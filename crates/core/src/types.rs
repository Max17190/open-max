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

const HASH_P0: u64 = 0xbf58_476d_1ce4_e5b9;
const HASH_P1: u64 = 0x94d0_49bb_1331_11eb;
const HASH_P2: u64 = 0x9e37_79b9_7f4a_7c15;
const HASH_P3: u64 = 0xd6e8_feb8_6659_fd93;

#[inline(always)]
fn mix(h: u64, v: u64) -> u64 { (h ^ v).rotate_left(27).wrapping_mul(HASH_P0) }

#[inline(always)]
fn fold_mul(a: u64, b: u64) -> u64 {
    let p = u128::from(a).wrapping_mul(u128::from(b));
    (p as u64) ^ ((p >> 64) as u64)
}

#[inline(always)]
fn stripe16(s: u64, v0: u64, v1: u64, p: u64) -> u64 {
    fold_mul(s ^ v0, v1 ^ p) ^ v0 ^ v1
}

// 4-lane ILP-unrolled stripe mixer (64B/iter widening u128 multiply fold + 32B/8B/tail)
// with 100% full-byte coverage (C5 invariant).
#[inline]
fn hash_bytes(mut h: u64, b: &[u8]) -> u64 {
    h = mix(h, b.len() as u64);
    let (stripes64, mut rem) = b.as_chunks::<64>();
    if !stripes64.is_empty() {
        let (mut s0, mut s1, mut s2, mut s3) = (
            h ^ HASH_P0,
            h.wrapping_add(HASH_P1),
            h ^ HASH_P2,
            h.wrapping_add(HASH_P3),
        );
        for c in stripes64 {
            let v0 = u64::from_le_bytes(c[0..8].try_into().unwrap());
            let v1 = u64::from_le_bytes(c[8..16].try_into().unwrap());
            let v2 = u64::from_le_bytes(c[16..24].try_into().unwrap());
            let v3 = u64::from_le_bytes(c[24..32].try_into().unwrap());
            let v4 = u64::from_le_bytes(c[32..40].try_into().unwrap());
            let v5 = u64::from_le_bytes(c[40..48].try_into().unwrap());
            let v6 = u64::from_le_bytes(c[48..56].try_into().unwrap());
            let v7 = u64::from_le_bytes(c[56..64].try_into().unwrap());
            s0 = stripe16(s0, v0, v1, HASH_P0);
            s1 = stripe16(s1, v2, v3, HASH_P1);
            s2 = stripe16(s2, v4, v5, HASH_P2);
            s3 = stripe16(s3, v6, v7, HASH_P3);
        }
        h = fold_mul(s0 ^ s2.rotate_left(17), HASH_P0)
            ^ fold_mul(s1 ^ s3.rotate_left(23), HASH_P1);
    }
    if rem.len() >= 32 {
        let (head, rest) = rem.split_at(32);
        let v0 = u64::from_le_bytes(head[0..8].try_into().unwrap());
        let v1 = u64::from_le_bytes(head[8..16].try_into().unwrap());
        let v2 = u64::from_le_bytes(head[16..24].try_into().unwrap());
        let v3 = u64::from_le_bytes(head[24..32].try_into().unwrap());
        let s0 = stripe16(h ^ HASH_P0, v0, v1, HASH_P0);
        let s1 = stripe16(h.wrapping_add(HASH_P1), v2, v3, HASH_P1);
        h = fold_mul(s0 ^ s1.rotate_left(19), HASH_P2);
        rem = rest;
    }
    let (chunks, tail) = rem.as_chunks::<8>();
    for c in chunks {
        h = fold_mul(h ^ u64::from_le_bytes(*c), HASH_P0);
    }
    if !tail.is_empty() {
        let n = tail.len();
        let v = if n >= 4 {
            u64::from(u32::from_le_bytes(tail[..4].try_into().unwrap()))
                | (u64::from(u32::from_le_bytes(tail[n - 4..].try_into().unwrap())) << 32)
        } else if n >= 2 {
            u64::from(u16::from_le_bytes(tail[..2].try_into().unwrap()))
                | (u64::from(tail[n - 1]) << 16)
        } else {
            u64::from(tail[0])
        };
        h = fold_mul(h ^ v, HASH_P1);
    }
    h
}
#[inline]
fn hash_opt(h: u64, s: Option<&str>) -> u64 {
    match s { Some(v) => hash_bytes(mix(h, 1), v.as_bytes()), None => mix(h, 0) }
}
fn sample_bytes_hash(b: &[u8]) -> u64 {
    let n = b.len();
    let mut h = (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (b.as_ptr() as u64);
    if n == 0 { return h; }
    if n <= 256 { return hash_bytes(h, b); }
    let (step, mut i) = ((n / 16).max(1), 0usize);
    while i + 8 <= n {
        h = (h ^ u64::from_le_bytes(b[i..i + 8].try_into().unwrap())).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        i += if i < 64 && step > 8 { 8 } else { step };
    }
    h ^ u64::from_le_bytes(b[n - 8..].try_into().unwrap())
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
    pub(crate) fn wire_fp(&self) -> u64 {
        let mut h = hash_bytes(0x517c_c1b7_2722_0a95, self.role.as_bytes());
        for s in [
            self.content.as_deref(),
            self.tool_call_id.as_deref(),
            self.reasoning_origin.as_deref(),
            self.reasoning_content.as_deref(),
            self.reasoning.as_deref(),
            self.reasoning_details.as_deref().map(RawValue::get),
        ] {
            h = hash_opt(h, s);
        }
        if let Some(cs) = self.tool_calls.as_deref() {
            h = mix(h, cs.len() as u64 + 1);
            for c in cs {
                for s in [&c.id, &c.kind, &c.function.name, &c.function.arguments] { h = hash_bytes(h, s.as_bytes()); }
                h = hash_opt(h, c.extra_content.as_deref().map(RawValue::get));
            }
        } else { h = mix(h, 0); }
        if let Some(imgs) = self.images.as_deref() {
            h = mix(h, imgs.len() as u64 + 1);
            for i in imgs {
                h = mix(hash_bytes(hash_bytes(h, i.mime.as_bytes()), i.data.as_bytes()), (u64::from(i.width) << 32) | u64::from(i.height));
                h = hash_opt(h, i.label.as_deref());
            }
        } else { h = mix(h, 0); }
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        (h ^ (h >> 31)) | 1
    }
}

// Zero-copy JSON pass: detects embedded visible items and discounts base64 `encrypted_content` by 4/5.
fn inspect_reasoning_details(raw: &RawValue) -> (bool, usize) {
    use std::borrow::Cow;
    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(borrow, rename = "type", default)] kind: Option<Cow<'a, str>>,
        #[serde(borrow, default)] encrypted_content: Option<Cow<'a, str>>,
    }
    #[derive(Deserialize)]
    struct Obj<'a> {
        #[serde(borrow, default)] content: Option<Vec<Item<'a>>>,
        #[serde(borrow, default)] encrypted_content: Option<Cow<'a, str>>,
    }
    let b64 = |s: &str| usize::from(!s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))) * (s.len() * 4 / 5);
    let is_vis = |k: Option<&str>| matches!(k, Some("message" | "function_call" | "text" | "tool_use"));
    let scan = |xs: &[Item<'_>]| (xs.iter().any(|x| is_vis(x.kind.as_deref())), xs.iter().filter_map(|x| x.encrypted_content.as_deref()).map(b64).sum());
    let s = raw.get();
    let res = match s.trim_start().as_bytes().first() {
        Some(b'[') => serde_json::from_str::<Vec<Item<'_>>>(s).ok().map(|xs| scan(&xs)),
        Some(b'{') => serde_json::from_str::<Obj<'_>>(s).ok().map(|o| o.content.as_deref().map_or_else(|| (false, o.encrypted_content.as_deref().map_or(0, b64)), scan)),
        _ => return (false, s.len()),
    };
    let (vis, disc) = res.unwrap_or_else(|| {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return (false, 0) };
        let arr = v.as_array().or_else(|| v["content"].as_array());
        let vis = arr.is_some_and(|a| a.iter().any(|x| is_vis(x["type"].as_str())));
        let disc = arr.map_or_else(|| v["encrypted_content"].as_str().map_or(0, b64), |a| a.iter().filter_map(|x| x["encrypted_content"].as_str()).map(b64).sum());
        (vis, disc)
    });
    (vis, s.len().saturating_sub(disc))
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

