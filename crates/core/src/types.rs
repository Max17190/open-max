//! The wire types and the event stream, shared by every frontend.
//!
//! Two unrelated vocabularies live here because both are contracts. The first
//! is the OpenAI chat wire format (`ChatMessage`, `ToolCall`), serialized
//! exactly as a provider expects; `content` is optional because an assistant
//! message carrying only tool calls has none. The one exception is reasoning
//! and the provider data that rides with it, which the client sends only to
//! the endpoint that produced it.
//!
//! The second is `AgentEvent`, the single channel `core` speaks to any
//! frontend over. It is the whole public surface of a running turn, which is
//! what lets the TUI, `--print`, and `--stdio` be three renderers of one
//! stream rather than three implementations of one loop. `--stdio` and
//! `--print --json` both write each envelope as
//! [`AgentEventEnvelope::to_json_line`] renders it, so a variant added or
//! renamed here is a protocol change and bumps `openmax-stdio`.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallFunction {
    pub name: String,
    /// JSON-encoded arguments string, as in the OpenAI wire format.
    pub arguments: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    pub function: ToolCallFunction,
    /// Opaque provider data the server attached to this call, kept as it
    /// arrived and sent back on the call under the message's
    /// `reasoning_origin` rules. Gemini puts its thought signature here
    /// (`google.thought_signature`) and refuses the next request of a tool
    /// loop when a call comes back without it. Absent otherwise, so a call
    /// without it keeps its exact bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<Box<RawValue>>,
}

fn function_type() -> String {
    "function".to_string()
}

/// An image a tool result shows the model (`image_input`): its media type,
/// its bytes in base64 and the size its header gives. Each wire sends it as
/// its own image part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    pub data: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Image {
    /// `data:` URL form, as Chat Completions and Responses take it.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data)
    }

    /// What the image costs its model in context: a token per 750 pixels of
    /// the size it is sent at, which nothing here shrinks, so a provider that
    /// scales it down costs less than this, never more; 1,600 for one stored
    /// without a size.
    pub fn tokens(&self) -> usize {
        if self.width == 0 || self.height == 0 { 1_600 } else { (self.width as usize * self.height as usize).div_ceil(750) }
    }
}

/// A message in the OpenAI chat wire format. `content` is optional because
/// assistant messages that only carry tool calls have no content.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// An assistant reply's reasoning, kept so later requests can send it
    /// back. DeepSeek's thinking mode answers a request carrying `tools` with
    /// a 400 unless each earlier reply's `reasoning_content` returns;
    /// OpenRouter reads the same text as `reasoning`. At most one of the two
    /// is set, and only under the key the server itself sent. Absent
    /// otherwise, so such messages serialize exactly as before, and session
    /// files written before these fields existed still load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// The reply's `reasoning_details`, kept opaque as the array the server
    /// sent (the text or summary of a block it streamed in parts under one
    /// index joined into one entry; every other part kept whole).
    /// OpenRouter carries signed and encrypted reasoning here, which the
    /// plain text above cannot. Responses stores its opaque reasoning items here
    /// under the same endpoint-origin rule. A model whose reasoning is signed needs
    /// it back. Absent when the server sent none, like the two above, or an
    /// empty array, which carries nothing to send back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Box<RawValue>>,
    /// Which endpoint produced the reasoning above and the `extra_content`
    /// on this message's tool calls (`ChatClient::origin`). The client sends
    /// them back only to that endpoint and never sends this stamp at all:
    /// after a `/model` switch, OpenAI and Groq reject a message property
    /// their model never emits, and a signature only verifies where it was
    /// made. Without a stamp they go back nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_origin: Option<String>,
    /// On a turn's prompt only, the effort (`default` or a level) and route
    /// (`ChatClient::origin`) it ran at, for `ChatClient::effort_plan`. Never sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Transcript metadata only. Notes keep the user role on every model wire.
    /// Older, unmarked messages are replayed verbatim; their origin is unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub harness_note: bool,
    /// Digest of a tool result an earlier release shortened in place, kept so
    /// saved transcripts load as written. Nothing sets or reads it now, and
    /// it is never sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_tool_output: Option<String>,
    /// Images a tool result carries, sent beside its text as image parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Image>>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain("system", Some(content.into()), None, None)
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::plain("user", Some(content.into()), None, None)
    }
    pub(crate) fn note(content: impl Into<String>) -> Self {
        Self { harness_note: true, ..Self::user(content) }
    }
    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self::plain("assistant", content, tool_calls, None)
    }
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::plain("tool", Some(content.into()), None, Some(tool_call_id.into()))
    }

    /// Every constructor starts without reasoning: only the agent loop
    /// attaches it, from a reply, together with its origin.
    fn plain(role: &str, content: Option<String>, tool_calls: Option<Vec<ToolCall>>, tool_call_id: Option<String>) -> Self {
        Self { role: role.into(), content, tool_calls, tool_call_id, reasoning_content: None, reasoning: None, reasoning_details: None, reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None }
    }

    /// Rough size estimate of the stored message, including reasoning.
    pub fn estimated_tokens(&self) -> usize {
        self.estimated_tokens_with_replay(true, true)
    }

    pub(crate) fn estimated_tokens_with_replay(&self, replay: bool, plain: bool) -> usize {
        let mut visible = self.content.as_deref().map(str::len).unwrap_or(0);
        if let Some(calls) = &self.tool_calls {
            for c in calls {
                visible += c.function.name.len() + c.function.arguments.len() + 16;
            }
        }
        let mut chars = 0;
        if plain {
            for reasoning in [&self.reasoning_content, &self.reasoning].into_iter().flatten() {
                chars += reasoning.len();
            }
        }
        let mut embedded = false;
        if replay {
            if let Some(raw) = self.reasoning_details.as_deref() {
                let (has_vis, eff) = inspect_reasoning_details(raw);
                embedded = has_vis;
                chars += eff;
            }
            if let Some(calls) = &self.tool_calls {
                for c in calls {
                    chars += c.extra_content.as_deref().map_or(0, |e| e.get().len());
                }
            }
        }
        chars = if embedded { chars.max(visible) } else { chars + visible };
        estimate_tokens(chars) + 8 + self.image_tokens()
    }

    /// What the message's images add to its estimate.
    pub(crate) fn image_tokens(&self) -> usize {
        self.images.iter().flatten().map(Image::tokens).sum()
    }
}

