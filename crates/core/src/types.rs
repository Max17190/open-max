use std::sync::atomic::{AtomicU64, Ordering};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[doc(hidden)]
#[derive(Default, Debug)]
pub struct TokCache {
    details: AtomicU64,
    repeat: AtomicU64,
}
impl Clone for TokCache { fn clone(&self) -> Self { Self::default() } }

fn sample_bytes_hash(b: &[u8]) -> u64 {
    let n = b.len();
    let mut h = (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (b.as_ptr() as u64);
    if n == 0 { return h; }
    let step = (n / 16).max(1);
    let mut i = 0usize;
    while i < n {
        let end = (i + 8).min(n);
        let mut w = 0u64;
        for &byte in &b[i..end] { w = (w << 8) | u64::from(byte); }
        h = (h ^ w).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        i = if i < 64 && step > 8 { i + 8 } else { i + step };
    }
    h ^ u64::from(b[n - 1])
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
    #[serde(skip)]
    #[doc(hidden)]
    pub tok_cache: TokCache,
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
                let h = sample_bytes_hash(raw.get().as_bytes());
                let tag = (1u64 << 63) | (((h ^ (h >> 30)) & 0x3fff_ffff) << 32);
                let c = self.tok_cache.details.load(Ordering::Relaxed);
                let (v, e) = if (c & 0xbfff_ffff_0000_0000) == tag { ((c & (1 << 62)) != 0, c as u32 as usize) } else {
                    let r = inspect_reasoning_details(raw);
                    let packed = tag | (u64::from(r.0) << 62) | r.1 as u64;
                    if r.1 <= u32::MAX as usize { self.tok_cache.details.store(packed, Ordering::Relaxed); }
                    r
                };
                (embedded, chars) = (v, chars + e);
            }
            if let Some(calls) = &self.tool_calls {
                chars += calls.iter().filter_map(|c| c.extra_content.as_deref()).map(|e| e.get().len()).sum::<usize>();
            }
        }
        chars = if embedded { chars.max(visible) } else { chars + visible };
        estimate_tokens(chars) + 8 + self.image_tokens()
    }
    pub(crate) fn cached_details_repeat_plaintext(
        &self,
        raw: &RawValue,
        plaintext: &str,
        allow_other: bool,
        compute: impl FnOnce(&RawValue, &str, bool) -> bool,
    ) -> bool {
        let hr = sample_bytes_hash(raw.get().as_bytes());
        let hp = sample_bytes_hash(plaintext.as_bytes());
        let mut h = hr ^ hp.rotate_left(29).wrapping_mul(0x94d0_49bb_1331_11eb) ^ u64::from(allow_other);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 31;
        let tag = (1u64 << 63) | (h & 0x7fff_ffff_ffff_fffe);
        let c = self.tok_cache.repeat.load(Ordering::Relaxed);
        if (c & !1u64) == tag { return (c & 1) != 0; }
        let v = compute(raw, plaintext, allow_other);
        self.tok_cache.repeat.store(tag | u64::from(v), Ordering::Relaxed);
        v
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
        AgentEventEnvelope { session_id: "s1".into(), event }.to_json_line().unwrap()
    }

    #[test]
    fn image_tokens_and_label_compat() {
        let img = |width, height| Image { mime: "image/png".into(), data: "AAAA".into(), width, height, label: None };
        assert_eq!((img(100, 75).tokens(), img(8_000, 2_000).tokens(), img(0, 0).tokens()), (10, 21_334, 1_600));
        assert_eq!(img(u32::MAX, u32::MAX).tokens(), (u32::MAX as usize).pow(2).div_ceil(750));
        let mut msg = ChatMessage::tool("c1", "a.png");
        let text = msg.estimated_tokens();
        msg.images = Some(vec![img(1_000, 750), img(100, 75)]);
        assert_eq!(msg.estimated_tokens(), text + 1_010);

        let legacy: Image = serde_json::from_str(r#"{"mime":"image/png","data":"AAAA","width":10,"height":20}"#).unwrap();
        assert!(legacy.label.is_none() && !serde_json::to_string(&legacy).unwrap().contains("label"));
        let labeled = Image { label: Some("f.png".into()), ..legacy };
        assert_eq!(serde_json::from_str::<Image>(&serde_json::to_string(&labeled).unwrap()).unwrap().label.as_deref(), Some("f.png"));
    }

    #[test]
    fn event_envelope_wire_and_round_trip() {
        let req = |e: Vec<String>| AgentEvent::ApprovalRequest {
            approval_id: "a1".into(), name: "t".into(), summary: "s".into(), detail: "d".into(),
            reason: "gate".into(), source_path: String::new(), source_sha: String::new(), env: e,
        };
        let cases = [
            (AgentEvent::Usage { prompt_tokens: 100, completion_tokens: 20, cached_tokens: None },
             r#"{"session_id":"s1","type":"usage","prompt_tokens":100,"completion_tokens":20,"cached_tokens":null}"#),
            (req(vec![]),
             r#"{"session_id":"s1","type":"approval_request","approval_id":"a1","name":"t","summary":"s","detail":"d","reason":"gate","source_path":"","source_sha":""}"#),
            (req(vec!["K".into()]),
             r#"{"session_id":"s1","type":"approval_request","approval_id":"a1","name":"t","summary":"s","detail":"d","reason":"gate","source_path":"","source_sha":"","env":["K"]}"#),
            (AgentEvent::Refrozen { tools: 7, skills: 2, changes: vec!["a".into()], runs: vec![("x".into(), "y".into())] },
             r#"{"session_id":"s1","type":"refrozen","tools":7,"skills":2,"changes":["a"]}"#),
            (AgentEvent::HarnessNote { call_id: String::new(), text: "n".into() },
             r#"{"session_id":"s1","type":"harness_note","call_id":"","text":"n"}"#),
        ];
        for (ev, want) in cases {
            assert_eq!(env(ev.clone()), want);
            let wire = serde_json::to_string(&ev).unwrap();
            let back: AgentEvent = serde_json::from_str(&wire).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), wire);
        }
        let parsed: AgentEvent = serde_json::from_str(r#"{"session_id":"s1","type":"token","text":"hi"}"#).unwrap();
        assert!(matches!(parsed, AgentEvent::Token { text } if text == "hi"));
    }

    #[test]
    fn every_agent_event_variant_is_pinned_in_the_golden() {
        use AgentEvent as E;
        fn _exhaustive(e: &AgentEvent) {
            match e {
                E::Token { .. } | E::Thinking { .. } | E::MessageDone { .. } | E::Budget { .. }
                | E::Usage { .. } | E::ToolStart { .. } | E::ToolEnd { .. } | E::ToolProgress { .. }
                | E::HarnessNote { .. } | E::Retry { .. } | E::Diff { .. } | E::ApprovalRequest { .. }
                | E::ApprovalSettled { .. } | E::Refrozen { .. } | E::Compacted { .. }
                | E::CompactionSkipped { .. } | E::SchemasOverBudget { .. } | E::HookFailed { .. }
                | E::TurnRefused { .. } | E::TurnVerified { .. } | E::SteerAccepted { .. }
                | E::SteerBlocked { .. } | E::Done { .. } | E::Error { .. } => {}
            }
        }
    }

    #[test]
    fn encrypted_content_base64_is_discounted_while_plain_reasoning_is_unchanged() {
        let with_rd = |content: &str, v: serde_json::Value| {
            let mut m = ChatMessage::assistant(Some(content.into()), None);
            m.reasoning_details = Some(RawValue::from_string(v.to_string()).unwrap());
            m.estimated_tokens()
        };
        let b64 = format!("gAAAAAB{}", "A".repeat(19_993));
        assert!((980..=1_100).contains(&with_rd("ok", json!([{"type":"reasoning","encrypted_content":b64}]))));
        assert!((980..=1_100).contains(&with_rd("ok", json!({"type":"reasoning","encrypted_content":b64}))));
        let mut plain = ChatMessage::assistant(Some("ok".into()), None);
        plain.reasoning_content = Some("a".repeat(12_000));
        assert!((2_950..=3_100).contains(&plain.estimated_tokens()));
        assert!(with_rd("ok", json!({"prefix":"0".repeat(64),"content":[{"type":"thinking","thinking":"t".repeat(12_000)}]})) >= 3_000);
        let interleaved = with_rd(&"body".repeat(1_000), json!([
            {"type":"reasoning","encrypted_content":"B".repeat(20_000)},
            {"type":"message","content":[{"type":"output_text","text":"body".repeat(1_000)}]},
        ]));
        assert!((1_950..=2_250).contains(&interleaved), "{interleaved}");

        // TokCache hits on repeated calls and invalidates on mutation or clone.
        let mut m = ChatMessage::assistant(Some("short".into()), None);
        m.reasoning_details = Some(RawValue::from_string(json!([{"type":"reasoning","encrypted_content":b64}]).to_string()).unwrap());
        let first = m.estimated_tokens();
        assert_eq!(m.estimated_tokens(), first);
        assert_eq!(m.clone().estimated_tokens(), first);
        m.content = Some("a".repeat(400));
        assert!(m.estimated_tokens() > first + 80);
        let after_content = m.estimated_tokens();
        m.reasoning_details = Some(RawValue::from_string(json!({"content":[{"type":"thinking","thinking":"t".repeat(12_000)}]}).to_string()).unwrap());
        assert!(m.estimated_tokens() > after_content + 1_500);

        // cached_details_repeat_plaintext hits on repeated calls and invalidates on mutation, flag flip, or clone.
        let mut r = ChatMessage::assistant(Some("ok".into()), None);
        r.reasoning_content = Some("step one".into());
        r.reasoning_details = Some(RawValue::from_string(r#"[{"type":"reasoning.text","text":"step one"}]"#.into()).unwrap());
        let mut calls = 0usize;
        let run = |msg: &ChatMessage, allow: bool, calls: &mut usize| {
            let raw = msg.reasoning_details.as_deref().unwrap();
            let pt = msg.reasoning_content.as_deref().unwrap();
            msg.cached_details_repeat_plaintext(raw, pt, allow, |_, _, a| { *calls += 1; a })
        };
        assert!(run(&r, true, &mut calls));
        assert!(run(&r, true, &mut calls));
        assert_eq!(calls, 1);
        assert!(!run(&r, false, &mut calls));
        assert_eq!(calls, 2);
        let cloned = r.clone();
        assert!(!run(&cloned, false, &mut calls));
        assert_eq!(calls, 3);
        r.reasoning_content = Some("step two".into());
        assert!(run(&r, true, &mut calls));
        assert_eq!(calls, 4);
    }
}