#[derive(Clone, Debug)]
pub struct AgentEventEnvelope {
    pub session_id: String,
    pub event: AgentEvent,
}

#[inline]
fn write_json_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut start = 0usize;
    let mut i = 0usize;
    let has = |w: u64| w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
    loop {
        while i + 8 <= len {
            let x = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
            let hit = (!x & x.wrapping_sub(0x2020_2020_2020_2020) & 0x8080_8080_8080_8080)
                | has(x ^ 0x2222_2222_2222_2222)
                | has(x ^ 0x5c5c_5c5c_5c5c_5c5c);
            if hit == 0 { i += 8; continue; }
            i += (hit.trailing_zeros() >> 3) as usize;
            break;
        }
        while i < len {
            let b = bytes[i];
            if b < 0x20 || b == b'"' || b == b'\\' { break; }
            i += 1;
        }
        if i >= len { break; }
        if start < i { out.extend_from_slice(&bytes[start..i]); }
        match bytes[i] {
            b'"' => out.extend_from_slice(br#"\""#),
            b'\\' => out.extend_from_slice(br#"\\"#),
            0x08 => out.extend_from_slice(br#"\b"#),
            0x09 => out.extend_from_slice(br#"\t"#),
            0x0a => out.extend_from_slice(br#"\n"#),
            0x0c => out.extend_from_slice(br#"\f"#),
            0x0d => out.extend_from_slice(br#"\r"#),
            c => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(c >> 4) as usize], HEX[(c & 0x0f) as usize]]);
            }
        }
        i += 1;
        start = i;
    }
    if start < len { out.extend_from_slice(&bytes[start..]); }
    out.push(b'"');
}

#[inline]
fn write_u64(out: &mut Vec<u8>, mut n: u64) {
    const DIGITS: &[u8; 200] = b"0001020304050607080910111213141516171819\
        2021222324252627282930313233343536373839\
        4041424344454647484950515253545556575859\
        6061626364656667686970717273747576777879\
        8081828384858687888990919293949596979899";
    let mut buf = [0u8; 20];
    let mut pos = 20usize;
    while n >= 100 {
        let rem = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        buf[pos] = DIGITS[rem];
        buf[pos + 1] = DIGITS[rem + 1];
    }
    if n >= 10 {
        let rem = (n as usize) * 2;
        pos -= 2;
        buf[pos] = DIGITS[rem];
        buf[pos + 1] = DIGITS[rem + 1];
    } else {
        pos -= 1;
        buf[pos] = b'0' + (n as u8);
    }
    out.extend_from_slice(&buf[pos..]);
}

#[inline]
fn write_opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v { Some(n) => write_u64(out, n), None => out.extend_from_slice(b"null") }
}

#[inline]
fn write_str_vec(out: &mut Vec<u8>, items: &[String]) {
    out.push(b'[');
    for (idx, s) in items.iter().enumerate() {
        if idx > 0 { out.push(b','); }
        write_json_str(out, s);
    }
    out.push(b']');
}

impl Serialize for AgentEventEnvelope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        use AgentEvent as E;
        let len = match &self.event {
            E::Token { .. } | E::Thinking { .. } | E::MessageDone { .. } | E::CompactionSkipped { .. }
            | E::TurnVerified { .. } | E::SteerAccepted { .. } | E::Done { .. } | E::Error { .. } => 3,
            E::Budget { .. } | E::HarnessNote { .. } | E::ApprovalSettled { .. }
            | E::SchemasOverBudget { .. } | E::SteerBlocked { .. } => 4,
            E::Usage { .. } | E::ToolStart { .. } | E::ToolProgress { .. } | E::Retry { .. }
            | E::Refrozen { .. } | E::Compacted { .. } | E::HookFailed { .. } => 5,
            E::ToolEnd { .. } | E::TurnRefused { .. } => 6,
            E::Diff { .. } => 7,
            E::ApprovalRequest { env, .. } => if env.is_empty() { 9 } else { 10 },
        };
        let mut m = serializer.serialize_map(Some(len))?;
        m.serialize_entry("session_id", &self.session_id)?;
        match &self.event {
            E::Token { text } => { m.serialize_entry("type", "token")?; m.serialize_entry("text", text)?; }
            E::Thinking { text } => { m.serialize_entry("type", "thinking")?; m.serialize_entry("text", text)?; }
            E::MessageDone { text } => { m.serialize_entry("type", "message_done")?; m.serialize_entry("text", text)?; }
            E::Budget { used_tokens, context_tokens } => {
                m.serialize_entry("type", "budget")?;
                m.serialize_entry("used_tokens", used_tokens)?;
                m.serialize_entry("context_tokens", context_tokens)?;
            }
            E::Usage { prompt_tokens, completion_tokens, cached_tokens } => {
                m.serialize_entry("type", "usage")?;
                m.serialize_entry("prompt_tokens", prompt_tokens)?;
                m.serialize_entry("completion_tokens", completion_tokens)?;
                m.serialize_entry("cached_tokens", cached_tokens)?;
            }
            E::ToolStart { call_id, name, args } => {
                m.serialize_entry("type", "tool_start")?;
                m.serialize_entry("call_id", call_id)?;
                m.serialize_entry("name", name)?;
                m.serialize_entry("args", args)?;
            }
            E::ToolEnd { call_id, ok, output, duration_ms } => {
                m.serialize_entry("type", "tool_end")?;
                m.serialize_entry("call_id", call_id)?;
                m.serialize_entry("ok", ok)?;
                m.serialize_entry("output", output)?;
                m.serialize_entry("duration_ms", duration_ms)?;
            }
            E::ToolProgress { call_id, line, lines } => {
                m.serialize_entry("type", "tool_progress")?;
                m.serialize_entry("call_id", call_id)?;
                m.serialize_entry("line", line)?;
                m.serialize_entry("lines", lines)?;
            }
            E::HarnessNote { call_id, text } => {
                m.serialize_entry("type", "harness_note")?;
                m.serialize_entry("call_id", call_id)?;
                m.serialize_entry("text", text)?;
            }
            E::Retry { attempt, max_attempts, reason } => {
                m.serialize_entry("type", "retry")?;
                m.serialize_entry("attempt", attempt)?;
                m.serialize_entry("max_attempts", max_attempts)?;
                m.serialize_entry("reason", reason)?;
            }
            E::Diff { call_id, path, diff, added, removed } => {
                m.serialize_entry("type", "diff")?;
                m.serialize_entry("call_id", call_id)?;
                m.serialize_entry("path", path)?;
                m.serialize_entry("diff", diff)?;
                m.serialize_entry("added", added)?;
                m.serialize_entry("removed", removed)?;
            }
            E::ApprovalRequest { approval_id, name, summary, detail, reason, source_path, source_sha, env } => {
                m.serialize_entry("type", "approval_request")?;
                m.serialize_entry("approval_id", approval_id)?;
                m.serialize_entry("name", name)?;
                m.serialize_entry("summary", summary)?;
                m.serialize_entry("detail", detail)?;
                m.serialize_entry("reason", reason)?;
                m.serialize_entry("source_path", source_path)?;
                m.serialize_entry("source_sha", source_sha)?;
                if !env.is_empty() { m.serialize_entry("env", env)?; }
            }
            E::ApprovalSettled { approval_id, outcome } => {
                m.serialize_entry("type", "approval_settled")?;
                m.serialize_entry("approval_id", approval_id)?;
                m.serialize_entry("outcome", outcome)?;
            }
            E::Refrozen { tools, skills, changes, runs: _ } => {
                m.serialize_entry("type", "refrozen")?;
                m.serialize_entry("tools", tools)?;
                m.serialize_entry("skills", skills)?;
                m.serialize_entry("changes", changes)?;
            }
            E::Compacted { tokens_before, tokens_after, compacted_messages } => {
                m.serialize_entry("type", "compacted")?;
                m.serialize_entry("tokens_before", tokens_before)?;
                m.serialize_entry("tokens_after", tokens_after)?;
                m.serialize_entry("compacted_messages", compacted_messages)?;
            }
            E::CompactionSkipped { reason } => {
                m.serialize_entry("type", "compaction_skipped")?;
                m.serialize_entry("reason", reason)?;
            }
            E::SchemasOverBudget { schema_tokens, budget_tokens } => {
                m.serialize_entry("type", "schemas_over_budget")?;
                m.serialize_entry("schema_tokens", schema_tokens)?;
                m.serialize_entry("budget_tokens", budget_tokens)?;
            }
            E::HookFailed { hook, event, detail } => {
                m.serialize_entry("type", "hook_failed")?;
                m.serialize_entry("hook", hook)?;
                m.serialize_entry("event", event)?;
                m.serialize_entry("detail", detail)?;
            }
            E::TurnRefused { hook, reason, continuation, continuations_left } => {
                m.serialize_entry("type", "turn_refused")?;
                m.serialize_entry("hook", hook)?;
                m.serialize_entry("reason", reason)?;
                m.serialize_entry("continuation", continuation)?;
                m.serialize_entry("continuations_left", continuations_left)?;
            }
            E::TurnVerified { hooks } => {
                m.serialize_entry("type", "turn_verified")?;
                m.serialize_entry("hooks", hooks)?;
            }
            E::SteerAccepted { text } => {
                m.serialize_entry("type", "steer_accepted")?;
                m.serialize_entry("text", text)?;
            }
            E::SteerBlocked { text, reason } => {
                m.serialize_entry("type", "steer_blocked")?;
                m.serialize_entry("text", text)?;
                m.serialize_entry("reason", reason)?;
            }
            E::Done { stop_reason } => {
                m.serialize_entry("type", "done")?;
                m.serialize_entry("stop_reason", stop_reason)?;
            }
            E::Error { message } => {
                m.serialize_entry("type", "error")?;
                m.serialize_entry("message", message)?;
            }
        }
        m.end()
    }
}