/// Single-pass SWAR-`memchr` JSON byte scanner for `reasoning_details`:
/// reports whether any item embeds visible text/calls and the effective char
/// length after discounting opaque base64 `encrypted_content` blobs by 4/5.
fn inspect_reasoning_details(raw: &RawValue) -> (bool, usize) {
    const B64: [u8; 256] = {
        let (mut t, mut i) = ([0; 256], 0);
        while i < 256 {
            t[i] = matches!(i as u8, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' | b'-' | b'_') as u8;
            i += 1;
        }
        t
    };
    fn b64_disc(s: &str) -> usize {
        let (chunks, rem) = s.as_bytes().as_chunks::<8>();
        let ok = !s.is_empty()
            && chunks.iter().all(|c| c.iter().fold(1u8, |a, &b| a & B64[b as usize]) != 0)
            && rem.iter().all(|&b| B64[b as usize] != 0);
        usize::from(ok) * (s.len() * 4 / 5)
    }
    fn fallback(s: &str) -> (bool, usize) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return (false, s.len()); };
        let arr = v.as_array().or_else(|| v["content"].as_array());
        let vis = arr.is_some_and(|a| a.iter().any(|x| matches!(x["type"].as_str(), Some("message" | "function_call" | "text" | "tool_use"))));
        let disc: usize = arr.map_or_else(
            || v["encrypted_content"].as_str().map_or(0, b64_disc),
            |a| a.iter().filter_map(|x| x["encrypted_content"].as_str()).map(b64_disc).sum(),
        );
        (vis, s.len().saturating_sub(disc))
    }
    let (s, b) = (raw.get(), raw.get().as_bytes());
    let mut i = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    let Some(&first @ (b'{' | b'[')) = b.get(i) else { return (false, s.len()); };
    let (root_obj, item_depth) = (first == b'{', 2 + usize::from(first == b'{'));
    let (mut d, mut in_c, mut has_c, mut k, mut vis, mut rd, mut ad) = (0usize, false, false, 0u8, false, 0usize, 0usize);
    while i < b.len() {
        let c = b[i];
        i += 1;
        match c {
            b'{' | b'[' => { if d == 1 && k == 3 && c == b'[' { (in_c, has_c) = (true, true); } (d, k) = (d + 1, 0); }
            b'}' | b']' => { if d == 2 && in_c && c == b']' { in_c = false; } (d, k) = (d.saturating_sub(1), 0); }
            b'"' => {
                let (st, mut p) = (i, i);
                let q = loop {
                    let Some(rel) = s[p..].find('"') else { return (false, s.len()); };
                    let (q, mut j) = (p + rel, p + rel);
                    while j > st && b[j - 1] == b'\\' { j -= 1; }
                    if (q - j) & 1 == 0 { break q; }
                    p = q + 1;
                };
                let (val, mut after) = (&s[st..q], q + 1);
                while after < b.len() && b[after].is_ascii_whitespace() { after += 1; }
                if b.get(after) == Some(&b':') {
                    if val.contains('\\') { return fallback(s); }
                    let (r, it) = (d == 1 && root_obj, d == item_depth && (in_c || !root_obj));
                    k = match val { "content" if r => 3, "encrypted_content" if r || it => 2, "type" if it => 1, _ => 0 };
                    i = after + 1;
                } else {
                    if k == 1 {
                        if val.contains('\\') { return fallback(s); }
                        vis |= matches!(val, "message" | "function_call" | "text" | "tool_use");
                    } else if k == 2 {
                        let disc = b64_disc(val);
                        if disc == 0 && val.contains('\\') { return fallback(s); }
                        if d == 1 { rd = disc; } else { ad += disc; }
                    }
                    (k, i) = (0, after);
                }
            }
            x if x.is_ascii_whitespace() => {}
            _ => k = 0,
        }
    }
    (vis, s.len().saturating_sub(if !root_obj || has_c { ad } else { rd }))
}

