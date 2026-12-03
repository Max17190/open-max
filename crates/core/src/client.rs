//! Streaming HTTP client for Chat Completions, Responses, and native Messages.
//! Serializes request bodies once before retries; enforces HTTPS for remote credentials and same-origin redirects.

mod anthropic;
mod responses;

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;

use crate::config::ReasoningEffort;
use crate::types::{ChatMessage, ToolCall, ToolCallFunction};

/// `/chat/completions` request body serialized once per call with frozen `RawValue` tool schemas and compat flags.
#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: WireMessages<'a>,
    // Omitted unless configured: some models reject any value but their own
    // default, and a server fills in its default when the field is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<usize>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// Wire transcript: trims tool-call text, gates reasoning on `reasoning_origin`, and adds `cache_control` marks.
struct WireMessages<'a> {
    messages: &'a [ChatMessage],
    origin: &'a str,
    marks: bool,
    prefer_reasoning_details: bool,
    /// Whether the endpoint reads images (see `ChatClient::images`).
    images: bool,
}

#[derive(Deserialize)]
struct ReasoningTextBlock<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: std::borrow::Cow<'a, str>,
    #[serde(default, borrow)]
    text: std::borrow::Cow<'a, str>,
}

pub(crate) fn details_repeat_plaintext(
    raw: &RawValue,
    mut remaining: &str,
    allow_other_blocks: bool,
) -> bool {
    let raw = raw.get();
    if remaining.is_empty() || raw.len() > MAX_RESPONSE_BYTES {
        return false;
    }
    // Compare blocks in order without assembling another copy of the text.
    let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw) else {
        return false;
    };
    for block in blocks {
        // A named Rust struct can deserialize from a JSON array, but a
        // reasoning block has to be an object on this wire.
        let raw = block.get().trim_start();
        if !raw.starts_with('{') {
            return false;
        }
        let Ok(block) = serde_json::from_str::<ReasoningTextBlock<'_>>(raw) else {
            return false;
        };
        match block.kind.as_ref() {
            "reasoning.text" if allow_other_blocks || !block.text.is_empty() => {}
            _ if allow_other_blocks => continue,
            _ => return false,
        }
        let Some(tail) = remaining.strip_prefix(block.text.as_ref()) else {
            return false;
        };
        remaining = tail;
    }
    remaining.is_empty()
}

fn chat_replay(message: &ChatMessage, origin: &str, prefer_details: bool) -> (bool, bool) {
    let replay = message.reasoning_origin.as_deref() == Some(origin);
    let mut plaintext = [
        message.reasoning_content.as_deref(),
        message.reasoning.as_deref(),
    ]
    .into_iter()
    .flatten();
    let repeated = replay
        && prefer_details
        && plaintext.next().is_some_and(|text| {
            plaintext.all(|other| other == text)
                && message
                    .reasoning_details
                    .as_deref()
                    .is_some_and(|raw| details_repeat_plaintext(raw, text, true))
        });
    (replay, replay && !repeated)
}

/// True for an assistant turn that would serialize empty (no text, calls, or replayed reasoning).
pub(crate) fn blank_on_wire(message: &ChatMessage, replay: bool) -> bool {
    message.role == "assistant"
        && message.content.as_deref().is_none_or(str::is_empty)
        && message.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
        && !(replay
            && (message.reasoning_content.is_some()
                || message.reasoning.is_some()
                || message.reasoning_details.is_some()))
}

/// Compact label for one tool message's images on the Chat Completions wire.
fn image_label(m: &ChatMessage) -> &str {
    let first = m
        .content
        .as_deref()
        .and_then(|s| s.lines().next())
        .unwrap_or("")
        .trim();
    let clean = first
        .strip_suffix(", shown to you as an image")
        .unwrap_or(first);
    let end = clean
        .char_indices()
        .nth(120)
        .map_or(clean.len(), |(i, _)| i);
    let label = clean[..end].trim();
    if label.is_empty() {
        m.tool_call_id.as_deref().unwrap_or("tool result")
    } else {
        label
    }
}

impl Serialize for WireMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let sent: Vec<&ChatMessage> = self
            .messages
            .iter()
            .filter(|m| !blank_on_wire(m, m.reasoning_origin.as_deref() == Some(self.origin)))
            .collect();
        let last = sent.len().saturating_sub(1);
        let mut run = 0; // Where the current run of tool results began.
        serializer.collect_seq(sent.iter().enumerate().flat_map(|(at, m)| {
            let (replay, plain) = chat_replay(m, self.origin, self.prefer_reasoning_details);
            // Emit tool-result images in a trailing user message (which takes the tail cache mark).
            if m.role != "tool" { run = at + 1; }
            let ends_run = m.role == "tool" && sent.get(at + 1).is_none_or(|next| next.role != "tool");
            let images: Vec<(&str, &crate::types::Image)> = sent[run..=at].iter()
                .filter(|_| self.images && ends_run)
                .flat_map(|m| {
                    let fallback = image_label(m);
                    m.images.iter().flatten().map(move |img| (img.label.as_deref().filter(|l| !l.is_empty()).unwrap_or(fallback), img))
                })
                .collect();
            let mark = self.marks && ((at == last && images.is_empty()) || m.role == "system");
            let text_mark = mark && matches!(m.role.as_str(), "system" | "user");
            let message = WireMessage {
                role: &m.role,
                content: wire_text(m).map(|text| WireContent { text, mark: text_mark }),
                tool_calls: m.tool_calls.as_deref().map(|calls| WireToolCalls { calls, replay }),
                tool_call_id: m.tool_call_id.as_deref(),
                reasoning_content: m.reasoning_content.as_deref().filter(|_| plain),
                reasoning: m.reasoning.as_deref().filter(|_| plain),
                reasoning_details: m.reasoning_details.as_deref().filter(|_| replay),
                cache_control: (mark && !text_mark).then(|| serde_json::json!({"type": "ephemeral"})),
            };
            let images = (!images.is_empty()).then(|| {
                let parts = images.iter().enumerate().flat_map(|(idx, (label, image))| [
                    serde_json::json!({"type": "text", "text": format!("Image {}: {label}", idx + 1)}),
                    serde_json::json!({"type": "image_url", "image_url": {"url": image.data_url()}}),
                ]);
                let text = serde_json::json!({"type": "text", "text": "The images the tool results above returned."});
                let mut content: Vec<Value> = std::iter::once(text).chain(parts).collect();
                if self.marks && at == last {
                    content.last_mut().unwrap()["cache_control"] = serde_json::json!({"type": "ephemeral"});
                }
                WireItem::Images(serde_json::json!({"role": "user", "content": content}))
            });
            std::iter::once(WireItem::Message(message)).chain(images)
        }))
    }
}

/// A message on the Chat Completions wire, or the user message that carries
/// a run of tool results' images.
#[derive(Serialize)]
#[serde(untagged)]
enum WireItem<'a> {
    Message(WireMessage<'a>),
    Images(Value),
}

/// Outgoing message text: trims trailing separator whitespace on tool-calling replies to preserve prefix-cache hits.
fn wire_text(message: &ChatMessage) -> Option<&str> {
    let text = message.content.as_deref()?;
    if message.role != "assistant" || message.tool_calls.as_deref().is_none_or(<[_]>::is_empty) {
        return Some(text);
    }
    Some(text.trim_end()).filter(|text| !text.is_empty())
}

/// Wire message matching `ChatMessage` field order so unmarked messages keep identical bytes.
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

/// Wire content: plain text, or one `cache_control` text part when marked and non-empty.
struct WireContent<'a> {
    text: &'a str,
    mark: bool,
}

impl Serialize for WireContent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.mark && !self.text.is_empty() {
            serializer.collect_seq([serde_json::json!({"type": "text", "text": self.text, "cache_control": {"type": "ephemeral"}})])
        } else {
            serializer.serialize_str(self.text)
        }
    }
}

/// One message's tool calls on the wire, each carrying its `extra_content`
/// only when `replay` says the receiver produced it.
struct WireToolCalls<'a> {
    calls: &'a [ToolCall],
    replay: bool,
}

impl Serialize for WireToolCalls<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.calls.iter().map(|c| WireToolCall {
            id: &c.id,
            kind: &c.kind,
            function: &c.function,
            extra_content: c.extra_content.as_deref().filter(|_| self.replay),
        }))
    }
}

/// One tool call on the wire. Fields, order, and skip rules follow
/// `ToolCall`, so a call without `extra_content` keeps its exact bytes.
#[derive(Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    function: &'a ToolCallFunction,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_content: Option<&'a RawValue>,
}

/// Serialize the Chat Completions body once, embedding the frozen `tools_wire`
/// bytes via `RawValue` and applying provider compat, origin, and cache-mark rules.
fn serialize_chat_request_body(
    client: &ChatClient,
    messages: &[ChatMessage],
    limit: usize,
    tools_wire: &str,
) -> Result<Vec<u8>, String> {
    let include_tools = !tools_wire.is_empty() && tools_wire != "[]";
    // Borrow the frozen wire as RawValue: validation only, no Value rebuild.
    // Serialize writes these exact bytes into the body.
    let tools: Option<&RawValue> = include_tools
        .then(|| serde_json::from_str(tools_wire))
        .transpose()
        .map_err(|e| format!("invalid tools wire JSON: {e}"))?;
    let (origin, completion) = (client.origin(), client.use_max_completion_tokens);
    let req = ChatCompletionRequest {
        model: &client.model,
        messages: WireMessages {
            messages,
            origin: &origin,
            marks: client.cache_marks(),
            prefer_reasoning_details: client.prefers_reasoning_details(),
            images: client.images,
        },
        temperature: client.temperature,
        reasoning_effort: client.wire_reasoning_effort(),
        max_tokens: (!completion).then_some(limit),
        max_completion_tokens: completion.then_some(limit),
        stream: true,
        stream_options: client.send_stream_options.then_some(StreamOptions {
            include_usage: true,
        }),
        tools,
        tool_choice: include_tools.then_some("auto"),
    };
    serde_json::to_vec(&req).map_err(|e| format!("failed to serialize chat request: {e}"))
}

/// Incremental output from a streaming completion.
pub enum StreamDelta {
    Content(String),
    Reasoning(String),
    /// Emitted before each retry backoff (everything streamed on the failed attempt is void).
    Retry {
        attempt: u32,
        max_attempts: u32,
        reason: String,
    },
    /// What the server reported for an attempt about to be sent again: paid
    /// for, so the caller charges it, but never the size of this reply.
    Usage(Usage),
    ThoughtRepresentationRefused,
}

/// `finish_reason` for an EOF before `[DONE]` or a finish chunk (distinct from `stop`).
pub const TRUNCATED: &str = "truncated";

// Bound wire input, including reasoning, unterminated lines, and tool arguments.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 128;
/// Default idle silence limit before ending an attempt; overridden by `idle_timeout_secs`.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// How long a Chat Completions stream is waited for after its finish, for the usage chunk and `[DONE]`.
const FINISHED_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Reads what is left of a body after the reply's last event, beside the turn and for at most a second. A body read
/// to its end gives its connection back for the next request; one dropped unread closes it, and the next opens a new one.
fn drain(mut stream: impl futures_util::Stream + Send + Unpin + 'static) {
    tokio::spawn(tokio::time::timeout(
        std::time::Duration::from_secs(1),
        async move { while stream.next().await.is_some() {} },
    ));
}

#[derive(Default)]
pub struct CompletionResult {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    /// Reply reasoning under the server's key (at most one set; stamped with `origin`).
    pub reasoning_content: Option<String>,
    pub reasoning: Option<String>,
    /// Opaque structured reasoning/output items for same-origin replay (omitted when empty).
    pub reasoning_details: Option<Box<RawValue>>,
    /// The server's reason, or `cancelled` (we stopped reading) or
    /// [`TRUNCATED`] (the server stopped writing without ever finishing).
    pub finish_reason: String,
    /// Server-reported token accounting, when the backend provides it.
    pub usage: Option<Usage>,
    /// True when the protocol (Responses / native Messages) verified every call
    /// in `tool_calls` completed before a `max_tokens` cut, so all kept calls run.
    pub calls_complete: bool,
}

impl CompletionResult {
    /// A Chat Completions refusal comes in its own field. Its text is the reply only when the model wrote none,
    /// and a reply that then stopped with no call ends as `refusal`: its own end, not a cut or an empty reply.
    fn take_refusal(&mut self, refusal: String, on_delta: &mut impl FnMut(StreamDelta)) {
        if self.content.is_empty() && !refusal.is_empty() {
            if self.tool_calls.is_empty() && self.finish_reason == "stop" {
                self.finish_reason = "refusal".into();
            }
            on_delta(StreamDelta::Content(refusal.clone()));
            self.content = refusal;
        }
    }

    pub(crate) fn hit_output_cap(&self, limit: usize) -> bool {
        // Some servers report tool_calls even when the arguments hit the cap, and some send no usage: a last call
        // whose JSON stops before it closes is cut whatever was reported (blank is a call with no arguments).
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

    /// Whether this reply stopped below the limit, past half of it, within one token of where an earlier one did
    /// (its reasoning count, else its output): a cap the provider applies without reporting it. Remembers the count.
    pub(crate) fn repeats_a_stop(&self, stops: &mut Vec<u64>, limit: usize) -> bool {
        let Some(n) = self
            .usage
            .map(|u| u.reasoning_tokens.unwrap_or(u.completion_tokens))
            .filter(|&n| n.saturating_mul(2) >= limit as u64 && n < limit as u64)
        else {
            return false;
        };
        stops.push(n);
        stops[..stops.len() - 1].iter().any(|&c| c.abs_diff(n) <= 1)
    }

    pub(crate) fn empty_reply_error(&self) -> String {
        let output = self
            .usage
            .map(|u| format!(" after {} output tokens", u.completion_tokens))
            .unwrap_or_default();
        format!("the model's reply had no text and no tool call (finish_reason {}{output}), so the turn ended without an answer", self.finish_reason)
    }

    fn normalize_empty_tool_arguments(mut self, limit: usize) -> Self {
        // Fill `{}` for completed no-arg calls, but leave a cap-cut last call blank so dispatch rejects it.
        let complete = self
            .tool_calls
            .len()
            .saturating_sub(usize::from(self.hit_output_cap(limit)));
        for call in self.tool_calls.iter_mut().take(complete) {
            if call.function.arguments.trim().is_empty() {
                call.function.arguments = "{}".into();
            }
        }
        self
    }
}

/// Server-reported token usage (`completion_tokens` counts against output cap; `output_tokens` is billed).
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: Option<u64>,
    /// The reasoning inside `output_tokens`, when the server reports it.
    pub reasoning_tokens: Option<u64>,
    /// The prompt written to the cache, inside `prompt_tokens`, when the server reports it: priced apart from both
    /// fresh and cached input, so it is kept apart too.
    pub cache_write_tokens: Option<u64>,
}

/// Streaming client for Chat Completions, Responses, and native Messages APIs,
/// including compatible local servers, cloud gateways, and private proxies.
#[derive(Clone)]
pub struct ChatClient {
    wire_api: crate::providers::WireApi,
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
    /// Whether the endpoint reads images: when not, a stored tool result's
    /// images stay in the session and only its text goes out.
    pub(crate) images: bool,
    /// How long the endpoint may send nothing before an attempt ends.
    idle_timeout: std::time::Duration,
    /// Why the settings key was withheld from this endpoint, for a 401 to
    /// report (see `ActiveEndpoint::key_hint`).
    key_hint: Option<String>,
    /// The prompt cache key of the conversation this client serves (see
    /// `for_conversation`).
    cache_key: Option<String>,
    pub(crate) reply_bounds: (usize, usize), // The longest reply and the window: bound a notes reply asked again higher.
    http: reqwest::Client,
}

#[derive(Default)]
struct PartialToolCall {
    // The streamed `index` that opened this call, if the server sent one.
    index: Option<u64>,
    id: String,
    name: String,
    // Pieces equal to `name` held back since it last grew: a repeat of the
    // whole name unless a different piece follows them.
    name_repeats: usize,
    arguments: String,
    extra_content: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct StreamChunk {
    // A failure line may carry no choices at all, or `choices: null`.
    choices: Option<Vec<StreamChoice>>,
    // Sent on the final chunk when the request asks for it via stream_options.
    // Kept untyped and read by [`parse_usage`]: a count typed as a float
    // (`12.0`) failed the whole chunk, and the reply text beside it.
    usage: Option<Value>,
    // A failure the server reports after its 200 has gone out: alone on its
    // line, or beside a choice that ends with finish_reason `error`.
    error: Option<Value>,
}

/// Parse token usage from any wire (`prompt_tokens`/`input_tokens`, adding Messages cache tokens and billed reasoning).
fn parse_usage(usage: &Value) -> Option<Usage> {
    if !usage.is_object() {
        return None;
    }
    let count = |key: &str| {
        usage.pointer(key).and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
        })
    };
    let input = [
        "/input_tokens",
        "/cache_creation_input_tokens",
        "/cache_read_input_tokens",
    ];
    let prompt_tokens = count("/prompt_tokens").unwrap_or_else(|| {
        input
            .iter()
            .filter_map(|k| count(k))
            .fold(0, u64::saturating_add)
    });
    let completion_tokens = count("/completion_tokens")
        .or_else(|| count("/output_tokens"))
        .unwrap_or(0);
    let reasoning_tokens = count("/completion_tokens_details/reasoning_tokens")
        .or_else(|| count("/output_tokens_details/reasoning_tokens"))
        .or_else(|| count("/reasoning_tokens"));
    let beside = reasoning_tokens.filter(|r| {
        count("/total_tokens")
            == Some(
                prompt_tokens
                    .saturating_add(completion_tokens)
                    .saturating_add(*r),
            )
    });
    Some(Usage {
        prompt_tokens,
        completion_tokens,
        output_tokens: completion_tokens.saturating_add(beside.unwrap_or(0)),
        cached_tokens: [
            "/prompt_tokens_details/cached_tokens",
            "/prompt_cache_hit_tokens",
            "/input_tokens_details/cached_tokens",
            input[2],
        ]
        .iter()
        .find_map(|k| count(k)),
        reasoning_tokens,
        cache_write_tokens: [
            input[1],
            "/prompt_tokens_details/cache_write_tokens",
            "/input_tokens_details/cache_write_tokens",
        ]
        .iter()
        .find_map(|k| count(k)),
    })
}

#[derive(Deserialize)]
struct StreamChoice {
    finish_reason: Option<String>,
    // Some servers omit `delta` entirely on the final finish_reason chunk,
    // and some send it as null.
    delta: Option<StreamDeltaJson>,
    // Whole JSON reply arriving through the stream path (no `delta`); re-parsed whole below.
    message: Option<serde::de::IgnoredAny>,
    // A failure can ride the choice instead of the chunk.
    error: Option<Value>,
}

#[derive(Deserialize, Default)]
struct StreamDeltaJson {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    // Kept untyped, so an entry of a shape this client does not expect
    // cannot fail the whole chunk and the content beside it.
    reasoning_details: Option<Value>,
    tool_calls: Option<Vec<ToolCallDelta>>,
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    index: Option<u64>,
    id: Option<String>,
    function: Option<ToolCallFnDelta>,
    // Opaque: any JSON value parses, so it cannot fail the chunk either.
    extra_content: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ToolCallFnDelta {
    name: Option<String>,
    // A string on the wire, but some gateways send the object itself.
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
        // Process-global HTTP pool so per-turn ChatClient rebuilds reuse TCP/TLS connections.
        static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let http = HTTP
            .get_or_init(|| {
                let builder = reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(10))
                    // No overall timeout: local generations can legitimately
                    // take minutes. `stream_chat` ends an attempt on silence.
                    .redirect(reqwest::redirect::Policy::custom(same_server_redirect));
                // Tests talk to stub servers on loopback, which a developer's
                // proxy variables must not reroute (see [`through_proxy`]).
                #[cfg(test)]
                let builder = builder.no_proxy();
                builder.build().expect("failed to build http client")
            })
            .clone();
        Self {
            wire_api: crate::providers::WireApi::ChatCompletions,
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
        }
    }

    /// Build a client from a resolved multi-provider endpoint.
    pub fn from_endpoint(ep: &crate::providers::ActiveEndpoint) -> Self {
        Self {
            wire_api: ep.wire_api,
            reasoning_effort: ep.reasoning_effort,
            chatgpt: ep.chatgpt.clone(),
            idle_timeout: ep.idle_timeout_secs.map_or(IDLE_TIMEOUT, |secs| {
                std::time::Duration::from_secs(secs.max(1))
            }),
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

    /// Key requests by a hash of the conversation's root session id so forks
    /// and rewinds share cache entries (`prompt_cache_key` on Responses, or
    /// `cache_route` header on matching Chat Completions providers).
    pub fn for_conversation(mut self, root: &str) -> Self {
        let mut key = crate::ledger::sha256_hex(format!("prompt cache\n{root}").as_bytes());
        key.truncate(16);
        self.cache_key = Some(key);
        self
    }

    fn prefers_reasoning_details(&self) -> bool {
        self.wire_api == crate::providers::WireApi::ChatCompletions
            && (self.prefer_reasoning_details
                || crate::providers::url_host(&self.base_url).as_deref() == Some("openrouter.ai"))
    }

    /// Key calibration by the replay format as well as the route. Changing
    /// a proxy's compatibility setting changes the estimate, but stored
    /// reasoning still belongs to the same endpoint.
    pub(crate) fn message_estimator<'a>(
        &self,
        origin: &'a str,
    ) -> (String, impl Fn(&ChatMessage) -> usize + 'a) {
        let chat = self.wire_api == crate::providers::WireApi::ChatCompletions;
        let prefer_details = self.prefers_reasoning_details();
        let ratio_origin = if prefer_details {
            format!("{origin}:details")
        } else {
            origin.to_owned()
        };
        let images = self.images;
        // A stored image an endpoint does not read is not sent, so not counted.
        let estimate = move |message: &ChatMessage| {
            let (replay, plain) = if chat {
                chat_replay(message, origin, prefer_details)
            } else {
                (message.reasoning_origin.as_deref() == Some(origin), false)
            };
            let tokens = message.estimated_tokens_with_replay(replay, plain);
            if images {
                tokens
            } else {
                tokens - message.image_tokens()
            }
        };
        (ratio_origin, estimate)
    }

    /// Sticky cache-routing header for Chat Completions (`providers::CACHE_ROUTES`), unless provider headers override it.
    fn cache_route(&self) -> Option<(&'static str, &str)> {
        let (.., name) = crate::providers::CACHE_ROUTES
            .iter()
            .find(|(host, prefix, _)| {
                crate::providers::serves(&self.base_url, &self.model, host, prefix)
            })?;
        let own = self
            .headers
            .iter()
            .any(|(header, _)| header.eq_ignore_ascii_case(name));
        (self.wire_api == crate::providers::WireApi::ChatCompletions && !own)
            .then_some((*name, self.cache_key.as_deref()?))
    }

    fn request_headers(&self, key: Option<&str>, beta: Option<&str>) -> Vec<(String, String)> {
        let (mut out, mut betas) = (Vec::<(String, String)>::new(), Vec::<&str>::new());
        let eq = str::eq_ignore_ascii_case;
        let has = |v: &[(String, String)], k| v.iter().any(|(n, _)| eq(n, k));
        let user = self.headers.iter().map(|(n, v)| (n.as_str(), v.as_str()));
        for (n, v) in user.chain(beta.map(|b| ("anthropic-beta", b))) {
            if eq(n, "anthropic-beta") {
                for p in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !betas.iter().any(|x| eq(x, p)) {
                        betas.push(p);
                    }
                }
            } else if !((eq(n, "content-type") || eq(n, "authorization")) && has(&out, n)) {
                out.push((n.into(), v.into()));
            }
        }
        let msg = self.wire_api == crate::providers::WireApi::Anthropic;
        let bearer = !msg && !has(&out, "authorization");
        let extra = [
            (!has(&out, "content-type")).then(|| ("content-type", "application/json".into())),
            key.filter(|_| msg).map(|k| ("x-api-key", k.into())),
            key.filter(|_| bearer)
                .map(|k| ("authorization", format!("Bearer {k}"))),
            (msg && !has(&out, "anthropic-version"))
                .then(|| ("anthropic-version", "2023-06-01".into())),
            (!betas.is_empty()).then(|| ("anthropic-beta", betas.join(","))),
            self.cache_route().map(|(n, v)| (n, v.into())),
        ];
        out.extend(extra.into_iter().flatten().map(|(k, v)| (k.into(), v)));
        out
    }

    /// True when this Chat Completions route requires explicit `cache_control` marks (`providers::CACHE_MARKS`).
    fn cache_marks(&self) -> bool {
        let host = crate::providers::url_host(&self.base_url);
        let model = self.model.trim_start_matches('~').to_ascii_lowercase();
        self.wire_api == crate::providers::WireApi::ChatCompletions
            && crate::providers::CACHE_MARKS
                .iter()
                .any(|(h, prefix)| host.as_deref() == Some(*h) && model.starts_with(prefix))
    }

    /// Top-level effort and mid-conversation `(index, level)` updates for routes in `providers::EFFORT_UPDATES`.
    pub(crate) fn wire_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort.filter(|&e| {
            !(e == ReasoningEffort::None && self.model.to_ascii_lowercase().contains("ergo"))
        })
    }

    pub(crate) fn effort_plan(
        &self,
        messages: &[ChatMessage],
    ) -> (Option<ReasoningEffort>, Vec<(usize, ReasoningEffort)>) {
        let (current, model, origin) = (
            (self.wire_reasoning_effort(), Vec::new()),
            self.model
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
            self.origin(),
        );
        if self.chatgpt.is_some()
            || !crate::providers::EFFORT_UPDATES
                .iter()
                .any(|(wire, prefix)| *wire == self.wire_api && model.starts_with(prefix))
        {
            return current;
        }
        let mut chosen = messages.iter().enumerate().filter_map(|(i, m)| {
            let (level, route) = m.effort.as_deref()?.split_once(' ')?;
            let answered = messages[i + 1..]
                .iter()
                .find(|m| m.effort.is_some() || m.role == "assistant")
                .is_none_or(|m| m.role == "assistant");
            Some((
                i,
                ReasoningEffort::parse(level)
                    .ok()
                    .filter(|_| route == origin && answered)?,
            ))
        });
        let Some((_, opening)) = chosen.next() else {
            return current;
        };
        let (mut running, mut changes) = (opening, Vec::new());
        for (i, effort) in chosen {
            if effort == running {
                continue;
            }
            let Some(level) = effort else { return current };
            changes.push((i, level));
            running = effort;
        }
        if running == self.reasoning_effort {
            (opening, changes)
        } else {
            current
        }
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            match self.wire_api {
                crate::providers::WireApi::ChatCompletions => "chat/completions",
                crate::providers::WireApi::Responses => "responses",
                crate::providers::WireApi::Anthropic => "messages",
            }
        )
    }

    /// True when the request sends any credential (ChatGPT auth, API key, credential header, or URL userinfo).
    fn sends_credential(&self) -> bool {
        self.chatgpt.is_some()
            || self.api_key.as_deref().is_some_and(|key| !key.is_empty())
            || self
                .headers
                .iter()
                .any(|(name, _)| is_credential_header(name))
            || reqwest::Url::parse(self.base_url.trim())
                .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
    }

    /// Effort and route stamp for `effort_plan`.
    pub(crate) fn effort_stamp(&self) -> String {
        format!(
            "{} {}",
            self.reasoning_effort
                .map_or("default", ReasoningEffort::as_str),
            self.origin()
        )
    }

    /// Whether this route supports mid-conversation effort updates without changing top-level effort.
    pub(crate) fn supports_effort_updates(&self) -> bool {
        crate::providers::route_supports_effort_updates(
            self.wire_api,
            &self.model,
            self.chatgpt.is_some(),
        )
    }

    /// Build a cache-safe `Low`-effort client and notes transcript for `summarize_compaction`
    /// on `EFFORT_UPDATES`-capable endpoints when current effort is above `Low`.
    /// Returns `None` if downgrading would alter the top-level effort or any earlier update.
    pub(crate) fn low_effort_notes(
        &self,
        sent: &[ChatMessage],
    ) -> Option<(Self, Vec<ChatMessage>)> {
        use ReasoningEffort::{High, Low, Max, Medium, XHigh};
        if !self.supports_effort_updates()
            || !matches!(self.reasoning_effort, Some(Medium | High | XHigh | Max))
            || !crate::providers::effort_levels(&self.base_url, self.wire_api, &self.model)
                .contains(&"low")
        {
            return None;
        }
        let orig_notes = crate::compaction::notes_messages(self, sent);
        let orig_plan = self.effort_plan(&orig_notes);
        let mut low = self.clone();
        low.reasoning_effort = Some(Low);
        let low_notes = crate::compaction::notes_messages(&low, sent);
        let low_plan = low.effort_plan(&low_notes);
        let prior = |changes: &[(usize, ReasoningEffort)]| -> Vec<_> {
            changes
                .iter()
                .copied()
                .filter(|(i, _)| *i < sent.len())
                .collect()
        };
        (low_plan.0 == orig_plan.0 && prior(&low_plan.1) == prior(&orig_plan.1))
            .then_some((low, low_notes))
    }

    /// 16-hex-char hash of route (normalized base_url, model, wire, credential,
    /// and headers) so opaque reasoning only returns to the endpoint that made it.
    pub fn origin(&self) -> String {
        let mut key = format!(
            "{}\n{}\n{}",
            self.base_url.trim_end_matches('/'),
            self.model,
            self.api_key.as_deref().unwrap_or("")
        );
        if self.wire_api == crate::providers::WireApi::Responses {
            key.push_str("\nresponses");
        }
        if self.wire_api == crate::providers::WireApi::Anthropic {
            key.push_str("\nanthropic");
        }
        if let Some(auth) = &self.chatgpt {
            key.push_str(&format!("\n{}", auth.identity));
        }
        for (name, value) in &self.headers {
            key.push_str(&format!("\n{}:{value}", name.to_ascii_lowercase()));
        }
        let mut origin = crate::ledger::sha256_hex(key.as_bytes());
        origin.truncate(16);
        origin
    }

    /// Stream a completion (or parse one-shot JSON) up to `limit` tokens using frozen `tools_wire`.
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        limit: usize,
        tools_wire: &str,
        cancelled: Arc<crate::state::CancelToken>,
        mut on_delta: impl FnMut(StreamDelta),
    ) -> Result<CompletionResult, String> {
        crate::providers::validate_reasoning_effort(
            &self.base_url,
            self.wire_api,
            &self.model,
            self.reasoning_effort,
        )?;
        if self.wire_api == crate::providers::WireApi::Anthropic {
            let keys = self
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("x-api-key"))
                .count();
            if keys > usize::from(self.api_key.is_none()) {
                return Err("native Messages requires one API key source".into());
            }
        }
        if self.chatgpt.is_some()
            && (self.wire_api != crate::providers::WireApi::Responses
                || self.base_url != crate::chatgpt::API
                || !self.headers.is_empty()
                || self.api_key.is_some())
        {
            return Err("ChatGPT credentials require the fixed OpenAI endpoint without custom credentials or headers".into());
        }
        if self.sends_credential() {
            if let Some(refusal) = plain_http_refusal(&self.base_url) {
                return Err(refusal);
            }
        }
        // Serialize once before retries so every attempt sends identical bytes.
        let body = if self.wire_api == crate::providers::WireApi::Anthropic {
            anthropic::serialize(self, messages, limit, tools_wire)?
        } else if self.wire_api == crate::providers::WireApi::Responses {
            responses::serialize(self, messages, limit, tools_wire)?
        } else {
            serialize_chat_request_body(self, messages, limit, tools_wire)?
        };
        // Native Messages takes an effort change as history under its beta.
        let beta = (self.wire_api == crate::providers::WireApi::Anthropic
            && !self.effort_plan(messages).1.is_empty())
        .then_some(crate::providers::EFFORT_BETA);

        let mut attempt = 0u32;
        // Attempts in a row that never reached the endpoint; any other
        // outcome, including a later transport fault, resets it.
        let mut unreached = 0u32;
        // Replies cut after their text began.
        let mut cuts = 0u32;
        let mut budget = MAX_ATTEMPTS;
        loop {
            attempt += 1;
            let access = if let Some(auth) = &self.chatgpt {
                tokio::select! {
                    result = auth.access() => Some(result?),
                    _ = cancelled.cancelled() => return Ok(cancelled_response()),
                }
            } else {
                None
            };
            let key = access
                .as_deref()
                .or(self.api_key.as_deref())
                .filter(|key| !key.is_empty());
            let req = self.request_headers(key, beta).into_iter().fold(
                self.http.post(self.endpoint()).body(body.clone()),
                |req, (n, v)| req.header(n, v),
            );
            // Keep cancellation responsive during long prompt prefill; only full `idle_timeout` silence aborts.
            let send_result = tokio::select! {
                r = tokio::time::timeout(self.idle_timeout, req.send()) => r,
                _ = cancelled.cancelled() => return Ok(cancelled_response()),
            };
            let resp = match send_result {
                Ok(Ok(r)) => r,
                // Wedged upstream (no status line within idle_timeout): retry like any pre-body transport fault.
                Err(_) => {
                    unreached = 0;
                    let msg = format!("request failed: {}", silence(self.idle_timeout));
                    if attempt < budget {
                        if !resend_after(
                            attempt,
                            budget,
                            &msg,
                            backoff(attempt, None),
                            &cancelled,
                            &mut on_delta,
                        )
                        .await
                        {
                            return Ok(cancelled_response());
                        }
                        continue;
                    }
                    return Err(msg);
                }
                Ok(Err(e)) => {
                    unreached = if e.is_connect() || e.is_timeout() {
                        unreached + 1
                    } else {
                        0
                    };
                    // Cap retry announcement at UNREACHED_ATTEMPTS consecutive connect/timeout failures.
                    let last = match unreached {
                        0 => budget,
                        n => budget.min(attempt + UNREACHED_ATTEMPTS - n),
                    };
                    let (msg, repair) = never_connected(&e, e.url().is_some_and(through_proxy))
                        .unwrap_or_else(|| {
                            (format!("request failed: {}", describe_transport(&e)), "")
                        });
                    if attempt < last && (e.is_connect() || e.is_timeout() || e.is_request()) {
                        if !resend_after(
                            attempt,
                            last,
                            &msg,
                            backoff(attempt, None),
                            &cancelled,
                            &mut on_delta,
                        )
                        .await
                        {
                            return Ok(cancelled_response());
                        }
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
            let status = resp.status();
            // The server's wait governs a resend whether it refused the request by status or failed
            // it inside a 200. An ask past the cap outlasts any wait this turn takes, so is not resent.
            let asked = retry_after_secs(resp.headers());
            let beyond_cap = asked.filter(|&secs| secs > RETRY_AFTER_CAP_SECS);
            if !status.is_success() {
                let code = status.as_u16();
                let request_id = resp
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = match read_body(resp, &cancelled, self.idle_timeout).await {
                    Ok(Some(body)) => body,
                    Ok(None) => return Ok(cancelled_response()),
                    Err(_)
                        if (is_gateway_status(code) || matches!(code, 408 | 429))
                            && !cancelled.is_cancelled() =>
                    {
                        Vec::new()
                    }
                    Err(e) => return Err(format!("backend returned {status}: {e}")),
                };
                let text = String::from_utf8_lossy(&body);
                let message = if self.wire_api == crate::providers::WireApi::Responses {
                    responses::http_failure(&text, request_id.as_deref())
                } else {
                    describe_backend(&text)
                };
                if matches!(code, 400 | 422)
                    && (thought_requires_text(&message)
                        || serde_json::from_str::<Value>(&text)
                            .ok()
                            .is_some_and(|body| {
                                body["error"]["metadata"]["raw"]
                                    .as_str()
                                    .is_some_and(thought_requires_text)
                            }))
                {
                    let origin = self.origin();
                    if messages.iter().any(|m| {
                        m.reasoning_origin.as_deref() == Some(&origin)
                            && blank_on_wire(m, false)
                            && !blank_on_wire(m, true)
                    }) {
                        on_delta(StreamDelta::ThoughtRepresentationRefused);
                    }
                }
                let mut err = format!("backend returned {status}: {message}");
                if let Some(hint) = temperature_hint(self.temperature, &message) {
                    err.push_str(&hint);
                }
                if code == 401 {
                    if let Some(hint) = &self.key_hint {
                        err.push_str(hint);
                    }
                }
                let exhausted = quota_exhausted(&text)
                    || (self.wire_api == crate::providers::WireApi::Responses
                        && responses::plan_limit(&text));
                if code == 429 && !exhausted {
                    budget = budget.max(RATE_LIMIT_ATTEMPTS);
                } else if is_gateway_status(code) {
                    budget = budget.max(GATEWAY_ATTEMPTS);
                }
                if attempt < budget
                    && is_retryable_status(code)
                    && !exhausted
                    && beyond_cap.is_none()
                {
                    if !resend_after(
                        attempt,
                        budget,
                        &err,
                        backoff(attempt, asked),
                        &cancelled,
                        &mut on_delta,
                    )
                    .await
                    {
                        return Ok(cancelled_response());
                    }
                    continue;
                }
                return Err(naming_wait(err, beyond_cap));
            }
            let is_json = self.wire_api == crate::providers::WireApi::ChatCompletions
                && resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.contains("application/json"));

            // Some servers ignore `stream` and return a complete JSON body.
            if is_json {
                let Some(body) = read_body(resp, &cancelled, self.idle_timeout).await? else {
                    return Ok(cancelled_response());
                };
                let v: Value =
                    serde_json::from_slice(&body).map_err(|e| format!("bad JSON response: {e}"))?;
                // HTTP 200 carrying an error payload (nothing streamed yet): apply standard retry rules.
                let choice = &v["choices"][0];
                let error = [&v["error"], &choice["error"]]
                    .into_iter()
                    .find(|e| !e.is_null());
                if error.is_some() || choice["finish_reason"] == "error" {
                    let failure = server_failure(
                        error.unwrap_or(&Value::Null),
                        &String::from_utf8_lossy(&body),
                    );
                    budget = failure.budget(budget);
                    if failure.retryable && attempt < budget && beyond_cap.is_none() {
                        if !resend_after(
                            attempt,
                            budget,
                            &failure.message,
                            backoff(attempt, asked),
                            &cancelled,
                            &mut on_delta,
                        )
                        .await
                        {
                            return Ok(cancelled_response());
                        }
                        continue;
                    }
                    return Err(naming_wait(failure.message, beyond_cap));
                }
                return parse_complete_response(&v, &mut on_delta)
                    .map(|reply| reply.normalize_empty_tool_arguments(limit));
            }

            let mut streamed_partial = false;
            let (reply, unfinished) = match self.wire_api {
                crate::providers::WireApi::Anthropic => {
                    let (mut reply, unfinished) = Box::pin(anthropic::read(
                        resp,
                        &cancelled,
                        self.idle_timeout,
                        &mut on_delta,
                        &mut streamed_partial,
                    ))
                    .await;
                    anthropic::stamp(&mut reply, &body)?;
                    (reply, unfinished)
                }
                crate::providers::WireApi::Responses => {
                    Box::pin(responses::read(
                        resp,
                        &cancelled,
                        self.idle_timeout,
                        &mut on_delta,
                        &mut streamed_partial,
                    ))
                    .await
                }
                crate::providers::WireApi::ChatCompletions => {
                    read_sse(resp, &cancelled, self.idle_timeout, &mut on_delta).await
                }
            };
            // Empty replies use the full retry budget; streams that already emitted
            // content, tool calls, or non-empty reasoning are capped at CUT_RETRIES.
            if let Some(Unfinished::Failed(f)) = &unfinished {
                budget = f.budget(budget);
            }
            let partial = streamed_partial
                || !reply.content.is_empty()
                || !reply.tool_calls.is_empty()
                || reply
                    .reasoning_content
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || reply.reasoning.as_deref().is_some_and(|s| !s.is_empty())
                || reply.reasoning_details.is_some();
            let restartable = !partial && attempt < budget;
            let cut = partial && attempt < budget && cuts < CUT_RETRIES;
            let (again, cut_last) = (
                " and is asked for again from its start",
                budget.min(attempt + CUT_RETRIES - cuts),
            );
            let (reason, wait, last) = match unfinished {
                // The network cut it: the server's headers never spoke to that.
                Some(Unfinished::Interrupted(reason) | Unfinished::Silent(reason))
                    if restartable =>
                {
                    (reason, backoff(attempt, None), budget)
                }
                Some(Unfinished::Silent(reason)) if cut && reply.content.is_empty() => {
                    (reason, backoff(attempt, None), cut_last)
                }
                Some(Unfinished::Interrupted(reason)) if cut => (
                    format!("the reply was cut short ({reason}){again}"),
                    backoff(attempt, None),
                    cut_last,
                ),
                Some(Unfinished::Failed(failure))
                    if failure.retryable && restartable && beyond_cap.is_none() =>
                {
                    (failure.message, backoff(attempt, asked), budget)
                }
                Some(Unfinished::Failed(f)) if f.retryable && cut && beyond_cap.is_none() => (
                    format!("the reply failed partway ({}){again}", f.message),
                    backoff(attempt, asked),
                    cut_last,
                ),
                // Never a truncated reply: the server said this one failed,
                // and a tool call it carried must not run.
                Some(Unfinished::Failed(failure)) => {
                    return Err(naming_wait(failure.message, beyond_cap))
                }
                _ => return Ok(reply.normalize_empty_tool_arguments(limit)),
            };
            cuts += u32::from(cut);
            if let Some(usage) = reply.usage {
                on_delta(StreamDelta::Usage(usage));
            }
            if !resend_after(attempt, last, &reason, wait, &cancelled, &mut on_delta).await {
                return Ok(cancelled_response());
            }
        }
    }
}