impl AgentEventEnvelope {
    #[inline]
    fn estimated_json_len(&self) -> usize {
        use AgentEvent as E;
        let payload = match &self.event {
            E::Token { text } | E::Thinking { text } | E::MessageDone { text } | E::SteerAccepted { text } => text.len() + 36,
            E::Budget { .. } | E::SchemasOverBudget { .. } => 80,
            E::Usage { .. } => 112,
            E::ToolStart { call_id, name, .. } => call_id.len() + name.len() + 128,
            E::ToolEnd { call_id, output, .. } => call_id.len() + output.len() + 80,
            E::ToolProgress { call_id, line, .. } => call_id.len() + line.len() + 64,
            E::HarnessNote { call_id, text } => call_id.len() + text.len() + 48,
            E::Retry { reason, .. } => reason.len() + 72,
            E::Diff { call_id, path, diff, .. } => call_id.len() + path.len() + diff.len() + 80,
            E::ApprovalRequest { approval_id, name, summary, detail, reason, source_path, source_sha, env } => {
                approval_id.len() + name.len() + summary.len() + detail.len() + reason.len()
                    + source_path.len() + source_sha.len()
                    + env.iter().map(|s| s.len() + 3).sum::<usize>() + 144
            }
            E::ApprovalSettled { approval_id, outcome } => approval_id.len() + outcome.len() + 64,
            E::Refrozen { changes, .. } => changes.iter().map(|s| s.len() + 3).sum::<usize>() + 72,
            E::Compacted { .. } => 96,
            E::CompactionSkipped { reason } => reason.len() + 48,
            E::HookFailed { hook, event, detail } => hook.len() + event.len() + detail.len() + 64,
            E::TurnRefused { hook, reason, .. } => hook.len() + reason.len() + 96,
            E::TurnVerified { hooks } => hooks.iter().map(|s| s.len() + 3).sum::<usize>() + 48,
            E::SteerBlocked { text, reason } => text.len() + reason.len() + 56,
            E::Done { stop_reason } => stop_reason.len() + 40,
            E::Error { message } => message.len() + 40,
        };
        self.session_id.len() + payload + 24
    }