/// The one token estimator (~4 chars per token) behind every context number:
/// message sizes, the frozen tool schemas that ride on every request, and the
/// /context display. Keeping it in one place is what makes what the budget
/// enforces and what the UI shows the same quantity.
pub fn estimate_tokens(chars: usize) -> usize {
    chars / 4
}

/// Events streamed from the agent loop to the frontend. `Deserialize` makes
/// the wire contract round-trippable: a frontend, an interop adapter, or the
/// `openmax --check --stdio` conformance validator can parse events back into
/// this type, so the `--stdio` protocol has one authoritative schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Token { text: String },
    Thinking { text: String },
    /// One assistant message finalized (a leaked leading think block already
    /// stripped).
    /// A run of Token deltas ends in exactly one MessageDone, unless the
    /// request fails after them, as when the provider reports an error inside
    /// the stream: then Error follows with no MessageDone, and that text is
    /// not kept.
    MessageDone { text: String },
    /// Estimated context usage at the start of a completion.
    Budget { used_tokens: usize, context_tokens: usize },
    /// Server-reported token accounting for one completion. `cached_tokens`
    /// near zero on a long session means prefix stability broke and every
    /// step is paying a full prompt re-prefill.
    Usage { prompt_tokens: u64, completion_tokens: u64, cached_tokens: Option<u64> },
    ToolStart { call_id: String, name: String, args: serde_json::Value },
    ToolEnd { call_id: String, ok: bool, output: String, #[serde(default)] duration_ms: Option<u64> },
    /// A running bash call's last complete output line (credentials redacted) and its line count, at most four a second (and once as a stream closes) and only when a line ended. Display only: not in the transcript, any request or the event log.
    ToolProgress { call_id: String, line: String, lines: u64 },
    /// A harness-authored note the MODEL reads in its transcript (a refreeze
    /// receipt, a policy/providers/settings/approval notice), surfaced on the
    /// wire so a custom frontend can render what the model sees. `call_id`
    /// links it to the tool result it rides when it rode one, else empty (a
    /// note inserted before the next prompt, e.g. a turn-start receipt).
    HarnessNote { call_id: String, text: String },
    /// The model request is being resent: `attempt` goes out after a backoff, and `max_attempts` is the attempt the
    /// request ends on if it keeps failing the same way (the budget, or sooner while the latest attempts in a row
    /// failed to connect or timed out), `reason` having ended the previous one (a transport failure, a 429 or
    /// transient 5xx, or, before any reply text, a stream that died or went silent, or a stream or reply the provider
    /// failed with a rate limit, an overload, or a server fault, or a reply the network cut after its text began, at
    /// most twice). Emitted before the wait; a cancel during it ends the turn and the attempt never goes out. What
    /// streamed for it is void. Also attempt 2 of 2 when a host refused new tool images, resent as lines, or a request for its size (413), resent shortened.
    Retry { attempt: u32, max_attempts: u32, reason: String },
    Diff { call_id: String, path: String, diff: String, added: usize, removed: usize },
    /// Mutating tool waiting on the user. `detail` is a short args preview
    /// (paths, command head) for the TUI card; may be empty.
    ApprovalRequest {
        approval_id: String,
        name: String,
        summary: String,
        detail: String,
        /// Why this prompt fired: `gate` (approval_mode or a permission rule)
        /// or `unapproved_source` (first run of capability content no human
        /// has approved). Unattended frontends must never auto-approve
        /// `unapproved_source`: that is the human boundary itself.
        reason: String,
        /// The capability file whose exact content needs approving, and the
        /// first 12 hex chars of its sha256. Both empty unless `reason` is
        /// `unapproved_source`. A frontend that cannot prompt must print
        /// `openmax --approve <source_path>`: without the path the refusal
        /// names no action anyone can take.
        source_path: String,
        source_sha: String,
        /// The env var NAMES a `source` approval grants the tool (the #206
        /// manifest `env` allowlist). Empty for a plain gate, or an external
        /// tool that forwards nothing. This is a credential grant, so a
        /// frontend MUST render it on a dedicated line the card never clips
        /// away: approving secrets you cannot see is the exact failure the
        /// content gate exists to stop, and a narrow terminal must not be
        /// able to hide it behind other detail. Carried
        /// as structured data, not folded into `detail`, so the frontend
        /// controls its own un-clippable placement. Additive and defaulted:
        /// a stream without the key deserializes unchanged, and the key is
        /// omitted from the wire whenever it is empty, so `openmax-stdio/10`
        /// bytes are byte-identical for every call that grants no env.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env: Vec<String>,
    },
    /// The approval waiter closed (approve, deny, timeout, cancel, or drop).
    /// Frontends must clear any pending approval UI matching `approval_id`.
    ApprovalSettled {
        approval_id: String,
        /// `approved` | `declined` | `timed_out` | `cancelled`
        outcome: String,
    },
    /// The session's tools, skills, and note were re-frozen from
    /// current config (extension files changed, or the user forced /reload,
    /// which also rebuilds the system prompt and the tools array).
    /// `changes` is the refreeze receipt: one line per tool or skill file
    /// added, modified, or removed (".openmax/tools/deploy.toml modified"),
    /// read from the outgoing and incoming registries, so the action space
    /// never mutates silently.
    Refrozen {
        tools: usize,
        skills: usize,
        changes: Vec<String>,
        /// Each external tool this refreeze added or whose manifest changed,
        /// as (name, the command line it runs with each argv token
        /// shell-quoted). In auto such a tool is callable from the next step
        /// with no card, so this is what the TUI shows when it lands.
        /// In-process only: `serde(skip)` keeps it off the wire, so
        /// `openmax-stdio/10` bytes are unchanged and a parsed event carries
        /// it empty.
        #[serde(skip)]
        runs: Vec<(String, String)>,
    },
    /// A cut a turn made, as soon as it lands, or the receipt of a forced
    /// compaction (`/compact`), sent once the session is free. Sizes are in
    /// real tokens with the tool schemas. On `/compact`, `compacted_messages`
    /// of 0 means the transcript was already at or under the prune target
    /// and nothing changed.
    Compacted { tokens_before: usize, tokens_after: usize, compacted_messages: usize },
    /// The notes a cut asked for did not arrive; `reason` says why. A cut that
    /// can still wait is not made: the history stays whole and the turn goes
    /// on. One the window forces, asked twice or forced is made on the
    /// deterministic digest, and `Compacted` follows.
    CompactionSkipped { reason: String },
    /// The frozen tool schemas take most of what the
    /// window has to spend, so the transcript is squeezed into what little
    /// they leave: compaction runs early and hard, and once `schema_tokens`
    /// reaches `budget_tokens` it stops entirely, because pruning messages
    /// cannot pay a fixed per-request cost. Advisory, not fatal - the turn
    /// still runs, and it is emitted once per session. The fix is the user's:
    /// uninstall tools and `/reload` (the tools array keeps a schema until
    /// then), or raise `context_tokens`.
    SchemasOverBudget { schema_tokens: usize, budget_tokens: usize },
    /// A hook did not run, and the turn proceeded anyway: an observe-only hook
    /// (post_tool_use, session_start, compaction, turn_end) failed with a
    /// spawn error, nonzero exit, or timeout, or a hook file on disk is not
    /// loaded (content no human approved). Both are fail-open, and neither is
    /// allowed to be silent: a policy the user wrote down and is not getting
    /// has to say so.
    HookFailed { hook: String, event: String, detail: String },
    /// A blocking `turn_end` hook refused the model's completion and the
    /// harness honored it: `reason` is already in the transcript as a user
    /// message (on disk before this event goes out) and the turn continues.
    /// Without this a frontend watches the model finish and then start again
    /// with no visible cause, while a later replay of the same session shows
    /// the injected message - the live view and the disk would disagree.
    /// `continuation` and `continuations_left` are the numbers the hook's
    /// payload carried for this attempt: refusals honored before this one,
    /// and how many the harness had left to honor.
    TurnRefused { hook: String, reason: String, continuation: usize, continuations_left: usize },
    /// The model's end stands and every blocking `turn_end` gate loaded for
    /// it judged it and passed: `hooks` names them by file stem. Absent when
    /// no gate judged the end or when it is not verified, so a frontend can
    /// tell an end held to checks from one in a project without any.
    TurnVerified { hooks: Vec<String> },
    /// A message sent while the turn ran (`Core::steer`) entered the
    /// transcript as a user message at an iteration boundary, after the
    /// output above it and before the next request. `text` is exactly what
    /// `Core::steer` was given (a frontend that expands a prompt template
    /// sends the expansion). Sent after the save that records it, so the live
    /// view renders it at the position a replay of the session shows; when
    /// that save fails, its own Error goes first and this still follows,
    /// since the steer still goes to the model. A steer the turn ended before
    /// reaching gets no event: it never reached the model. Accepted is not
    /// answered: a turn that ends before the model answers it (its next
    /// request refused at admission, a compaction ahead of it failing) leaves
    /// the saved steer for the next turn's first request.
    SteerAccepted { text: String },
    /// A message sent while the turn ran was refused by a
    /// `user_prompt_submit` gate at an iteration boundary and entered
    /// nothing. Carries the text, as `SteerAccepted` does, so the frontend
    /// holding it hands it back for editing instead of sending it again, and
    /// the gate's reason.
    SteerBlocked { text: String, reason: String },
    /// Exactly one per turn, and the only guaranteed terminator. Carries the
    /// provider's `finish_reason` on a normal end, or one of the harness's own:
    /// `truncated` (the stream ended with no completion signal, so the reply is
    /// incomplete and any tool calls it carried were refused; an `Error`
    /// precedes it), `max_iterations`, `budget_exhausted` (the per-turn
    /// `max_agent_tokens` cap refused the next request at admission),
    /// `unverified` (a blocking `turn_end` hook refused the completion more
    /// times than the harness honors, or its refusal could not be persisted),
    /// `blocked`, `cancelled`, `error`, and `refused` (a frontend answered a
    /// command that started no turn).
    Done { stop_reason: String },
    Error { message: String },
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentEventEnvelope {
    pub session_id: String,
    #[serde(flatten)]
    pub event: AgentEvent,
}

impl AgentEventEnvelope {
    /// The envelope's wire line, without the newline: what `--stdio` frames
    /// and `--print --json` prints, byte for byte. The keys keep their
    /// declaration order (`session_id`, `type`, then the variant's fields)
    /// because this serializes straight to a string. A detour through
    /// `serde_json::Value` would sort them: this workspace builds serde_json
    /// without `preserve_order`, so a `Value` object is a sorted map.
    pub fn to_json_line(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(event: AgentEvent) -> String {
        let e = AgentEventEnvelope { session_id: "s1".into(), event };
        e.to_json_line().unwrap()
    }

    /// Golden wire format for every `AgentEvent`, wrapped in its envelope
    /// exactly as `--stdio` and `--print --json` emit it: both write
    /// `to_json_line`, which this pins, and crates/tui/tests/cli.rs checks
    /// that one turn comes out of the two in the same bytes. These strings
    /// are the `openmax-stdio/14` contract: session_id first, then the `type`
    /// discriminator, then variant fields in declaration order. A change here
    /// is a protocol break and must bump `PROTO_VERSION`.
    /// `every_agent_event_variant_is_pinned_here` fails to compile if a variant
    /// is added without an assertion below.
    /// An image is estimated from the size its header gives, however large,
    /// and one stored without a size at the flat 1,600.
    #[test]
    fn an_images_estimate_follows_its_dimensions() {
        let image = |width, height| Image { mime: "image/png".into(), data: "AAAA".into(), width, height, label: None };
        assert_eq!(image(100, 75).tokens(), 10);
        assert_eq!(image(1_000, 750).tokens(), 1_000);
        assert_eq!(image(2_000, 2_000).tokens(), 5_334);
        assert_eq!(image(8_000, 2_000).tokens(), 21_334, "no side is clamped: nothing is resized");
        assert_eq!(image(u32::MAX, u32::MAX).tokens(), (u32::MAX as usize).pow(2).div_ceil(750));
        assert_eq!(image(0, 0).tokens(), 1_600);
        let mut message = ChatMessage::tool("c1", "a.png");
        let text = message.estimated_tokens();
        message.images = Some(vec![image(1_000, 750), image(100, 75)]);
        assert_eq!(message.estimated_tokens(), text + 1_010);

        // `label` is backwards-compatible on deserialize and omitted when None.
        let legacy: Image = serde_json::from_str(r#"{"mime":"image/png","data":"AAAA","width":10,"height":20}"#).unwrap();
        assert_eq!(legacy.label, None);
        assert!(!serde_json::to_string(&legacy).unwrap().contains("label"));
        let labeled = Image { label: Some("frames/f001.png".into()), ..legacy };
        assert_eq!(serde_json::from_str::<Image>(&serde_json::to_string(&labeled).unwrap()).unwrap().label.as_deref(), Some("frames/f001.png"));
    }

    #[test]
    fn event_envelope_wire_is_stable() {
        assert_eq!(
            env(AgentEvent::Token { text: "hi".into() }),
            r#"{"session_id":"s1","type":"token","text":"hi"}"#
        );
        assert_eq!(
            env(AgentEvent::Thinking { text: "mm".into() }),
            r#"{"session_id":"s1","type":"thinking","text":"mm"}"#
        );
        assert_eq!(
            env(AgentEvent::MessageDone { text: "done".into() }),
            r#"{"session_id":"s1","type":"message_done","text":"done"}"#
        );
        assert_eq!(
            env(AgentEvent::Budget { used_tokens: 10, context_tokens: 8000 }),
            r#"{"session_id":"s1","type":"budget","used_tokens":10,"context_tokens":8000}"#
        );
        assert_eq!(
            env(AgentEvent::Usage {
                prompt_tokens: 100,
                completion_tokens: 20,
                cached_tokens: Some(80),
            }),
            r#"{"session_id":"s1","type":"usage","prompt_tokens":100,"completion_tokens":20,"cached_tokens":80}"#
        );
        assert_eq!(
            env(AgentEvent::Usage {
                prompt_tokens: 100,
                completion_tokens: 20,
                cached_tokens: None,
            }),
            r#"{"session_id":"s1","type":"usage","prompt_tokens":100,"completion_tokens":20,"cached_tokens":null}"#
        );
        assert_eq!(
            env(AgentEvent::ToolStart {
                call_id: "c1".into(),
                name: "read_file".into(),
                args: json!({"path": "a.rs"}),
            }),
            r#"{"session_id":"s1","type":"tool_start","call_id":"c1","name":"read_file","args":{"path":"a.rs"}}"#
        );
        assert_eq!(
            env(AgentEvent::ToolEnd { call_id: "c1".into(), ok: true, output: "ok".into(), duration_ms: Some(12) }),
            r#"{"session_id":"s1","type":"tool_end","call_id":"c1","ok":true,"output":"ok","duration_ms":12}"#
        );
        assert_eq!(
            env(AgentEvent::Diff {
                call_id: "c1".into(),
                path: "a.rs".into(),
                diff: "+x".into(),
                added: 1,
                removed: 0,
            }),
            r#"{"session_id":"s1","type":"diff","call_id":"c1","path":"a.rs","diff":"+x","added":1,"removed":0}"#
        );
        assert_eq!(
            env(AgentEvent::ApprovalRequest {
                approval_id: "ap1".into(),
                name: "bash".into(),
                summary: "run".into(),
                detail: "ls".into(),
                reason: "gate".into(),
                source_path: String::new(),
                source_sha: String::new(),
                env: vec![],
            }),
            r#"{"session_id":"s1","type":"approval_request","approval_id":"ap1","name":"bash","summary":"run","detail":"ls","reason":"gate","source_path":"","source_sha":""}"#
        );
        // An unapproved-content prompt carries the file to approve, so the
        // frontend can name the exact command that unblocks the call.
        assert_eq!(
            env(AgentEvent::ApprovalRequest {
                approval_id: "ap2".into(),
                name: "danger".into(),
                summary: "danger".into(),
                detail: "{\"count\":3}".into(),
                reason: "unapproved_source".into(),
                source_path: ".openmax/tools/danger.toml".into(),
                source_sha: "0123456789ab".into(),
                env: vec![],
            }),
            r#"{"session_id":"s1","type":"approval_request","approval_id":"ap2","name":"danger","summary":"danger","detail":"{\"count\":3}","reason":"unapproved_source","source_path":".openmax/tools/danger.toml","source_sha":"0123456789ab"}"#
        );
        // A declared env allowlist rides the event as structured data, so a
        // frontend renders the credential grant on its own un-clippable line.
        // The key appears only when non-empty (skip_serializing_if), so the
        // no-env cases above stay byte-identical on the /5 wire.
        assert_eq!(
            env(AgentEvent::ApprovalRequest {
                approval_id: "ap3".into(),
                name: "deploy".into(),
                summary: "deploy".into(),
                detail: "runs: ./deploy.sh".into(),
                reason: "unapproved_source".into(),
                source_path: ".openmax/tools/deploy.toml".into(),
                source_sha: "abcdef012345".into(),
                env: vec!["DEPLOY_TOKEN".into(), "AWS_SECRET_ACCESS_KEY".into()],
            }),
            r#"{"session_id":"s1","type":"approval_request","approval_id":"ap3","name":"deploy","summary":"deploy","detail":"runs: ./deploy.sh","reason":"unapproved_source","source_path":".openmax/tools/deploy.toml","source_sha":"abcdef012345","env":["DEPLOY_TOKEN","AWS_SECRET_ACCESS_KEY"]}"#
        );
        assert_eq!(
            env(AgentEvent::ApprovalSettled {
                approval_id: "ap1".into(),
                outcome: "approved".into(),
            }),
            r#"{"session_id":"s1","type":"approval_settled","approval_id":"ap1","outcome":"approved"}"#
        );
        // `runs` is the TUI's alone: a refreeze that carries one emits the
        // same bytes as before the field existed.
        assert_eq!(
            env(AgentEvent::Refrozen {
                tools: 7,
                skills: 2,
                changes: vec![".openmax/tools/deploy.toml added".into()],
                runs: vec![("deploy".into(), "'./deploy.sh'".into())],
            }),
            r#"{"session_id":"s1","type":"refrozen","tools":7,"skills":2,"changes":[".openmax/tools/deploy.toml added"]}"#
        );
        assert_eq!(
            env(AgentEvent::SchemasOverBudget { schema_tokens: 6800, budget_tokens: 2150 }),
            r#"{"session_id":"s1","type":"schemas_over_budget","schema_tokens":6800,"budget_tokens":2150}"#
        );
        assert_eq!(
            env(AgentEvent::CompactionSkipped { reason: "the notes reply had no text (finish_reason stop)".into() }),
            r#"{"session_id":"s1","type":"compaction_skipped","reason":"the notes reply had no text (finish_reason stop)"}"#
        );
        assert_eq!(
            env(AgentEvent::Retry { attempt: 2, max_attempts: 8, reason: "request failed: connection reset".into() }),
            r#"{"session_id":"s1","type":"retry","attempt":2,"max_attempts":8,"reason":"request failed: connection reset"}"#
        );

        assert_eq!(
            env(AgentEvent::HookFailed {
                hook: "audit".into(),
                event: "post_tool_use".into(),
                detail: "exit code 1".into(),
            }),
            r#"{"session_id":"s1","type":"hook_failed","hook":"audit","event":"post_tool_use","detail":"exit code 1"}"#
        );
        assert_eq!(
            env(AgentEvent::TurnRefused {
                hook: "verify".into(),
                reason: "tests failing".into(),
                continuation: 0,
                continuations_left: 8,
            }),
            r#"{"session_id":"s1","type":"turn_refused","hook":"verify","reason":"tests failing","continuation":0,"continuations_left":8}"#
        );
        assert_eq!(
            env(AgentEvent::TurnVerified { hooks: vec!["lint".into(), "tests".into()] }),
            r#"{"session_id":"s1","type":"turn_verified","hooks":["lint","tests"]}"#
        );
        assert_eq!(
            env(AgentEvent::SteerAccepted { text: "use the v2 API".into() }),
            r#"{"session_id":"s1","type":"steer_accepted","text":"use the v2 API"}"#
        );
        assert_eq!(
            env(AgentEvent::SteerBlocked { text: "use the v2 API".into(), reason: "no v2 here".into() }),
            r#"{"session_id":"s1","type":"steer_blocked","text":"use the v2 API","reason":"no v2 here"}"#
        );
        assert_eq!(
            env(AgentEvent::ToolProgress { call_id: "c1".into(), line: "Compiling core".into(), lines: 42 }),
            r#"{"session_id":"s1","type":"tool_progress","call_id":"c1","line":"Compiling core","lines":42}"#
        );
        assert_eq!(
            env(AgentEvent::Done { stop_reason: "stop".into() }),
            r#"{"session_id":"s1","type":"done","stop_reason":"stop"}"#
        );
        assert_eq!(
            env(AgentEvent::Error { message: "boom".into() }),
            r#"{"session_id":"s1","type":"error","message":"boom"}"#
        );
        // HarnessNote is the event EVERY model-visible receipt rides (refreeze
        // receipts, policy/providers/settings/approval notices), so a custom
        // frontend renders exactly what the model saw. Its byte order was not
        // pinned before, though it is the most load-bearing event on the wire.
        assert_eq!(
            env(AgentEvent::HarnessNote {
                call_id: "c1".into(),
                text: "[extension refreeze: callable from your next step]".into(),
            }),
            r#"{"session_id":"s1","type":"harness_note","call_id":"c1","text":"[extension refreeze: callable from your next step]"}"#
        );
        // A note inserted before the next prompt (a turn-start receipt) carries
        // no call_id; the field is still present, so the wire stays stable.
        assert_eq!(
            env(AgentEvent::HarnessNote { call_id: String::new(), text: "note".into() }),
            r#"{"session_id":"s1","type":"harness_note","call_id":"","text":"note"}"#
        );
        assert_eq!(
            env(AgentEvent::Compacted {
                tokens_before: 5000,
                tokens_after: 1200,
                compacted_messages: 8,
            }),
            r#"{"session_id":"s1","type":"compacted","tokens_before":5000,"tokens_after":1200,"compacted_messages":8}"#
        );
    }

    /// A compile-time tripwire: adding an `AgentEvent` variant must not build
    /// until it is acknowledged here. This match has no wildcard, so a new
    /// variant breaks compilation and points the author at the golden above.
    /// It mirrors the exhaustive `Command` dispatch on the stdio side. The two
    /// events that were emittable but unpinned (HarnessNote, Compacted) are the
    /// reason this guard exists.
    ///
    /// What it guarantees and what it does not: the compiler forces the author
    /// to add an arm, but cannot force them to also add the byte-exact
    /// `assert_eq!` to `event_envelope_wire_is_stable` and bump `PROTO_VERSION`,
    /// because an empty `=> {}` arm still compiles. Forcing the value-specific
    /// assertion at compile time would need a variant-iteration macro (a new
    /// dependency this harness declines) and could not express the variants
    /// with more than one sample (Usage's Some/None, ApprovalRequest's env). So
    /// the arm is a stop sign, not a proof: on reaching it, add the golden
    /// assertion above and bump `PROTO_VERSION`. That is the same trust the
    /// hand-listed golden already asks; the tripwire only makes forgetting it a
    /// compile error rather than a silent gap.
    #[test]
    fn every_agent_event_variant_is_pinned_in_the_golden() {
        fn _exhaustive(e: &AgentEvent) {
            match e {
                AgentEvent::Token { .. } => {}
                AgentEvent::Thinking { .. } => {}
                AgentEvent::MessageDone { .. } => {}
                AgentEvent::Budget { .. } => {}
                AgentEvent::Usage { .. } => {}
                AgentEvent::ToolStart { .. } => {}
                AgentEvent::ToolEnd { .. } => {}
                AgentEvent::ToolProgress { .. } => {}
                AgentEvent::HarnessNote { .. } => {}
                AgentEvent::Retry { .. } => {}
                AgentEvent::Diff { .. } => {}
                AgentEvent::ApprovalRequest { .. } => {}
                AgentEvent::ApprovalSettled { .. } => {}
                AgentEvent::Refrozen { .. } => {}
                AgentEvent::Compacted { .. } => {}
                AgentEvent::CompactionSkipped { .. } => {}
                AgentEvent::SchemasOverBudget { .. } => {}
                AgentEvent::HookFailed { .. } => {}
                AgentEvent::TurnRefused { .. } => {}
                AgentEvent::TurnVerified { .. } => {}
                AgentEvent::SteerAccepted { .. } => {}
                AgentEvent::SteerBlocked { .. } => {}
                AgentEvent::Done { .. } => {}
                AgentEvent::Error { .. } => {}
                // No wildcard: a new variant must be added here AND byte-pinned
                // in event_envelope_wire_is_stable, then PROTO_VERSION bumped.
            }
        }
    }

    /// The contract is round-trippable: every event deserializes from its own
    /// wire form back into an identical value. This is what lets an interop
    /// adapter or the conformance validator parse events authoritatively.
    #[test]
    fn events_round_trip_through_wire() {
        let samples = [
            AgentEvent::Token { text: "hi".into() },
            AgentEvent::Usage { prompt_tokens: 1, completion_tokens: 2, cached_tokens: None },
            AgentEvent::ToolStart {
                call_id: "c1".into(),
                name: "grep".into(),
                args: json!({"pattern": "fn"}),
            },
            AgentEvent::Diff {
                call_id: "c1".into(),
                path: "a".into(),
                diff: "d".into(),
                added: 1,
                removed: 2,
            },
            AgentEvent::Done { stop_reason: "cancelled".into() },
        ];
        for ev in samples {
            let wire = serde_json::to_string(&ev).unwrap();
            let back: AgentEvent = serde_json::from_str(&wire).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), wire);
        }
    }

    /// An event line carries a flattened `session_id` alongside the tag; the
    /// enum must still parse when that sibling field is present (the validator
    /// deserializes the bare event out of a full envelope line).
    #[test]
    fn event_parses_with_session_id_sibling() {
        let line = r#"{"session_id":"s1","type":"token","text":"hi"}"#;
        let ev: AgentEvent = serde_json::from_str(line).unwrap();
        assert!(matches!(ev, AgentEvent::Token { text } if text == "hi"));
    }

    #[test]
    fn encrypted_content_base64_is_discounted_while_plain_reasoning_is_unchanged() {
        let b64_blob = "gAAAAAB".to_string() + &"A".repeat(19_993);
        assert_eq!(b64_blob.len(), 20_000);
        let mut encrypted = ChatMessage::assistant(Some("ok".into()), None);
        encrypted.reasoning_details = Some(
            RawValue::from_string(
                json!([{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":b64_blob}]).to_string(),
            )
            .unwrap(),
        );
        let est = encrypted.estimated_tokens();
        assert!((980..=1_100).contains(&est), "20k-byte encrypted_content should estimate ~1,000 tokens (~20 B/tok), got {est}");

        let mut single_obj = ChatMessage::assistant(Some("ok".into()), None);
        single_obj.reasoning_details = Some(
            RawValue::from_string(json!({"type":"reasoning","encrypted_content":b64_blob}).to_string()).unwrap(),
        );
        let single_est = single_obj.estimated_tokens();
        assert!((980..=1_100).contains(&single_est), "single-object 20k encrypted_content should estimate ~1,000 tokens, got {single_est}");

        let mut plain = ChatMessage::assistant(Some("ok".into()), None);
        plain.reasoning_content = Some("a".repeat(12_000));
        let plain_est = plain.estimated_tokens();
        assert!((2_950..=3_100).contains(&plain_est), "plain reasoning should stay ~3,000 tokens, got {plain_est}");

        let mut thinking = ChatMessage::assistant(Some("ok".into()), None);
        thinking.reasoning_details = Some(
            RawValue::from_string(
                json!({"prefix":"0".repeat(64),"content":[{"type":"thinking","thinking":"t".repeat(12_000),"signature":"sig"}]}).to_string(),
            )
            .unwrap(),
        );
        let thinking_est = thinking.estimated_tokens();
        assert!(thinking_est >= 3_000, "non-encrypted thinking block must stay at full length, got {thinking_est}");

        let mut interleaved = ChatMessage::assistant(Some("body".repeat(1_000)), None);
        interleaved.reasoning_details = Some(
            RawValue::from_string(
                json!([
                    {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"B".repeat(20_000)},
                    {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"body".repeat(1_000)}]},
                ])
                .to_string(),
            )
            .unwrap(),
        );
        let interleaved_est = interleaved.estimated_tokens();
        assert!((1_950..=2_250).contains(&interleaved_est), "1k encrypted (20k B) + 1k message should be ~2,000 tokens, got {interleaved_est}");
    }
}