/// Why a stream ended without the reply it promised.
enum Unfinished {
    /// The network ended the stream before the server did: EOF with no
    /// terminator, or a read error before one.
    Interrupted(String),
    /// Nothing arrived for the idle interval: this client's own deadline,
    /// which a reply cut by it after its text began would only meet again.
    Silent(String),
    /// The server reported a failure inside the stream.
    Failed(ServerFailure),
}

/// Failure reported inside a 200 response rather than as an HTTP status.
#[derive(Default)]
struct ServerFailure {
    message: String,
    /// Rate limit, overload, or transient server fault worth retrying.
    retryable: bool,
    /// Non-quota rate limit (429 / rate_limit): given [`RATE_LIMIT_ATTEMPTS`].
    limited: bool,
    /// Transient gateway error (502/503/504/522/524): given [`GATEWAY_ATTEMPTS`].
    gateway: bool,
}

impl ServerFailure {
    pub(super) fn fatal(message: String) -> Self {
        Self {
            message,
            ..Self::default()
        }
    }
    fn budget(&self, b: u32) -> u32 {
        let b = b.max(u32::from(self.limited) * RATE_LIMIT_ATTEMPTS);
        b.max(u32::from(self.gateway) * GATEWAY_ATTEMPTS)
    }
}

/// Extract provider error message from an `error` object/string, falling back to `raw`.
fn server_failure(error: &Value, raw: &str) -> ServerFailure {
    let code = &error["code"];
    // A numeric code, sometimes sent as a string, is an HTTP status.
    let status = code.as_u64().or_else(|| code.as_str()?.parse().ok());
    // Only the code and type tell an exhausted quota from a rate limit: a
    // per-minute limit's message can say "quota" too, and is worth a retry.
    let kinds = || [code, &error["type"]].into_iter().filter_map(Value::as_str);
    let quota = kinds().any(|kind| kind.contains("quota"));
    let message = error["message"]
        .as_str()
        .or(error.as_str())
        .map_or_else(|| describe_backend(raw), |m| truncate(m, 600));
    let msg_lower = message.to_ascii_lowercase();
    let msg_rate_limited = status.is_none()
        && !quota
        && !msg_lower.contains("insufficient_quota")
        && (msg_lower.contains("rate limit reached") || msg_lower.contains("too many requests"));
    let retryable = !quota
        && match status {
            // Resent exactly when that status would be: a 501 inside a 200
            // is no more worth a retry than a 501 status.
            Some(status) => u16::try_from(status).is_ok_and(is_retryable_status),
            None => {
                msg_rate_limited
                    || kinds().any(|kind| {
                        ["rate_limit", "overloaded", "server_error"]
                            .iter()
                            .any(|k| kind.contains(k))
                    })
            }
        };
    let limited = retryable
        && (status == Some(429)
            || msg_rate_limited
            || kinds().any(|kind| kind.contains("rate_limit")));
    let gateway =
        retryable && status.is_some_and(|s| u16::try_from(s).is_ok_and(is_gateway_status));
    let code = match code {
        Value::Null => String::new(),
        // Without the quotes a JSON string would print with.
        Value::String(code) => format!(" ({code})"),
        code => format!(" ({code})"),
    };
    ServerFailure {
        message: format!("backend reported an error{code}: {message}"),
        retryable,
        limited,
        gateway,
    }
}

/// Parse an SSE stream to completion; returns `Some(reason)` only for retryable mid-stream faults.
async fn read_sse(
    resp: reqwest::Response,
    cancelled: &crate::state::CancelToken,
    idle: std::time::Duration,
    on_delta: &mut impl FnMut(StreamDelta),
) -> (CompletionResult, Option<Unfinished>) {
    let mut content = String::new();
    // One buffer per key, so the reply goes back under the key that carried
    // it. `None` until the server sends that key as a string, even an empty one.
    let mut reasoning_content: Option<String> = None;
    let mut reasoning: Option<String> = None;
    // Empty until the server sends `reasoning_details` with an entry in it.
    let mut reasoning_details: Vec<Value> = Vec::new();
    let mut open_details = OpenDetails::new();
    let mut partials: Vec<PartialToolCall> = Vec::new();
    let mut finish_reason = String::from("stop");
    let mut refusal = String::new();
    // Did the server ever say it was done (a `[DONE]` line or a
    // finish_reason chunk)? Without one, the stream ending means the
    // connection dropped mid-answer, not that the model finished.
    let mut saw_terminator = false;
    let mut finish_deadline: Option<tokio::time::Instant> = None;
    let mut usage: Option<Usage> = None;
    // Byte buffer: chunks can split multi-byte UTF-8 sequences, so text
    // conversion only happens on complete lines ('\n' is never part of a
    // multi-byte sequence).
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    let mut received = 0usize;
    let mut scanned = 0usize;
    // Set when something outside this client ended the stream unfinished:
    // the network cut it, or the server reported a failure in it.
    let mut unfinished: Option<Unfinished> = None;

    'outer: loop {
        // After the finish only the usage chunk and `[DONE]` are due, and they come at once: a server that sends
        // neither and holds the stream open (even with keepalive comments) is waited for until one fixed deadline,
        // not for the whole idle interval.
        let wait = match finish_deadline {
            Some(deadline) => match deadline.checked_duration_since(tokio::time::Instant::now()) {
                Some(left) if !left.is_zero() => left,
                _ => break,
            },
            None => idle,
        };
        let next = tokio::select! {
            c = tokio::time::timeout(wait, stream.next()) => c,
            _ = cancelled.cancelled() => {
                finish_reason = "cancelled".into();
                break;
            }
        };
        // Not a byte, not even a keepalive comment, for the whole idle
        // interval: the connection failed as surely as a cut, and ends the
        // same way. After the server finished, the reply stands.
        let Ok(next) = next else {
            if !saw_terminator {
                finish_reason = TRUNCATED.into();
                unfinished = Some(Unfinished::Silent(silence(idle)));
            }
            break;
        };
        let Some(chunk) = next else {
            if !saw_terminator {
                unfinished = Some(Unfinished::Interrupted(
                    "the stream ended before the reply finished".into(),
                ));
            }
            break;
        };
        let chunk = match chunk {
            Ok(chunk) if chunk.len() <= MAX_RESPONSE_BYTES - received => chunk,
            Ok(_) => {
                saw_terminator = false;
                finish_reason = TRUNCATED.into();
                break;
            }
            // Cut after finish_reason arrived (e.g. before `[DONE]`): keep the completed reply.
            Err(_) if saw_terminator => break,
            Err(e) => {
                finish_reason = TRUNCATED.into();
                // Stream body error (truncated chunk/connection): eligible for retry.
                unfinished = Some(Unfinished::Interrupted(describe_transport(&e)));
                break;
            }
        };
        received += chunk.len();
        buf.extend_from_slice(&chunk);

        while let Some(rel) = buf[scanned..].iter().position(|&b| b == b'\n') {
            let pos = scanned + rel;
            scanned = 0;
            let rest = buf.split_off(pos + 1);
            let consumed = std::mem::replace(&mut buf, rest);
            let line = consumed[..pos].trim_ascii();
            if line.is_empty() || line.first() == Some(&b':') {
                continue;
            }
            let Some(data) = data_line(line) else {
                continue;
            };
            if data == b"[DONE]" {
                saw_terminator = true;
                drain(stream);
                break 'outer;
            }
            let chunk = match serde_json::from_slice::<StreamChunk>(data) {
                Ok(chunk) => chunk,
                // After the server finished, only the usage or `[DONE]` was
                // still due: the reply stands.
                Err(_) if saw_terminator => break 'outer,
                // Unparseable SSE chunk: abort attempt (never splice around missing deltas).
                Err(e) => {
                    finish_reason = TRUNCATED.into();
                    unfinished = Some(Unfinished::Interrupted(format!(
                        "the stream carried a line this client cannot read: {e}"
                    )));
                    break 'outer;
                }
            };
            if let Some(u) = chunk.usage.as_ref().and_then(parse_usage) {
                usage = Some(u);
            }
            let mut choice = chunk.choices.unwrap_or_default().into_iter().next();
            let error = chunk.error.or_else(|| choice.as_mut()?.error.take());
            // finish_reason `error` ends the stream, but not as a reply. With no error beside it to name
            // a status or type, it says nothing about the request: it is resent as a stream the network cut.
            if error.is_some()
                || choice
                    .as_ref()
                    .is_some_and(|c| c.finish_reason.as_deref() == Some("error"))
            {
                let bare = || {
                    Unfinished::Interrupted(
                        "the server ended the stream with finish_reason error and no error".into(),
                    )
                };
                unfinished = Some(error.map_or_else(bare, |error| {
                    Unfinished::Failed(server_failure(&error, &String::from_utf8_lossy(data)))
                }));
                break 'outer;
            }
            // The usage-bearing final chunk has an empty choices array. After the finish it ends the reply: only
            // `[DONE]` may follow, and a server that holds the stream open without it would hold the turn.
            let Some(choice) = choice else {
                if saw_terminator && chunk.usage.is_some_and(|u| u.is_object()) {
                    drain(stream);
                    break 'outer;
                }
                continue;
            };
            // Non-streaming JSON body arriving on the SSE path before any deltas: parse whole.
            if choice.delta.is_none()
                && choice.message.is_some()
                && content.is_empty()
                && partials.is_empty()
            {
                let whole = serde_json::from_slice::<Value>(data)
                    .map_err(|e| format!("bad JSON response: {e}"));
                match whole.and_then(|v| parse_complete_response(&v, on_delta)) {
                    Ok(reply) => return (reply, None),
                    // Refused as the labeled body is, and not resent: the same
                    // body would come back.
                    Err(message) => {
                        unfinished = Some(Unfinished::Failed(ServerFailure::fatal(message)));
                        break 'outer;
                    }
                }
            }

            if let Some(reason) = choice.finish_reason {
                // Servers that end a stream here and never send `[DONE]`
                // are still finished: this is a terminator too.
                saw_terminator = true;
                finish_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + idle.min(FINISHED_GRACE));
                finish_reason = reason;
            }
            let delta = choice.delta.unwrap_or_default();
            if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
                content.push_str(&text);
                on_delta(StreamDelta::Content(text));
            }
            // Shown once the reply is over, and only if it has no text.
            refusal.push_str(delta.refusal.as_deref().unwrap_or_default());
            // Reasoning models surface thinking under different keys.
            if let Some(text) = &delta.reasoning_content {
                reasoning_content
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            if let Some(text) = &delta.reasoning {
                reasoning.get_or_insert_with(String::new).push_str(text);
            }
            if let Some(text) = delta
                .reasoning_content
                .or(delta.reasoning)
                .filter(|text| !text.is_empty())
            {
                on_delta(StreamDelta::Reasoning(text));
            }
            if let Some(Value::Array(parts)) = delta.reasoning_details {
                for part in parts {
                    merge_reasoning_detail(&mut reasoning_details, &mut open_details, part);
                }
            }
            if let Some(calls) = delta.tool_calls {
                for tc in calls {
                    let (name, args) = tc.function.map_or((None, None), |f| (f.name, f.arguments));
                    let id = tc.id.filter(|id| !id.is_empty());
                    let name = name.filter(|name| !name.is_empty());
                    let Some(at) = tool_slot(
                        &mut partials,
                        tc.index,
                        id.as_deref(),
                        name.as_deref(),
                        args.as_ref(),
                    ) else {
                        saw_terminator = false;
                        finish_reason = TRUNCATED.into();
                        break 'outer;
                    };
                    let call = &mut partials[at];
                    // Keep first id; defer duplicate-name pieces so repeated full names aren't doubled.
                    if let Some(id) = id.filter(|_| call.id.is_empty()) {
                        call.id = id;
                    }
                    match name {
                        Some(name) if name == call.name => call.name_repeats += 1,
                        Some(name) => {
                            let held = call.name.repeat(std::mem::take(&mut call.name_repeats));
                            call.name.push_str(&held);
                            call.name.push_str(&name);
                        }
                        None => {}
                    }
                    match args {
                        Some(Value::String(args)) => call.arguments.push_str(&args),
                        // Sent as a JSON value rather than its text, the
                        // arguments come whole.
                        Some(args) => call.arguments = args.to_string(),
                        None => {}
                    }
                    if let Some(extra) = tc.extra_content {
                        call.extra_content = Some(extra);
                    }
                }
            }
        }
        scanned = buf.len();
    }

    // Unfinished non-cancelled stream: mark truncated instead of defaulting to "stop".
    if !saw_terminator && finish_reason != "cancelled" {
        finish_reason = TRUNCATED.into();
    }
    let tool_calls = finalize_tool_calls(partials);
    if !tool_calls.is_empty() && finish_reason == "stop" {
        finish_reason = "tool_calls".into();
    }
    // Reject empty `tool_calls` finish (no usable call and no text) instead of treating it as a normal answer.
    if tool_calls.is_empty()
        && content.is_empty()
        && finish_reason == "tool_calls"
        && unfinished.is_none()
    {
        unfinished = Some(Unfinished::Failed(ServerFailure::fatal(
            "backend ended the reply with finish_reason tool_calls but sent no tool call".into(),
        )));
    }
    let (reasoning_content, reasoning) = reasoning_fields(reasoning_content, reasoning);
    let reasoning_details = Some(reasoning_details)
        .filter(|d| !d.is_empty())
        .and_then(|d| serde_json::value::to_raw_value(&d).ok());
    let mut result = CompletionResult {
        content,
        tool_calls,
        reasoning_content,
        reasoning,
        reasoning_details,
        finish_reason,
        usage,
        calls_complete: false,
    };
    result.take_refusal(refusal, on_delta);
    (result, unfinished)
}

/// O(1) index of the latest `reasoning_details` entry per `(index, field)` during streaming.
type OpenDetails = HashMap<(u64, &'static str), usize>;

/// Fold one streamed `reasoning_details` part into `details`: text/summary parts
/// with matching `index` and non-conflicting `id` append into the latest entry;
/// encrypted or unindexed parts stay separate.
fn merge_reasoning_detail(details: &mut Vec<Value>, open: &mut OpenDetails, part: Value) {
    let text_key = match part["type"].as_str() {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => {
            details.push(part);
            return;
        }
    };
    let Some(index) = part["index"].as_u64() else {
        details.push(part);
        return;
    };
    // The entry's `index` and `type` are never null or empty, so merging
    // never changes them: the entry stays under the key it was opened with.
    let latest = open.get(&(index, text_key)).map(|&at| &mut details[at]);
    let continued = latest
        .filter(|entry| entry["id"].is_null() || part["id"].is_null() || entry["id"] == part["id"]);
    let Some(Value::Object(entry)) = continued else {
        open.insert((index, text_key), details.len());
        details.push(part);
        return;
    };
    let Value::Object(part) = part else { return };
    for (key, value) in part {
        match entry.get_mut(&key) {
            Some(Value::String(held)) if key == text_key => {
                if let Value::String(more) = value {
                    held.push_str(&more);
                }
            }
            Some(held) if !held.is_null() && held.as_str() != Some("") => {}
            _ => {
                entry.insert(key, value);
            }
        }
    }
}

/// Pick one reasoning key to echo back (presence beats text; prefer non-empty, else `reasoning_content`).
fn reasoning_fields(
    reasoning_content: Option<String>,
    reasoning: Option<String>,
) -> (Option<String>, Option<String>) {
    let has_text = |key: &Option<String>| key.as_deref().is_some_and(|t| !t.is_empty());
    if has_text(&reasoning_content) || (reasoning_content.is_some() && !has_text(&reasoning)) {
        (reasoning_content, None)
    } else {
        (None, reasoning)
    }
}

fn cancelled_response() -> CompletionResult {
    CompletionResult {
        finish_reason: "cancelled".into(),
        ..CompletionResult::default()
    }
}

async fn read_body(
    resp: reqwest::Response,
    cancelled: &crate::state::CancelToken,
    idle: std::time::Duration,
) -> Result<Option<Vec<u8>>, String> {
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            _ = cancelled.cancelled() => return Ok(None),
            next = tokio::time::timeout(idle, stream.next()) => next,
        };
        let Ok(next) = next else {
            return Err(format!("response body failed: {}", silence(idle)));
        };
        let Some(chunk) = next else {
            return Ok(Some(body));
        };
        let chunk = chunk.map_err(|e| format!("response body failed: {e}"))?;
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
}

/// Strip a leaked leading `<think>…</think>` block (including unterminated cut blocks) from assistant content.
pub(crate) fn strip_leading_think(content: &str) -> Option<String> {
    let trimmed = content.trim_start();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>")] {
        if let Some(body) = trimmed.strip_prefix(open) {
            let rest = match body.find(close) {
                Some(i) => &body[i + close.len()..],
                None => "",
            };
            return Some(rest.trim_start().to_string());
        }
    }
    None
}

/// Extract payload from an SSE `data:` line or bare JSON line (ignoring empty/control fields).
fn data_line(line: &[u8]) -> Option<&[u8]> {
    match line.strip_prefix(b"data:") {
        Some(data) => Some(data.trim_ascii()).filter(|data| !data.is_empty()),
        None => matches!(line.first(), Some(b'{' | b'[')).then_some(line),
    }
}

/// The events of an SSE stream however its chunks split them, for the
/// Responses and native Messages readers.
#[derive(Default)]
struct SseEvents {
    buffer: Vec<u8>,
    data: Vec<u8>,
}

impl SseEvents {
    /// Take `chunk` and return the data of each event it completes, an
    /// event's data lines joined by newlines.
    fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(chunk);
        let end = self
            .buffer
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        let lines: Vec<u8> = self.buffer.drain(..end).collect();
        let mut events = Vec::new();
        for line in lines
            .split_inclusive(|b| *b == b'\n')
            .map(<[u8]>::trim_ascii)
        {
            if let Some(bytes) = data_line(line) {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(bytes);
            } else if line.is_empty() && !self.data.is_empty() {
                events.push(std::mem::take(&mut self.data));
            }
        }
        events
    }
}

fn parse_complete_response(
    v: &Value,
    on_delta: &mut impl FnMut(StreamDelta),
) -> Result<CompletionResult, String> {
    let Some(choice) = v["choices"].get(0) else {
        return Err(format!(
            "response had no choices: {}",
            truncate(&v.to_string(), 400)
        ));
    };
    let msg = &choice["message"];
    let content = msg["content"].as_str().unwrap_or("").to_string();
    if !content.is_empty() {
        on_delta(StreamDelta::Content(content.clone()));
    }
    let mut partials = Vec::new();
    if let Some(calls) = msg["tool_calls"].as_array() {
        if calls.len() > MAX_TOOL_CALLS {
            return Err(format!("response exceeded {MAX_TOOL_CALLS} tool calls"));
        }
        for tc in calls {
            partials.push(PartialToolCall {
                id: tc["id"].as_str().unwrap_or("").to_string(),
                name: tc["function"]["name"].as_str().unwrap_or("").to_string(),
                arguments: match &tc["function"]["arguments"] {
                    Value::String(args) => args.clone(),
                    Value::Null => String::new(),
                    args => args.to_string(),
                },
                extra_content: opaque(&tc["extra_content"]),
                ..PartialToolCall::default()
            });
        }
    }
    let tool_calls = finalize_tool_calls(partials);
    let finish_reason = choice["finish_reason"]
        .as_str()
        .unwrap_or(if tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        })
        .to_string();
    // Reject empty `tool_calls` finish on non-streaming JSON bodies just like the stream parser.
    if tool_calls.is_empty() && content.is_empty() && finish_reason == "tool_calls" {
        return Err(
            "backend ended the reply with finish_reason tool_calls but sent no tool call".into(),
        );
    }
    let usage = parse_usage(&v["usage"]);
    let text = |key: &str| msg[key].as_str().map(str::to_string);
    let (reasoning_content, reasoning) =
        reasoning_fields(text("reasoning_content"), text("reasoning"));
    let reasoning_details = Some(&msg["reasoning_details"])
        .filter(|d| d.as_array().is_some_and(|a| !a.is_empty()))
        .and_then(opaque);
    let mut result = CompletionResult {
        content,
        tool_calls,
        reasoning_content,
        reasoning,
        reasoning_details,
        finish_reason,
        usage,
        calls_complete: false,
    };
    result.take_refusal(
        msg["refusal"].as_str().unwrap_or_default().to_string(),
        on_delta,
    );
    Ok(result)
}

/// A value from a one-shot reply, kept to send back; null is absent. It is
/// encoded once, here, from the parsed reply, and goes out as stored.
fn opaque(value: &Value) -> Option<Box<RawValue>> {
    if value.is_null() {
        return None;
    }
    serde_json::value::to_raw_value(value).ok()
}

/// Locate or open the partial tool call that a streamed delta continues (`None` past `MAX_TOOL_CALLS`).
fn tool_slot(
    partials: &mut Vec<PartialToolCall>,
    index: Option<u64>,
    id: Option<&str>,
    name: Option<&str>,
    args: Option<&Value>,
) -> Option<usize> {
    if index.is_some_and(|index| index >= MAX_TOOL_CALLS as u64) {
        return None;
    }
    let latest = match index {
        Some(index) => partials
            .iter()
            .rposition(|call| call.index.unwrap_or(0) == index),
        // A server that sends no index can still interleave the pieces of
        // parallel calls, each marked with its call's id.
        None => id
            .and_then(|id| partials.iter().rposition(|call| call.id == id))
            .or(partials.len().checked_sub(1)),
    };
    if let Some(at) =
        latest.filter(|&at| !starts_call(&partials[at], index.is_some(), id, name, args))
    {
        return Some(at);
    }
    if partials.len() >= MAX_TOOL_CALLS {
        return None;
    }
    partials.push(PartialToolCall {
        index,
        ..PartialToolCall::default()
    });
    Some(partials.len() - 1)
}