    // Direct JSON line writer bypassing #[serde(flatten)] FlatMapSerializer with zero String allocation
    // and identical declaration key order for openmax-stdio wire compatibility.
    pub fn write_json_line(&self, out: &mut Vec<u8>) -> serde_json::Result<()> {
        use AgentEvent as E;
        let start = out.len();
        out.reserve(self.estimated_json_len());
        out.extend_from_slice(br#"{"session_id":"#);
        write_json_str(out, &self.session_id);
        match &self.event {
            E::Token { text } => {
                out.extend_from_slice(br#","type":"token","text":"#);
                write_json_str(out, text);
            }
            E::Thinking { text } => {
                out.extend_from_slice(br#","type":"thinking","text":"#);
                write_json_str(out, text);
            }
            E::MessageDone { text } => {
                out.extend_from_slice(br#","type":"message_done","text":"#);
                write_json_str(out, text);
            }
            E::Budget { used_tokens, context_tokens } => {
                out.extend_from_slice(br#","type":"budget","used_tokens":"#);
                write_u64(out, *used_tokens as u64);
                out.extend_from_slice(br#","context_tokens":"#);
                write_u64(out, *context_tokens as u64);
            }
            E::Usage { prompt_tokens, completion_tokens, cached_tokens } => {
                out.extend_from_slice(br#","type":"usage","prompt_tokens":"#);
                write_u64(out, *prompt_tokens);
                out.extend_from_slice(br#","completion_tokens":"#);
                write_u64(out, *completion_tokens);
                out.extend_from_slice(br#","cached_tokens":"#);
                write_opt_u64(out, *cached_tokens);
            }
            E::ToolStart { call_id, name, args } => {
                out.extend_from_slice(br#","type":"tool_start","call_id":"#);
                write_json_str(out, call_id);
                out.extend_from_slice(br#","name":"#);
                write_json_str(out, name);
                out.extend_from_slice(br#","args":"#);
                if let Err(e) = serde_json::to_writer(&mut *out, args) {
                    out.truncate(start);
                    return Err(e);
                }
            }
            E::ToolEnd { call_id, ok, output, duration_ms } => {
                out.extend_from_slice(br#","type":"tool_end","call_id":"#);
                write_json_str(out, call_id);
                out.extend_from_slice(if *ok { br#","ok":true,"output":"# } else { br#","ok":false,"output":"# });
                write_json_str(out, output);
                out.extend_from_slice(br#","duration_ms":"#);
                write_opt_u64(out, *duration_ms);
            }
            E::ToolProgress { call_id, line, lines } => {
                out.extend_from_slice(br#","type":"tool_progress","call_id":"#);
                write_json_str(out, call_id);
                out.extend_from_slice(br#","line":"#);
                write_json_str(out, line);
                out.extend_from_slice(br#","lines":"#);
                write_u64(out, *lines);
            }
            E::HarnessNote { call_id, text } => {
                out.extend_from_slice(br#","type":"harness_note","call_id":"#);
                write_json_str(out, call_id);
                out.extend_from_slice(br#","text":"#);
                write_json_str(out, text);
            }
            E::Retry { attempt, max_attempts, reason } => {
                out.extend_from_slice(br#","type":"retry","attempt":"#);
                write_u64(out, u64::from(*attempt));
                out.extend_from_slice(br#","max_attempts":"#);
                write_u64(out, u64::from(*max_attempts));
                out.extend_from_slice(br#","reason":"#);
                write_json_str(out, reason);
            }
            E::Diff { call_id, path, diff, added, removed } => {
                out.extend_from_slice(br#","type":"diff","call_id":"#);
                write_json_str(out, call_id);
                out.extend_from_slice(br#","path":"#);
                write_json_str(out, path);
                out.extend_from_slice(br#","diff":"#);
                write_json_str(out, diff);
                out.extend_from_slice(br#","added":"#);
                write_u64(out, *added as u64);
                out.extend_from_slice(br#","removed":"#);
                write_u64(out, *removed as u64);
            }
            E::ApprovalRequest { approval_id, name, summary, detail, reason, source_path, source_sha, env } => {
                out.extend_from_slice(br#","type":"approval_request","approval_id":"#);
                write_json_str(out, approval_id);
                out.extend_from_slice(br#","name":"#);
                write_json_str(out, name);
                out.extend_from_slice(br#","summary":"#);
                write_json_str(out, summary);
                out.extend_from_slice(br#","detail":"#);
                write_json_str(out, detail);
                out.extend_from_slice(br#","reason":"#);
                write_json_str(out, reason);
                out.extend_from_slice(br#","source_path":"#);
                write_json_str(out, source_path);
                out.extend_from_slice(br#","source_sha":"#);
                write_json_str(out, source_sha);
                if !env.is_empty() {
                    out.extend_from_slice(br#","env":"#);
                    write_str_vec(out, env);
                }
            }
            E::ApprovalSettled { approval_id, outcome } => {
                out.extend_from_slice(br#","type":"approval_settled","approval_id":"#);
                write_json_str(out, approval_id);
                out.extend_from_slice(br#","outcome":"#);
                write_json_str(out, outcome);
            }
            E::Refrozen { tools, skills, changes, runs: _ } => {
                out.extend_from_slice(br#","type":"refrozen","tools":"#);
                write_u64(out, *tools as u64);
                out.extend_from_slice(br#","skills":"#);
                write_u64(out, *skills as u64);
                out.extend_from_slice(br#","changes":"#);
                write_str_vec(out, changes);
            }
            E::Compacted { tokens_before, tokens_after, compacted_messages } => {
                out.extend_from_slice(br#","type":"compacted","tokens_before":"#);
                write_u64(out, *tokens_before as u64);
                out.extend_from_slice(br#","tokens_after":"#);
                write_u64(out, *tokens_after as u64);
                out.extend_from_slice(br#","compacted_messages":"#);
                write_u64(out, *compacted_messages as u64);
            }
            E::CompactionSkipped { reason } => {
                out.extend_from_slice(br#","type":"compaction_skipped","reason":"#);
                write_json_str(out, reason);
            }
            E::SchemasOverBudget { schema_tokens, budget_tokens } => {
                out.extend_from_slice(br#","type":"schemas_over_budget","schema_tokens":"#);
                write_u64(out, *schema_tokens as u64);
                out.extend_from_slice(br#","budget_tokens":"#);
                write_u64(out, *budget_tokens as u64);
            }
            E::HookFailed { hook, event, detail } => {
                out.extend_from_slice(br#","type":"hook_failed","hook":"#);
                write_json_str(out, hook);
                out.extend_from_slice(br#","event":"#);
                write_json_str(out, event);
                out.extend_from_slice(br#","detail":"#);
                write_json_str(out, detail);
            }
            E::TurnRefused { hook, reason, continuation, continuations_left } => {
                out.extend_from_slice(br#","type":"turn_refused","hook":"#);
                write_json_str(out, hook);
                out.extend_from_slice(br#","reason":"#);
                write_json_str(out, reason);
                out.extend_from_slice(br#","continuation":"#);
                write_u64(out, *continuation as u64);
                out.extend_from_slice(br#","continuations_left":"#);
                write_u64(out, *continuations_left as u64);
            }
            E::TurnVerified { hooks } => {
                out.extend_from_slice(br#","type":"turn_verified","hooks":"#);
                write_str_vec(out, hooks);
            }
            E::SteerAccepted { text } => {
                out.extend_from_slice(br#","type":"steer_accepted","text":"#);
                write_json_str(out, text);
            }
            E::SteerBlocked { text, reason } => {
                out.extend_from_slice(br#","type":"steer_blocked","text":"#);
                write_json_str(out, text);
                out.extend_from_slice(br#","reason":"#);
                write_json_str(out, reason);
            }
            E::Done { stop_reason } => {
                out.extend_from_slice(br#","type":"done","stop_reason":"#);
                write_json_str(out, stop_reason);
            }
            E::Error { message } => {
                out.extend_from_slice(br#","type":"error","message":"#);
                write_json_str(out, message);
            }
        }
        out.push(b'}');
        Ok(())
    }

    // Direct serialization preserves declaration key order for openmax-stdio wire compatibility.
    pub fn to_json_line(&self) -> serde_json::Result<String> {
        let mut buf = Vec::new();
        self.write_json_line(&mut buf)?;
        Ok(String::from_utf8(buf).expect("write_json_line emits valid UTF-8"))
    }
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

    #[test]
    fn write_json_line_matches_serde_flatten_byte_for_byte_for_all_variants() {
        #[derive(Serialize)]
        struct RefEnvelope<'a> {
            session_id: &'a str,
            #[serde(flatten)]
            event: &'a AgentEvent,
        }
        use AgentEvent as E;
        let all_events: Vec<AgentEvent> = vec![
            E::Token { text: "hello \"world\" \\ \n\t\r\x08\x0c\x00\x1f\x7f … ✓ ❯ café 🦀".into() },
            E::Thinking { text: "step 1\u{2028}\u{2029}\u{0080}".into() },
            E::MessageDone { text: String::new() },
            E::Budget { used_tokens: 0, context_tokens: usize::MAX },
            E::Usage { prompt_tokens: 100, completion_tokens: 20, cached_tokens: None },
            E::Usage { prompt_tokens: u64::MAX, completion_tokens: 9, cached_tokens: Some(10) },
            E::ToolStart { call_id: "c1".into(), name: "edit_file".into(), args: json!({"path": "a/b.rs", "n": [1, true, null, "x\"y"]}) },
            E::ToolEnd { call_id: "c1".into(), ok: true, output: "ok\nline2".into(), duration_ms: Some(99) },
            E::ToolEnd { call_id: "c2".into(), ok: false, output: "err".into(), duration_ms: None },
            E::ToolProgress { call_id: "c1".into(), line: "compiling…".into(), lines: 100 },
            E::HarnessNote { call_id: String::new(), text: "note".into() },
            E::Retry { attempt: 1, max_attempts: 3, reason: "429".into() },
            E::Diff { call_id: "c1".into(), path: "a.rs".into(), diff: "+a\n-b".into(), added: 1, removed: 1 },
            E::ApprovalRequest {
                approval_id: "a1".into(), name: "bash".into(), summary: "s".into(), detail: "d".into(),
                reason: "r".into(), source_path: String::new(), source_sha: String::new(), env: vec![],
            },
            E::ApprovalRequest {
                approval_id: "a2".into(), name: "bash".into(), summary: "s".into(), detail: "d".into(),
                reason: "r".into(), source_path: "p".into(), source_sha: "sha".into(), env: vec!["K=1".into(), "V=\"2\"".into()],
            },
            E::ApprovalSettled { approval_id: "a1".into(), outcome: "approved".into() },
            E::Refrozen { tools: 7, skills: 2, changes: vec!["a".into(), "b".into()], runs: vec![("skip".into(), "me".into())] },
            E::Compacted { tokens_before: 1000, tokens_after: 200, compacted_messages: 15 },
            E::CompactionSkipped { reason: "small".into() },
            E::SchemasOverBudget { schema_tokens: 5000, budget_tokens: 4000 },
            E::HookFailed { hook: "lint".into(), event: "stop".into(), detail: "exit 1".into() },
            E::TurnRefused { hook: "check".into(), reason: "fail".into(), continuation: 1, continuations_left: 2 },
            E::TurnVerified { hooks: vec!["h1".into(), "h2".into()] },
            E::SteerAccepted { text: "go".into() },
            E::SteerBlocked { text: "go".into(), reason: "busy".into() },
            E::Done { stop_reason: "stop".into() },
            E::Error { message: "boom".into() },
        ];
        let mut streamed = Vec::new();
        let mut expected_stream = String::new();
        for ev in all_events {
            let envelope = AgentEventEnvelope { session_id: "s-\"1\"\\\n…".into(), event: ev };
            let reference = serde_json::to_string(&RefEnvelope { session_id: &envelope.session_id, event: &envelope.event }).unwrap();
            let manual_ser = serde_json::to_string(&envelope).unwrap();
            let direct = envelope.to_json_line().unwrap();
            let mut buf = Vec::new();
            envelope.write_json_line(&mut buf).unwrap();
            let written = String::from_utf8(buf).unwrap();
            assert_eq!(written, reference, "write_json_line mismatch");
            assert_eq!(direct, reference, "to_json_line mismatch");
            assert_eq!(manual_ser, reference, "manual Serialize mismatch");
            envelope.write_json_line(&mut streamed).unwrap();
            streamed.push(b'\n');
            expected_stream.push_str(&reference);
            expected_stream.push('\n');
        }
        assert_eq!(String::from_utf8(streamed).unwrap(), expected_stream);

        // Exhaustive ASCII byte 0x00..=0x7F escaping parity with serde_json.
        let all_ascii: String = (0u8..=0x7F).map(char::from).collect();
        let mut esc_buf = Vec::new();
        write_json_str(&mut esc_buf, &all_ascii);
        assert_eq!(String::from_utf8(esc_buf).unwrap(), serde_json::to_string(&all_ascii).unwrap());
    }

    #[test]
    fn hash_bytes_full_coverage_and_single_byte_avalanche() {
        let seed = 0x517c_c1b7_2722_0a95u64;
        // Every stripe/chunk/tail boundary length: flipping any single byte changes the hash.
        for len in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 31, 32, 33, 40, 63, 64, 65, 95, 96, 127, 128, 257] {
            let base: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(73) ^ 0x5a) as u8).collect();
            let h0 = hash_bytes(seed, &base);
            let mut total_bits = 0u64;
            for pos in 0..len {
                for mask in [0x01u8, 0x80u8] {
                    let mut flipped = base.clone();
                    flipped[pos] ^= mask;
                    let h1 = hash_bytes(seed, &flipped);
                    assert_ne!(h1, h0, "collision on len={len} pos={pos} mask={mask:#x}");
                    total_bits += u64::from((h0 ^ h1).count_ones());
                }
            }
            if len == 257 {
                let mean = total_bits as f64 / (len as f64 * 2.0);
                assert!((24.0..=40.0).contains(&mean), "weak avalanche mean={mean:.2} bits");
            }
        }
        // Swapping 8-byte words or 16-byte lanes inside a 64-byte stripe changes the hash.
        let mut stripe = [0u8; 64];
        for (i, b) in stripe.iter_mut().enumerate() { *b = i as u8 + 1; }
        let mut swap8 = stripe;
        swap8[0..8].copy_from_slice(&stripe[8..16]);
        swap8[8..16].copy_from_slice(&stripe[0..8]);
        assert_ne!(hash_bytes(seed, &stripe), hash_bytes(seed, &swap8));
        let mut swap16 = stripe;
        swap16[0..16].copy_from_slice(&stripe[16..32]);
        swap16[16..32].copy_from_slice(&stripe[0..16]);
        assert_ne!(hash_bytes(seed, &stripe), hash_bytes(seed, &swap16));
    }
}
