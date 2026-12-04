use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallFunction { pub name: String, pub arguments: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    pub function: ToolCallFunction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<Box<RawValue>>,
}
fn function_type() -> String { "function".into() }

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
    pub fn data_url(&self) -> String { format!("data:{};base64,{}", self.mime, self.data) }
    pub fn tokens(&self) -> usize {
        if self.width == 0 || self.height == 0 { 1_600 } else { (self.width as usize * self.height as usize).div_ceil(750) }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub harness_note: bool,
    // Legacy transcript compatibility; never read or sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_tool_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Image>>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self { Self { role: "system".into(), content: Some(content.into()), ..Self::default() } }
    pub fn user(content: impl Into<String>) -> Self { Self { role: "user".into(), content: Some(content.into()), ..Self::default() } }
    pub(crate) fn note(content: impl Into<String>) -> Self { Self { harness_note: true, ..Self::user(content) } }
    pub fn assistant(content: Option<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self { role: "assistant".into(), content, tool_calls, ..Self::default() }
    }
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self { role: "tool".into(), content: Some(content.into()), tool_call_id: Some(tool_call_id.into()), ..Self::default() }
    }
    pub fn estimated_tokens(&self) -> usize { self.estimated_tokens_with_replay(true, true) }
    pub(crate) fn estimated_tokens_with_replay(&self, replay: bool, plain: bool) -> usize {
        let mut visible = self.content.as_deref().map_or(0, str::len);
        if let Some(calls) = &self.tool_calls {
            visible += calls.iter().map(|c| c.function.name.len() + c.function.arguments.len() + 16).sum::<usize>();
        }
        let mut chars = if plain { [&self.reasoning_content, &self.reasoning].into_iter().flatten().map(String::len).sum() } else { 0 };
        let mut embedded = false;
        if replay {
            if let Some(raw) = self.reasoning_details.as_deref() {
                let (has_vis, eff) = inspect_reasoning_details(raw);
                embedded = has_vis;
                chars += eff;
            }
            if let Some(calls) = &self.tool_calls {
                chars += calls.iter().filter_map(|c| c.extra_content.as_deref()).map(|e| e.get().len()).sum::<usize>();
            }
        }
        chars = if embedded { chars.max(visible) } else { chars + visible };
        estimate_tokens(chars) + 8 + self.image_tokens()
    }
    pub(crate) fn image_tokens(&self) -> usize { self.images.iter().flatten().map(Image::tokens).sum() }
}

// Single-pass JSON byte scanner: detects embedded visible items and discounts base64 `encrypted_content` by 4/5.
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
        let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return (false, s.len()) };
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
    let Some(&first @ (b'{' | b'[')) = b.get(i) else { return (false, s.len()) };
    let (root_obj, item_depth) = (first == b'{', 2 + usize::from(first == b'{'));
    let (mut d, mut in_c, mut has_c, mut k, mut vis, mut rd, mut ad) = (0usize, false, false, 0u8, false, 0usize, 0usize);
    while i < b.len() {
        let c = b[i];
        i += 1;
        match c {
            b'{' | b'[' => {
                if d == 1 && k == 3 && c == b'[' { (in_c, has_c) = (true, true); }
                (d, k) = (d + 1, 0);
            }
            b'}' | b']' => {
                if d == 2 && in_c && c == b']' { in_c = false; }
                (d, k) = (d.saturating_sub(1), 0);
            }
            b'"' => {
                let (st, mut p) = (i, i);
                let q = loop {
                    let Some(rel) = s[p..].find('"') else { return (false, s.len()) };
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

pub fn estimate_tokens(chars: usize) -> usize { chars / 4 }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Token { text: String },
    Thinking { text: String },
    MessageDone { text: String },
    Budget { used_tokens: usize, context_tokens: usize },
    Usage { prompt_tokens: u64, completion_tokens: u64, cached_tokens: Option<u64> },
    ToolStart { call_id: String, name: String, args: serde_json::Value },
    ToolEnd { call_id: String, ok: bool, output: String, #[serde(default)] duration_ms: Option<u64> },
    ToolProgress { call_id: String, line: String, lines: u64 },
    HarnessNote { call_id: String, text: String },
    Retry { attempt: u32, max_attempts: u32, reason: String },
    Diff { call_id: String, path: String, diff: String, added: usize, removed: usize },
    ApprovalRequest {
        approval_id: String,
        name: String,
        summary: String,
        detail: String,
        reason: String,
        // Retained empty for openmax-stdio/14 wire compatibility.
        source_path: String,
        source_sha: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env: Vec<String>,
    },
    ApprovalSettled { approval_id: String, outcome: String },
    Refrozen { tools: usize, skills: usize, changes: Vec<String>, #[serde(skip)] runs: Vec<(String, String)> },
    Compacted { tokens_before: usize, tokens_after: usize, compacted_messages: usize },
    CompactionSkipped { reason: String },
    SchemasOverBudget { schema_tokens: usize, budget_tokens: usize },
    HookFailed { hook: String, event: String, detail: String },
    TurnRefused { hook: String, reason: String, continuation: usize, continuations_left: usize },
    TurnVerified { hooks: Vec<String> },
    SteerAccepted { text: String },
    SteerBlocked { text: String, reason: String },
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
    // Direct serialization preserves declaration key order for openmax-stdio wire compatibility.
    pub fn to_json_line(&self) -> serde_json::Result<String> { serde_json::to_string(self) }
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