/// True when a named tool-call delta begins a new call (different id, or complete JSON object after a complete call).
fn starts_call(
    call: &PartialToolCall,
    indexed: bool,
    id: Option<&str>,
    name: Option<&str>,
    args: Option<&Value>,
) -> bool {
    if name.is_none() || call.name.is_empty() {
        return false;
    }
    let complete = |args: &str| serde_json::from_str::<serde::de::IgnoredAny>(args).is_ok();
    match id {
        Some(id) if !call.id.is_empty() => id != call.id,
        _ if indexed => false,
        _ => {
            let whole = match args {
                Some(Value::String(args)) => args.trim_start().starts_with('{') && complete(args),
                Some(args) => args.is_object(),
                None => false,
            };
            whole && complete(&call.arguments)
        }
    }
}

fn finalize_tool_calls(mut partials: Vec<PartialToolCall>) -> Vec<ToolCall> {
    partials.retain(|p| !p.name.is_empty());
    let mut taken: std::collections::HashSet<_> = partials.iter().map(|p| p.id.clone()).collect();
    let mut seen = std::collections::HashSet::with_capacity(partials.len());
    partials.into_iter().enumerate().map(|(i, p)| {
        let id = if !p.id.is_empty() && seen.insert(p.id.clone()) {
            p.id
        } else {
            let (pre, start) = if p.id.is_empty() { ("call", i) } else { (p.id.as_str(), 1) };
            (start..).map(|k| format!("{pre}_{k}")).find(|c| taken.insert(c.clone())).unwrap()
        };
        ToolCall {
            id,
            kind: "function".into(),
            function: ToolCallFunction { name: p.name, arguments: p.arguments },
            extra_content: p.extra_content,
        }
    }).collect()
}

/// Walk `reqwest::Error`'s source chain to surface actionable transport causes.
fn describe_transport(e: &reqwest::Error) -> String {
    use std::error::Error;
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        // Wrappers often restate their child verbatim; keep the chain short.
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    truncate(&out, 600)
}

/// Shorten a direct connect failure to server, cause, and repair hint; returns
/// None for post-connect faults or proxied requests so their full chain stays.
fn never_connected(e: &reqwest::Error, proxied: bool) -> Option<(String, &'static str)> {
    use std::error::Error;
    if !e.is_connect() || proxied {
        return None;
    }
    let chain = || std::iter::successors(e.source(), |&cause| cause.source());
    // An io::Error's source() skips the error it wraps, and the kind can sit
    // on one wrapped inside another (the TLS connector wraps the
    // handshake's InvalidData as Other), so look through the wrapping.
    let io_kind = |kind| {
        chain().any(|c| {
            std::iter::successors(c.downcast_ref::<std::io::Error>(), |io| {
                io.get_ref()?.downcast_ref()
            })
            .any(|io| io.kind() == kind)
        })
    };
    // The innermost cause, which names what failed in its own words.
    let innermost = || {
        truncate(
            &chain()
                .last()
                .map_or_else(|| e.to_string(), |c| c.to_string()),
            600,
        )
    };
    let (cause, repair) = if e.is_timeout() {
        ("timed out".to_string(), "nothing answered; check that the host is up and that base_url names it (openmax --spec settings)")
    } else if io_kind(std::io::ErrorKind::ConnectionRefused) {
        ("connection refused".to_string(), "nothing is listening there; start the server or fix base_url (openmax --spec settings)")
    } else if chain().any(|c| c.to_string() == "dns error") {
        // Strip generic system lookup prefix while keeping the underlying resolver reason.
        let why = innermost();
        let why = why
            .strip_prefix("failed to lookup address information: ")
            .unwrap_or(&why);
        (
            format!("DNS lookup failed: {why}"),
            "fix the host in base_url or check the network (openmax --spec settings)",
        )
    } else if io_kind(std::io::ErrorKind::InvalidData) {
        // How the TLS layer reports a handshake it could not complete: a
        // certificate it does not trust, or a server not speaking TLS.
        (format!("TLS handshake failed: {}", innermost()), "")
    } else {
        (innermost(), "")
    };
    let server = e
        .url()
        .and_then(|url| {
            Some(format!(
                "{}:{}",
                url.host_str()?,
                url.port_or_known_default()?
            ))
        })
        .unwrap_or_else(|| "base_url".to_string());
    Some((format!("cannot connect to {server} ({cause})"), repair))
}

/// True when the shared HTTP client routes `url` through an env-configured proxy (no-op in test builds).
fn through_proxy(url: &reqwest::Url) -> bool {
    if cfg!(test) {
        return false;
    }
    match url.as_str().parse() {
        Ok(uri) => hyper_util::client::proxy::matcher::Matcher::from_system()
            .intercept(&uri)
            .is_some(),
        Err(_) => true,
    }
}

/// OpenAI-compatible servers wrap failures in `{"error": {"message": ...}}`.
/// Show that message; fall back to the raw body for servers that do not.
fn describe_backend(body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let error = &parsed["error"];
    let message = error.get("message").unwrap_or(error).as_str();
    truncate(message.unwrap_or(body), 600)
}

fn thought_requires_text(message: &str) -> bool {
    message.contains(
        "content items of type 'thinking' must be followed by content items of type 'text'",
    )
}

/// Hint when a server rejects a configured `temperature` (older settings saved 0.2).
fn temperature_hint(sent: Option<f32>, message: &str) -> Option<String> {
    let sent = sent?;
    message.to_ascii_lowercase().contains("temperature").then(|| {
        format!(
            " (settings.json sets temperature {sent}; older versions wrote 0.2 there on every save, so if you did not choose it, delete the key and the server's default applies)"
        )
    })
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", &s[..crate::text::floor_char_boundary(s, max)])
    }
}

/// Standard transient retry budget (~1 min with exponential backoff up to `BACKOFF_CAP`).
const MAX_ATTEMPTS: u32 = 8;
/// Extended retry budget (~2.5-3 min) for transient gateway restarts (502, 503, 504).
const GATEWAY_ATTEMPTS: u32 = 14;
/// Extended retry budget (~5 min) for non-quota rate limits (429).
const RATE_LIMIT_ATTEMPTS: u32 = 20;
/// Consecutive pre-connect failures before giving up early.
const UNREACHED_ATTEMPTS: u32 = 3;
/// Maximum retries once a stream has already emitted content, tool calls, or reasoning.
const CUT_RETRIES: u32 = 2;

#[cfg(not(test))]
const BACKOFF_UNIT: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(test)]
const BACKOFF_UNIT: std::time::Duration = std::time::Duration::from_millis(1);
const BACKOFF_CAP: u32 = 16;
/// Longest Retry-After wait honored (seconds); longer waits fail immediately.
const RETRY_AFTER_CAP_SECS: u64 = 60;

/// Transient statuses worth retrying: request timeouts, rate limits (excluding exhausted quotas),
/// and upstream 5xx/gateway/overload errors.
fn is_retryable_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500 | 502..=504 | 520 | 522 | 524 | 529)
}

/// Transient gateway/upstream-restart statuses given [`GATEWAY_ATTEMPTS`].
fn is_gateway_status(code: u16) -> bool {
    matches!(code, 502..=504 | 522 | 524)
}

/// True when a 429 body indicates exhausted quota (`insufficient_quota`) rather than a retryable rate limit.
fn quota_exhausted(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(error) = v.get("error") else {
        return false;
    };
    ["code", "type"]
        .iter()
        .any(|key| error.get(key).and_then(Value::as_str) == Some("insufficient_quota"))
}

/// A Retry-After header in delta-seconds. The HTTP-date form is left to the
/// backoff: honoring it means trusting this clock to agree with the server's.
fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Exponential backoff after 1-based `attempt`, raised to `asked` (capped at
/// `RETRY_AFTER_CAP_SECS`) plus up to 25% jitter. Debug builds honor `OPENMAX_TEST_BACKOFF_UNIT_MS`.
fn backoff(attempt: u32, asked: Option<u64>) -> std::time::Duration {
    let set = cfg!(all(debug_assertions, not(test)))
        .then(|| {
            std::env::var("OPENMAX_TEST_BACKOFF_UNIT_MS")
                .ok()?
                .parse()
                .ok()
        })
        .flatten();
    let unit = set.map_or(BACKOFF_UNIT, std::time::Duration::from_millis);
    let floor = unit
        .saturating_mul(1u32 << attempt.saturating_sub(1).min(8))
        .min(unit * BACKOFF_CAP);
    let asked = unit.saturating_mul(asked.unwrap_or(0).min(RETRY_AFTER_CAP_SECS) as u32);
    let draw =
        std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), attempt);
    floor.max(asked) + floor.mul_f64(draw as f64 / u64::MAX as f64 / 4.0)
}

/// Why an attempt ended when the endpoint sent nothing for `idle`.
fn silence(idle: std::time::Duration) -> String {
    format!("the endpoint sent nothing for {}s", idle.as_secs_f64())
}

/// Refuse credentials over plain HTTP to non-loopback hosts (0.0.0.0 / :: allowed as local).
fn plain_http_refusal(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    (!crate::providers::is_loopback_host(host, true)).then(|| {
        format!(
            "refusing to send credentials over plain http to {host}, where anyone on the network path can read them: use an https base_url, or a loopback address (127.0.0.1, ::1, or localhost) for a server on this machine. A server that needs no key works over http once none is configured for it (api_key, api_key_env, OPENMAX_API_KEY, a credential header such as Authorization or X-API-Key, or user:password in the base_url)"
        )
    })
}

/// True for credential-bearing header names (Authorization, Cookie, key/token/secret/password/credential).
pub fn is_credential_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "auth",
        "key",
        "token",
        "secret",
        "password",
        "credential",
        "cookie",
    ]
    .iter()
    .any(|word| name.contains(word))
}

/// Follow redirects only within the original scheme, host, and port so custom
/// credential headers (like X-API-Key) and request bodies never leak to another
/// server or drop onto plain HTTP.
fn same_server_redirect(attempt: reqwest::redirect::Attempt) -> reqwest::redirect::Action {
    let server = |url: &reqwest::Url| {
        (
            url.scheme().to_string(),
            url.host_str().map(str::to_string),
            url.port_or_known_default(),
        )
    };
    let next = server(attempt.url());
    let to = attempt.url().origin().ascii_serialization();
    if attempt.previous().len() > 10 {
        // The default policy's limit, for a server that redirects to itself.
        attempt.error("too many redirects")
    } else if attempt.previous().first().map(server) == Some(next) {
        // The first previous URL is the one the request was sent to.
        attempt.follow()
    } else {
        attempt.error(format!(
            "refusing to follow a redirect to {to}, a server other than the one base_url names: a request and its credentials go only to that server, by scheme, host, and port. If {to} is the endpoint, point base_url at it"
        ))
    }
}

/// `err`, naming the server's wait when that is past
/// [`RETRY_AFTER_CAP_SECS`]: why it was not resent, and when to try again.
fn naming_wait(mut err: String, beyond_cap: Option<u64>) -> String {
    if let Some(secs) = beyond_cap {
        err.push_str(&format!(" (the server asks for a retry after {secs}s)"));
    }
    err
}

/// Emit retry announcement and sleep `wait`, returning `false` immediately if cancelled.
async fn resend_after(
    attempt: u32,
    last: u32,
    reason: &str,
    wait: std::time::Duration,
    cancelled: &crate::state::CancelToken,
    on_delta: &mut impl FnMut(StreamDelta),
) -> bool {
    on_delta(StreamDelta::Retry {
        attempt: attempt + 1,
        max_attempts: last,
        reason: reason.to_string(),
    });
    tokio::select! {
        _ = tokio::time::sleep(wait) => true,
        _ = cancelled.cancelled() => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_leading_think("<think>hmm, let me see</think>\nThe answer is 4.").as_deref(),
            Some("The answer is 4.")
        );
        assert_eq!(
            strip_leading_think("  <thinking>pondering</thinking>done").as_deref(),
            Some("done")
        );
    }

    #[test]
    fn unterminated_think_block_consumes_the_rest() {
        assert_eq!(
            strip_leading_think("<think>cut off mid-").as_deref(),
            Some("")
        );
    }

    #[test]
    fn think_tag_mid_message_is_left_alone() {
        assert!(strip_leading_think("The `<think>` tag is used by Qwen3.").is_none());
        assert!(strip_leading_think("plain answer").is_none());
    }

    #[test]
    fn sse_lines_are_trimmed_of_ascii_whitespace() {
        assert_eq!(b"  hello \r".trim_ascii(), b"hello");
    }

    #[test]
    fn backend_errors_surface_the_message_not_the_envelope() {
        let body =
            r#"{"error":{"message":"model \"fixture-model\" not found","type":"not_found"}}"#;
        assert_eq!(describe_backend(body), "model \"fixture-model\" not found");
        // Servers that answer with plain text or HTML still show something.
        assert_eq!(describe_backend("upstream timeout"), "upstream timeout");
        assert_eq!(describe_backend(""), "");
    }

    /// A settings.json saved before temperature became optional still holds
    /// the old 0.2 default, which reasoning models refuse. The refusal must
    /// name the setting and the fix; nothing is said when no temperature was
    /// sent or the refusal is about something else.
    #[tokio::test]
    async fn a_refused_temperature_names_the_setting_to_remove() {
        let refusal = r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.2 with this model. Only the default (1) value is supported."}}"#;
        let refuse = || {
            spawn_response_once(
            format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}", refusal.len()),
            None,
        )
        };
        let err = ChatClient::new(refuse(), None, "m".into(), Some(0.2), 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .err()
            .expect("a 400 is an error");
        assert!(err.contains("does not support 0.2"), "{err}");
        assert!(
            err.contains("settings.json sets temperature 0.2") && err.contains("delete the key"),
            "{err}"
        );

        assert!(
            temperature_hint(None, refusal).is_none(),
            "nothing was sent, so nothing to remove"
        );
        assert!(temperature_hint(Some(0.2), "model not found").is_none());

        // A backend that echoes the request beside an unrelated error says
        // nothing about temperature in its message: no advice to delete it.
        let echoed = r#"{"error":{"message":"You exceeded your current quota"},"request":{"model":"m","temperature":0.2}}"#;
        let refuse = || {
            spawn_response_once(
            format!("HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{echoed}", echoed.len()),
            None,
        )
        };
        let err = ChatClient::new(refuse(), None, "m".into(), Some(0.2), 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .err()
            .expect("a 422 is an error");
        assert!(err.contains("exceeded your current quota"), "{err}");
        assert!(!err.contains("settings.json"), "{err}");
    }

    #[test]
    fn backend_error_without_a_message_falls_back_to_the_error_value() {
        assert_eq!(
            describe_backend(r#"{"error":"quota exceeded"}"#),
            "quota exceeded"
        );
        // An object with no message is not a string; keep the raw body.
        let body = r#"{"error":{"code":42}}"#;
        assert_eq!(describe_backend(body), body);
    }

    #[test]
    fn data_lines_are_told_from_the_other_fields() {
        let json = &b"{\"x\":1}"[..];
        assert_eq!(data_line(b"data: {\"x\":1}"), Some(json));
        assert_eq!(data_line(b"data:{\"x\":1}"), Some(json));
        assert_eq!(data_line(b"{\"x\":1}"), Some(json));
        assert_eq!(data_line(b"[DONE]"), Some(&b"[DONE]"[..]));
        for field in [
            &b"data:"[..],
            b"event: message",
            b"id: 1",
            b"retry: 3000",
            b"tool_calls\": [{\"index\": 0}]}",
        ] {
            assert_eq!(data_line(field), None, "{}", String::from_utf8_lossy(field));
        }
    }

    #[test]
    fn parse_sse_line_extracts_content() {
        let line = br#"data: {"choices":[{"delta":{"content":"hi"}}]}"#;
        let data = data_line(line.trim_ascii()).unwrap();
        let chunk: StreamChunk = serde_json::from_slice(data).unwrap();
        let delta = chunk.choices.unwrap().remove(0).delta.unwrap();
        assert_eq!(delta.content.as_deref(), Some("hi"));
    }

    /// One-shot endpoint that answers with a close-delimited SSE body (no
    /// Content-Length, so the body ends at EOF) and then drops the connection.
    /// That is exactly what a provider dying mid-stream looks like on the wire:
    /// the transfer is well-formed, only the completion signal is missing.
    fn spawn_sse_once(sse: &str) -> String {
        spawn_response_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"), None)
    }

    fn spawn_response_once(
        response: String,
        hold: Option<std::sync::mpsc::Receiver<()>>,
    ) -> String {
        serve_once(response, hold, None)
    }

    /// [`spawn_response_once`] that also hands back the request head it read
    /// (request line and headers), to show what the client sent.
    pub(crate) fn spawn_recording_once(
        response: String,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let (head, heads) = std::sync::mpsc::channel();
        (serve_once(response, None, Some(head)), heads)
    }

    fn serve_once(
        response: String,
        hold: Option<std::sync::mpsc::Receiver<()>>,
        head: Option<std::sync::mpsc::Sender<String>>,
    ) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // Read headers, then the request body, so the client never sees a
            // reset while it is still writing.
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => buf.push(byte[0]),
                    _ => return,
                }
            }
            let headers = String::from_utf8_lossy(&buf).to_string();
            let content_length: usize = headers
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            if content_length > 0 && stream.read_exact(&mut body).is_err() {
                return;
            }
            if let Some(head) = head {
                let _ = head.send(format!("{headers}{}", String::from_utf8_lossy(&body)));
            }
            let _ = stream.write_all(response.as_bytes());
            if let Some(hold) = hold {
                let _ = hold.recv();
            }
            // Dropping the socket ends the body: the client sees a plain EOF.
        });
        format!("http://{addr}/v1")
    }

    async fn stream_once(sse: &str) -> CompletionResult {
        let client = ChatClient::new(spawn_sse_once(sse), None, "m".into(), None, 64);
        client
            .stream_chat(
                &[ChatMessage::user("hi")],
                client.reply_reserve,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .expect("a close-delimited body is not a transport error")
    }

    #[tokio::test]
    async fn response_bodies_observe_cancellation() {
        for status in ["200 OK", "400 Bad Request"] {
            let (release, hold) = std::sync::mpsc::channel();
            let url = spawn_response_once(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 10000\r\n\r\n{{"), Some(hold));
            let cancelled = Arc::new(crate::state::CancelToken::default());
            let task_cancel = cancelled.clone();
            let mut task = tokio::spawn(async move {
                ChatClient::new(url, None, "m".into(), None, 64)
                    .stream_chat(&[ChatMessage::user("hi")], 64, "[]", task_cancel, |_| {})
                    .await
            });
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancelled.cancel();
            let result =
                tokio::time::timeout(std::time::Duration::from_millis(200), &mut task).await;
            let _ = release.send(());
            assert_eq!(
                result
                    .expect("body cancellation must finish promptly")
                    .unwrap()
                    .unwrap()
                    .finish_reason,
                "cancelled"
            );
        }
    }

    /// A body cut short of its length after reply text is a transport error:
    /// the reply is asked for again [`CUT_RETRIES`] times, each announced
    /// with the attempt the request ends on, and then comes back truncated
    /// with its partial text.
    #[tokio::test]
    async fn a_transport_error_keeps_partial_text() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"keep this\"}}]}\n\n";
        let cut = format!("RAW:HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\n\r\n{body}");
        let (result, deltas, served) = stream_sequence(vec![cut; 3]).await;
        assert_eq!(served, 3);
        assert_eq!(result.content, "keep this");
        assert_eq!(result.finish_reason, TRUNCATED);
        let retries: Vec<&String> = deltas.iter().filter(|d| d.starts_with("retry:")).collect();
        assert_eq!(retries.len(), 2, "{deltas:?}");
        assert!(
            retries[0].starts_with("retry:2/3:the reply was cut short (")
                && retries[1].starts_with("retry:3/3:"),
            "{deltas:?}"
        );
    }

    #[tokio::test]
    async fn an_oversized_stream_is_refused() {
        let body = format!("{}\ndata: [DONE]\n\n", "x".repeat(17 * 1024 * 1024));
        assert_eq!(stream_once(&body).await.finish_reason, TRUNCATED);
    }

    #[tokio::test]
    async fn an_out_of_bounds_tool_index_is_refused() {
        let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":128,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n";
        assert_eq!(stream_once(body).await.finish_reason, TRUNCATED);
    }

    fn tool_call_line(calls: Value) -> String {
        format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}, "finish_reason": null}]})
        )
    }

    async fn stream_calls(lines: Vec<Value>) -> CompletionResult {
        let mut body: String = lines.into_iter().map(tool_call_line).collect();
        body.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
        stream_once(&body).await
    }

    async fn calls_of(lines: Vec<Value>) -> Vec<(String, String, String)> {
        let calls = stream_calls(lines).await.tool_calls;
        calls
            .into_iter()
            .map(|c| (c.id, c.function.name, c.function.arguments))
            .collect()
    }

    fn call(id: &str, name: &str, args: &str) -> (String, String, String) {
        (id.into(), name.into(), args.into())
    }

    /// Gemini's OpenAI-compatible endpoint streams parallel calls whole and
    /// without an `index`, in one chunk or one per chunk, with a thought
    /// signature on the first. Read as index 0, they merged into one call
    /// named `read_fileread_file` with unparseable arguments, so every
    /// parallel batch failed.
    #[tokio::test]
    async fn parallel_calls_without_an_index_stay_separate() {
        let (a, b) = (r#"{"path":"a.txt"}"#, r#"{"path":"b.txt"}"#);
        let signature = json!({"google": {"thought_signature": "sigA=="}});
        let first = json!({"id": "function-call-111", "type": "function", "function": {"name": "read_file", "arguments": a}, "extra_content": signature});
        let second = json!({"id": "function-call-222", "type": "function", "function": {"name": "read_file", "arguments": b}});
        let expected = vec![
            call("function-call-111", "read_file", a),
            call("function-call-222", "read_file", b),
        ];
        for lines in [
            vec![json!([first, second])],
            vec![json!([first]), json!([second])],
        ] {
            let result = stream_calls(lines).await;
            let signatures: Vec<_> = result
                .tool_calls
                .iter()
                .map(|c| c.extra_content.as_ref().map(|e| e.get().to_string()))
                .collect();
            let calls: Vec<_> = result
                .tool_calls
                .into_iter()
                .map(|c| (c.id, c.function.name, c.function.arguments))
                .collect();
            assert_eq!(calls, expected);
            assert_eq!(
                signatures,
                vec![Some(signature.to_string()), None],
                "the signature stays on its own call"
            );
        }
        // Without an id either, a call that arrives whole after a complete
        // one is the next call.
        let anonymous = calls_of(vec![json!([
            {"function": {"name": "read_file", "arguments": a}},
            {"function": {"name": "read_file", "arguments": b}},
        ])])
        .await;
        assert_eq!(
            anonymous,
            vec![
                call("call_0", "read_file", a),
                call("call_1", "read_file", b)
            ]
        );
        // Pieces without an index still join the call they follow, even one
        // that repeats the name and looks whole on its own.
        let continued = calls_of(vec![
            json!([{"id": "c1", "function": {"name": "bash", "arguments": "{\"command\":"}}]),
            json!([{"function": {"arguments": "{\"x\":"}}]),
            json!([{"function": {"name": "bash", "arguments": "{\"y\":1}"}}]),
            json!([{"function": {"name": "bash", "arguments": "}}"}}]),
        ])
        .await;
        assert_eq!(
            continued,
            vec![call("c1", "bash", r#"{"command":{"x":{"y":1}}}"#)]
        );
        // Servers that drop zero values send call 0 without an index, yet may
        // still mark its later pieces index 0; those pieces stay on it.
        let zero_dropped = calls_of(vec![
            json!([{"id": "c1", "function": {"name": "read_file", "arguments": "{\"path\":"}}]),
            json!([{"index": 0, "function": {"arguments": "\"a.txt\"}"}}]),
            json!([{"index": 1, "function": {"name": "read_file", "arguments": b}}]),
        ])
        .await;
        assert_eq!(
            zero_dropped,
            vec![call("c1", "read_file", a), call("call_1", "read_file", b)]
        );
        // The count stays bounded without an index too.
        let whole = |i: usize| json!([{"id": format!("c{i}"), "function": {"name": "bash", "arguments": "{}"}}]);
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

    /// A server that sends no `index` can still stream parallel calls side
    /// by side, marking each piece with its call's id, with or without the
    /// name again. Each piece joined the latest call instead of the one its
    /// id names: resending the name split two calls into four with torn
    /// arguments and repeated ids, and sending only the id gave the second
    /// call the first one's arguments.
    #[tokio::test]
    async fn interleaved_calls_without_an_index_join_the_call_their_id_names() {
        let (a, b) = (r#"{"path":"a.txt"}"#, r#"{"pattern":"x"}"#);
        let expected = vec![call("a", "read_file", a), call("b", "grep", b)];
        let named = calls_of(vec![
            json!([{"id": "a", "function": {"name": "read_file", "arguments": "{\"path\":"}}, {"id": "b", "function": {"name": "grep", "arguments": "{\"pattern\":"}}]),
            json!([{"id": "a", "function": {"name": "read_file", "arguments": "\"a.txt\"}"}}, {"id": "b", "function": {"name": "grep", "arguments": "\"x\"}"}}]),
        ])
        .await;
        assert_eq!(named, expected);
        let ids_only = calls_of(vec![
            json!([{"id": "a", "function": {"name": "read_file", "arguments": "{\"path\":"}}]),
            json!([{"id": "b", "function": {"name": "grep", "arguments": "{\"pattern\":"}}]),
            json!([{"id": "a", "function": {"arguments": "\"a.txt\"}"}}]),
            json!([{"id": "b", "function": {"arguments": "\"x\"}"}}]),
        ])
        .await;
        assert_eq!(ids_only, expected);
    }

    /// Some servers repeat the id and name on every delta of a call, some
    /// reuse index 0 for every call, and some mint a new id for every delta.
    /// Appended, the first came out as a call to `bashbashbash` and the
    /// second as one call merging them all. Each call stays whole, and a name
    /// streamed in pieces is still joined, even when a piece repeats the name
    /// so far.
    #[tokio::test]
    async fn repeated_ids_and_reused_indexes_keep_calls_whole() {
        let repeated = calls_of(vec![
            json!([{"index": 0, "id": "chatcmpl-tool-aa62", "type": "function", "function": {"name": "bash", "arguments": ""}}]),
            json!([{"index": 0, "id": "chatcmpl-tool-aa62", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": "}}]),
            json!([{"index": 0, "id": "chatcmpl-tool-aa62", "type": "function", "function": {"name": "bash", "arguments": "\"ls\"}"}}]),
        ])
        .await;
        assert_eq!(
            repeated,
            vec![call("chatcmpl-tool-aa62", "bash", r#"{"command": "ls"}"#)]
        );
        let reused = calls_of(vec![
            json!([{"index": 0, "id": "call_1", "type": "function", "function": {"name": "list_dir", "arguments": ""}}]),
            json!([{"index": 0, "id": "call_2", "type": "function", "function": {"name": "grep", "arguments": ""}}]),
            json!([{"index": 0, "function": {"arguments": "{\"pattern\":\"x\"}"}}]),
            json!([{"index": 0, "id": "call_3", "type": "function", "function": {"name": "grep", "arguments": ""}}]),
            json!([{"index": 0, "function": {"arguments": "{\"pattern\":\"y\"}"}}]),
        ])
        .await;
        assert_eq!(
            reused,
            vec![
                call("call_1", "list_dir", "{}"),
                call("call_2", "grep", r#"{"pattern":"x"}"#),
                call("call_3", "grep", r#"{"pattern":"y"}"#)
            ]
        );
        let minted = calls_of(vec![
            json!([{"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file"}}]),
            json!([{"index": 0, "id": "call_b", "type": "function", "function": {"arguments": "{\"path\":"}}]),
            json!([{"index": 0, "id": "call_c", "type": "function", "function": {"arguments": "\"a.txt\"}"}}]),
        ])
        .await;
        assert_eq!(
            minted,
            vec![call("call_a", "read_file", r#"{"path":"a.txt"}"#)]
        );
        let pieces = calls_of(vec![
            json!([{"index": 0, "id": "c1", "function": {"name": "read_", "arguments": ""}}]),
            json!([{"index": 0, "function": {"name": "file", "arguments": "{}"}}]),
        ])
        .await;
        assert_eq!(pieces, vec![call("c1", "read_file", "{}")]);
        // A piece equal to the name so far is part of it when another piece
        // follows, and a repeat of the whole name when none does.
        let stutter = calls_of(vec![
            json!([{"index": 0, "id": "c1", "function": {"name": "re", "arguments": ""}}]),
            json!([{"index": 0, "function": {"name": "re"}}]),
            json!([{"index": 0, "function": {"name": "nder", "arguments": "{}"}}]),
            json!([{"index": 0, "function": {"name": "rerender"}}]),
        ])
        .await;
        assert_eq!(stutter, vec![call("c1", "rerender", "{}")]);
    }

    /// A call to a tool without parameters can come with blank arguments or
    /// none, which failed as invalid JSON; and arguments sent as an object
    /// rather than a string failed the whole chunk, so the call vanished.
    #[tokio::test]
    async fn empty_or_object_arguments_are_the_arguments() {
        let blank = calls_of(vec![
            json!([{"index": 0, "id": "c1", "function": {"name": "ping", "arguments": ""}}]),
        ])
        .await;
        assert_eq!(blank, vec![call("c1", "ping", "{}")]);
        let absent = calls_of(vec![
            json!([{"index": 0, "id": "c1", "function": {"name": "ping", "arguments": null}}]),
        ])
        .await;
        assert_eq!(absent, vec![call("c1", "ping", "{}")]);
        let object = calls_of(vec![json!([{"index": 0, "id": "c1", "function": {"name": "read_file", "arguments": {"path": "a.txt"}}}])]).await;
        assert_eq!(object, vec![call("c1", "read_file", r#"{"path":"a.txt"}"#)]);
        let one_shot = json!({"choices": [{"message": {"tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": {"path": "a.txt"}}},
            {"id": "c2", "type": "function", "function": {"name": "ping", "arguments": ""}},
        ]}, "finish_reason": "tool_calls"}]});
        let calls = parse_complete_response(&one_shot, &mut |_| {})
            .unwrap()
            .normalize_empty_tool_arguments(4096)
            .tool_calls;
        let calls: Vec<_> = calls
            .into_iter()
            .map(|c| (c.id, c.function.name, c.function.arguments))
            .collect();
        assert_eq!(
            calls,
            vec![
                call("c1", "read_file", r#"{"path":"a.txt"}"#),
                call("c2", "ping", "{}")
            ]
        );
    }

    /// The one-shot mirror of the stream rule: a server that ignores `stream`
    /// and ends a JSON reply as a tool call with nothing usable as one (a call
    /// without a name) and no text used to parse as an empty success, so the
    /// turn ended as if the model had answered. The same reply with text, or
    /// with a usable call, still parses.
    #[test]
    fn a_one_shot_tool_calls_finish_with_no_call_and_no_text_is_an_error() {
        let nameless = json!({"choices": [{"message": {"content": null, "tool_calls": [
            {"id": "c1", "type": "function", "function": {"arguments": "{}"}},
        ]}, "finish_reason": "tool_calls"}]});
        let err = match parse_complete_response(&nameless, &mut |_| {}) {
            Err(e) => e,
            Ok(_) => panic!("an empty tool_calls reply parsed as a success"),
        };
        assert!(
            err.contains("finish_reason tool_calls but sent no tool call"),
            "{err}"
        );
        let with_text = json!({"choices": [{"message": {"content": "done", "tool_calls": []}, "finish_reason": "tool_calls"}]});
        assert_eq!(
            parse_complete_response(&with_text, &mut |_| {})
                .unwrap()
                .content,
            "done"
        );
        let with_call = json!({"choices": [{"message": {"tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "ping", "arguments": "{}"}},
        ]}, "finish_reason": "tool_calls"}]});
        assert_eq!(
            parse_complete_response(&with_call, &mut |_| {})
                .unwrap()
                .tool_calls
                .len(),
            1
        );
    }

    /// The bug this guards: a server that dies mid-answer sends neither
    /// `[DONE]` nor a finish_reason, and the partial reply used to come back
    /// as a normal "stop": a cut-off answer no client could tell from a
    /// finished one.
    #[tokio::test]
    async fn a_stream_that_ends_with_no_terminator_reports_truncation() {
        let half = "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n";
        let (result, _, served) = stream_sequence(vec![half.into(); 3]).await;
        assert_eq!(served, 3, "asked for again twice before it is reported");
        assert_eq!(result.finish_reason, TRUNCATED);
        // The partial text still comes back: it lands in the transcript so the
        // session stays resumable.
        assert_eq!(result.content, "half an ans");
    }

    /// Plenty of servers close right after the finish_reason chunk and never
    /// send `[DONE]`. That is a finished answer, not a truncation.
    #[tokio::test]
    async fn an_explicit_finish_reason_is_a_clean_stop_without_done() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.content, "all of it");
    }

    #[tokio::test]
    async fn done_without_a_finish_reason_chunk_is_a_clean_stop() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"}}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        assert_eq!(result.finish_reason, "stop");
    }

    /// DeepSeek's thinking mode streams its reasoning as `reasoning_content`
    /// and answers the next request carrying tools with a 400 unless it comes
    /// back, so the result keeps the whole of it, under that key.
    #[tokio::test]
    async fn streamed_reasoning_content_is_kept_for_the_next_request() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"check\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        assert_eq!(result.reasoning_content.as_deref(), Some("let me check"));
        assert_eq!(result.reasoning, None);
        assert_eq!(result.content, "done");
    }

    /// Reasoning goes back under the key the server sent it in and no other:
    /// a strict server rejects a message property it never emits.
    #[tokio::test]
    async fn reasoning_goes_back_under_the_key_the_server_used() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"hmm\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(result.reasoning.as_deref(), Some("hmm"));
        assert_eq!(result.reasoning_content, None);
        let origin = ChatClient::new("http://a/v1".into(), None, "m".into(), None, 64).origin();
        let mut reply = ChatMessage::assistant(Some(result.content), None);
        reply.reasoning_content = result.reasoning_content;
        reply.reasoning = result.reasoning;
        reply.reasoning_origin = Some(origin.clone());
        assert_eq!(
            wire(std::slice::from_ref(&reply), &origin),
            r#"[{"role":"assistant","content":"ok","reasoning":"hmm"}]"#
        );
        // It rides every later request, so the context budget counts it.
        assert!(
            reply.estimated_tokens()
                > ChatMessage::assistant(Some("ok".into()), None).estimated_tokens()
        );

        // A server that uses both keys gets one back, the display's choice.
        let both = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"same\",\"reasoning\":\"same\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(both.reasoning_content.as_deref(), Some("same"));
        assert_eq!(both.reasoning, None);
        // Unless only the other one carries text: the thinking is not lost.
        let both = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":\"real\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(both.reasoning_content, None);
        assert_eq!(both.reasoning.as_deref(), Some("real"));
    }

    /// A server that ignores `stream` and answers in one JSON body keeps its
    /// reasoning too: the next request owes it back all the same.
    #[tokio::test]
    async fn a_one_shot_json_reply_keeps_its_reasoning() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok","reasoning_content":"thought"},"finish_reason":"stop"}]}"#;
        let url = spawn_response_once(
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()),
            None,
        );
        let result = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(result.content, "ok");
        assert_eq!(result.reasoning_content.as_deref(), Some("thought"));
        assert_eq!(result.reasoning, None);

        let reply = json!({"choices":[{"message":{"content":"ok","reasoning":"aside"}}]});
        let result = parse_complete_response(&reply, &mut |_| {}).unwrap();
        assert_eq!(result.reasoning.as_deref(), Some("aside"));
        assert_eq!(result.reasoning_content, None);
        let reply = json!({"choices":[{"message":{"content":"ok"}}]});
        let result = parse_complete_response(&reply, &mut |_| {}).unwrap();
        assert!(result.reasoning_content.is_none() && result.reasoning.is_none());
    }

    /// A one-shot JSON reply labeled as anything but application/json is
    /// read as a stream of one bare line, whose choice carries the whole
    /// reply as `message` rather than `delta`. Reading only `delta` dropped
    /// the answer and its calls while the finish_reason ended the reply as
    /// complete. It parses as the labeled body does, so two calls without ids,
    /// the first without arguments, stay two calls rather than joining.
    #[tokio::test]
    async fn a_one_shot_json_reply_under_another_content_type_keeps_its_answer() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok","tool_calls":[{"type":"function","function":{"name":"ping","arguments":""}},{"type":"function","function":{"name":"bash","arguments":"{\"command\":\"true\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
        let mut replies = Vec::new();
        for label in [
            "Content-Type: application/json\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Type: text/event-stream\r\n",
            "",
        ] {
            let url = spawn_response_once(
                format!(
                    "HTTP/1.1 200 OK\r\n{label}Content-Length: {}\r\n\r\n{body}\n",
                    body.len() + 1
                ),
                None,
            );
            let mut texts = Vec::new();
            let result = ChatClient::new(url, None, "m".into(), None, 64)
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    64,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |delta| {
                        if let StreamDelta::Content(text) = delta {
                            texts.push(text);
                        }
                    },
                )
                .await
                .unwrap();
            let calls: Vec<String> = result
                .tool_calls
                .iter()
                .map(|c| format!("{} {} {}", c.id, c.function.name, c.function.arguments))
                .collect();
            replies.push((
                texts,
                result.content,
                result.finish_reason,
                calls,
                result.usage.map(|u| (u.prompt_tokens, u.completion_tokens)),
            ));
        }
        assert_eq!(
            replies[0].3,
            ["call_0 ping {}", r#"call_1 bash {"command":"true"}"#]
        );
        assert_eq!(replies[0].0, ["ok"]);
        for reply in &replies[1..] {
            assert_eq!(reply, &replies[0]);
        }
    }

    /// Some servers report prompt cache hits only as a top-level
    /// `prompt_cache_hit_tokens`. Reading `prompt_tokens_details` alone shows
    /// their hits as not reported, so a working prompt cache looks absent.
    #[tokio::test]
    async fn cache_hits_reported_as_prompt_cache_hit_tokens_are_counted() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":80,\"prompt_cache_miss_tokens\":20}}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        let usage = result.usage.expect("the final chunk carries usage");
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens
            ),
            (100, 5, Some(80))
        );

        let usage_of = |usage: Value| {
            let reply = json!({"choices":[{"message":{"content":"ok"}}],"usage":usage});
            parse_complete_response(&reply, &mut |_| {})
                .unwrap()
                .usage
                .expect("usage is parsed")
        };
        assert_eq!(
            usage_of(json!({"prompt_tokens":100,"prompt_cache_hit_tokens":64})).cached_tokens,
            Some(64)
        );
        // The details field wins when a server sends both.
        let both = json!({"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":70},"prompt_cache_hit_tokens":64});
        assert_eq!(usage_of(both).cached_tokens, Some(70));
        let null_details =
            json!({"prompt_tokens":100,"prompt_tokens_details":null,"prompt_cache_hit_tokens":64});
        assert_eq!(usage_of(null_details).cached_tokens, Some(64));
        assert_eq!(
            usage_of(json!({"prompt_tokens_details":{"cached_tokens":70}})).cached_tokens,
            Some(70)
        );
        // A server that reports neither still reads as not reported, not zero.
        assert_eq!(usage_of(json!({"prompt_tokens":100})).cached_tokens, None);
    }

    /// `prompt_cache_hit_tokens` is only a fallback. A value of the wrong
    /// type there must not fail the whole usage object (or, when streamed,
    /// the whole chunk with its content): that would lose token counts and
    /// text that parsed fine before the field was read at all.
    #[tokio::test]
    async fn an_unusable_prompt_cache_hit_tokens_keeps_the_rest_of_usage() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,",
            "\"prompt_tokens_details\":{\"cached_tokens\":70},\"prompt_cache_hit_tokens\":\"80\"}}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("ok", "stop")
        );
        let usage = result
            .usage
            .expect("usage beside an unusable fallback still parses");
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens
            ),
            (100, 5, Some(70))
        );

        let usage_of = |usage: Value| {
            let reply = json!({"choices":[{"message":{"content":"ok"}}],"usage":usage});
            parse_complete_response(&reply, &mut |_| {})
                .unwrap()
                .usage
                .expect("usage is parsed")
        };
        let with_details = json!({"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":70},"prompt_cache_hit_tokens":"80"});
        assert_eq!(usage_of(with_details).cached_tokens, Some(70));
        // With nothing usable to fall back on, cached tokens read as not reported.
        for bad in [json!("80"), json!(-1), json!(1.5), json!({})] {
            let usage = usage_of(json!({"prompt_tokens":100,"prompt_cache_hit_tokens":bad}));
            assert_eq!((usage.prompt_tokens, usage.cached_tokens), (100, None));
        }
    }

    /// A chunk with one field of a shape this client did not expect (`delta:
    /// null` on the finish chunk, token counts typed `12.0`, `choices: null`
    /// on the usage chunk) failed as a whole and vanished with everything it
    /// carried: a reply whose finish chunk was the one lost came back
    /// truncated, and one whose usage chunk was lost its last words.
    #[tokio::test]
    async fn a_null_delta_or_a_float_count_keeps_the_chunk() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"the answer\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":null,\"finish_reason\":\"length\"}]}\n\n",
        ))
        .await;
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("the answer", "length")
        );

        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"the\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" answer\"},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":12.0,\"completion_tokens\":3.0,\"prompt_tokens_details\":{\"cached_tokens\":8.0}}}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("the answer", "stop")
        );
        let usage = result
            .usage
            .expect("whole counts typed as floats are counts");
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens
            ),
            (12, 3, Some(8))
        );

        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":null,\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        ))
        .await;
        assert_eq!(
            result.usage.map(|u| (u.prompt_tokens, u.completion_tokens)),
            Some((12, 3))
        );
    }

    /// An endpoint that answers successive connections with successive
    /// bodies, each close-delimited, then stops listening. An empty body
    /// closes the connection after reading the request without answering:
    /// the shape of a transport fault on send. Returns the URL and the
    /// number of connections it served.
    pub(crate) fn spawn_sse_sequence(
        bodies: Vec<String>,
    ) -> (String, Arc<std::sync::Mutex<usize>>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(std::sync::Mutex::new(0usize));
        let count = served.clone();
        std::thread::spawn(move || {
            // Connections that a SILENT or STALL: body leaves open, held
            // until the sequence ends.
            let mut held = Vec::new();
            for sse in bodies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => buf.push(byte[0]),
                        _ => return,
                    }
                }
                let headers = String::from_utf8_lossy(&buf).to_string();
                let content_length: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; content_length];
                if content_length > 0 && stream.read_exact(&mut body).is_err() {
                    return;
                }
                *count.lock().unwrap() += 1;
                if sse.is_empty() {
                    continue;
                }
                // SILENT takes the request and answers nothing, not even a
                // status line, while keeping the connection open.
                if sse == "SILENT" {
                    held.push(stream);
                    continue;
                }
                // A body prefixed with STALL: is sent as one chunk of a
                // chunked stream, which then neither continues nor ends.
                if let Some(payload) = sse.strip_prefix("STALL:") {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                    held.push(stream);
                    continue;
                }
                // A body prefixed with KEEPALIVE: is preceded by SSE comments,
                // each sent well inside [`SILENT_FOR`] and all of them well
                // past it: a server holding its stream open through a long
                // prompt.
                if let Some(payload) = sse.strip_prefix("KEEPALIVE:") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
                    for _ in 0..12 {
                        std::thread::sleep(SILENT_FOR / 5);
                        let _ = stream.write_all(b": keepalive\n\n");
                    }
                    let _ = stream.write_all(payload.as_bytes());
                    continue;
                }
                // A body prefixed with RAW: is the whole response, status
                // line and headers included (see `status_response`).
                if let Some(response) = sse.strip_prefix("RAW:") {
                    let _ = stream.write_all(response.as_bytes());
                    continue;
                }
                // A body prefixed with CHUNKED: is framed the way real servers
                // frame a stream, `Transfer-Encoding: chunked`, and the socket
                // closes after the first chunk with no terminating chunk: the
                // cut arrives as a body error, not as a clean end.
                if let Some(payload) = sse.strip_prefix("CHUNKED:") {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                // A body prefixed with JSON: is a whole JSON reply, the
                // shape of a server that ignores `stream`.
                if let Some(json) = sse.strip_prefix("JSON:") {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{json}",
                            json.len()
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}").as_bytes(),
                );
            }
        });
        (format!("http://{addr}/v1"), served)
    }

    async fn stream_sequence(bodies: Vec<String>) -> (CompletionResult, Vec<String>, usize) {
        let (result, deltas, served) = try_stream_sequence(bodies).await;
        (result.unwrap(), deltas, served)
    }

    async fn try_stream_sequence(
        bodies: Vec<String>,
    ) -> (Result<CompletionResult, String>, Vec<String>, usize) {
        try_stream_sequence_idle(bodies, IDLE_TIMEOUT).await
    }

    /// [`try_stream_sequence`] with the client giving up on an endpoint
    /// after `idle` of silence.
    async fn try_stream_sequence_idle(
        bodies: Vec<String>,
        idle: std::time::Duration,
    ) -> (Result<CompletionResult, String>, Vec<String>, usize) {
        let (url, served) = spawn_sse_sequence(bodies);
        let mut deltas: Vec<String> = Vec::new();
        let mut client = ChatClient::new(url, None, "m".into(), None, 64);
        client.idle_timeout = idle;
        let result = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                client.reply_reserve,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |d| {
                    deltas.push(match d {
                        StreamDelta::Content(t) => format!("content:{t}"),
                        StreamDelta::Reasoning(t) => format!("reasoning:{t}"),
                        StreamDelta::Retry {
                            attempt,
                            max_attempts,
                            reason,
                        } => format!("retry:{attempt}/{max_attempts}:{reason}"),
                        StreamDelta::Usage(usage) => format!("usage:{}", usage.completion_tokens),
                        StreamDelta::ThoughtRepresentationRefused => "thought refused".into(),
                    })
                },
            )
            .await;
        let served = *served.lock().unwrap();
        (result, deltas, served)
    }

    /// The bug this guards: a connection that died while the model was still
    /// reasoning ended the whole turn with the task half done, on a fault the
    /// next connection did not see. Nothing the caller keeps had arrived, so
    /// the client starts the reply over, announces the retry after the
    /// reasoning it voids, and the result is the finished reply alone.
    #[tokio::test]
    async fn a_stream_interrupted_before_any_reply_text_is_started_over() {
        let (result, deltas, served) = stream_sequence(vec![
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me\"},\"finish_reason\":null}]}\n\n".into(),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )
            .into(),
        ])
        .await;
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.content, "all of it");
        assert_eq!(served, 2);
        assert_eq!(
            deltas,
            vec![
                "reasoning:let me".to_string(),
                format!("retry:2/{}:the reply was cut short (the stream ended before the reply finished) and is asked for again from its start", 1 + CUT_RETRIES),
                "content:all of it".to_string(),
            ]
        );
        // An empty stream with no reasoning, content, or tool calls keeps the full budget.
        let (result, deltas, served) = stream_sequence(vec![
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}]}\n\n".into(),
            FINISHED.into(),
        ])
        .await;
        assert_eq!(
            (
                result.finish_reason.as_str(),
                result.content.as_str(),
                served
            ),
            ("stop", "all of it", 2)
        );
        assert_eq!(
            deltas,
            vec![
                format!("retry:2/{MAX_ATTEMPTS}:the stream ended before the reply finished"),
                "content:all of it".to_string()
            ]
        );
    }

    /// The same interruption as a real server delivers it. Streams are framed
    /// chunked, and a connection cut mid-body arrives as a read error rather
    /// than a clean end. The bug this guards: that arm never restarted the
    /// reply, so the fault it was written for still ended the turn.
    #[tokio::test]
    async fn a_stream_cut_mid_chunk_is_started_over() {
        let (result, deltas, served) = stream_sequence(vec![
            "CHUNKED:data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me\"},\"finish_reason\":null}]}\n\n".into(),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )
            .into(),
        ])
        .await;
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.content, "all of it");
        assert_eq!(
            served, 2,
            "the cut stream was started over on a second connection"
        );
        assert_eq!(deltas.len(), 3, "{deltas:?}");
        assert_eq!(deltas[0], "reasoning:let me");
        assert!(
            deltas[1].starts_with(&format!("retry:2/{}:", 1 + CUT_RETRIES)),
            "{}",
            deltas[1]
        );
        assert_eq!(deltas[2], "content:all of it");
    }

    /// A connection the far side drops before answering is a transport fault
    /// after the connection existed: each one is resent after a backoff,
    /// announced, and the turn goes on with the reply that arrives.
    #[tokio::test]
    async fn a_request_dropped_on_send_is_resent_until_a_reply_arrives() {
        let good = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (result, deltas, served) = stream_sequence(vec![
            String::new(),
            String::new(),
            String::new(),
            good.into(),
        ])
        .await;
        assert_eq!(served, 4);
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.content, "all of it");
        assert_eq!(deltas.len(), 4);
        for (i, delta) in deltas.iter().take(3).enumerate() {
            assert!(
                delta.starts_with(&format!("retry:{}/{MAX_ATTEMPTS}:request failed: ", i + 2)),
                "resend {} is announced with its cause: {delta}",
                i + 2
            );
        }
        assert_eq!(deltas[3], "content:all of it");
    }

    /// Nothing listening is not a fault worth a minute of backoff: after
    /// [`UNREACHED_ATTEMPTS`] in a row the request gives up early, and the
    /// retry line counts to that attempt rather than to a budget it never
    /// spends. The port was bound and released by this test, so nothing
    /// answers on it; the deadline keeps a stray listener from turning that
    /// into a hang.
    #[tokio::test]
    async fn an_address_that_never_answers_gives_up_before_the_budget() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        close_until_refused(listener);
        let (err, deltas) = unreached_request(format!("http://{addr}/v1")).await;
        let reason = format!("cannot connect to {addr} (connection refused)");
        assert_eq!(
            deltas,
            [2, 3].map(|n| format!("{n}/{UNREACHED_ATTEMPTS}:{reason}"))
        );
        assert_eq!(err, format!("{reason}: nothing is listening there; start the server or fix base_url (openmax --spec settings)"));
    }

    /// The bug this guards: an address with nothing listening was announced
    /// as "retrying (2 of 8)" although the request ends on the third attempt
    /// that cannot connect. The count follows the attempts that can still
    /// happen: here the first attempt reaches a server that answers 503 and
    /// then stops listening, so the streak, and the count to its end, starts
    /// at the second.
    #[tokio::test]
    async fn unreached_retry_line_counts_unreached_attempts() {
        use std::io::{BufRead as _, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Gone before it answers, so every later attempt is refused.
            close_until_refused(listener);
            let mut reader = std::io::BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                match line.to_ascii_lowercase().strip_prefix("content-length:") {
                    Some(n) => length = n.trim().parse().unwrap(),
                    None if line.trim().is_empty() => break,
                    None => {}
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let _ = reader.get_mut().write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy");
        });
        let (err, deltas) = unreached_request(format!("http://{addr}/v1")).await;
        let refused = format!("cannot connect to {addr} (connection refused)");
        assert_eq!(
            deltas,
            [
                format!("2/{GATEWAY_ATTEMPTS}:backend returned 503 Service Unavailable: busy"),
                format!("3/4:{refused}"),
                format!("4/4:{refused}"),
            ]
        );
        assert!(
            err.starts_with(&format!("{refused}: nothing is listening there")),
            "{err}"
        );
    }

    /// Close `listener` and return once its port refuses connections. A
    /// child process that another test forks holds a copy of every open
    /// descriptor until it execs, so a dropped listener can still take a
    /// connection, which is reset when that copy closes: a busy machine
    /// stretches that window enough for a retry to land in it. Each probe
    /// is bounded: one the open copy never accepts can fill its queue, and a
    /// connect to a full queue waits instead of failing.
    fn close_until_refused(listener: std::net::TcpListener) {
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let probe =
                std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(100));
            if probe
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{addr} still takes connections after its listener closed: {probe:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// The error a request to `url` ends with and its retry announcements,
    /// as "attempt/max_attempts:reason", bounded so a stray listener on a
    /// released port cannot hang the test.
    async fn unreached_request(url: String) -> (String, Vec<String>) {
        let mut deltas = Vec::new();
        let client = ChatClient::new(url, None, "m".into(), None, 64);
        let messages = [ChatMessage::user("hi")];
        let request = client.stream_chat(
            &messages,
            client.reply_reserve,
            "[]",
            Arc::new(crate::state::CancelToken::default()),
            |d| {
                if let StreamDelta::Retry {
                    attempt,
                    max_attempts,
                    reason,
                } = d
                {
                    deltas.push(format!("{attempt}/{max_attempts}:{reason}"));
                }
            },
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), request)
            .await
            .expect("a released port answers with a refusal, not silence");
        let Err(err) = result else {
            panic!("no listener is a failed request")
        };
        (err, deltas)
    }

    /// A failure before any connection names the server and the cause: a
    /// name that does not resolve and a connect that never completes (from
    /// resolvers that fail every lookup or never answer, so the test asks no
    /// real one), and a TLS handshake with a server that does not speak TLS,
    /// which says what failed and offers no repair it cannot know.
    #[tokio::test]
    async fn a_connect_failure_names_the_server_and_its_cause() {
        struct NoSuchHost;
        impl reqwest::dns::Resolve for NoSuchHost {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(std::io::Error::other("no such host").into()) })
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(NoSuchHost))
            .build()
            .unwrap();
        let err = http
            .get("http://models.example:8080/v1")
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            never_connected(&err, false),
            Some((
                "cannot connect to models.example:8080 (DNS lookup failed: no such host)"
                    .to_string(),
                "fix the host in base_url or check the network (openmax --spec settings)"
            ))
        );
        // Through a proxy the same causes can be the proxy's own.
        assert_eq!(never_connected(&err, true), None);

        struct NoAnswer;
        impl reqwest::dns::Resolve for NoAnswer {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(std::future::pending())
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(NoAnswer))
            .connect_timeout(std::time::Duration::from_millis(20))
            .build()
            .unwrap();
        let err = http
            .get("http://models.example:8080/v1")
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            never_connected(&err, false),
            Some((
                "cannot connect to models.example:8080 (timed out)".to_string(),
                "nothing answered; check that the host is up and that base_url names it (openmax --spec settings)"
            ))
        );

        // Plain http where the handshake expects TLS; the connection stays
        // open until the client hangs up, so the cause is the handshake's.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::Write as _;
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = http
            .get(format!("https://{addr}/v1"))
            .send()
            .await
            .unwrap_err();
        let (line, repair) =
            never_connected(&err, false).expect("a failed handshake never reached the endpoint");
        assert!(
            line.starts_with(&format!("cannot connect to {addr} (TLS handshake failed: ")),
            "{line}"
        );
        assert!(!line.contains("error sending request"), "{line}");
        assert_eq!(repair, "");
    }

    /// A timeout after the connection existed is not a failure to connect:
    /// TCP keepalive giving up on a server that took the request and then
    /// went away reads as a timeout too, and telling the user nothing
    /// answered there would be false. It keeps the chain.
    #[tokio::test]
    async fn a_timeout_after_connecting_is_not_named_a_connect_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, hold) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let accepted = listener.accept();
            let _ = hold.recv();
            drop(accepted);
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap();
        let err = http
            .get(format!("http://{addr}/v1"))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_timeout() && !err.is_connect(), "{err:?}");
        assert_eq!(never_connected(&err, false), None);
        let _ = release.send(());
    }

    /// The client reports what arrived without hiding it: once the retry
    /// budget is spent, the calls come back alongside the truncation, and
    /// refusing to dispatch them is the agent loop's decision (a call from a
    /// stream the model never finished may not be the call it meant to make).
    #[tokio::test]
    async fn a_truncated_stream_still_returns_the_tool_calls_it_carried() {
        let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n";
        let (result, deltas, served) =
            stream_sequence(vec![body.to_string(); 1 + CUT_RETRIES as usize]).await;
        assert_eq!(
            served,
            1 + CUT_RETRIES as usize,
            "partial tool-call stream caps at CUT_RETRIES"
        );
        assert_eq!(
            deltas.len(),
            CUT_RETRIES as usize,
            "each resend was announced"
        );
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].function.name, "read_file");
        assert_eq!(
            result.finish_reason, TRUNCATED,
            "an unfinished stream is not a clean tool_calls stop"
        );
    }

    /// The bug this guards: a connection that dropped after reply text began
    /// ended the turn, although nothing from the reply had run and the same
    /// request could be sent again. The reply is asked for again from its
    /// start, the announcement says the text shown is void, and the usage the
    /// cut reply reported goes to the caller apart from the reply's own.
    #[tokio::test]
    async fn a_stream_interrupted_after_reply_text_is_asked_for_again() {
        let (result, deltas, served) = stream_sequence(vec![
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3}}\n\n",
            )
            .into(),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":5}}\n\n",
                "data: [DONE]\n\n",
            )
            .into(),
        ])
        .await;
        assert_eq!(served, 2);
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("all of it", "stop")
        );
        assert_eq!(
            deltas,
            [
                "content:half an ans",
                "usage:3",
                "retry:2/3:the reply was cut short (the stream ended before the reply finished) and is asked for again from its start",
                "content:all of it",
            ]
        );
        assert_eq!(result.usage.map(|u| u.completion_tokens), Some(5));
    }

    /// The reasoning an interrupted attempt streamed is void once the reply
    /// starts over: the result carries the attempt that finished, never the
    /// two run together.
    #[tokio::test]
    async fn a_retried_reply_keeps_only_the_final_attempts_reasoning() {
        let (result, _, served) = stream_sequence(vec![
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"abandoned\"},\"finish_reason\":null}]}\n\n".into(),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"fresh\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )
            .into(),
        ])
        .await;
        assert_eq!(served, 2);
        assert_eq!(result.content, "all of it");
        assert_eq!(result.reasoning_content.as_deref(), Some("fresh"));
    }

    /// A data line a proxy split in two with a stray newline is one this
    /// client cannot read. Skipped, the lines around it joined: a call whose
    /// arguments streamed as `{"command": "rm -rf ./build`, `/cache`, `"}`
    /// came back without the middle piece as `rm -rf ./build`, finished as
    /// `tool_calls`, and ran. The attempt ends at that line instead: a reply
    /// nothing of which has streamed starts over, and one that has streamed
    /// is asked for again like any cut reply.
    #[tokio::test]
    async fn an_unreadable_stream_line_ends_the_attempt() {
        let piece = |call: Value| {
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"tool_calls": [call]}, "finish_reason": null}]})
            )
        };
        let opening = piece(
            json!({"index": 0, "id": "c1", "function": {"name": "bash", "arguments": "{\"command\": \"rm -rf ./build"}}),
        );
        let middle = piece(json!({"index": 0, "function": {"arguments": "/cache"}}));
        let (head, tail) = middle.split_at(40);
        let closing = piece(json!({"index": 0, "function": {"arguments": "\"}"}}));
        let corrupted = format!("{opening}{head}\n{tail}{closing}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n");
        let good = "data: {\"choices\":[{\"delta\":{\"content\":\"cleaned\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

        let (result, deltas, served) = stream_sequence(vec![corrupted.clone(), good.into()]).await;
        assert_eq!(served, 2, "the attempt was started over");
        assert!(
            result.tool_calls.is_empty(),
            "{:?}",
            result
                .tool_calls
                .iter()
                .map(|c| &c.function.arguments)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("cleaned", "stop")
        );
        assert_eq!(deltas.len(), 2, "{deltas:?}");
        assert!(deltas[0].starts_with(&format!("retry:2/{}:the reply was cut short (the stream carried a line this client cannot read", 1 + CUT_RETRIES)), "{}", deltas[0]);

        let shown = "data: {\"choices\":[{\"delta\":{\"content\":\"Clearing.\"},\"finish_reason\":null}]}\n\n";
        // After reply text it is a cut like a dropped connection: the reply is
        // asked for again from its start.
        let (result, deltas, served) =
            stream_sequence(vec![format!("{shown}{corrupted}"), good.into()]).await;
        assert_eq!(served, 2, "{deltas:?}");
        assert!(
            deltas[1].starts_with("retry:2/3:the reply was cut short (the stream carried a line"),
            "{deltas:?}"
        );
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("cleaned", "stop")
        );

        // After the finish chunk, nothing of the reply was still due: an
        // unreadable usage line costs the usage alone.
        let finished = "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n";
        let result = stream_once(&format!(
            "{finished}data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\"\n\ndata: [DONE]\n\n"
        ))
        .await;
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("all of it", "stop")
        );
        assert!(result.usage.is_none());
    }

    /// The other SSE fields and comments are passed over, never read as data:
    /// ending the attempt on them would fail every server that sends
    /// `event:` or `id:` lines, or keepalive comments, beside its chunks.
    #[tokio::test]
    async fn field_lines_and_comments_between_chunks_are_passed_over() {
        let result = stream_once(concat!(
            "event: message\nid: 1\nretry: 3000\ndata:{\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":null}]}\n\n",
            ": keepalive\n\n",
            "data:\n\n",
            "event: message\ndata:{\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data:[DONE]\n\n",
        ))
        .await;
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("all of it", "stop")
        );
    }

    /// The server ended the reply as a tool call (finish_reason `tool_calls`)
    /// and the one call it streamed has no name, so there is nothing to run,
    /// and no text, so nothing to show. Returned as it came, that reply ended
    /// the turn as if the model had answered, with nothing done and nothing
    /// reported. It is a failure of the server's, not one a resend outlasts.
    #[tokio::test]
    async fn a_tool_calls_finish_with_no_call_and_no_text_is_an_error() {
        let nameless = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n";
        let finish = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let (result, _, served) = try_stream_sequence(vec![format!("{nameless}{finish}")]).await;
        assert_eq!(served, 1);
        let Err(err) = result else {
            panic!("nothing to run and nothing to show is not a reply")
        };
        assert!(
            err.contains("finish_reason tool_calls but sent no tool call"),
            "{err}"
        );
        // With text, the model answered, whatever it called the finish.
        let text =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Done.\"},\"finish_reason\":null}]}\n\n";
        let result = stream_once(&format!("{text}{nameless}{finish}")).await;
        assert_eq!(
            (result.content.as_str(), result.tool_calls.len()),
            ("Done.", 0)
        );
    }

    /// A refusal for [`spawn_sse_sequence`] to send verbatim: `status`, any
    /// extra `headers` (each ending in CRLF), and a JSON error body.
    fn status_response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "RAW:HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// How a gateway reports a failure once its 200 has gone out: an `error`
    /// object beside a choice that ends with finish_reason `error`.
    fn gateway_error_chunk(code: Value, message: &str) -> String {
        let chunk = json!({
            "id": "gen-1",
            "object": "chat.completion.chunk",
            "error": {"code": code, "message": message},
            "choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": "error"}],
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    const FINISHED: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    const GATEWAY_520: &str = "520 Web Server Returned an Unknown Error";

    /// The bug this guards: an overloaded or failing upstream ended the turn
    /// on a refusal the next attempt would not have seen. A refused status
    /// carries no reply text, and a chat completion has no side effect before
    /// the agent loop dispatches tools, so it is resent like a 429.
    #[tokio::test]
    async fn a_transient_server_error_is_resent_until_a_reply_arrives() {
        for status in [
            "500 Internal Server Error",
            "502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
            GATEWAY_520,
            "529 Overloaded",
        ] {
            let refused =
                status_response(status, "", r#"{"error":{"message":"upstream overloaded"}}"#);
            let (result, deltas, served) = stream_sequence(vec![refused, FINISHED.into()]).await;
            let budget = if matches!(&status[..3], "502" | "503" | "504") {
                GATEWAY_ATTEMPTS
            } else {
                MAX_ATTEMPTS
            };
            assert_eq!(served, 2, "{status} was resent");
            assert_eq!(result.content, "all of it", "{status}");
            assert_eq!(deltas.len(), 2, "{status}: {deltas:?}");
            assert!(
                deltas[0].starts_with(&format!(
                    "retry:2/{budget}:backend returned {}",
                    &status[..3]
                )) && deltas[0].ends_with("upstream overloaded"),
                "the resend names the refusal: {}",
                deltas[0]
            );
            assert_eq!(deltas[1], "content:all of it");
        }
    }

    #[tokio::test]
    async fn gateway_restart_statuses_use_extended_retry_budget() {
        assert_eq!(GATEWAY_ATTEMPTS, 14);
        for code in [502, 503, 504, 522, 524] {
            assert!(is_gateway_status(code), "{code}");
        }
        for other in [408, 429, 500, 520, 529] {
            assert!(
                !is_gateway_status(other),
                "{other} must not be classified as gateway restart"
            );
        }
        // 502/503/504/522/524 survive 10 consecutive gateway failures (past MAX_ATTEMPTS = 8).
        for status in [
            "502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
            "522 Connection Timed Out",
            "524 A Timeout Occurred",
        ] {
            let refusal =
                status_response(status, "", r#"{"error":{"message":"replica restarting"}}"#);
            let mut replies = vec![refusal; 10];
            replies.push(FINISHED.into());
            let (result, deltas, served) = try_stream_sequence(replies).await;
            assert_eq!(
                result
                    .expect("gateway restart recovers within GATEWAY_ATTEMPTS")
                    .content,
                "all of it",
                "{status}"
            );
            assert_eq!(served, 11, "{status}");
            assert!(
                deltas[9].starts_with(&format!(
                    "retry:11/{GATEWAY_ATTEMPTS}:backend returned {}",
                    &status[..3]
                )),
                "{status}: {}",
                deltas[9]
            );
        }
        // In-stream SSE and HTTP-200 JSON body 502/503/504/522/524 also get GATEWAY_ATTEMPTS (14).
        for code in [502u16, 503, 504, 522, 524] {
            let mut sse_replies = vec![gateway_error_chunk(json!(code), "upstream restarting"); 10];
            sse_replies.push(FINISHED.into());
            let (res, deltas, served) = try_stream_sequence(sse_replies).await;
            assert_eq!(
                res.expect("in-stream gateway error recovers within GATEWAY_ATTEMPTS")
                    .content,
                "all of it",
                "{code}"
            );
            assert_eq!(served, 11, "{code}");
            assert!(
                deltas[9].starts_with(&format!(
                    "retry:11/{GATEWAY_ATTEMPTS}:backend reported an error ({code})"
                )),
                "{code}: {}",
                deltas[9]
            );
        }
        let json_524 = format!(
            "JSON:{}",
            json!({"error": {"code": 524, "message": "origin timeout"}})
        );
        let mut json_replies = vec![json_524; 10];
        json_replies.push(FINISHED.into());
        let (res, deltas, served) = try_stream_sequence(json_replies).await;
        assert_eq!(
            res.expect("HTTP-200 JSON 524 recovers within GATEWAY_ATTEMPTS")
                .content,
            "all of it"
        );
        assert_eq!(served, 11);
        assert!(
            deltas[9].starts_with(&format!(
                "retry:11/{GATEWAY_ATTEMPTS}:backend reported an error (524)"
            )),
            "{}",
            deltas[9]
        );
        // Retryable gateway/408/429 statuses whose error body fails to read (broken TCP EOF mid-body) still retry.
        let broken_502 = "RAW:HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"error\":".to_string();
        let (res, deltas, served) = try_stream_sequence(vec![broken_502, FINISHED.into()]).await;
        assert_eq!(
            res.expect("broken 502 error body still retries").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert!(
            deltas[0].starts_with(&format!("retry:2/{GATEWAY_ATTEMPTS}:backend returned 502")),
            "{}",
            deltas[0]
        );
        let broken_408 = "RAW:HTTP/1.1 408 Request Timeout\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"error\":".to_string();
        let (res, deltas, served) = try_stream_sequence(vec![broken_408, FINISHED.into()]).await;
        assert_eq!(
            res.expect("broken 408 error body still retries").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert!(
            deltas[0].starts_with(&format!("retry:2/{MAX_ATTEMPTS}:backend returned 408")),
            "{}",
            deltas[0]
        );
        // Non-retryable status with broken error body still aborts immediately without retrying.
        let broken_400 = "RAW:HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"error\":".to_string();
        let (res, deltas, served) = try_stream_sequence(vec![broken_400, FINISHED.into()]).await;
        assert!(res.is_err(), "broken 400 must fail immediately");
        assert_eq!(served, 1);
        assert!(deltas.is_empty());
        // Persistent 502 exhausts GATEWAY_ATTEMPTS (14), while persistent 500 stays at MAX_ATTEMPTS (8).
        for (status, want_attempts) in [
            ("502 Bad Gateway", GATEWAY_ATTEMPTS),
            ("500 Internal Server Error", MAX_ATTEMPTS),
        ] {
            let refusal = status_response(status, "", r#"{"error":{"message":"still down"}}"#);
            let mut replies = vec![refusal; want_attempts as usize + 1];
            replies.push(FINISHED.into());
            let (result, deltas, served) = try_stream_sequence(replies).await;
            assert!(
                result.is_err(),
                "{status} must fail once budget is exhausted"
            );
            assert_eq!(served, want_attempts as usize, "{status}");
            assert_eq!(deltas.len(), want_attempts as usize - 1, "{status}");
        }
        // Gateway retry remains immediately cancellable via CancelToken.
        let refusal = status_response(
            "502 Bad Gateway",
            "Retry-After: 40\r\n",
            r#"{"error":{"message":"restarting"}}"#,
        );
        let (url, served) = spawn_sse_sequence(vec![refusal, FINISHED.into()]);
        let cancelled = Arc::new(crate::state::CancelToken::default());
        let reply = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                cancelled.clone(),
                |delta| {
                    if matches!(delta, StreamDelta::Retry { .. }) {
                        cancelled.cancel();
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(reply.finish_reason, "cancelled");
        assert_eq!(*served.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_persistent_gateway_error_stops_at_the_attempt_limit_or_retry_after_cap() {
        for (headers, attempts) in [("", MAX_ATTEMPTS), ("Retry-After: 3600\r\n", 1)] {
            let refusal = status_response(
                GATEWAY_520,
                headers,
                r#"{"error":{"message":"upstream failed"}}"#,
            );
            let mut replies = vec![refusal; attempts as usize];
            replies.push(FINISHED.into());
            let (result, deltas, served) = try_stream_sequence(replies).await;
            let err = result.err().expect("the gateway refusal is reported");
            assert!(
                err.starts_with("backend returned 520 ") && err.contains("upstream failed"),
                "{err}"
            );
            assert_eq!(served, attempts as usize, "{headers:?}");
            assert_eq!(deltas.len(), attempts as usize - 1, "{deltas:?}");
        }
    }

    #[tokio::test]
    async fn a_gateway_retry_can_be_cancelled_before_the_resend() {
        let refusal = status_response(
            GATEWAY_520,
            "Retry-After: 40\r\n",
            r#"{"error":{"message":"upstream failed"}}"#,
        );
        let (url, served) = spawn_sse_sequence(vec![refusal, FINISHED.into()]);
        let cancelled = Arc::new(crate::state::CancelToken::default());
        let reply = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                cancelled.clone(),
                |delta| {
                    if matches!(delta, StreamDelta::Retry { .. }) {
                        cancelled.cancel();
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(reply.finish_reason, "cancelled");
        assert_eq!(*served.lock().unwrap(), 1);
    }

    /// The bug this guards: finish_reason `error` read as a clean end, so a
    /// failure the server reported inside its stream ended the turn with
    /// nothing said. It is an error carrying the provider's own message, and
    /// one that would fail the same way again is not resent.
    #[tokio::test]
    async fn an_error_inside_the_stream_is_reported_with_the_providers_message() {
        let (result, deltas, served) = try_stream_sequence(vec![
            gateway_error_chunk(
                json!(400),
                "the prompt is longer than this endpoint accepts",
            ),
            FINISHED.into(),
        ])
        .await;
        let err = result
            .err()
            .expect("a failure the server reported is an error");
        assert!(
            err.contains("the prompt is longer than this endpoint accepts"),
            "{err}"
        );
        assert_eq!(served, 1, "a refused request is not resent");
        assert!(deltas.is_empty(), "{deltas:?}");

        // A refusal after reply text is reported too, and not resent.
        let (result, deltas, served) = try_stream_sequence(vec![
            format!(
                "{HALF}{}",
                gateway_error_chunk(
                    json!(400),
                    "the prompt is longer than this endpoint accepts"
                )
            ),
            FINISHED.into(),
        ])
        .await;
        assert!(result
            .err()
            .expect("a refusal is an error")
            .contains("the prompt is longer"));
        assert_eq!(served, 1);
        assert_eq!(deltas, vec!["content:half an ans".to_string()]);
    }

    const HALF: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n";

    /// The bug this guards: a server fault reported inside the stream after
    /// reply text began ended the turn, while a network cut at the same point
    /// was asked for again, and a rerun of that trial passed. It is asked for
    /// again from its start on the terms of a cut, and a fault that persists
    /// is reported once the cut budget is spent.
    #[tokio::test]
    async fn a_retryable_error_after_reply_text_is_asked_for_again() {
        for code in [json!("server_error"), json!(520)] {
            let failed = format!(
                "{HALF}{}",
                gateway_error_chunk(code.clone(), "upstream disconnected unexpectedly")
            );
            let (result, deltas, served) =
                try_stream_sequence(vec![failed.clone(), FINISHED.into()]).await;
            assert_eq!(
                result.expect("the second attempt finished").content,
                "all of it",
                "{code}"
            );
            assert_eq!(served, 2, "{code}");
            let code = code
                .as_str()
                .map_or_else(|| code.to_string(), str::to_string);
            assert_eq!(deltas, [
                "content:half an ans".to_string(),
                format!("retry:2/3:the reply failed partway (backend reported an error ({code}): upstream disconnected unexpectedly) and is asked for again from its start"),
                "content:all of it".to_string(),
            ]);

            let mut replies = vec![failed; 1 + CUT_RETRIES as usize];
            replies.push(FINISHED.into());
            let (result, _, served) = try_stream_sequence(replies).await;
            assert!(result
                .err()
                .expect("a fault that persists is reported")
                .contains("upstream disconnected unexpectedly"));
            assert_eq!(served, 1 + CUT_RETRIES as usize, "{code}");
        }
    }

    /// A rate limit, an overloaded upstream, or a server fault reported
    /// before any reply text is what a fresh attempt outlasts, as the same
    /// failure sent as a status is: the reply starts over under the same
    /// rules as a dropped stream, and the retry names the provider's reason.
    #[tokio::test]
    async fn a_retryable_error_inside_the_stream_is_started_over_before_reply_text() {
        for (failure, reason) in [
            (
                gateway_error_chunk(json!(429), "rate limit reached upstream"),
                "backend reported an error (429): rate limit reached upstream",
            ),
            (
                "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"too many requests upstream\"}}\n\n".to_string(),
                "backend reported an error: too many requests upstream",
            ),
            (
                "data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream overloaded\"}}\n\n".to_string(),
                "backend reported an error: upstream overloaded",
            ),
            (
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"upstream reset\"}}]}\n\n".to_string(),
                "backend reported an error (server_error): upstream reset",
            ),
            // The failure can ride the choice instead of the chunk. Read only
            // at the top level, this one was a failure with no code (never
            // retried) and the raw chunk stood in for its message.
            (
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\",\"error\":{\"code\":429,\"message\":\"Rate limit exceeded\"}}]}\n\n".to_string(),
                "backend reported an error (429): Rate limit exceeded",
            ),
        ] {
            // A rate limit raises the budget, as a 429 status does.
            let budget = if failure.contains("429") || failure.contains("rate_limit") { RATE_LIMIT_ATTEMPTS } else { MAX_ATTEMPTS };
            let (result, deltas, served) = try_stream_sequence(vec![failure, FINISHED.into()]).await;
            let result = result.expect("the second attempt finished");
            assert_eq!(served, 2);
            assert_eq!(result.finish_reason, "stop");
            assert_eq!(result.content, "all of it");
            assert_eq!(
                deltas,
                vec![format!("retry:2/{budget}:{reason}"), "content:all of it".to_string()]
            );
        }
    }

    /// The bug this guards: a status code inside a 200 was resent whenever it
    /// was a 5xx, so a 501 or 505, which no attempt can get past and which
    /// the same refusal as a status reports at once, cost the whole retry
    /// budget, about a minute, before its message was shown. A code inside a
    /// 200 is resent exactly when that status would be.
    #[tokio::test]
    async fn a_status_inside_a_200_is_resent_on_the_terms_of_that_status() {
        for code in [408, 429, 500, 502, 503, 504, 520, 522, 524, 529, 501, 505] {
            let failure = gateway_error_chunk(json!(code), "upstream failed");
            let (result, deltas, served) =
                try_stream_sequence(vec![failure, FINISHED.into()]).await;
            if is_retryable_status(code) {
                assert_eq!(
                    result.expect("the second attempt finished").content,
                    "all of it",
                    "{code}"
                );
                assert_eq!(served, 2, "{code} is resent as its status is");
                let budget = if code == 429 {
                    RATE_LIMIT_ATTEMPTS
                } else if is_gateway_status(code) {
                    GATEWAY_ATTEMPTS
                } else {
                    MAX_ATTEMPTS
                };
                assert_eq!(
                    deltas[0],
                    format!("retry:2/{budget}:backend reported an error ({code}): upstream failed")
                );
            } else {
                assert_eq!(
                    result.err(),
                    Some(format!(
                        "backend reported an error ({code}): upstream failed"
                    ))
                );
                assert_eq!(served, 1, "{code} is reported at once, as its status is");
                assert!(deltas.is_empty(), "{code}: {deltas:?}");
            }
        }
    }

    /// A server that names its wait is waited for. Before, Retry-After was
    /// ignored and the resend went out after the bare backoff, into the same
    /// limit. The header counts seconds, which are [`BACKOFF_UNIT`]s outside
    /// tests; here a unit is a millisecond, so the wait stays measurable.
    #[tokio::test]
    async fn a_retry_after_header_sets_the_wait_before_the_resend() {
        let limited = status_response(
            "429 Too Many Requests",
            "Retry-After: 40\r\n",
            r#"{"error":{"message":"rate limited"}}"#,
        );
        let started = std::time::Instant::now();
        let (result, deltas, served) = stream_sequence(vec![limited, FINISHED.into()]).await;
        let waited = started.elapsed();
        assert_eq!(served, 2);
        assert_eq!(result.content, "all of it");
        assert_eq!(deltas[0], format!("retry:2/{RATE_LIMIT_ATTEMPTS}:backend returned 429 Too Many Requests: rate limited"));
        assert!(
            waited >= BACKOFF_UNIT * 40,
            "resent after {waited:?}, before the 40 units the server asked for"
        );
    }

    /// Waits are drawn, not fixed: sessions a limit refused at the same
    /// moment would otherwise all come back at the same moment, into it again.
    #[test]
    fn backoff_waits_are_spread_so_sessions_do_not_retry_in_step() {
        let waits: std::collections::HashSet<_> = (0..32).map(|_| backoff(5, None)).collect();
        assert!(waits.len() > 1, "32 draws were all {waits:?}");
    }

    /// Serve 429 for `window` after the first request, then a finished
    /// reply. Returns the url and the requests served.
    fn spawn_limited_for(window: std::time::Duration) -> (String, Arc<std::sync::Mutex<usize>>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(std::sync::Mutex::new(0usize));
        let count = served.clone();
        std::thread::spawn(move || {
            let mut first = None;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    buf.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&buf).to_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                let _ = stream.read_exact(&mut vec![0u8; length]);
                *count.lock().unwrap() += 1;
                let since = *first.get_or_insert_with(std::time::Instant::now);
                let lifted = since.elapsed() >= window;
                let reply = if !lifted {
                    status_response(
                        "429 Too Many Requests",
                        "",
                        r#"{"error":{"code":429,"message":"rate limited upstream"}}"#,
                    )[4..]
                        .to_string()
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{FINISHED}", FINISHED.len())
                };
                let _ = stream.write_all(reply.as_bytes());
                if lifted {
                    return;
                }
            }
        });
        (url, served)
    }

    /// The bug this guards: a provider's shared pool answered 429 for over a
    /// minute, and a turn gave up after the eight attempts that fit in one,
    /// although the pool cleared soon after. A rate limit now gets about five
    /// minutes. Here the stub refuses for 90 units (seconds outside tests),
    /// then answers. Wall time on a loaded runner can stretch eight attempts'
    /// 63 to 79 units past 90, so the count is left to the test below.
    #[tokio::test]
    async fn a_rate_limit_that_lasts_ninety_seconds_is_waited_out() {
        let (url, served) = spawn_limited_for(BACKOFF_UNIT * 90);
        let started = std::time::Instant::now();
        let mut retries = Vec::new();
        let result = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |d| {
                    if let StreamDelta::Retry {
                        attempt,
                        max_attempts,
                        ..
                    } = d
                    {
                        retries.push((attempt, max_attempts));
                    }
                },
            )
            .await;
        assert_eq!(result.unwrap().content, "all of it");
        assert!(started.elapsed() >= BACKOFF_UNIT * 90);
        let served = *served.lock().unwrap();
        assert_eq!(
            retries,
            (2..=served as u32)
                .map(|attempt| (attempt, RATE_LIMIT_ATTEMPTS))
                .collect::<Vec<_>>()
        );
    }

    /// Nine refusals in a row span at least 1+2+4+8+16*5 = 95 units of waits,
    /// more than the eight attempts of [`MAX_ATTEMPTS`] could outlast: the
    /// tenth attempt gets the reply.
    #[tokio::test]
    async fn nine_rate_limits_in_a_row_no_longer_end_the_request() {
        let limited = status_response(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"rate limited"}}"#,
        );
        let mut bodies = vec![limited; 9];
        bodies.push(FINISHED.into());
        let started = std::time::Instant::now();
        let (result, deltas, served) = stream_sequence(bodies).await;
        assert!(started.elapsed() >= BACKOFF_UNIT * 95);
        assert_eq!((result.content.as_str(), served), ("all of it", 10));
        assert_eq!(deltas[8], format!("retry:10/{RATE_LIMIT_ATTEMPTS}:backend returned 429 Too Many Requests: rate limited"));
    }

    /// A rate limit a gateway reports inside a 200 gets the same longer
    /// budget as a 429 status, in each shape it arrives in on a stream: an
    /// error chunk with code 429, a choice that finished as `error` with code
    /// 429, and a JSON body. Nine in a row would have ended the request at
    /// eight attempts; the tenth now gets the reply.
    #[tokio::test]
    async fn nine_rate_limits_inside_a_200_no_longer_end_the_request() {
        let json = |body: &str| {
            format!(
            "RAW:HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        };
        for (failure, reason) in [
            (gateway_error_chunk(json!(429), "rate limit reached upstream"), "backend reported an error (429): rate limit reached upstream"),
            (
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\",\"error\":{\"code\":429,\"message\":\"Rate limit exceeded\"}}]}\n\n".to_string(),
                "backend reported an error (429): Rate limit exceeded",
            ),
            (json(r#"{"error":{"code":429,"message":"rate limit reached upstream"}}"#), "backend reported an error (429): rate limit reached upstream"),
        ] {
            let mut bodies = vec![failure; 9];
            bodies.push(FINISHED.into());
            let (result, deltas, served) = try_stream_sequence(bodies).await;
            assert_eq!(result.expect("the tenth attempt finished").content, "all of it", "{reason}");
            assert_eq!(served, 10, "{reason}");
            assert_eq!(deltas[8], format!("retry:10/{RATE_LIMIT_ATTEMPTS}:{reason}"));
        }
    }

    /// A quota reported inside a 200 is no rate limit: it keeps the short
    /// budget's terms and is reported at once.
    #[tokio::test]
    async fn a_quota_inside_a_200_does_not_get_the_longer_budget() {
        let quota = gateway_error_chunk(json!("insufficient_quota"), "out of credit");
        let (result, deltas, served) = try_stream_sequence(vec![quota, FINISHED.into()]).await;
        assert!(result
            .err()
            .expect("a quota is reported")
            .contains("out of credit"));
        assert_eq!((served, deltas.len()), (1, 0));
    }

    /// The longer budget has an end: a limit that never lifts is reported
    /// after RATE_LIMIT_ATTEMPTS, each wait announced first.
    #[tokio::test]
    async fn a_rate_limit_that_never_lifts_is_reported_after_the_longer_budget() {
        let limited = status_response(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"rate limited"}}"#,
        );
        let (result, deltas, served) =
            try_stream_sequence(vec![limited; RATE_LIMIT_ATTEMPTS as usize + 1]).await;
        assert_eq!(
            result.err().as_deref(),
            Some("backend returned 429 Too Many Requests: rate limited")
        );
        assert_eq!(served, RATE_LIMIT_ATTEMPTS as usize);
        assert_eq!(
            deltas.len(),
            RATE_LIMIT_ATTEMPTS as usize - 1,
            "each resend was announced"
        );
    }

    /// Stream against a server that sends `refusal` and then a finished
    /// reply. Returns the outcome, the resends announced, and the requests
    /// served.
    async fn stream_after_refusal(
        refusal: String,
    ) -> (Result<CompletionResult, String>, usize, usize) {
        let (url, served) = spawn_sse_sequence(vec![refusal, FINISHED.into()]);
        let mut retries = 0;
        let result = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |d| {
                    if let StreamDelta::Retry { .. } = d {
                        retries += 1;
                    }
                },
            )
            .await;
        let served = *served.lock().unwrap();
        (result, retries, served)
    }

    /// An exhausted account also answers 429, but no wait makes it succeed:
    /// the bug this guards spent the whole retry budget, about a minute, on
    /// such a refusal before showing it. The server's message comes back
    /// after the one request.
    #[tokio::test]
    async fn an_exhausted_quota_is_reported_without_a_retry() {
        let exhausted = status_response(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#,
        );
        let (result, retries, served) = stream_after_refusal(exhausted).await;
        let Err(err) = result else {
            panic!("an exhausted quota is an error, not a resend")
        };
        assert_eq!(
            err,
            "backend returned 429 Too Many Requests: You exceeded your current quota, please check your plan and billing details."
        );
        assert_eq!(retries, 0);
        assert_eq!(served, 1);
    }

    /// A Retry-After past [`RETRY_AFTER_CAP_SECS`] is a limit that lifts
    /// long after any wait a turn can take (a daily token limit, a
    /// maintenance window). The bug this guards cut such an ask to the cap
    /// and resent anyway on every attempt: minutes of waits, each answered
    /// with the same refusal. It comes back at once with the server's wait,
    /// so the user knows when to try again.
    #[tokio::test]
    async fn a_retry_after_past_the_cap_is_reported_without_a_retry() {
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            let refused = status_response(
                status,
                "Retry-After: 3600\r\n",
                r#"{"error":{"message":"daily limit reached"}}"#,
            );
            let (result, retries, served) = stream_after_refusal(refused).await;
            let Err(err) = result else {
                panic!("{status}: an ask past the cap is an error, not a resend")
            };
            assert_eq!(err, format!("backend returned {status}: daily limit reached (the server asks for a retry after 3600s)"));
            assert_eq!(retries, 0, "{status}");
            assert_eq!(served, 1, "{status}");
        }
    }

    /// A failure inside a 200 is resent on the terms of a refused status,
    /// and those include the server's Retry-After. The bug this guards read
    /// the header only on a refused status: a rate limit a gateway put
    /// inside a 200 with `Retry-After: 3600` was resent on the bare backoff
    /// into a limit the server said would hold for an hour, and the error
    /// came only after the whole budget, without the server's wait.
    #[tokio::test]
    async fn a_failure_inside_a_200_waits_as_the_server_asks() {
        let ok = |content_type: &str, retry_after: u64, body: &str| {
            format!(
                "RAW:HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nRetry-After: {retry_after}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let json_failure =
            r#"{"error":{"code":429,"message":"rate limit reached upstream"}}"#.to_string();
        let sse_failure = gateway_error_chunk(json!(429), "rate limit reached upstream");
        for (content_type, body) in [
            ("application/json", json_failure),
            ("text/event-stream", sse_failure),
        ] {
            let (result, retries, served) =
                stream_after_refusal(ok(content_type, 3600, &body)).await;
            assert_eq!(
                result.err().as_deref(),
                Some("backend reported an error (429): rate limit reached upstream (the server asks for a retry after 3600s)"),
                "{content_type}"
            );
            assert_eq!((retries, served), (0, 1), "{content_type}");

            let started = std::time::Instant::now();
            let (result, retries, served) = stream_after_refusal(ok(content_type, 40, &body)).await;
            let waited = started.elapsed();
            assert_eq!(
                result.expect("the second attempt finished").content,
                "all of it",
                "{content_type}"
            );
            assert_eq!((retries, served), (1, 2), "{content_type}");
            assert!(
                waited >= BACKOFF_UNIT * 40,
                "{content_type}: resent after {waited:?}, before the 40 units the server asked for"
            );
        }
    }

    /// Some servers send the failure alone on its line, with no choices. That
    /// line failed to parse and was skipped, so the stream read as one that
    /// died with nothing said, and was resent until the budget ran out.
    #[tokio::test]
    async fn a_bare_error_line_is_reported_with_the_providers_message() {
        for line in [
            r#"data: {"error":{"message":"insufficient credits for this request","code":402}}"#,
            r#"data: {"error":"insufficient credits for this request"}"#,
        ] {
            let (result, _, served) =
                try_stream_sequence(vec![format!("{line}\n\n"), FINISHED.into()]).await;
            let err = result.err().expect("a bare error line is an error");
            assert!(
                err.contains("insufficient credits for this request"),
                "{err}"
            );
            assert_eq!(served, 1, "a refused request is not resent");
        }
    }

    /// finish_reason `error` with no error beside it names no status and no
    /// type, so nothing says the request was refused: it is resent as a
    /// stream the network cut. Before reply text that is the whole budget;
    /// after it, CUT_RETRIES. An error that names a status keeps its rules: a
    /// 400 inside a 200 is reported at once.
    #[tokio::test]
    async fn a_bare_finish_reason_error_is_resent_as_a_cut_stream() {
        let bare =
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\ndata: [DONE]\n\n"
                .to_string();
        let (result, deltas, served) =
            try_stream_sequence(vec![bare.clone(), FINISHED.into()]).await;
        assert_eq!(
            result.expect("the second attempt finished").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert_eq!(deltas[0], format!("retry:2/{MAX_ATTEMPTS}:the server ended the stream with finish_reason error and no error"));

        let (result, _, served) = try_stream_sequence(vec![bare; MAX_ATTEMPTS as usize]).await;
        assert_eq!(
            result
                .expect("a cut that persists is a truncation")
                .finish_reason,
            TRUNCATED
        );
        assert_eq!(
            served, MAX_ATTEMPTS as usize,
            "the full budget before any reply text"
        );

        let after_text = "data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\n".to_string();
        let mut replies = vec![after_text; 1 + CUT_RETRIES as usize];
        replies.push(FINISHED.into());
        let (result, _, served) = try_stream_sequence(replies).await;
        assert_eq!(
            result
                .expect("the last cut stands as a truncation")
                .finish_reason,
            TRUNCATED
        );
        assert_eq!(
            served,
            1 + CUT_RETRIES as usize,
            "CUT_RETRIES once reply text began"
        );

        let (result, _, served) = try_stream_sequence(vec![
            gateway_error_chunk(json!(400), "invalid request"),
            FINISHED.into(),
        ])
        .await;
        assert!(result
            .err()
            .expect("a 400 inside a 200 is an error")
            .contains("invalid request"));
        assert_eq!(served, 1, "an error that names a status is not resent");
    }

    /// A server that ignores `stream` can put the same failure in its JSON
    /// reply. It reads the same way: the provider's message, and a retry when
    /// a fresh attempt can outlast it.
    #[tokio::test]
    async fn a_failure_in_a_json_reply_is_reported_like_one_in_a_stream() {
        for code in [503, 520] {
            let error = json!({"error": {"code": code, "message": "upstream failed"}});
            let (result, deltas, served) =
                try_stream_sequence(vec![format!("JSON:{error}"), FINISHED.into()]).await;
            assert_eq!(
                result.expect("the second attempt finished").content,
                "all of it",
                "{code}"
            );
            assert_eq!(served, 2, "{code}");
            let budget = if is_gateway_status(code) {
                GATEWAY_ATTEMPTS
            } else {
                MAX_ATTEMPTS
            };
            assert_eq!(
                deltas[0],
                format!("retry:2/{budget}:backend reported an error ({code}): upstream failed")
            );
        }

        let (result, _, served) = try_stream_sequence(vec![
            r#"JSON:{"error":{"type":"invalid_request_error","message":"unknown parameter: tools"}}"#.into(),
            FINISHED.into(),
        ])
        .await;
        let err = result.err().expect("a refused request is an error");
        assert_eq!(err, "backend reported an error: unknown parameter: tools");
        assert_eq!(served, 1);

        // A failed JSON reply can instead carry its error on the choice,
        // beside finish_reason `error` and the partial output that came
        // first. That read as a finished reply: the partial text was kept
        // and its tool call ran. None of it has reached the caller yet, so
        // a failure a fresh attempt can outlast is resent.
        let (result, deltas, served) = try_stream_sequence(vec![
            failed_json_reply(json!({"code": 502, "message": "Provider disconnected mid-stream"})),
            FINISHED.into(),
        ])
        .await;
        assert_eq!(
            result.expect("the second attempt finished").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert_eq!(
            deltas,
            vec![
                format!("retry:2/{GATEWAY_ATTEMPTS}:backend reported an error (502): Provider disconnected mid-stream"),
                "content:all of it".to_string(),
            ]
        );

        // One that would fail the same way again is an error, and neither
        // the partial text nor the tool call comes back.
        let (result, deltas, served) = try_stream_sequence(vec![
            failed_json_reply(
                json!({"code": 403, "message": "output flagged by a content filter"}),
            ),
            FINISHED.into(),
        ])
        .await;
        let err = result.err().expect("a failed reply is an error");
        assert_eq!(
            err,
            "backend reported an error (403): output flagged by a content filter"
        );
        assert_eq!(served, 1);
        assert!(deltas.is_empty(), "{deltas:?}");

        // finish_reason `error` with no error beside it fails the reply too.
        let (result, deltas, served) =
            try_stream_sequence(vec![failed_json_reply(Value::Null), FINISHED.into()]).await;
        let err = result.err().expect("finish_reason error is an error");
        assert!(err.contains(r#""finish_reason":"error""#), "{err}");
        assert_eq!(served, 1);
        assert!(deltas.is_empty(), "{deltas:?}");
    }

    /// A JSON reply a gateway failed partway: partial output, a tool call,
    /// and finish_reason `error` with `error` on the choice.
    fn failed_json_reply(error: Value) -> String {
        let reply = json!({"choices": [{
            "message": {
                "role": "assistant",
                "content": "partial output",
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": {"name": "write_file", "arguments": "{\"path\":\"a.rs\",\"content\":\"x\"}"},
                }],
            },
            "finish_reason": "error",
            "error": error,
        }]});
        format!("JSON:{reply}")
    }

    #[test]
    fn server_failures_a_retry_can_outlast() {
        let retryable = |error: Value| server_failure(&error, "").retryable;
        // A status code is retried exactly when that status would be.
        for code in [
            json!(408),
            json!(429),
            json!(500),
            json!(502),
            json!(503),
            json!(504),
            json!(522),
            json!(524),
            json!(529),
            json!("429"),
            json!("503"),
        ] {
            assert!(retryable(json!({"code": code, "message": "m"})), "{code}");
        }
        for code in [502, 503, 504, 522, 524] {
            assert!(
                server_failure(&json!({"code": code, "message": "m"}), "").gateway,
                "{code}"
            );
        }
        for code in [408, 429, 500, 520, 529] {
            assert!(
                !server_failure(&json!({"code": code, "message": "m"}), "").gateway,
                "{code}"
            );
        }
        for kind in [
            "rate_limit_exceeded",
            "rate_limit_error",
            "server_error",
            "overloaded_error",
        ] {
            assert!(retryable(json!({"code": kind})), "{kind}");
            assert!(retryable(json!({"type": kind})), "{kind}");
        }
        // A per-minute limit can name its quota in the message; only the
        // code and type mark one as exhausted.
        assert!(retryable(
            json!({"code": 429, "message": "Quota exceeded for requests per minute"})
        ));
        for error in [
            // A refusal no attempt gets past, as a status or inside a 200.
            json!({"code": 501}),
            json!({"code": 505}),
            json!({"code": "501"}),
            json!({"code": 400}),
            json!({"code": 401}),
            json!({"code": 402}),
            json!({"code": 404}),
            json!({"code": "insufficient_quota", "type": "insufficient_quota"}),
            // An exhausted quota fails the same way however it is coded.
            json!({"code": 429, "type": "insufficient_quota"}),
            json!({"type": "invalid_request_error"}),
            json!({"message": "no code at all"}),
            json!("a bare message"),
            Value::Null,
        ] {
            assert!(!retryable(error.clone()), "{error}");
        }

        let raw = r#"{"error":{"code":429,"message":"slow down"}}"#;
        let error: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            server_failure(&error["error"], raw).message,
            "backend reported an error (429): slow down"
        );
        let raw = r#"{"error":{"code":"server_error","message":"upstream reset"}}"#;
        let error: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            server_failure(&error["error"], raw).message,
            "backend reported an error (server_error): upstream reset"
        );
    }

    #[test]
    fn uncoded_rate_limit_messages_retry_within_rate_limit_budget() {
        for error in [
            json!({"code": null, "message": "Rate limit reached for gpt-6-luna in organization org-1 on tokens per min (TPM): Limit 30000, Used 29999, Requested 100. Please try again in 263ms."}),
            json!({"type": "error", "code": null, "message": "Too Many Requests"}),
            json!({"type": "rate_limit_error", "code": "rate_limit_exceeded", "message": "Rate limit reached for gpt-6-luna. Please try again in 263ms."}),
        ] {
            let f = server_failure(&error, "");
            assert!(f.retryable && f.limited && !f.gateway, "{error}");
        }
        for error in [
            json!({"code": "insufficient_quota", "message": "Rate limit reached"}),
            json!({"type": "insufficient_quota", "message": "Too many requests"}),
            json!({"code": null, "message": "Rate limit reached: insufficient_quota"}),
            json!({"code": 400, "message": "Rate limit reached"}),
        ] {
            let f = server_failure(&error, "");
            assert!(!f.retryable && !f.limited, "{error}");
        }
    }

    /// The bug this guards: a connection cut after the server finished its
    /// reply threw that finish away. A reply with text came back truncated,
    /// and one carrying only tool calls has no text, so it was generated and
    /// billed a second time. The finish the server sent stands.
    #[tokio::test]
    async fn a_finished_reply_survives_a_connection_cut_after_it() {
        let (result, deltas, served) = stream_sequence(vec![
            concat!(
                "CHUNKED:data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            )
            .into(),
            FINISHED.into(),
        ])
        .await;
        assert_eq!(result.finish_reason, "stop");
        assert_eq!(result.content, "all of it");
        assert_eq!(served, 1);
        assert_eq!(deltas, vec!["content:all of it".to_string()]);

        let call = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        let (result, deltas, served) =
            stream_sequence(vec![format!("CHUNKED:{call}"), call.into()]).await;
        assert_eq!(served, 1, "the finished reply is generated once");
        assert!(deltas.is_empty(), "{deltas:?}");
        assert_eq!(result.finish_reason, "tool_calls");
        assert_eq!(result.tool_calls.len(), 1);
    }

    /// How long a test endpoint stays quiet before the client gives up on
    /// it: the idle interval, injected in place of the minutes a real
    /// endpoint gets.
    const SILENT_FOR: std::time::Duration = std::time::Duration::from_millis(250);

    /// [`try_stream_sequence_idle`] at [`SILENT_FOR`], under a deadline that
    /// turns a hang into a failure.
    async fn stream_with_silence(
        bodies: Vec<String>,
    ) -> (Result<CompletionResult, String>, Vec<String>, usize) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            try_stream_sequence_idle(bodies, SILENT_FOR),
        )
        .await
        .expect("a silent endpoint must not hold the request forever")
    }

    /// The bug this guards: only connecting had a deadline, so an endpoint
    /// that took the request and then sent nothing (a wedged server, a proxy
    /// holding a dead upstream) held the turn forever, and a headless run
    /// never exited. Silence for the whole idle interval ends the attempt as
    /// a transport fault: before any reply text it is resent, whether the
    /// endpoint never answered or its stream stopped part way.
    #[tokio::test]
    async fn a_silent_endpoint_is_resent_before_reply_text() {
        let silent = format!(
            "the endpoint sent nothing for {}s",
            SILENT_FOR.as_secs_f64()
        );
        let (result, deltas, served) =
            stream_with_silence(vec!["SILENT".into(), FINISHED.into()]).await;
        assert_eq!(
            result.expect("the second attempt finished").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert_eq!(
            deltas,
            vec![
                format!("retry:2/{MAX_ATTEMPTS}:request failed: {silent}"),
                "content:all of it".to_string()
            ]
        );

        let thinking = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"let me\"},\"finish_reason\":null}]}\n\n";
        let (result, deltas, served) =
            stream_with_silence(vec![format!("STALL:{thinking}"), FINISHED.into()]).await;
        assert_eq!(
            result.expect("the second attempt finished").content,
            "all of it"
        );
        assert_eq!(served, 2);
        assert_eq!(
            deltas,
            vec![
                "reasoning:let me".to_string(),
                format!("retry:2/{}:{silent}", 1 + CUT_RETRIES),
                "content:all of it".to_string()
            ]
        );
    }

    /// Silence after reply text is a truncation, as a cut there is: the
    /// caller has already shown that text. Silence after the server finished
    /// leaves the reply finished.
    #[tokio::test]
    async fn a_stream_silent_after_reply_text_or_its_finish_is_not_resent() {
        let half = "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n";
        let (result, deltas, served) =
            stream_with_silence(vec![format!("STALL:{half}"), FINISHED.into()]).await;
        let result = result.expect("a truncated reply is still a reply");
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("half an ans", TRUNCATED)
        );
        assert_eq!(served, 1);
        assert_eq!(deltas, vec!["content:half an ans".to_string()]);

        let done = "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n";
        let (result, _, served) =
            stream_with_silence(vec![format!("STALL:{done}"), FINISHED.into()]).await;
        let result = result.expect("a finished reply");
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("all of it", "stop")
        );
        assert_eq!(served, 1);
    }

    /// The bug this guards: a server that sent its finish, then held the stream open with neither `[DONE]` nor the
    /// body's end, held the request for the whole idle interval (600 seconds by default) before the finished reply
    /// stood. The usage chunk after the finish is the reply's last, so the reply ends there; with no usage chunk,
    /// the reply ends a short grace after its finish.
    #[tokio::test]
    async fn a_finished_reply_does_not_wait_for_done() {
        let finish = "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\n";
        let usage =
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n";
        for (stream, usage, within) in [
            (format!("{finish}{usage}"), Some((10, 3)), 1),
            (finish.to_string(), None, FINISHED_GRACE.as_secs() + 1),
        ] {
            let started = std::time::Instant::now();
            // The second body is never served: the server waits for it, holding the first stream open.
            let held = try_stream_sequence_idle(
                vec![format!("STALL:{stream}"), FINISHED.into()],
                IDLE_TIMEOUT,
            );
            let (result, _, served) =
                tokio::time::timeout(std::time::Duration::from_secs(30), held)
                    .await
                    .expect("the finished reply does not wait out the idle interval");
            let result = result.expect("a finished reply");
            assert_eq!(
                (
                    result.content.as_str(),
                    result.finish_reason.as_str(),
                    served
                ),
                ("all of it", "stop", 1)
            );
            assert_eq!(
                result.usage.map(|u| (u.prompt_tokens, u.completion_tokens)),
                usage
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(within),
                "{:?}",
                started.elapsed()
            );
        }
        // SSE keepalive comments arriving after finish must not restart the grace deadline.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let (mut line, mut length) = (String::new(), 0);
            while socket.read_line(&mut line).await.unwrap_or(0) > 0 && line != "\r\n" {
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(format!("{head}{finish}").as_bytes()).await;
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                if socket.write_all(b": ping\n\n").await.is_err() {
                    break;
                }
            }
        });
        let mut client = ChatClient::new(url, Some("key".into()), "fixture".into(), None, 64);
        client.idle_timeout = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.stream_chat(
                &[ChatMessage::user("go")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            ),
        )
        .await
        .expect("keepalive comments after finish must not hold the stream open")
        .unwrap();
        server.abort();
        assert_eq!(
            (result.content.as_str(), result.finish_reason.as_str()),
            ("all of it", "stop")
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    /// Any byte is activity, an SSE comment too: a server that keeps its
    /// stream alive with comments through a long prompt is waited for, however
    /// long that takes in all.
    #[tokio::test]
    async fn keepalive_comments_hold_off_the_idle_timeout() {
        let started = std::time::Instant::now();
        let (result, deltas, served) =
            stream_with_silence(vec![format!("KEEPALIVE:{FINISHED}")]).await;
        assert_eq!(
            result.expect("a kept-alive stream finishes").content,
            "all of it"
        );
        assert_eq!((served, deltas), (1, vec!["content:all of it".to_string()]));
        assert!(
            started.elapsed() > SILENT_FOR * 2,
            "the stream outlasted the idle interval"
        );
    }

    /// A reply for [`spawn_recording_once`]: the finished stream.
    fn finished_response() -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{FINISHED}")
    }

    /// The bug this guards: a provider without a key of its own was sent the
    /// key settings.json holds for settings.base_url, whatever host the
    /// provider named. It inherits that key only when it is the same server
    /// (scheme, host, and port); any other gets no key, and the 401 that
    /// follows says how to give it its own.
    #[tokio::test]
    async fn a_settings_key_reaches_only_its_own_host() {
        let dir = std::env::temp_dir().join(format!("openmax-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let provider_at = |url: &str| {
            let catalog = json!({"providers": {"local": {"base_url": url, "models": [{"id": "m", "context_tokens": 8192}]}}});
            std::fs::write(crate::providers::providers_path(&dir), catalog.to_string()).unwrap();
        };
        let mut settings = crate::config::Settings {
            provider: Some("local".into()),
            model: "m".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-settings".into()),
            ..Default::default()
        };
        let request = |endpoint: &crate::providers::ActiveEndpoint| {
            let client = ChatClient::from_endpoint(endpoint);
            async move {
                client
                    .stream_chat(
                        &[ChatMessage::user("hi")],
                        client.reply_reserve,
                        "[]",
                        Arc::new(crate::state::CancelToken::default()),
                        |_| {},
                    )
                    .await
            }
        };

        let refusal = r#"{"error":{"message":"missing credentials"}}"#;
        let (url, heads) = spawn_recording_once(format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}",
            refusal.len()
        ));
        provider_at(&url);
        let endpoint = crate::providers::resolve(&settings, &dir).unwrap();
        let err = request(&endpoint).await.err().expect("a 401 is an error");
        let head = heads
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            !head.contains("authorization") && !head.contains("sk-settings"),
            "{head}"
        );
        assert!(
            err.starts_with("backend returned 401 Unauthorized: missing credentials"),
            "{err}"
        );
        assert!(
            err.contains("provider 'local'") && err.contains("api_key_env"),
            "{err}"
        );

        // The same scheme, host, and port is the same server, whatever the path.
        let (url, heads) = spawn_recording_once(finished_response());
        provider_at(&url);
        settings.base_url = url.trim_end_matches("/v1").into();
        let endpoint = crate::providers::resolve(&settings, &dir).unwrap();
        assert_eq!(request(&endpoint).await.unwrap().content, "all of it");
        let head = heads
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase();
        assert!(head.contains("authorization: bearer sk-settings"), "{head}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A provider's own headers and compat flags reach its requests: the
    /// client built from its resolved endpoint sends the headers, the token
    /// limit under the field the provider names, and no `stream_options`
    /// where the provider refuses them.
    #[tokio::test]
    async fn a_providers_headers_and_compat_flags_reach_its_requests() {
        let dir = std::env::temp_dir().join(format!("openmax-compat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (url, requests) = spawn_recording_once(finished_response());
        let catalog = json!({"providers": {"picky": {"base_url": url, "headers": {"X-Gateway-Route": "fixture"},
            "compat": {"use_max_completion_tokens": true, "send_stream_options": false},
            "models": [{"id": "m", "context_tokens": 8192}]}}});
        std::fs::write(crate::providers::providers_path(&dir), catalog.to_string()).unwrap();
        let settings = crate::config::Settings {
            provider: Some("picky".into()),
            model: "m".into(),
            ..Default::default()
        };
        let client =
            ChatClient::from_endpoint(&crate::providers::resolve(&settings, &dir).unwrap());
        let reply = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                client.reply_reserve,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await;
        assert_eq!(reply.unwrap().content, "all of it");
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains("x-gateway-route: fixture"),
            "{head}"
        );
        let body: Value = serde_json::from_str(body).unwrap();
        assert!(
            body["max_completion_tokens"].is_u64() && body.get("max_tokens").is_none(),
            "{body}"
        );
        assert!(body.get("stream_options").is_none(), "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The bug this guards: the key went out as a bearer header over plain
    /// http to any host, readable anywhere on the path. A request that would
    /// carry a credential (the key, a credential header such as Authorization
    /// or X-API-Key, or user:password in the base_url, which the HTTP client
    /// sends as Basic auth) over http to another machine is refused before
    /// anything is sent, naming the fix; over loopback, to a server on this
    /// machine, it goes out.
    #[tokio::test]
    async fn a_key_never_crosses_plain_http_to_another_machine() {
        for (base_url, key, headers) in [
            (
                "http://models.example.invalid/v1",
                Some("sk-test".to_string()),
                Vec::new(),
            ),
            (
                "http://models.example.invalid/v1",
                None,
                vec![("Authorization".to_string(), "Bearer sk-test".to_string())],
            ),
            (
                "http://models.example.invalid/v1",
                None,
                vec![("X-API-Key".to_string(), "sk-test".to_string())],
            ),
            (
                "http://user:secret@models.example.invalid/v1",
                None,
                Vec::new(),
            ),
            ("http://:secret@models.example.invalid/v1", None, Vec::new()),
        ] {
            let mut client = ChatClient::new(base_url.into(), key, "m".into(), None, 64);
            client.headers = headers;
            let mut retries = 0;
            let err = client
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    client.reply_reserve,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |_| retries += 1,
                )
                .await
                .err()
                .expect("a key over plain http to another machine is refused");
            assert!(err.starts_with("refusing to send"), "{err}");
            assert!(
                err.contains("models.example.invalid")
                    && err.contains("https")
                    && err.contains("127.0.0.1"),
                "{err}"
            );
            assert!(
                err.contains("user:password in the base_url") && !err.contains("secret"),
                "{err}"
            );
            assert_eq!(retries, 0, "nothing was sent, so nothing was resent");
        }

        let (url, heads) = spawn_recording_once(finished_response());
        let result = ChatClient::new(url, Some("sk-local".into()), "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .expect("loopback http carries a key");
        assert_eq!(result.content, "all of it");
        let head = heads
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase();
        assert!(head.contains("authorization: bearer sk-local"), "{head}");
    }

    /// https goes anywhere; plain http only to this machine, however its
    /// address is spelled.
    #[test]
    fn only_https_or_this_machine_may_carry_a_key() {
        for url in [
            "https://api.example.com/v1",
            "http://127.0.0.1:11434/v1",
            "http://127.8.9.10/v1",
            "http://localhost:1234/v1",
            "http://LOCALHOST/v1",
            "http://[::1]:8080/v1",
            "http://[::ffff:127.0.0.1]/v1",
            "http://0.0.0.0:8000/v1",
        ] {
            assert_eq!(plain_http_refusal(url), None, "{url}");
        }
        for url in [
            "http://api.example.com/v1",
            "http://192.168.1.5:8000/v1",
            "http://10.0.0.2/v1",
            "http://[2001:db8::1]/v1",
            "http://localhost.example.com/v1",
        ] {
            assert!(plain_http_refusal(url).is_some(), "{url}");
        }
    }

    /// A header is a credential by its name, whatever name the server picked
    /// for its key or token; routing and attribution headers are not, so a
    /// keyless server that wants one still works over http.
    #[test]
    fn a_credential_header_is_known_by_its_name() {
        let sends = |name: &str| {
            let mut client = ChatClient::new(
                "http://models.example.invalid/v1".into(),
                None,
                "m".into(),
                None,
                64,
            );
            client.headers = vec![(name.to_string(), "value".to_string())];
            client.sends_credential()
        };
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "X-API-Key",
            "api-key",
            "X-Auth-Token",
            "X-Access-Token",
            "Cookie",
            "X-Client-Secret",
            "X-Upstream-Password",
        ] {
            assert!(sends(name), "{name}");
        }
        for name in ["X-Route", "HTTP-Referer", "X-Title", "User-Agent", "Accept"] {
            assert!(!sends(name), "{name}");
        }
    }

    /// The bug this guards: the HTTP client followed any redirect, and on a
    /// move to another host it drops only Authorization and cookies, so an
    /// endpoint that redirected sent the request on, with a key in X-API-Key
    /// or any other header, to a server nobody configured. A redirect is
    /// followed only within the server the base_url names (scheme, host, and
    /// port); one anywhere else fails the request, and nothing reaches that
    /// server.
    #[tokio::test]
    async fn a_redirect_never_carries_a_request_to_another_server() {
        let (elsewhere, heads) = spawn_recording_once(finished_response());
        let elsewhere = elsewhere.trim_end_matches("/v1").to_string();
        let moved = |location: &str| {
            status_response(
                "307 Temporary Redirect",
                &format!("Location: {location}\r\n"),
                "",
            )
        };
        let (url, served) =
            spawn_sse_sequence(vec![moved(&format!("{elsewhere}/v1/chat/completions"))]);
        let mut client = ChatClient::new(url, None, "m".into(), None, 64);
        client.headers = vec![("X-API-Key".into(), "sk-test".into())];
        let mut deltas = 0;
        let err = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                client.reply_reserve,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| deltas += 1,
            )
            .await
            .err()
            .expect("a redirect to another server fails the request");
        assert!(
            err.contains("redirect") && err.contains(&elsewhere) && !err.contains("sk-test"),
            "{err}"
        );
        assert!(
            heads.try_recv().is_err(),
            "the other server was sent nothing"
        );
        assert_eq!(
            (*served.lock().unwrap(), deltas),
            (1, 0),
            "the refusal is not resent"
        );

        // Within the same server, a moved path is followed.
        let (url, served) =
            spawn_sse_sequence(vec![moved("/v2/chat/completions"), FINISHED.into()]);
        let result = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .expect("a redirect within the server is followed");
        assert_eq!(result.content, "all of it");
        assert_eq!(*served.lock().unwrap(), 2);
    }

    /// A provider's `idle_timeout_secs` replaces the default interval for
    /// its requests; a provider without one keeps the default.
    #[test]
    fn a_providers_idle_timeout_secs_sets_its_interval() {
        let dir = std::env::temp_dir().join(format!("openmax-idle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = json!({"providers": {
            "slow": {"base_url": "http://127.0.0.1:8080/v1", "idle_timeout_secs": 1800, "models": [{"id": "m", "context_tokens": 8192}]},
            "plain": {"base_url": "http://127.0.0.1:8081/v1", "models": [{"id": "m", "context_tokens": 8192}]},
        }});
        std::fs::write(crate::providers::providers_path(&dir), catalog.to_string()).unwrap();
        let idle = |provider: &str| {
            let settings = crate::config::Settings {
                provider: Some(provider.into()),
                model: "m".into(),
                ..Default::default()
            };
            ChatClient::from_endpoint(&crate::providers::resolve(&settings, &dir).unwrap())
                .idle_timeout
        };
        assert_eq!(idle("slow"), std::time::Duration::from_secs(1800));
        assert_eq!(idle("plain"), IDLE_TIMEOUT);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retryable_status_codes() {
        // Request timeout, rate limit, or an upstream that cannot serve the request right now.
        for code in [408, 429, 500, 502, 503, 504, 520, 522, 524, 529] {
            assert!(is_retryable_status(code), "{code}");
        }
        // A refusal of the request itself: every attempt gets the same answer.
        for code in [400, 401, 403, 404, 413, 422, 501] {
            assert!(!is_retryable_status(code), "{code}");
        }
    }

    /// Retry-After stretches the backoff up to the cap and never shortens
    /// it; a value the header cannot hold as whole seconds is left to the
    /// backoff.
    #[test]
    fn retry_after_stretches_the_backoff_but_never_shortens_it() {
        // The wait is the larger of the two, plus at most a quarter of the backoff.
        let waits = |attempt, asked, base: u32, step: u32| {
            let wait = backoff(attempt, asked);
            assert!(
                wait >= BACKOFF_UNIT * base
                    && wait <= BACKOFF_UNIT * base + BACKOFF_UNIT * step / 4,
                "{attempt} {asked:?}: {wait:?}"
            );
        };
        waits(1, None, 1, 1);
        waits(4, None, 8, 8);
        waits(1, Some(40), 40, 1);
        waits(1, Some(u64::MAX), RETRY_AFTER_CAP_SECS as u32, 1);
        waits(4, Some(0), 8, 8);
        waits(4, Some(3), 8, 8);

        let header = |value: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::RETRY_AFTER, value.parse().unwrap());
            retry_after_secs(&headers)
        };
        assert_eq!(header("40"), Some(40));
        assert_eq!(header(" 7 "), Some(7));
        assert_eq!(header("99999999999999"), Some(99_999_999_999_999));
        assert_eq!(header("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(header("1.5"), None);
        assert_eq!(header("-1"), None);
        assert_eq!(retry_after_secs(&reqwest::header::HeaderMap::new()), None);
    }

    /// Only an exhausted quota stops the retry: a rate limit says when it
    /// lifts, and a body that is not an error envelope says nothing.
    #[test]
    fn only_an_exhausted_quota_is_not_worth_a_retry() {
        assert!(quota_exhausted(
            r#"{"error":{"message":"out of credit","type":"insufficient_quota","code":"insufficient_quota"}}"#
        ));
        assert!(quota_exhausted(
            r#"{"error":{"message":"out of credit","code":"insufficient_quota"}}"#
        ));
        assert!(quota_exhausted(
            r#"{"error":{"message":"out of credit","type":"insufficient_quota","code":null}}"#
        ));
        assert!(!quota_exhausted(
            r#"{"error":{"message":"Rate limit reached","type":"requests","code":"rate_limit_exceeded"}}"#
        ));
        assert!(!quota_exhausted("insufficient_quota"));
        assert!(!quota_exhausted(""));
    }

    /// A stored image counts toward a request only to an endpoint it is sent to.
    #[test]
    fn an_image_the_endpoint_does_not_read_is_not_estimated() {
        let mut message = ChatMessage::tool("c1", "a.png");
        message.images = Some(vec![crate::types::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            width: 750,
            height: 1,
            label: None,
        }]);
        let mut client = chat_client("m", None, 64, false, true);
        let blind = client.message_estimator("o").1(&message);
        client.images = true;
        assert_eq!(client.message_estimator("o").1(&message), blind + 1);
        assert_eq!(blind, ChatMessage::tool("c1", "a.png").estimated_tokens());
    }

    /// A tool result's images go out on each wire to an endpoint that reads
    /// them: beside its text in Responses and Messages, and in one user
    /// message after the run of tool results in Chat Completions, whose tool
    /// messages take text only. An endpoint that does not read images gets
    /// the text alone, byte for byte as if there were none.
    #[test]
    fn a_tool_result_carries_its_images_on_every_wire() {
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            extra_content: None,
        };
        let text = "a.png: image/png, 3 bytes, shown to you as an image";
        let mut shown = ChatMessage::tool("c1", text);
        shown.images = Some(vec![crate::types::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            width: 1,
            height: 1,
            label: None,
        }]);
        let messages = vec![
            ChatMessage::user("look"),
            ChatMessage::assistant(None, Some(vec![call])),
            shown,
            ChatMessage::tool("c2", "plain"),
        ];
        let mut bare = messages.clone();
        bare[2].images = None;
        let tools = "[]";
        let mut client = chat_client("m", None, 64, false, true);
        client.images = true;
        let chat: Value = serde_json::from_slice(
            &serialize_chat_request_body(&client, &messages, 64, tools).unwrap(),
        )
        .unwrap();
        assert_eq!(chat["messages"][2]["content"], text);
        assert_eq!(chat["messages"][3]["content"], "plain");
        assert_eq!(
            chat["messages"][4],
            json!({"role": "user", "content": [
                {"type": "text", "text": "The images the tool results above returned."},
                {"type": "text", "text": "Image 1: a.png: image/png, 3 bytes"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ]})
        );
        assert_eq!(chat["messages"].as_array().unwrap().len(), 5);
        client.wire_api = crate::providers::WireApi::Responses;
        let responses: Value =
            serde_json::from_slice(&responses::serialize(&client, &messages, 64, tools).unwrap())
                .unwrap();
        let outputs: Vec<&Value> = responses["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .collect();
        assert_eq!(
            outputs[0]["output"][1],
            json!({"type": "input_image", "image_url": "data:image/png;base64,AAAA"})
        );
        assert_eq!(outputs[1]["output"], "plain");
        client.wire_api = crate::providers::WireApi::Anthropic;
        let native: Value =
            serde_json::from_slice(&anthropic::serialize(&client, &messages, 64, tools).unwrap())
                .unwrap();
        let results: Vec<&Value> = native["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_result")
            .collect();
        assert_eq!(
            results[0]["content"][1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
        );
        assert_eq!(results[1]["content"], "plain");
        // With cache markers, the image message ends the request and so
        // carries the last marker; the tool result before it carries none.
        let marked = serde_json::to_value(WireMessages {
            messages: &messages[..3],
            origin: "o",
            marks: true,
            prefer_reasoning_details: false,
            images: true,
        })
        .unwrap();
        assert_eq!(marked[2].get("cache_control"), None);
        assert_eq!(
            marked[3]["content"][2]["cache_control"],
            json!({"type": "ephemeral"})
        );
        client.images = false;
        for wire in [
            crate::providers::WireApi::ChatCompletions,
            crate::providers::WireApi::Responses,
            crate::providers::WireApi::Anthropic,
        ] {
            client.wire_api = wire;
            let body = |messages: &[ChatMessage]| {
                match wire {
                    crate::providers::WireApi::Responses => {
                        responses::serialize(&client, messages, 64, tools)
                    }
                    crate::providers::WireApi::Anthropic => {
                        anthropic::serialize(&client, messages, 64, tools)
                    }
                    _ => serialize_chat_request_body(&client, messages, 64, tools),
                }
                .unwrap()
            };
            assert_eq!(body(&messages), body(&bare));
        }
    }

    #[test]
    fn parallel_image_tool_results_interleave_filename_labels_in_order() {
        let mk_call = |id: &str, path: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction {
                name: "read_file".into(),
                arguments: json!({"path": path}).to_string(),
            },
            extra_content: None,
        };
        let mut first = ChatMessage::tool("c1", "docs/lxtL9XrYRsVG.jpg: image/jpeg, 1024x768, 42000 bytes, shown to you as an image\n[note: ignored second line]");
        first.images = Some(vec![crate::types::Image {
            mime: "image/jpeg".into(),
            data: "FIRST".into(),
            width: 1024,
            height: 768,
            label: None,
        }]);
        let mut second = ChatMessage::tool(
            "c2",
            "docs/vvK89XK847m3.jpg: image/jpeg, 800x600, 31000 bytes, shown to you as an image",
        );
        second.images = Some(vec![crate::types::Image {
            mime: "image/jpeg".into(),
            data: "SECOND".into(),
            width: 800,
            height: 600,
            label: None,
        }]);
        let messages = vec![
            ChatMessage::user("compare both"),
            ChatMessage::assistant(
                None,
                Some(vec![
                    mk_call("c1", "docs/lxtL9XrYRsVG.jpg"),
                    mk_call("c2", "docs/vvK89XK847m3.jpg"),
                ]),
            ),
            first,
            second,
        ];
        let marked = serde_json::to_value(WireMessages {
            messages: &messages,
            origin: "o",
            marks: true,
            prefer_reasoning_details: false,
            images: true,
        })
        .unwrap();
        assert_eq!(marked.as_array().unwrap().len(), 5);
        assert_eq!(
            marked[4],
            json!({"role": "user", "content": [
                {"type": "text", "text": "The images the tool results above returned."},
                {"type": "text", "text": "Image 1: docs/lxtL9XrYRsVG.jpg: image/jpeg, 1024x768, 42000 bytes"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,FIRST"}},
                {"type": "text", "text": "Image 2: docs/vvK89XK847m3.jpg: image/jpeg, 800x600, 31000 bytes"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,SECOND"}, "cache_control": {"type": "ephemeral"}},
            ]})
        );
    }

    /// A 3-image batched `read_file.files[]` tool result carries distinct per-image
    /// labels (`Image 1: ...`, `Image 2: ...`, `Image 3: ...`) on Chat Completions,
    /// Responses, and Anthropic wires instead of repeating the first file's header.
    #[test]
    fn batched_multi_image_tool_result_sends_distinct_labels_on_every_wire() {
        let dir = std::env::temp_dir().join(format!("omx-img-wire-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        // Minimal valid 1x1 PNG bytes.
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 1, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[10, 20, 30]).unwrap();
        }
        for name in ["frames/f001.png", "frames/f002.png", "frames/f003.png"] {
            std::fs::write(dir.join(name), &png_bytes).unwrap();
        }
        let outcome = tokio::runtime::Runtime::new().unwrap().block_on(crate::tools::execute(
            "read_file",
            &json!({"files": [{"path": "frames/f001.png"}, {"path": "frames/f002.png"}, {"path": "frames/f003.png"}]}),
            &dir.join("data"),
            &dir,
            crate::tools::OutputCaps { images: true, ..crate::tools::OutputCaps::default() },
            std::sync::Arc::new(crate::state::CancelToken::default()),
        ));
        assert!(outcome.ok && outcome.images.len() == 3, "{}", outcome.output);
        let labels: Vec<&str> = outcome.images.iter().map(|i| i.label.as_deref().unwrap_or("")).collect();
        assert_eq!(labels, ["frames/f001.png", "frames/f002.png", "frames/f003.png"]);

        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction { name: "read_file".into(), arguments: "{}".into() },
            extra_content: None,
        };
        let mut tool_msg = ChatMessage::tool("c1", outcome.output);
        tool_msg.images = Some(outcome.images);
        let messages = vec![
            ChatMessage::user("inspect frames"),
            ChatMessage::assistant(None, Some(vec![call])),
            tool_msg,
        ];
        let tools = "[]";
        let mut client = chat_client("m", None, 64, false, true);
        client.images = true;

        // 1. Chat Completions wire.
        let chat: Value = serde_json::from_slice(&serialize_chat_request_body(&client, &messages, 64, tools).unwrap()).unwrap();
        let chat_parts = chat["messages"][3]["content"].as_array().unwrap();
        assert_eq!(chat_parts[1]["text"], "Image 1: frames/f001.png");
        assert_eq!(chat_parts[3]["text"], "Image 2: frames/f002.png");
        assert_eq!(chat_parts[5]["text"], "Image 3: frames/f003.png");

        // Empty `img.label` falls back cleanly to `image_label(m)` on Chat Completions.
        let mut empty_lbl_msg = ChatMessage::tool("c1", "fallback.png: image/png, 1x1, shown to you as an image");
        empty_lbl_msg.images = Some(vec![crate::types::Image {
            mime: "image/png".into(),
            data: "AA==".into(),
            width: 1,
            height: 1,
            label: Some(String::new()),
        }]);
        let chat_empty: Value = serde_json::from_slice(&serialize_chat_request_body(&client, &[messages[0].clone(), messages[1].clone(), empty_lbl_msg], 64, tools).unwrap()).unwrap();
        assert_eq!(chat_empty["messages"][3]["content"][1]["text"], "Image 1: fallback.png: image/png, 1x1");

        // 2. Responses wire.
        client.wire_api = crate::providers::WireApi::Responses;
        let resp: Value = serde_json::from_slice(&responses::serialize(&client, &messages, 64, tools).unwrap()).unwrap();
        let resp_out = resp["input"].as_array().unwrap().iter().find(|i| i["type"] == "function_call_output").unwrap()["output"].as_array().unwrap();
        assert_eq!(resp_out[1], json!({"type": "input_text", "text": "Image 1: frames/f001.png"}));
        assert_eq!(resp_out[2]["type"], "input_image");
        assert_eq!(resp_out[3], json!({"type": "input_text", "text": "Image 2: frames/f002.png"}));
        assert_eq!(resp_out[4]["type"], "input_image");
        assert_eq!(resp_out[5], json!({"type": "input_text", "text": "Image 3: frames/f003.png"}));
        assert_eq!(resp_out[6]["type"], "input_image");

        // 3. Anthropic Messages wire.
        client.wire_api = crate::providers::WireApi::Anthropic;
        let anth: Value = serde_json::from_slice(&anthropic::serialize(&client, &messages, 64, tools).unwrap()).unwrap();
        let anth_res = anth["messages"].as_array().unwrap().iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .find(|b| b["type"] == "tool_result")
            .unwrap()["content"]
            .as_array()
            .unwrap();
        assert_eq!(anth_res[1], json!({"type": "text", "text": "Image 1: frames/f001.png"}));
        assert_eq!(anth_res[2]["type"], "image");
        assert_eq!(anth_res[3], json!({"type": "text", "text": "Image 2: frames/f002.png"}));
        assert_eq!(anth_res[4]["type"], "image");
        assert_eq!(anth_res[5], json!({"type": "text", "text": "Image 3: frames/f003.png"}));
        assert_eq!(anth_res[6]["type"], "image");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn serialize_chat_request_body_includes_expected_fields_and_messages() {
        let messages = vec![
            ChatMessage::system("you are helpful"),
            ChatMessage::user("list files"),
            ChatMessage::assistant(Some("calling a tool".into()), None),
        ];
        let tools_wire = json!([{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                }
            }
        }])
        .to_string();
        // Default compat: max_tokens + stream_options (local OpenAI-compatible).
        let bytes = serialize_chat_request_body(
            &chat_client("test-model", Some(0.2), 1024, false, true),
            &messages,
            1024,
            &tools_wire,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(v["model"], "test-model");
        assert!((v["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-5);
        assert_eq!(v["max_tokens"], 1024);
        assert!(v.get("max_completion_tokens").is_none());
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert_eq!(v["tool_choice"], "auto");
        assert!(v["tools"].as_array().is_some_and(|a| a.len() == 1));
        assert_eq!(v["tools"][0]["function"]["name"], "read_file");
        // RawValue must embed the frozen wire bytes exactly.
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(
            body.contains(&tools_wire),
            "body must contain exact tools wire substring"
        );

        let msgs = v["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "you are helpful");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "list files");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "calling a tool");
    }

    /// A message with no reasoning keeps the exact bytes it had before the
    /// reasoning fields existed, on the wire and on disk, so a server that
    /// never sends reasoning sees no change, and a session file from before
    /// them still loads. Reasoning withheld from another endpoint leaves the
    /// same bytes behind.
    #[test]
    fn a_message_without_reasoning_serializes_as_before() {
        let messages = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant(Some("calling".into()), Some(vec![bash_call()])),
            ChatMessage::tool("c1", "out"),
        ];
        let old_shape = concat!(
            r#"[{"role":"user","content":"hi"},"#,
            r#"{"role":"assistant","content":"calling","tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}}]},"#,
            r#"{"role":"tool","content":"out","tool_call_id":"c1"}]"#,
        );
        assert_eq!(wire(&messages, "o"), old_shape);
        assert_eq!(serde_json::to_string(&messages).unwrap(), old_shape);
        let bytes = serialize_chat_request_body(
            &chat_client("m", None, 64, false, false),
            &messages,
            64,
            "",
        )
        .unwrap();
        let body = String::from_utf8(bytes).unwrap();
        assert!(
            body.contains(&format!(r#""messages":{old_shape}"#)),
            "{body}"
        );

        let mut foreign = messages.clone();
        foreign[1].reasoning_content = Some("thought".into());
        foreign[1].reasoning_details = Some(
            RawValue::from_string(r#"[{"type":"reasoning.encrypted","data":"x"}]"#.into()).unwrap(),
        );
        foreign[1].tool_calls.as_mut().unwrap()[0].extra_content =
            Some(RawValue::from_string(r#"{"google":{"thought_signature":"s"}}"#.into()).unwrap());
        foreign[1].reasoning_origin = Some("elsewhere".into());
        assert_eq!(wire(&foreign, "o"), old_shape);

        let old: ChatMessage =
            serde_json::from_str(r#"{"role":"assistant","content":"hi"}"#).unwrap();
        assert!(
            old.reasoning_content.is_none()
                && old.reasoning.is_none()
                && old.reasoning_origin.is_none()
        );
        assert!(old.reasoning_details.is_none());
        let old: ToolCall = serde_json::from_str(
            r#"{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}}"#,
        )
        .unwrap();
        assert!(old.extra_content.is_none());
    }

    /// A reply that called tools goes back without the whitespace that ended
    /// its text, and without its text when nothing else was in it, so the
    /// replay matches what the model generated. Text without calls, and
    /// every other role, keep their bytes.
    #[test]
    fn a_reply_with_calls_goes_back_without_its_trailing_whitespace() {
        let call = r#""tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}}]"#;
        let messages = vec![
            ChatMessage::user("hi\n\n"),
            ChatMessage::assistant(Some("\n\n".into()), Some(vec![bash_call()])),
            ChatMessage::tool("c1", "out\n"),
            ChatMessage::assistant(Some("Reading it.\n\n".into()), Some(vec![bash_call()])),
            ChatMessage::tool("c1", "out\n"),
            ChatMessage::assistant(Some("done\n\n".into()), None),
        ];
        let expected = format!(
            concat!(
                r#"[{{"role":"user","content":"hi\n\n"}},"#,
                r#"{{"role":"assistant",{call}}},"#,
                r#"{{"role":"tool","content":"out\n","tool_call_id":"c1"}},"#,
                r#"{{"role":"assistant","content":"Reading it.",{call}}},"#,
                r#"{{"role":"tool","content":"out\n","tool_call_id":"c1"}},"#,
                r#"{{"role":"assistant","content":"done\n\n"}}]"#,
            ),
            call = call
        );
        assert_eq!(wire(&messages, "o"), expected);
        // The session file keeps the text as the server sent it.
        let saved = serde_json::to_string(&messages[1]).unwrap();
        assert!(saved.contains(r#""content":"\n\n""#), "{saved}");
    }

    /// Gemini streams each call whole, without an `index`, and puts its
    /// thought signature in the call's `extra_content`; its next request
    /// fails without it. The value comes back on that call exactly as it
    /// arrived, through the session file too, to the endpoint that produced
    /// it and to no other. A call beside it without one keeps its old bytes.
    #[tokio::test]
    async fn a_calls_extra_content_goes_back_as_it_came_to_its_endpoint_only() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"extra_content\": {\"google\": {\"thought_signature\": \"sig/A==\"}},\"function\":{\"arguments\":\"{}\",\"name\":\"bash\"},\"id\":\"c1\",\"type\":\"function\"}]},\"index\":0}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c2\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(result.finish_reason, "tool_calls");
        let signature = r#"{"google": {"thought_signature": "sig/A=="}}"#;
        assert_eq!(
            result.tool_calls[0]
                .extra_content
                .as_deref()
                .map(RawValue::get),
            Some(signature)
        );
        assert!(result.tool_calls[1].extra_content.is_none());

        let client = |base: &str| ChatClient::new(base.into(), None, "m".into(), None, 64);
        let (signing, other) = (client("http://signing/v1"), client("http://other/v1"));
        let mut reply = ChatMessage::assistant(None, Some(result.tool_calls));
        reply.reasoning_origin = Some(signing.origin());
        let signed = concat!(
            r#"[{"role":"assistant","tool_calls":["#,
            r#"{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"},"extra_content":{"google": {"thought_signature": "sig/A=="}}},"#,
            r#"{"id":"c2","type":"function","function":{"name":"bash","arguments":"{}"}}]}]"#,
        );
        let unsigned = concat!(
            r#"[{"role":"assistant","tool_calls":["#,
            r#"{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}},"#,
            r#"{"id":"c2","type":"function","function":{"name":"bash","arguments":"{}"}}]}]"#,
        );
        assert_eq!(
            wire(std::slice::from_ref(&reply), &signing.origin()),
            signed
        );
        assert_eq!(
            wire(std::slice::from_ref(&reply), &other.origin()),
            unsigned
        );

        // The session file holds the same bytes, and a resumed session sends them.
        let line = serde_json::to_string(&reply).unwrap();
        assert!(
            line.contains(&format!(r#""extra_content":{signature}"#)),
            "{line}"
        );
        let resumed: ChatMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(wire(&[resumed], &signing.origin()), signed);
        // Unstamped, it goes nowhere; it rides every request, so it is counted.
        let mut unstamped = reply.clone();
        unstamped.reasoning_origin = None;
        assert_eq!(
            wire(std::slice::from_ref(&unstamped), &signing.origin()),
            unsigned
        );
        unstamped.tool_calls.as_mut().unwrap()[0].extra_content = None;
        assert!(reply.estimated_tokens() > unstamped.estimated_tokens());

        // A one-shot JSON reply keeps it too; a null is no value.
        let one_shot = json!({"choices":[{"message":{"tool_calls":[
            {"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"},"extra_content":{"google":{"thought_signature":"sig"}}},
            {"id":"c2","type":"function","function":{"name":"bash","arguments":"{}"},"extra_content":null},
        ]},"finish_reason":"tool_calls"}]});
        let calls = parse_complete_response(&one_shot, &mut |_| {})
            .unwrap()
            .tool_calls;
        assert_eq!(
            calls[0].extra_content.as_deref().map(RawValue::get),
            Some(r#"{"google":{"thought_signature":"sig"}}"#)
        );
        assert!(calls[1].extra_content.is_none());
    }

    /// OpenRouter streams a signed model's `reasoning_details` in parts: a
    /// block's text in pieces under one `index`, its signature null until a
    /// later part. Those parts come back as one entry per block, with the
    /// signature; encrypted blobs, and a block with another `id`, stay
    /// separate entries even under a shared index, since joining them would
    /// corrupt them. An array the server sent empty carries no signature and
    /// is no details at all, as if absent; a key of another shape is ignored
    /// without losing the chunk.
    #[tokio::test]
    async fn streamed_reasoning_details_are_merged_by_index() {
        let detail = |parts: &str| {
            format!("data: {{\"choices\":[{{\"delta\":{{\"reasoning_details\":{parts}}},\"finish_reason\":null}}]}}\n\n")
        };
        let sse = [
            detail(r#"[{"type":"reasoning.summary","summary":"plan ","index":0},{"type":"reasoning.text","text":"think ","signature":null,"id":"t1","index":1}]"#),
            detail(r#"[{"type":"reasoning.summary","summary":"done","index":0},{"type":"reasoning.text","text":"more","signature":null,"index":1}]"#),
            detail(r#"[{"type":"reasoning.text","text":"","signature":"sig1","index":1},{"type":"reasoning.encrypted","data":"blobA","id":"e1","index":2},{"type":"reasoning.encrypted","data":"blobB","id":"e2","index":2}]"#),
            detail(r#"[{"type":"reasoning.text","text":"second","signature":"sig2","id":"t2","index":1}]"#),
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\",\"reasoning_details\":{\"odd\":true}},\"finish_reason\":\"stop\"}]}\n\n".into(),
        ]
        .concat();
        let result = stream_once(&sse).await;
        assert_eq!(
            result.content, "ok",
            "a key of another shape must not cost the chunk its content"
        );
        let details: Value = serde_json::from_str(
            result
                .reasoning_details
                .as_deref()
                .expect("the server sent details")
                .get(),
        )
        .unwrap();
        assert_eq!(
            details,
            json!([
                {"type": "reasoning.summary", "summary": "plan done", "index": 0},
                {"type": "reasoning.text", "text": "think more", "signature": "sig1", "id": "t1", "index": 1},
                {"type": "reasoning.encrypted", "data": "blobA", "id": "e1", "index": 2},
                {"type": "reasoning.encrypted", "data": "blobB", "id": "e2", "index": 2},
                {"type": "reasoning.text", "text": "second", "signature": "sig2", "id": "t2", "index": 1},
            ])
        );

        // OpenRouter sends an empty array on every delta of a model that
        // does not reason.
        let empty = stream_once(&[detail("[]"), detail("[]"), "data: {\"choices\":[{\"delta\":{\"content\":\"ok\",\"reasoning\":null,\"reasoning_details\":[]},\"finish_reason\":\"stop\"}]}\n\n".into()].concat()).await;
        assert_eq!(empty.content, "ok");
        assert!(
            empty.reasoning_details.is_none(),
            "{:?}",
            empty.reasoning_details
        );
        let absent = stream_once(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .await;
        assert!(absent.reasoning_details.is_none());

        // A one-shot JSON reply keeps its array as sent, unless it is empty.
        let one_shot = |details: Value| {
            let reply =
                json!({"choices":[{"message":{"content":"ok","reasoning_details":details}}]});
            parse_complete_response(&reply, &mut |_| {})
                .unwrap()
                .reasoning_details
                .map(|d| d.get().to_string())
        };
        assert_eq!(
            one_shot(json!([{"data": "x", "type": "reasoning.encrypted"}])).as_deref(),
            Some(r#"[{"data":"x","type":"reasoning.encrypted"}]"#)
        );
        assert_eq!(one_shot(json!([])), None);
        assert_eq!(one_shot(Value::Null), None);
        assert_eq!(one_shot(json!("text")), None);

        // They go back, as stored, beside the plain text, to their endpoint only.
        let origin = ChatClient::new("http://a/v1".into(), None, "m".into(), None, 64).origin();
        let mut reply = ChatMessage::assistant(Some("ok".into()), None);
        reply.reasoning = Some("think more".into());
        reply.reasoning_details = result.reasoning_details;
        reply.reasoning_origin = Some(origin.clone());
        let stored = reply
            .reasoning_details
            .as_deref()
            .unwrap()
            .get()
            .to_string();
        assert_eq!(
            wire(std::slice::from_ref(&reply), &origin),
            format!(
                r#"[{{"role":"assistant","content":"ok","reasoning":"think more","reasoning_details":{stored}}}]"#
            )
        );
        assert_eq!(
            wire(std::slice::from_ref(&reply), "elsewhere"),
            r#"[{"role":"assistant","content":"ok"}]"#
        );
        let mut without = reply.clone();
        without.reasoning_details = None;
        assert!(
            reply.estimated_tokens() > without.estimated_tokens(),
            "they ride every request, so they are counted"
        );
    }

    /// The server decides how many `reasoning_details` parts a stream has, so
    /// a part must find the entry it continues without scanning every entry
    /// kept so far: a stream of parts that each start a new block (a fresh
    /// `index`, or none) would otherwise cost time quadratic in its length
    /// and stall the turn. Each such part stays its own entry, and a late
    /// part of an early block still finds that block.
    #[test]
    fn many_reasoning_detail_blocks_each_keep_their_own_entry() {
        let blocks = 10_000u64;
        let (mut details, mut open) = (Vec::new(), OpenDetails::new());
        for index in 0..blocks {
            merge_reasoning_detail(
                &mut details,
                &mut open,
                json!({"type": "reasoning.text", "text": "a", "index": index}),
            );
            merge_reasoning_detail(
                &mut details,
                &mut open,
                json!({"type": "reasoning.summary", "summary": "s"}),
            );
        }
        merge_reasoning_detail(
            &mut details,
            &mut open,
            json!({"type": "reasoning.text", "text": "b", "signature": "sig", "index": 0}),
        );
        let mut expected: Vec<Value> = (0..blocks)
            .flat_map(|index| {
                [
                    json!({"type": "reasoning.text", "text": "a", "index": index}),
                    json!({"type": "reasoning.summary", "summary": "s"}),
                ]
            })
            .collect();
        expected[0] =
            json!({"type": "reasoning.text", "text": "ab", "signature": "sig", "index": 0});
        assert_eq!(
            details.len(),
            expected.len(),
            "a part with a new index, or none, starts its own entry"
        );
        assert!(
            details == expected,
            "each block keeps its own entry, and a late part continues its block"
        );
    }

    /// The bug this guards: a session that ran on DeepSeek and then moved to
    /// OpenAI or Groq with `/model` sent DeepSeek's reasoning along, and both
    /// answer a message property their model never emits with a 400. The
    /// reasoning goes back to the endpoint that produced it and nowhere else,
    /// and the stamp that decides it never leaves the session file.
    #[test]
    fn reasoning_goes_only_to_the_endpoint_that_produced_it() {
        // Existing session stamps must survive adding another wire protocol.
        let mut legacy = ChatClient::new(
            "https://example.invalid/v1".into(),
            Some("fixture-key".into()),
            "fixture-model".into(),
            None,
            64,
        );
        legacy.headers = vec![("X-Route".into(), "fixture".into())];
        assert_eq!(legacy.origin(), "c50bd9d1e91d9ebb");
        let client =
            |base: &str, model: &str| ChatClient::new(base.into(), None, model.into(), None, 64);
        let deepseek = client("https://api.deepseek.com", "deepseek-reasoner");
        let mut reply = ChatMessage::assistant(None, Some(vec![bash_call()]));
        reply.reasoning_content = Some("thought".into());
        reply.reasoning_origin = Some(deepseek.origin());
        let messages = vec![
            ChatMessage::user("hi"),
            reply,
            ChatMessage::tool("c1", "out"),
        ];

        // The same endpoint, however its base_url ends, gets it back.
        let same = client("https://api.deepseek.com/", "deepseek-reasoner");
        assert_eq!(same.origin(), deepseek.origin());
        assert_eq!(deepseek.origin().len(), 16);
        let body = request_body(&same, &messages);
        assert!(body.contains(r#""tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}}],"reasoning_content":"thought"}"#), "{body}");

        // A `/model` switch to another base_url, or to another model on the
        // same one, sends the transcript without it.
        for other in [
            client("https://api.openai.com/v1", "gpt-5"),
            client("https://api.deepseek.com", "deepseek-chat"),
        ] {
            assert_ne!(other.origin(), deepseek.origin());
            let body = request_body(&other, &messages);
            assert!(
                !body.contains("reasoning_content") && !body.contains(r#""reasoning""#),
                "{body}"
            );
        }

        // Two providers on one URL and model are still two routes when the
        // credential or a routing header differs: neither gets the other's.
        let mut keyed = client("https://api.deepseek.com", "deepseek-reasoner");
        keyed.api_key = Some("sk-other-account".into());
        let mut routed = client("https://api.deepseek.com", "deepseek-reasoner");
        routed.headers = vec![("X-Route".into(), "backend-b".into())];
        for other in [keyed, routed] {
            assert_ne!(other.origin(), deepseek.origin());
            assert!(!request_body(&other, &messages).contains("reasoning_content"));
        }

        // Reasoning no endpoint stamped goes back to none.
        let mut unstamped = messages.clone();
        unstamped[1].reasoning_origin = None;
        assert!(!request_body(&deepseek, &unstamped).contains("reasoning_content"));

        // The stamp itself is never on the wire, though the session file keeps it.
        let body = request_body(&deepseek, &messages);
        assert!(
            !body.contains("reasoning_origin") && !body.contains(&deepseek.origin()),
            "{body}"
        );
        let mut secret = client("https://api.deepseek.com", "deepseek-reasoner");
        secret.api_key = Some("sk-live-secret".into());
        assert!(
            !secret.origin().contains("sk-"),
            "the stamp is a hash, never the key"
        );
        assert!(serde_json::to_string(&messages[1])
            .unwrap()
            .contains(&deepseek.origin()));
    }

    /// DeepSeek wants the key back on every later assistant message, and an
    /// empty string satisfies it: a key the server sent as a string is kept
    /// and echoed even when it carried no text. A null key is no key.
    #[tokio::test]
    async fn an_empty_reasoning_key_is_echoed_as_an_empty_string() {
        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":null},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert_eq!(result.reasoning_content.as_deref(), Some(""));
        assert_eq!(result.reasoning, None);
        let origin = ChatClient::new("http://a/v1".into(), None, "m".into(), None, 64).origin();
        let mut reply = ChatMessage::assistant(Some(result.content), None);
        reply.reasoning_content = result.reasoning_content;
        reply.reasoning_origin = Some(origin.clone());
        assert_eq!(
            wire(&[reply], &origin),
            r#"[{"role":"assistant","content":"ok","reasoning_content":""}]"#
        );

        let result = stream_once(concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":null},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))
        .await;
        assert!(result.reasoning_content.is_none() && result.reasoning.is_none());

        let reply = json!({"choices":[{"message":{"content":"ok","reasoning_content":""}}]});
        let result = parse_complete_response(&reply, &mut |_| {}).unwrap();
        assert_eq!(result.reasoning_content.as_deref(), Some(""));
        let reply = json!({"choices":[{"message":{"content":"ok","reasoning_content":null}}]});
        let result = parse_complete_response(&reply, &mut |_| {}).unwrap();
        assert!(result.reasoning_content.is_none() && result.reasoning.is_none());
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

    /// The messages array exactly as `origin` would receive it.
    fn wire(messages: &[ChatMessage], origin: &str) -> String {
        serde_json::to_string(&WireMessages {
            messages,
            origin,
            marks: false,
            prefer_reasoning_details: false,
            images: false,
        })
        .unwrap()
    }

    /// A reply of reasoning alone whose reasoning a server refused loses its
    /// stamp, and then goes out on no wire: no assistant entry, no reasoning
    /// item, none of its text. With its stamp it goes back as reasoning only.
    #[test]
    fn a_reply_of_reasoning_alone_without_its_stamp_goes_out_on_no_wire() {
        let mut lone = ChatMessage::assistant(None, None);
        lone.reasoning_content = Some("half a thought".into());
        lone.reasoning = Some("half a thought".into());
        lone.reasoning_details = serde_json::value::to_raw_value(
            &json!([{"type": "reasoning.text", "text": "half a thought"}]),
        )
        .ok();
        let messages = [
            ChatMessage::system("p"),
            ChatMessage::user("go"),
            lone,
            ChatMessage::user("[reply cut]"),
        ];
        for wire_api in [
            crate::providers::WireApi::ChatCompletions,
            crate::providers::WireApi::Responses,
            crate::providers::WireApi::Anthropic,
        ] {
            let client = ChatClient {
                wire_api,
                ..ChatClient::new(
                    "http://127.0.0.1:8080/v1".into(),
                    None,
                    "m".into(),
                    None,
                    64,
                )
            };
            let body = match wire_api {
                crate::providers::WireApi::ChatCompletions => {
                    serialize_chat_request_body(&client, &messages, client.reply_reserve, "[]")
                }
                crate::providers::WireApi::Responses => {
                    responses::serialize(&client, &messages, client.reply_reserve, "[]")
                }
                crate::providers::WireApi::Anthropic => {
                    anthropic::serialize(&client, &messages, client.reply_reserve, "[]")
                }
            };
            let body: Value = serde_json::from_slice(&body.unwrap()).unwrap();
            let entries = body
                .get("messages")
                .or(body.get("input"))
                .and_then(Value::as_array)
                .unwrap();
            assert!(
                !entries
                    .iter()
                    .any(|e| e["role"] == "assistant" || e["type"] == "reasoning"),
                "{wire_api:?}: {body}"
            );
            assert!(
                !body.to_string().contains("half a thought"),
                "{wire_api:?}: {body}"
            );
        }

        let client = ChatClient::new(
            "http://127.0.0.1:8080/v1".into(),
            None,
            "m".into(),
            None,
            64,
        );
        let mut stamped = ChatMessage::assistant(None, None);
        stamped.reasoning_content = Some("half a thought".into());
        stamped.reasoning_origin = Some(client.origin());
        let body: Value = serde_json::from_str(&request_body(&client, &[stamped])).unwrap();
        assert_eq!(
            body["messages"][0],
            json!({"role": "assistant", "reasoning_content": "half a thought"})
        );
    }

    #[test]
    fn chat_reasoning_replay_uses_structured_blocks_only_on_compatible_routes() {
        let cases = [
            ("https://openrouter.ai/api/v1", true),
            ("https://openrouter.ai.example/v1", false),
            ("https://api.deepseek.com", false),
        ];
        for (url, prefers_details) in cases {
            let client = ChatClient::new(url.into(), None, "fixture".into(), None, 512);
            let mut reply = ChatMessage::assistant(Some("done".into()), None);
            reply.reasoning_origin = Some(client.origin());
            reply.reasoning_content = Some("reasoning text".into());
            for (raw, duplicates_plaintext) in [
                (
                    r#"[ {"type":"reasoning.text","text":"reasoning text","signature":"sig"} ]"#,
                    true,
                ),
                (
                    r#"[{"type":"reasoning.text","text":"reasoning "},{"type":"reasoning.text","text":"text"}]"#,
                    true,
                ),
                (
                    r#"[{"type":"reasoning.text","text":"reasoning \u0074ext"}]"#,
                    true,
                ),
                ("[ ]", false),
                ("[{}]", false),
                (r#"[{"type":"reasoning.text","text":""}]"#, false),
                (r#"[{"type":"reasoning.text","text":"different"}]"#, false),
                (
                    r#"[{"type":"reasoning.summary","summary":"reasoning text"}]"#,
                    false,
                ),
                (
                    r#"[{"type":"reasoning.encrypted","data":"opaque=="}]"#,
                    false,
                ),
                (r#"[{"type":"custom","text":"reasoning text"}]"#, false),
                (r#"[["reasoning.text","reasoning text"]]"#, false),
                ("null", false),
            ] {
                reply.reasoning_details = Some(RawValue::from_string(raw.into()).unwrap());
                let body = request_body(&client, &[reply.clone()]);
                assert!(body.contains(&format!(r#""reasoning_details":{raw}"#)));
                assert_eq!(
                    body.contains(r#""reasoning_content":"reasoning text""#),
                    !(prefers_details && duplicates_plaintext)
                );
            }
            reply.reasoning_content = Some("line one\n\"quoted\"".into());
            let raw = r#"[{"type":"reasoning.text","text":"line one\n"},{"type":"reasoning.text","text":"\"quoted\""}]"#;
            reply.reasoning_details = Some(RawValue::from_string(raw.into()).unwrap());
            let body = request_body(&client, &[reply.clone()]);
            assert!(body.contains(&format!(r#""reasoning_details":{raw}"#)));
            assert_eq!(
                body.contains(r#""reasoning_content":"line one\n\"quoted\"""#),
                !prefers_details
            );

            reply.reasoning = Some("another plaintext alias".into());
            let body = request_body(&client, &[reply.clone()]);
            assert!(body.contains(r#""reasoning_content":"line one\n\"quoted\"""#));
            assert!(body.contains(r#""reasoning":"another plaintext alias""#));

            reply.reasoning_details = None;
            assert!(request_body(&client, &[reply])
                .contains(r#""reasoning_content":"line one\n\"quoted\"""#));
        }
    }

    #[test]
    fn changing_proxy_replay_format_discards_incompatible_calibration() {
        let mut client = ChatClient::new(
            "http://127.0.0.1/v1".into(),
            None,
            "fixture".into(),
            None,
            512,
        );
        let origin = client.origin();
        let (plain_ratio_origin, _) = client.message_estimator(&origin);
        client.prefer_reasoning_details = true;
        let (details_ratio_origin, _) = client.message_estimator(&origin);
        assert_ne!(plain_ratio_origin, details_ratio_origin);
        assert_eq!(
            client.origin(),
            origin,
            "stored reasoning still belongs to the route"
        );
    }

    /// The whole request body `client` would send for `messages`.
    fn request_body(client: &ChatClient, messages: &[ChatMessage]) -> String {
        let bytes =
            serialize_chat_request_body(client, messages, client.reply_reserve, "").unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// A local Chat Completions client for `model` with these request
    /// settings: temperature, output cap, `max_completion_tokens` in place of
    /// `max_tokens`, and `stream_options`.
    fn chat_client(
        model: &str,
        temperature: Option<f32>,
        max_tokens: usize,
        completion: bool,
        stream_options: bool,
    ) -> ChatClient {
        let client = ChatClient::new(
            "http://127.0.0.1:8080/v1".into(),
            None,
            model.into(),
            temperature,
            max_tokens,
        );
        ChatClient {
            use_max_completion_tokens: completion,
            send_stream_options: stream_options,
            ..client
        }
    }

    /// The vendor table is pinned: a route joins it only with its host and
    /// its model id prefix. OpenRouter caches an Anthropic model's prompt
    /// only up to a `cache_control` marker, so a request there marks two
    /// messages, the system prompt (with the tools ahead of it, what every
    /// session shares) and the newest stored one (what the next request
    /// reads back): a system or user message on its text as one text part,
    /// a tool result or an assistant reply beside its role, a note stored on
    /// it included. Nothing else changes. Empty text takes no marker. Another model there, an Anthropic model elsewhere, or
    /// another wire, marks nothing.
    #[test]
    fn an_anthropic_model_through_openrouter_marks_its_cache_entries() {
        assert_eq!(
            crate::providers::CACHE_MARKS,
            [
                ("openrouter.ai", "anthropic/"),
                ("openrouter.ai", "google/gemini-")
            ]
        );
        let serving =
            |url: &str, model: &str| ChatClient::new(url.into(), None, model.into(), None, 64);
        for model in [
            "anthropic/claude-sonnet-5.5",
            "Anthropic/Claude-Opus-5.5",
            "~anthropic/claude-sonnet-latest",
            "google/gemini-2.5-pro",
            "Google/Gemini-3-Pro",
            "~google/gemini-2.5-flash",
        ] {
            assert!(
                serving(" https://OpenRouter.ai/api/v1/ ", model).cache_marks(),
                "{model}"
            );
        }
        for (url, model) in [
            ("https://openrouter.ai/api/v1", "openai/gpt-5.6"),
            ("https://openrouter.ai/api/v1", "claude-sonnet-5.5"),
            ("https://openrouter.ai/api/v1", "vendor/anthropic/claude"),
            ("https://openrouter.ai/api/v1", "google/gemma-3-27b"),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "google/gemini-2.5-pro",
            ),
            (
                "https://api.anthropic.com/v1",
                "anthropic/claude-sonnet-5.5",
            ),
            ("http://127.0.0.1:8080/v1", "anthropic/claude-sonnet-5.5"),
            (
                "https://openrouter.ai.example/api/v1",
                "anthropic/claude-sonnet-5.5",
            ),
            ("not a url", "anthropic/claude-sonnet-5.5"),
        ] {
            assert!(!serving(url, model).cache_marks(), "{model} at {url}");
        }
        let mut responses = serving(
            "https://openrouter.ai/api/v1",
            "anthropic/claude-sonnet-5.5",
        );
        responses.wire_api = crate::providers::WireApi::Responses;
        assert!(!responses.cache_marks(), "only Chat Completions");

        let marked = |text: &str| json!([{ "type": "text", "text": text, "cache_control": { "type": "ephemeral" } }]);
        let sent = |messages: &[ChatMessage]| {
            serde_json::to_value(WireMessages {
                messages,
                origin: "o",
                marks: true,
                prefer_reasoning_details: false,
                images: false,
            })
            .unwrap()
        };
        let round = vec![
            ChatMessage::system("p"),
            ChatMessage::user("hi"),
            ChatMessage::assistant(Some("calling".into()), Some(vec![bash_call()])),
            ChatMessage::tool("c1", "out"),
        ];
        let plain = serde_json::to_value(&round).unwrap();
        let mut expected = plain.clone();
        expected[0]["content"] = marked("p");
        expected[3]["cache_control"] = json!({ "type": "ephemeral" });
        assert_eq!(sent(&round), expected);
        for model in ["anthropic/claude-sonnet-5.5", "google/gemini-2.5-pro"] {
            let body = serialize_chat_request_body(
                &serving("https://openrouter.ai/api/v1", model),
                &round,
                4096,
                "",
            )
            .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                body["messages"],
                sent(&round),
                "the route's requests carry them: {model}"
            );
            assert_eq!(
                body.to_string().matches("cache_control").count(),
                2,
                "{model}: {body}"
            );
        }
        let body = serialize_chat_request_body(
            &serving("https://openrouter.ai/api/v1", "openai/gpt-5.6"),
            &round,
            4096,
            "",
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["messages"],
            plain,
            "another model's do not"
        );

        let mut expected = serde_json::to_value(&round[..2]).unwrap();
        expected[0]["content"] = marked("p");
        expected[1]["content"] = marked("hi");
        assert_eq!(
            sent(&round[..2]),
            expected,
            "the prompt is the newest stored message"
        );
        let answered = vec![
            ChatMessage::system("p"),
            ChatMessage::user("hi"),
            ChatMessage::assistant(Some("done".into()), None),
        ];
        let mut expected = serde_json::to_value(&answered).unwrap();
        expected[0]["content"] = marked("p");
        expected[2]["cache_control"] = json!({ "type": "ephemeral" });
        assert_eq!(sent(&answered), expected, "so is an assistant reply");
        let silent = vec![ChatMessage::system("p"), ChatMessage::user("")];
        assert_eq!(
            sent(&silent)[1],
            json!({ "role": "user", "content": "" }),
            "empty text takes no marker"
        );
    }

    #[test]
    fn serialize_chat_request_body_omits_tools_when_empty() {
        let messages = vec![ChatMessage::user("hi")];
        for tools_wire in ["", "[]"] {
            let bytes = serialize_chat_request_body(
                &chat_client("m", None, 64, false, true),
                &messages,
                64,
                tools_wire,
            )
            .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                v.get("tools").is_none(),
                "tools should be omitted for {tools_wire:?}"
            );
            assert!(
                v.get("tool_choice").is_none(),
                "tool_choice should be omitted for {tools_wire:?}"
            );
            assert_eq!(v["messages"][0]["content"], "hi");
            assert_eq!(v["stream"], true);
            assert_eq!(v["stream_options"]["include_usage"], true);
        }
    }

    #[test]
    fn archive_provenance_does_not_change_provider_requests_or_token_estimates() {
        let client = ChatClient::new(
            "http://127.0.0.1/v1".into(),
            None,
            "fixture".into(),
            None,
            512,
        );
        let original = ChatMessage::tool("call", "shortened result");
        let marked = ChatMessage {
            archived_tool_output: Some("archive-reference".into()),
            ..original.clone()
        };
        let (original, marked) = (&[original], &[marked]);
        assert_eq!(original[0].estimated_tokens(), marked[0].estimated_tokens());
        assert_eq!(
            serialize_chat_request_body(&client, original, client.reply_reserve, "[]").unwrap(),
            serialize_chat_request_body(&client, marked, client.reply_reserve, "[]").unwrap()
        );
        assert_eq!(
            responses::serialize(&client, original, client.reply_reserve, "[]").unwrap(),
            responses::serialize(&client, marked, client.reply_reserve, "[]").unwrap()
        );
    }

    #[test]
    fn serialize_chat_request_body_is_byte_stable_for_retries() {
        let messages = vec![ChatMessage::user("stable body")];
        let tools_wire = json!([{
            "type": "function",
            "function": { "name": "bash", "parameters": { "type": "object" } }
        }])
        .to_string();
        let a = serialize_chat_request_body(
            &chat_client("m", Some(0.5), 256, false, true),
            &messages,
            256,
            &tools_wire,
        )
        .unwrap();
        let b = serialize_chat_request_body(
            &chat_client("m", Some(0.5), 256, false, true),
            &messages,
            256,
            &tools_wire,
        )
        .unwrap();
        assert_eq!(a, b);
    }

    /// Unset means absent, not a placeholder: a model that accepts only its
    /// own default refuses the request when the field is present at all.
    #[test]
    fn serialize_omits_temperature_unless_configured() {
        let messages = vec![ChatMessage::user("hi")];
        let unset = serialize_chat_request_body(
            &chat_client("m", None, 64, false, true),
            &messages,
            64,
            "",
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&unset).unwrap();
        assert!(v.get("temperature").is_none(), "{v}");
        let set = serialize_chat_request_body(
            &chat_client("m", Some(0.7), 64, false, true),
            &messages,
            64,
            "",
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&set).unwrap();
        assert!(
            (v["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-5,
            "{v}"
        );
    }

    #[test]
    fn serialize_respects_max_completion_tokens_and_omits_stream_options() {
        let messages = vec![ChatMessage::user("compat")];
        // max_completion_tokens, no stream_options, no tools.
        let bytes = serialize_chat_request_body(
            &chat_client("gpt-style", Some(0.1), 512, true, false),
            &messages,
            512,
            "",
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["max_completion_tokens"], 512);
        assert!(v.get("max_tokens").is_none());
        assert!(v.get("stream_options").is_none());
        assert_eq!(v["stream"], true);
        assert!(v.get("tools").is_none());
    }

    #[test]
    fn registry_tools_wire_embeds_exact_substring_in_body() {
        let registry = crate::registry::Registry::builtin_only();
        assert_eq!(
            registry.tool_schemas_wire(),
            registry.tool_schemas_json().to_string()
        );
        let messages = vec![ChatMessage::user("hi")];
        let wire = registry.tool_schemas_wire();
        let bytes = serialize_chat_request_body(
            &chat_client("m", None, 64, false, true),
            &messages,
            64,
            wire,
        )
        .unwrap();
        let body = std::str::from_utf8(&bytes).unwrap();
        assert!(
            body.contains(wire),
            "HTTP body must embed the frozen tools wire bytes exactly"
        );
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["tool_choice"], "auto");
        assert!(v["tools"].as_array().is_some_and(|a| !a.is_empty()));
    }

    /// Each wire names its counts its own way, and the cost of a request
    /// turns on the cached share, so one reader takes them all: Messages adds
    /// what it read from the cache or wrote to it back to `input_tokens`, and
    /// a whole count typed as a float is a count on every wire.
    #[test]
    fn every_wires_usage_counts_its_prompt_and_its_cache_hits() {
        for (usage, counts) in [
            (
                json!({"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":80}}),
                (100, 7, Some(80)),
            ),
            (
                json!({"prompt_tokens":100,"completion_tokens":7,"prompt_cache_hit_tokens":64}),
                (100, 7, Some(64)),
            ),
            (
                json!({"input_tokens":120,"output_tokens":15,"input_tokens_details":{"cached_tokens":90}}),
                (120, 15, Some(90)),
            ),
            (
                json!({"input_tokens":10,"output_tokens":7,"cache_creation_input_tokens":3,"cache_read_input_tokens":4}),
                (17, 7, Some(4)),
            ),
            (
                json!({"input_tokens":10.0,"output_tokens":7.0,"cache_read_input_tokens":4.0}),
                (14, 7, Some(4)),
            ),
            (
                json!({"input_tokens":u64::MAX,"cache_read_input_tokens":1}),
                (u64::MAX, 0, Some(1)),
            ),
            (
                json!({"prompt_tokens":100,"input_tokens":5,"cache_read_input_tokens":60}),
                (100, 0, Some(60)),
            ),
            (json!({"input_tokens":10,"output_tokens":7}), (10, 7, None)),
            (json!({}), (0, 0, None)),
        ] {
            let u = parse_usage(&usage).expect("a usage object is usage");
            assert_eq!(
                (u.prompt_tokens, u.completion_tokens, u.cached_tokens),
                counts,
                "{usage}"
            );
            assert_eq!(u.output_tokens, u.completion_tokens, "{usage}");
        }
        // A cache write stays inside the prompt and is counted apart as well, on Messages and in a routed
        // Chat Completions' details; a server that names none reports none.
        let writes =
            |usage: Value| parse_usage(&usage).map(|u| (u.prompt_tokens, u.cache_write_tokens));
        assert_eq!(
            writes(
                json!({"input_tokens":10,"cache_creation_input_tokens":3,"cache_read_input_tokens":4})
            ),
            Some((17, Some(3)))
        );
        assert_eq!(
            writes(
                json!({"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":60,"cache_write_tokens":30}})
            ),
            Some((100, Some(30)))
        );
        assert_eq!(
            writes(
                json!({"input_tokens":120,"output_tokens":15,"input_tokens_details":{"cached_tokens":80,"cache_write_tokens":25}})
            ),
            Some((120, Some(25)))
        );
        assert_eq!(
            writes(json!({"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":60}})),
            Some((100, None))
        );
        assert!(parse_usage(&Value::Null).is_none());
    }

    /// Reasoning is output the provider bills. xAI's Chat Completions counts
    /// it beside `completion_tokens` and in `total_tokens` (the first row is
    /// one real reply's counts), where OpenAI counts it inside both, and a
    /// Responses reply inside `output_tokens`: the total says which, and a
    /// total that says neither adds nothing. `completion_tokens` stays the
    /// server's own count, the one its output cap applies to.
    #[test]
    fn reasoning_billed_beside_the_completion_is_output() {
        let chat = |completion: u64, total: Value| json!({"prompt_tokens":2243,"completion_tokens":completion,"total_tokens":total,"completion_tokens_details":{"reasoning_tokens":35}});
        for (usage, counts) in [
            (chat(55, json!(2333)), (55, 90)),
            (chat(55, json!(2333.0)), (55, 90)),
            (chat(90, json!(2333)), (90, 90)),
            (chat(55, json!(2334)), (55, 55)),
            (chat(55, Value::Null), (55, 55)),
            (
                json!({"input_tokens":2538,"output_tokens":90,"total_tokens":2628,"output_tokens_details":{"reasoning_tokens":35}}),
                (90, 90),
            ),
            (
                json!({"prompt_tokens":u64::MAX,"completion_tokens":1,"total_tokens":u64::MAX,"completion_tokens_details":{"reasoning_tokens":2}}),
                (1, 3),
            ),
        ] {
            let u = parse_usage(&usage).expect("a usage object is usage");
            assert_eq!((u.completion_tokens, u.output_tokens), counts, "{usage}");
            assert!(
                u.reasoning_tokens.is_some_and(|r| r == 35 || r == 2),
                "the count is kept as reported: {usage}"
            );
        }
        assert_eq!(
            parse_usage(&json!({"prompt_tokens":1,"completion_tokens":2}))
                .unwrap()
                .reasoning_tokens,
            None
        );
    }

    /// The vendor table is pinned: a provider joins it only with its host,
    /// its model prefix and its header. A conversation's requests to that
    /// host, or for one of its models at any host (a proxy or gateway in
    /// front of it), carry its key in that header, one key per conversation,
    /// and nothing goes anywhere else, to another wire, or over a value the
    /// provider's own headers set.
    #[test]
    fn a_host_that_routes_by_conversation_gets_the_key_in_its_header() {
        assert_eq!(
            crate::providers::CACHE_ROUTES,
            [
                ("api.x.ai", "grok-", "x-grok-conv-id"),
                ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key")
            ]
        );
        let serving = |url: &str, model: &str| {
            ChatClient::new(url.into(), None, model.into(), None, 64).for_conversation("root")
        };
        let routed = |url: &str, root: &str| {
            ChatClient::new(url.into(), None, "m".into(), None, 64).for_conversation(root)
        };
        let xai = routed("https://api.x.ai/v1", "root");
        let key = xai.cache_key.clone().unwrap();
        assert_eq!(xai.cache_route(), Some(("x-grok-conv-id", key.as_str())));
        assert_eq!(
            routed(" https://API.x.ai/v1/ ", "root").cache_route(),
            Some(("x-grok-conv-id", key.as_str()))
        );
        assert_ne!(
            routed("https://api.x.ai/v1", "other").cache_route(),
            xai.cache_route(),
            "one key per conversation"
        );
        assert_eq!(
            ChatClient::new("https://api.x.ai/v1".into(), None, "m".into(), None, 64).cache_route(),
            None
        );
        for elsewhere in [
            "http://127.0.0.1:8080/v1",
            "https://openrouter.ai/api/v1",
            "https://api.x.ai.example/v1",
            "not a url",
        ] {
            assert_eq!(routed(elsewhere, "root").cache_route(), None, "{elsewhere}");
            for model in ["grok-4.7", "x-ai/Grok-4.7"] {
                assert_eq!(
                    serving(elsewhere, model).cache_route(),
                    Some(("x-grok-conv-id", key.as_str())),
                    "{model} at {elsewhere}"
                );
            }
            for model in ["x-grok-4.7", "grok", "grok/m"] {
                assert_eq!(
                    serving(elsewhere, model).cache_route(),
                    None,
                    "{model} at {elsewhere}"
                );
            }
        }
        let mut responses = routed("https://api.x.ai/v1", "root");
        responses.wire_api = crate::providers::WireApi::Responses;
        assert_eq!(
            responses.cache_route(),
            None,
            "Responses carries the key in its body"
        );
        let mut own = routed("https://api.x.ai/v1", "root");
        own.headers = vec![("X-Grok-Conv-Id".into(), "configured".into())];
        assert_eq!(own.cache_route(), None);
    }

    /// Modal's shared DeepSeek endpoints route a conversation by an affinity
    /// key; its GLM NVFP4 endpoint caches without one and ran slower with it.
    /// Modal names DeepSeek `deepseek-ai/...`, so that id carries the key at
    /// Modal's host and behind the bench's meter alike; DeepSeek's own API,
    /// OpenRouter's `deepseek/...` and every GLM id carry none.
    #[test]
    fn a_modal_deepseek_conversation_carries_its_affinity_key() {
        const MODAL: &str = "https://ws--ep-deepseek-v4-1-flash-server.us-west.modal.direct/v1";
        let serving = |url: &str, model: &str| {
            ChatClient::new(url.into(), None, model.into(), None, 64).for_conversation("root")
        };
        let modal = serving(MODAL, "deepseek-ai/DeepSeek-V4.1-Flash");
        let key = modal.cache_key.clone().unwrap();
        assert_eq!(
            modal.cache_route(),
            Some(("modal-routing-affinity-key", key.as_str()))
        );
        assert_eq!(
            serving(
                "http://127.0.0.1:18080/v1",
                "deepseek-ai/DeepSeek-V4.1-Flash"
            )
            .cache_route(),
            Some(("modal-routing-affinity-key", key.as_str())),
            "behind the meter"
        );
        assert_eq!(
            serving(
                "https://ws--deepseek.modal.run/v1",
                "deepseek-ai/DeepSeek-V4.1-Flash"
            )
            .cache_route(),
            Some(("modal-routing-affinity-key", key.as_str())),
            "modal.run DeepSeek"
        );
        assert_ne!(
            serving(MODAL, "deepseek-ai/DeepSeek-V4.1-Flash")
                .for_conversation("other")
                .cache_route(),
            modal.cache_route()
        );
        for (url, model) in [
            (
                "https://ws--ep-glm-5-3-flash-nvfp4-server.us-west.modal.direct/v1",
                "nvidia/GLM-5.3-Flash-NVFP4",
            ),
            (
                "https://ws--ep-glm-5-3-flash-server.us-west.modal.direct/v1",
                "zai-org/GLM-5.3-Flash",
            ),
            ("https://ws--glm.modal.run/v1", "nvidia/GLM-5.3-Flash-NVFP4"),
            ("https://api.deepseek.com", "deepseek-v4.1-flash"),
            ("https://api.deepseek.com", "deepseek-reasoner"),
            (
                "https://openrouter.ai/api/v1",
                "deepseek/deepseek-v4.1-flash-1017",
            ),
            ("http://127.0.0.1:18080/v1", "nvidia/GLM-5.3-Flash-NVFP4"),
            ("http://127.0.0.1:18080/v1", "deepseek-ai"),
        ] {
            assert_eq!(serving(url, model).cache_route(), None, "{model} at {url}");
        }
        let mut own = serving(MODAL, "deepseek-ai/DeepSeek-V4.1-Flash");
        own.headers = vec![("Modal-Routing-Affinity-Key".into(), "configured".into())];
        assert_eq!(own.cache_route(), None);
    }

    /// The bug this guards: behind a proxy (a usage logger, a gateway, a
    /// local relay) the host was the proxy's, so a grok conversation's
    /// requests went out without the header, met whichever server the
    /// provider picked, and prefilled the history again wherever that server
    /// had not seen it. A request for a grok model to a local endpoint now
    /// carries the conversation's key, one for Modal's DeepSeek its affinity
    /// key, and one for another model neither.
    #[tokio::test]
    async fn a_grok_conversation_behind_a_proxy_carries_its_route() {
        for (model, routed) in [
            ("grok-4.7", Some("x-grok-conv-id")),
            (
                "deepseek-ai/DeepSeek-V4.1-Flash",
                Some("modal-routing-affinity-key"),
            ),
            ("nvidia/GLM-5.3-Flash-NVFP4", None),
            ("m", None),
        ] {
            let (url, requests) = spawn_recording_once(finished_response());
            let client =
                ChatClient::new(url, None, model.into(), None, 64).for_conversation("root");
            let reply = client
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    client.reply_reserve,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |_| {},
                )
                .await;
            assert_eq!(reply.unwrap().content, "all of it");
            let request = requests
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
            let head = request
                .split_once("\r\n\r\n")
                .unwrap()
                .0
                .to_ascii_lowercase();
            let key = client.cache_key.as_deref().unwrap();
            for name in ["x-grok-conv-id", "modal-routing-affinity-key"] {
                assert_eq!(
                    head.contains(&format!("{name}: {key}")),
                    routed == Some(name),
                    "{model}: {head}"
                );
            }
        }
    }

    #[tokio::test]
    async fn request_headers_merges_anthropic_beta_and_deduplicates_content_type_and_authorization()
    {
        let count = |headers: &[(String, String)], target: &str| {
            headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(target))
                .count()
        };
        fn get<'a>(headers: &'a [(String, String)], target: &str) -> Option<&'a str> {
            headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(target))
                .map(|(_, v)| v.as_str())
        }
        let mut anth = ChatClient::new(
            "https://api.anthropic.com/v1".into(),
            Some("sk-anth".into()),
            "claude-sonnet-5-5".into(),
            None,
            64,
        );
        anth.wire_api = crate::providers::WireApi::Anthropic;
        anth.headers = vec![
            (
                "Anthropic-Beta".into(),
                "prompt-caching-2024-07-31, interleaved-thinking-2025-05-14".into(),
            ),
            ("anthropic-beta".into(), "prompt-caching-2024-07-31".into()),
            (
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            ),
            ("content-type".into(), "text/plain".into()),
        ];
        let merged = anth.request_headers(Some("sk-anth"), Some(crate::providers::EFFORT_BETA));
        assert_eq!(count(&merged, "anthropic-beta"), 1);
        assert_eq!(
            get(&merged, "anthropic-beta"),
            Some(
                format!(
                    "prompt-caching-2024-07-31,interleaved-thinking-2025-05-14,{}",
                    crate::providers::EFFORT_BETA
                )
                .as_str()
            )
        );
        assert_eq!(count(&merged, "content-type"), 1);
        assert_eq!(
            get(&merged, "content-type"),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(get(&merged, "x-api-key"), Some("sk-anth"));
        assert_eq!(get(&merged, "anthropic-version"), Some("2023-06-01"));

        // If user headers already carry EFFORT_BETA, it is not duplicated.
        anth.headers = vec![(
            "anthropic-beta".into(),
            format!("{}, extra-beta", crate::providers::EFFORT_BETA),
        )];
        let dedup_beta = anth.request_headers(Some("sk-anth"), Some(crate::providers::EFFORT_BETA));
        assert_eq!(
            get(&dedup_beta, "anthropic-beta"),
            Some(format!("{},extra-beta", crate::providers::EFFORT_BETA).as_str())
        );

        // Non-Anthropic: user Authorization and Content-Type do not duplicate built-in headers on the wire.
        let (url, requests) = spawn_recording_once(finished_response());
        let mut chat = ChatClient::new(url, Some("sk-key".into()), "m".into(), None, 64);
        chat.headers = vec![
            ("Authorization".into(), "Bearer sk-hdr".into()),
            ("authorization".into(), "Bearer sk-second".into()),
            (
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            ),
            ("content-type".into(), "application/json".into()),
        ];
        let reply = chat
            .stream_chat(
                &[ChatMessage::user("hi")],
                chat.reply_reserve,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await;
        assert_eq!(reply.unwrap().content, "all of it");
        let head = requests
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .split_once("\r\n\r\n")
            .unwrap()
            .0
            .to_ascii_lowercase();
        assert_eq!(head.matches("\r\nauthorization:").count(), 1, "{head}");
        assert!(
            head.contains("\r\nauthorization: bearer sk-hdr\r\n"),
            "{head}"
        );
        assert_eq!(head.matches("\r\ncontent-type:").count(), 1, "{head}");
        assert!(
            head.contains("\r\ncontent-type: application/json; charset=utf-8\r\n"),
            "{head}"
        );
    }

    /// The bug this guards: a reply was taken at its last event and the rest of its body dropped unread, so the
    /// connection closed and every request opened a new one (on a remote endpoint, a new TLS handshake each). A
    /// server that ends each body a moment after its last event, as one behind a proxy does, then serves three
    /// requests on every wire over the connection the first one opened.
    #[tokio::test]
    async fn a_finished_reply_gives_its_connection_back_on_every_wire() {
        use crate::providers::WireApi;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let replies = [
            (WireApi::ChatCompletions, "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
            (WireApi::Responses, "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"),
            (WireApi::Responses, "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"),
            (WireApi::Anthropic, concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":1}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n")),
        ];
        for (wire, reply) in replies {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = ChatClient::new(
                format!("http://{}", listener.local_addr().unwrap()),
                Some("key".into()),
                "fixture".into(),
                None,
                64,
            );
            client.wire_api = wire;
            let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = accepted.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut socket = tokio::io::BufReader::new(socket);
                        loop {
                            let (mut line, mut length) = (String::new(), 0);
                            while socket.read_line(&mut line).await.unwrap_or(0) > 0
                                && line != "\r\n"
                            {
                                if let Some(n) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    length = n.trim().parse().unwrap();
                                }
                                line.clear();
                            }
                            if line.is_empty() {
                                return;
                            }
                            socket.read_exact(&mut vec![0; length]).await.unwrap();
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                            let _ = socket
                                .write_all(
                                    format!("{head}{:x}\r\n{reply}\r\n", reply.len()).as_bytes(),
                                )
                                .await;
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            let _ = socket.write_all(b"0\r\n\r\n").await;
                        }
                    });
                }
            });
            for _ in 0..3 {
                let result = client
                    .stream_chat(
                        &[ChatMessage::user("go")],
                        64,
                        "[]",
                        Arc::new(crate::state::CancelToken::default()),
                        |_| {},
                    )
                    .await
                    .unwrap();
                assert_eq!(result.content, "ok", "{wire:?}");
                // The tool a reply calls runs before the next request.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            server.abort();
            assert_eq!(
                accepted.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{wire:?}"
            );
        }
    }

    #[test]
    fn non_chat_message_estimator_avoids_double_counting_and_foreign_origin() {
        let text = "a".repeat(2_000);
        let args = format!("{{\"content\":\"{}\"}}", "b".repeat(2_000));
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "write_file".into(),
                arguments: args.clone(),
            },
            extra_content: None,
        };
        let plain_msg = ChatMessage::assistant(Some(text.clone()), Some(vec![call]));
        let plain_tokens = plain_msg.estimated_tokens();

        // Responses full output array embeds message and function_call: no double counting, foreign origin excluded.
        let mut resp = ChatClient::new(
            "https://api.openai.com/v1".into(),
            None,
            "fixture".into(),
            None,
            64,
        );
        resp.wire_api = crate::providers::WireApi::Responses;
        let resp_origin = resp.origin();
        let (_, resp_est) = resp.message_estimator(&resp_origin);
        let full_details = json!([
            {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"c".repeat(400)},
            {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":text}]},
            {"type":"function_call","call_id":"c1","name":"write_file","arguments":args},
        ]);
        let mut msg = plain_msg.clone();
        msg.reasoning_details = Some(RawValue::from_string(full_details.to_string()).unwrap());
        msg.reasoning_content = Some("d".repeat(2_000));
        msg.reasoning_origin = Some(resp_origin.clone());
        let est = resp_est(&msg);
        // Plain visible is ~1008 tokens; embedded reasoning adds ~100 tokens, not another ~1000 visible or ~500 plain reasoning.
        assert!(
            est > plain_tokens && est < plain_tokens + 250,
            "est={est}, plain={plain_tokens}"
        );

        // Legacy Responses reasoning-only array counts both reasoning (base64 encrypted_content at ~20 bytes/token) and visible payload.
        let legacy_details = json!([{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"c".repeat(400)}]);
        let mut legacy = plain_msg.clone();
        legacy.reasoning_details = Some(RawValue::from_string(legacy_details.to_string()).unwrap());
        legacy.reasoning_origin = Some(resp_origin.clone());
        let legacy_est = resp_est(&legacy);
        assert!(
            legacy_est >= plain_tokens + 25 && legacy_est < plain_tokens + 80,
            "legacy={legacy_est}, plain={plain_tokens}"
        );

        // Foreign origin excludes reasoning_details, plain reasoning, and extra_content on non-Chat wires.
        let mut foreign = msg;
        foreign.reasoning_origin = Some("other-origin".into());
        foreign.tool_calls.as_mut().unwrap()[0].extra_content =
            Some(RawValue::from_string(json!({"sig":"x".repeat(800)}).to_string()).unwrap());
        assert_eq!(resp_est(&foreign), plain_tokens);

        // Anthropic stamped content blocks embed text and tool_use: no double counting, foreign origin excluded.
        let mut ant = ChatClient::new(
            "https://api.anthropic.com/v1".into(),
            None,
            "fixture".into(),
            None,
            64,
        );
        ant.wire_api = crate::providers::WireApi::Anthropic;
        let ant_origin = ant.origin();
        let (_, ant_est) = ant.message_estimator(&ant_origin);
        let stamped = json!({"prefix":"0".repeat(64),"content":[
            {"type":"thinking","thinking":"c".repeat(400),"signature":"sig"},
            {"type":"text","text":text},
            {"type":"tool_use","id":"c1","name":"write_file","input":{"content":"b".repeat(2_000)}},
        ]});
        let mut ant_msg = plain_msg;
        ant_msg.reasoning_details = Some(RawValue::from_string(stamped.to_string()).unwrap());
        ant_msg.reasoning_content = Some("d".repeat(2_000));
        ant_msg.reasoning_origin = Some(ant_origin.clone());
        let est = ant_est(&ant_msg);
        assert!(
            est > plain_tokens && est < plain_tokens + 250,
            "ant est={est}, plain={plain_tokens}"
        );
        ant_msg.reasoning_origin = Some("other-origin".into());
        assert_eq!(ant_est(&ant_msg), plain_tokens);
    }

    #[tokio::test]
    async fn mid_stream_partial_replies_cap_retries_at_cut_retries_across_wires() {
        // Chat Completions: mid-reasoning EOF and mid-tool-call rate limit both cap at CUT_RETRIES.
        let reasoning_cut = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":null}]}\n\n".to_string();
        let (result, deltas, served) = stream_sequence(vec![reasoning_cut; 5]).await;
        assert_eq!(
            (
                result.finish_reason.as_str(),
                served,
                deltas.iter().filter(|d| d.starts_with("retry:")).count()
            ),
            (TRUNCATED, 1 + CUT_RETRIES as usize, CUT_RETRIES as usize)
        );

        let call_then_429 = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c1\",\"function\":{{\"name\":\"read_file\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n{}",
            gateway_error_chunk(json!(429), "rate limited")
        );
        let (result, _, served) = try_stream_sequence(vec![call_then_429; 5]).await;
        assert!(result.err().unwrap().contains("rate limited"));
        assert_eq!(served, 1 + CUT_RETRIES as usize);

        // Anthropic: mid-thinking EOF and mid-tool_use overloaded error both cap at CUT_RETRIES.
        let start = format!(
            "data: {}\n\n",
            json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":10}}})
        );
        let thinking_cut = format!(
            "{start}data: {}\n\ndata: {}\n\n",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"pondering"}})
        );
        let tool_err = format!(
            "{start}data: {}\n\ndata: {}\n\n",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read_file","input":{}}}),
            json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}})
        );
        for (body, expect_err) in [(thinking_cut, false), (tool_err, true)] {
            let (url, served) = spawn_sse_sequence(vec![body; 5]);
            let mut client = ChatClient::new(url, None, "fixture".into(), None, 64);
            client.wire_api = crate::providers::WireApi::Anthropic;
            let mut retries = Vec::new();
            let outcome = client
                .stream_chat(
                    &[ChatMessage::user("go")],
                    64,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |d| {
                        if let StreamDelta::Retry {
                            attempt,
                            max_attempts,
                            ..
                        } = d
                        {
                            retries.push((attempt, max_attempts));
                        }
                    },
                )
                .await;
            assert_eq!(outcome.is_err(), expect_err);
            assert_eq!(*served.lock().unwrap(), 1 + CUT_RETRIES as usize);
            assert_eq!(retries, vec![(2, 3), (3, 3)]);
        }
    }

    #[test]
    fn ergo_omits_effort_none_on_wire_and_keeps_active_levels() {
        let msgs = vec![ChatMessage::user("hi")];
        for model in ["amazon/ergo-1.0", "us.amazon.ergo-1.0"] {
            let mut client = ChatClient::new(
                "https://openrouter.ai/api/v1".into(),
                None,
                model.into(),
                None,
                4096,
            );
            client.reasoning_effort = Some(ReasoningEffort::None);
            let body: Value = serde_json::from_slice(
                &serialize_chat_request_body(&client, &msgs, 4096, "[]").unwrap(),
            )
            .unwrap();
            assert!(
                body.get("reasoning_effort").is_none(),
                "{model} must omit effort=none: {body}"
            );
            let resp_body: Value =
                serde_json::from_slice(&responses::serialize(&client, &msgs, 4096, "[]").unwrap())
                    .unwrap();
            assert!(
                resp_body.get("reasoning").is_none(),
                "{model} responses must omit effort=none: {resp_body}"
            );
            for (level, expected) in [
                (ReasoningEffort::Low, "low"),
                (ReasoningEffort::Medium, "medium"),
                (ReasoningEffort::High, "high"),
                (ReasoningEffort::XHigh, "xhigh"),
                (ReasoningEffort::Max, "max"),
            ] {
                client.reasoning_effort = Some(level);
                let body: Value = serde_json::from_slice(
                    &serialize_chat_request_body(&client, &msgs, 4096, "[]").unwrap(),
                )
                .unwrap();
                assert_eq!(body["reasoning_effort"], expected, "{model} {expected}");
            }
        }
        // Non-ergo models continue to serialize effort=none unchanged.
        let mut other = ChatClient::new(
            "http://127.0.0.1:9/v1".into(),
            None,
            "gpt-5.4".into(),
            None,
            4096,
        );
        other.reasoning_effort = Some(ReasoningEffort::None);
        let body: Value = serde_json::from_slice(
            &serialize_chat_request_body(&other, &msgs, 4096, "[]").unwrap(),
        )
        .unwrap();
        assert_eq!(body["reasoning_effort"], "none");
    }
}
