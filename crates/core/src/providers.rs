use crate::config::{ReasoningEffort, Settings};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
mod setup;
pub use setup::{edit_catalog, read_catalog};
pub(crate) use setup::{acquire_lock, save_private};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CompatFlags {
    #[serde(deserialize_with = "flag::<false, _>")]
    pub use_max_completion_tokens: bool,
    #[serde(deserialize_with = "flag::<true, _>")]
    pub send_stream_options: bool,
    #[serde(deserialize_with = "flag::<false, _>")]
    pub omit_temperature: bool,
    #[serde(deserialize_with = "flag::<false, _>")]
    pub prefer_reasoning_details: bool,
    #[serde(deserialize_with = "flag::<false, _>")]
    pub reports_cuts: bool,
    #[serde(deserialize_with = "flag::<false, _>")]
    pub parse_text_tool_calls: bool,
}
fn flag<'de, const OMITTED: bool, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(OMITTED))
}
impl Default for CompatFlags {
    fn default() -> Self {
        Self {
            use_max_completion_tokens: false,
            send_stream_options: true,
            omit_temperature: false,
            prefer_reasoning_details: false,
            reports_cuts: false,
            parse_text_tool_calls: false,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireApi {
    #[default]
    ChatCompletions,
    Responses,
    Anthropic,
}
impl WireApi {
    fn reports_cuts(self, base: &str, declared: bool) -> bool {
        let host = match self {
            Self::Responses => crate::chatgpt::API,
            Self::Anthropic => "https://api.anthropic.com",
            Self::ChatCompletions => return false,
        };
        declared || same_server(base, host)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context_tokens: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<Prices>,
}
pub(crate) const DEFAULT_CACHE_RATIO: f64 = 10.0;
pub(crate) const DEFAULT_OUTPUT_CACHE_RATIO: f64 = 40.0;
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_above: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_multiplier: Option<f64>,
}
impl Prices {
    pub(crate) fn is_valid(&self) -> bool {
        let fin = |v: f64, lo: f64| v.is_finite() && v >= lo;
        fin(self.input, 0.0)
            && self.cached_input.is_finite()
            && self.cached_input > 0.0
            && fin(self.output, 0.0)
            && self.cache_write.is_none_or(|c| fin(c, 0.0))
            && self.long_multiplier.is_none_or(|m| fin(m, 1.0))
    }
    pub(crate) fn new_input(&self) -> f64 {
        self.cache_write.unwrap_or(self.input)
    }
    pub(crate) fn cache_ratio(&self) -> f64 {
        if self.is_valid() { (self.new_input() / self.cached_input).max(1.0) } else { DEFAULT_CACHE_RATIO }
    }
    pub(crate) fn output_cache_ratio(&self) -> f64 {
        if self.is_valid() { (self.output / self.cached_input.max(1e-9)).clamp(1.0, 200.0) } else { DEFAULT_OUTPUT_CACHE_RATIO }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ApiKeyEnv {
    One(String),
    Many(Vec<String>),
}
fn api_key_env<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let raw = match Option::<ApiKeyEnv>::deserialize(d)? {
        Some(ApiKeyEnv::One(s)) => vec![s],
        Some(ApiKeyEnv::Many(v)) => v,
        None => Vec::new(),
    };
    Ok(raw.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}
#[derive(Clone, Debug, Deserialize)]
pub struct ProviderConfig {
    pub base_url: String,
    #[serde(default)]
    pub wire_api: WireApi,
    #[serde(default)]
    pub chatgpt_account: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default, deserialize_with = "api_key_env")]
    pub api_key_env: Vec<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub models: Vec<ProviderModel>,
    #[serde(default)]
    pub compat: CompatFlags,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}
#[derive(Clone, Debug, Default, Deserialize)]
struct ProvidersFile {
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
}
#[derive(Clone, Debug)]
pub struct ActiveEndpoint {
    pub wire_api: WireApi,
    pub chatgpt: Option<crate::chatgpt::Connection>,
    pub provider: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub model: String,
    pub context_tokens: usize,
    pub max_tokens: usize,
    pub reply_reserve: usize,
    pub reply_room: usize,
    pub reply_ceiling: usize,
    pub(crate) reports_cuts: bool,
    pub compaction_tokens: usize,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub compat: CompatFlags,
    pub idle_timeout_secs: Option<u64>,
    pub key_hint: Option<String>,
    pub image_input: bool,
    pub prices: Option<Prices>,
}

pub(crate) fn reply_limits(context: usize, max_tokens: usize) -> (usize, usize) {
    let limit = max_tokens.max(1).min(context.saturating_sub(2048).max(1));
    (limit, limit.min((context / 8).max(4096)))
}
pub(crate) const THOUGHT_LOOP_EVICT_TOKENS: usize = 49_152;
pub(crate) const THOUGHT_MAX_ASK: usize = 131_072;
pub(crate) fn is_soft_effort(effort: Option<ReasoningEffort>) -> bool {
    use ReasoningEffort as E;
    matches!(effort, Some(E::Low | E::Medium | E::High | E::XHigh | E::Max))
}
fn model_tail(model: &str) -> String {
    model.rsplit('/').next().unwrap_or_default().to_ascii_lowercase()
}
fn reasoning_step_down_floor_for(ctx: usize, model: &str, effort: Option<ReasoningEffort>, prefer_details: bool) -> usize {
    if ctx < 128_000 {
        return 0;
    }
    let m = model_tail(model);
    const PFX: &str = "gpt-5|gpt-6|glm-5|glm-4.5|glm-z|deepseek-r|deepseek-v3.2|deepseek-v4|claude-opus-4|claude-opus-5|claude-sonnet-4|claude-sonnet-5|claude-haiku-5|claude-fable|claude-mythos|grok-4|grok-3-mini|qwen3|qwen4|qwq|kimi-k2|gemini-2.5|gemini-3|gemini-4|o1-|o3-|o4-";
    let r = is_soft_effort(effort)
        || prefer_details
        || PFX.split('|').any(|p| m.starts_with(p))
        || matches!(m.as_str(), "o1" | "o3" | "o4")
        || m.contains("reasoner")
        || m.contains("thinking");
    usize::from(r) * 16_384
}
fn reply_asks(ctx: usize, s: &Settings, entry: Option<usize>, val: bool, rfloor: usize) -> (usize, usize, usize, usize) {
    let def = Settings::default().max_tokens;
    let (pinned, soft) = (s.max_tokens != def, is_soft_effort(s.reasoning_effort));
    let (base, reserve) = reply_limits(ctx, s.max_tokens.min(entry.unwrap_or(s.max_tokens)));
    let def_ceil = if soft { (def * 8).max(THOUGHT_MAX_ASK) } else { def * 4 };
    let cap = entry.unwrap_or(if val { (ctx / 4).max(def_ceil) } else { def_ceil });
    let ceil = if pinned { base } else { reply_limits(ctx, cap).0 };
    let ask = match (pinned, soft, s.reasoning_effort.is_none() && rfloor >= 16_384) {
        (false, true, _) => entry.map_or_else(|| ceil.min(65_536), |_| ceil),
        (false, false, true) => base.max(16_384).min(ceil),
        _ => base,
    };
    (ask, reserve, ceil.min(ask.saturating_mul(if !pinned && soft { 2 } else { 4 })), ceil)
}
pub(crate) fn is_limit_400(err: &str) -> bool {
    let lo = err.to_ascii_lowercase();
    "max_tokens|max_completion_tokens|max_output_tokens|output token|token limit|maximum|too large|exceed|at most|range|context|length"
        .split('|')
        .any(|k| lo.contains(k))
}
static STEPPED_DOWN_CEILINGS: OnceLock<Mutex<HashMap<(String, String), usize>>> = OnceLock::new();
pub(crate) fn remembered_ceiling(base_url: &str, model: &str) -> Option<usize> {
    STEPPED_DOWN_CEILINGS.get()?.lock().ok()?.get(&(base_url.to_string(), model.to_string())).copied()
}
fn remember_ceiling(base_url: &str, model: &str, cap: usize) {
    let mut g = crate::lock(STEPPED_DOWN_CEILINGS.get_or_init(Default::default));
    if g.len() >= 128 {
        g.clear();
    }
    let e = g.entry((base_url.to_string(), model.to_string())).or_insert(cap);
    *e = (*e).min(cap);
}
impl ActiveEndpoint {
    fn headroom(&self) -> usize {
        (self.context_tokens / 32).clamp(1024, 8192)
    }
    fn avail(&self, prompt: usize) -> usize {
        self.context_tokens.saturating_sub(self.headroom() + prompt)
    }
    pub(crate) fn tariff_cliff_tokens(&self) -> Option<usize> {
        self.prices.and_then(|p| p.long_above).filter(|&t| t > 28_000)
            .or_else(|| self.model.to_ascii_lowercase().contains("gpt-6").then_some(272_000))
    }
    pub(crate) fn reasoning_step_down_floor(&self) -> usize {
        reasoning_step_down_floor_for(self.context_tokens, &self.model, self.reasoning_effort, self.compat.prefer_reasoning_details)
    }
    pub(crate) fn reply_limit(&self, prompt: usize) -> usize {
        self.raised_limit(prompt, 0)
    }
    pub(crate) fn raised_limit(&self, prompt: usize, raise: u32) -> usize {
        let ask = self.max_tokens.saturating_mul(1usize.checked_shl(raise).unwrap_or(usize::MAX))
            .min(self.reply_ceiling).max(self.max_tokens);
        self.avail(prompt).clamp(self.reply_reserve, ask)
    }
    pub(crate) fn reply_room(&self, prompt: usize) -> usize {
        self.avail(prompt).clamp(self.reply_limit(prompt), self.reply_room.max(self.max_tokens))
    }
    pub(crate) fn keeps_base_ask(&self) -> bool {
        is_soft_effort(self.reasoning_effort) && self.reply_ceiling > self.max_tokens
    }
    pub(crate) fn turn_ceiling(&self, resets: u32, pre_edit: bool) -> usize {
        crate::compaction::turn_ceiling(self.compaction_tokens, self.context_tokens, resets, pre_edit)
    }
    pub(crate) fn step_down_half(&mut self, limit: usize, bound: &mut usize) -> bool {
        let r = self.reasoning_step_down_floor();
        let (soft, hard) = (self.reply_reserve.max(r), self.reply_reserve.max(r.min(8_192)));
        let half = (limit / 2).max(if limit > soft { soft } else { hard });
        if limit < 16_384 || limit <= hard || half >= limit {
            return false;
        }
        for v in [&mut self.max_tokens, &mut self.reply_ceiling, &mut self.reply_room, bound] {
            *v = (*v).min(half);
        }
        remember_ceiling(&self.base_url, &self.model, half);
        true
    }
}
#[derive(Default)]
pub(crate) struct CutState {
    pub cuts: usize,
    pub total_cuts: usize,
    pub thought_cuts: usize,
    pub thought_tokens: usize,
    pub thought_evictions: usize,
    pub stalled: usize,
    pub raise: u32,
    pub base_raise: u32,
    pub floor: usize,
}
impl CutState {
    pub fn on_cut(&mut self) {
        self.total_cuts += 1;
    }
    fn is_thought_loop(&self, ceiling: usize) -> bool {
        self.thought_cuts >= 2 && self.thought_tokens >= ceiling.clamp(1, THOUGHT_LOOP_EVICT_TOKENS)
    }
    pub fn note_thought_cut(&mut self, pure_thought: bool, limit: usize, ceiling: usize) -> bool {
        if pure_thought {
            self.thought_cuts += 1;
            self.thought_tokens = self.thought_tokens.saturating_add(limit);
            self.thought_evictions += usize::from(self.is_thought_loop(ceiling));
        } else {
            self.thought_cuts = 0;
            self.thought_tokens = 0;
            self.thought_evictions = 0;
        }
        self.is_thought_loop(ceiling)
    }
    pub fn on_uncut(&mut self, no_room: bool, keeps_base: bool) {
        let next = u32::from(self.total_cuts >= 2)
            .max(u32::from(!keeps_base && (self.cuts > 1 || self.total_cuts >= 3)) * 2);
        let base_raise = if no_room { 0 } else { self.base_raise.max(self.raise).max(next) };
        *self = Self { total_cuts: self.total_cuts, base_raise, raise: base_raise, ..Self::default() };
    }
    pub(crate) fn advance(&mut self, ep: &ActiveEndpoint, p: usize, capped: bool, th: bool, no_room: bool, kept: bool) -> Option<u32> {
        let (keeps, evicted, ceil) = (ep.keeps_base_ask(), self.is_thought_loop(ep.reply_ceiling), ep.reply_ceiling);
        let cap = th && keeps;
        let lim = if cap { ep.max_tokens.saturating_mul(8).min(THOUGHT_MAX_ASK).min(ceil) } else { usize::MAX };
        if capped && cap {
            let top = (0..=3u32).rfind(|&r| ep.max_tokens.saturating_mul(1 << r).min(ceil) <= lim);
            self.raise = self.raise.min(top.unwrap_or(0));
        }
        let jump_ok = self.raise == 0 && if keeps { self.cuts >= 1 } else { self.cuts > 1 };
        let jump = usize::from(jump_ok) * ep.reply_room(p).min(lim).saturating_sub(1);
        let min = ep.raised_limit(p, self.raise).max(if th { 0 } else { self.floor }).max(jump);
        let allow = capped && !no_room && (self.cuts > 1 || (self.cuts >= 1 && keeps) || self.base_raise > 0 || (self.floor > 0 && !th));
        let up = allow.then(|| (self.raise + 1..self.raise + 32).find(|&r| (min + 1..=lim).contains(&ep.raised_limit(p, r)))).flatten();
        self.raise = up.unwrap_or(self.raise);
        let stalled = if cap && kept && self.thought_cuts > 0 {
            self.thought_evictions > 1 || (!evicted && up.is_none() && self.cuts > 3)
        } else {
            up.is_none() && self.cuts > 1
        };
        self.stalled += usize::from(capped && stalled);
        up
    }
    pub fn on_refused(&mut self) {
        (self.raise, self.base_raise) = (0, 0);
    }
    pub fn step_down(&mut self, ep: &mut ActiveEndpoint, prompt: usize, limit: usize, accepted: usize) -> Option<usize> {
        let lower = (self.raise > 1).then(|| ep.raised_limit(prompt, self.raise - 1))?;
        let lo = accepted.max(ep.reply_limit(prompt));
        (lower < limit && lower > lo && lower >= ep.reasoning_step_down_floor()).then(|| {
            self.raise -= 1;
            self.base_raise = self.base_raise.min(self.raise);
            ep.reply_ceiling = ep.reply_ceiling.min(lower);
            ep.reply_room = ep.reply_room.min(lower);
            lower
        })
    }
}

pub fn providers_path(data_dir: &Path) -> PathBuf {
    data_dir.join("providers.json")
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvidersStatus {
    pub count: usize,
    pub names: Vec<String>,
    pub parse_error: Option<String>,
    pub content_hash: Option<u64>,
}
type ProvEntry = Result<BTreeMap<String, ProviderConfig>, String>;
static PROVIDERS_CACHE: OnceLock<crate::util::StatCachedJson<ProvEntry>> = OnceLock::new();
fn pcache() -> &'static crate::util::StatCachedJson<ProvEntry> {
    PROVIDERS_CACHE.get_or_init(|| crate::util::StatCachedJson::new(16, 16 * 1024 * 1024))
}
pub fn invalidate_providers_cache() {
    if let Some(c) = PROVIDERS_CACHE.get() {
        c.clear();
    }
}
fn parse_providers_file(text: &str) -> Result<BTreeMap<String, ProviderConfig>, String> {
    let mut map = serde_json::from_str::<ProvidersFile>(text).map_err(|e| e.to_string())?.providers;
    for p in map.values_mut() {
        p.base_url = p.base_url.trim().to_string();
    }
    Ok(map)
}
fn load_entry(data_dir: &Path) -> Option<(Arc<ProvEntry>, u64)> {
    let parse = |b: &[u8]| Ok(std::str::from_utf8(b).map_err(|e| e.to_string()).and_then(parse_providers_file));
    let (entry, sha) = pcache().load_with(&providers_path(data_dir), parse).ok()??;
    Some((entry, u64::from_le_bytes(sha[..8].try_into().unwrap())))
}
pub fn load_providers(data_dir: &Path) -> BTreeMap<String, ProviderConfig> {
    load_entry(data_dir).and_then(|(e, _)| (*e).as_ref().ok().cloned()).unwrap_or_default()
}
pub fn providers_status(data_dir: &Path) -> ProvidersStatus {
    let Some((entry, hash)) = load_entry(data_dir) else { return ProvidersStatus::default() };
    match entry.as_ref() {
        Ok(m) => ProvidersStatus { count: m.len(), names: m.keys().cloned().collect(), parse_error: None, content_hash: Some(hash) },
        Err(e) => ProvidersStatus { parse_error: Some(e.clone()), content_hash: Some(hash), ..Default::default() },
    }
}
pub(crate) fn check_file(path: &Path) -> Option<Result<(usize, Vec<String>), String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Some(check_providers_text(&t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(format!("cannot read: {e}"))),
    }
}
fn check_providers_text(text: &str) -> Result<(usize, Vec<String>), String> {
    let file = serde_json::from_str::<ProvidersFile>(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let raw: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let trimmed = |what: &str, s: &str, empty: &str| {
        if s.trim().is_empty() {
            Err(empty.into())
        } else if s != s.trim() {
            Err(format!("{what} '{s}' cannot have surrounding whitespace"))
        } else {
            Ok(())
        }
    };
    for (n, p) in &file.providers {
        trimmed("provider name", n, "provider name cannot be empty")?;
        if p.chatgpt_account.is_some() {
            let extra = p.api_key.is_some() || !raw["providers"][n]["api_key_env"].is_null() || !p.headers.is_empty();
            validate_chatgpt(&p.base_url, p.wire_api, extra)?;
        }
        let u = p.base_url.trim();
        if u.is_empty() {
            return Err(format!("provider '{n}' has an empty base_url"));
        }
        let url = reqwest::Url::parse(u).map_err(|e| format!("provider '{n}' has an invalid base_url: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("provider '{n}' base_url must use http or https"));
        }
        if p.idle_timeout_secs == Some(0) {
            return Err(format!("provider '{n}' has zero idle_timeout_secs"));
        }
        for (h, v) in &p.headers {
            reqwest::header::HeaderName::from_bytes(h.as_bytes()).map_err(|_| format!("provider '{n}' has an invalid header name '{h}'"))?;
            reqwest::header::HeaderValue::from_str(v).map_err(|_| format!("provider '{n}' header '{h}' has an invalid value"))?;
        }
        for m in &p.models {
            let id = &m.id;
            trimmed(&format!("provider '{n}' model id"), id, &format!("provider '{n}' contains a model with an empty id"))?;
            for (k, v) in [("context_tokens", m.context_tokens), ("max_tokens", m.max_tokens)] {
                if v == Some(0) {
                    return Err(format!("provider '{n}' model '{id}' has zero {k}"));
                }
            }
        }
    }
    Ok((file.providers.len(), unknown_key_warnings(&raw)))
}
fn unknown_key_warnings(val: &serde_json::Value) -> Vec<String> {
    use serde_json::{Map, Value};
    let mut out = Vec::new();
    let Some(top) = val.as_object() else { return out };
    let mut chk = |obj: Option<&Map<String, Value>>, known: &str, place: &str| {
        for k in obj.into_iter().flat_map(Map::keys).filter(|k| !known.split('|').any(|n| n == *k)) {
            let h = known.split('|').find(|n| crate::doctor::near(n, k))
                .map_or(String::new(), |n| format!(", did you mean '{n}'"));
            out.push(format!("unknown key '{k}' {place} configures nothing{h}"));
        }
    };
    const K: [&str; 4] = [
        "base_url|api_key|api_key_env|headers|models|compat|idle_timeout_secs|wire_api|chatgpt_account",
        "use_max_completion_tokens|send_stream_options|omit_temperature|prefer_reasoning_details|reports_cuts|parse_text_tool_calls",
        "id|name|context_tokens|max_tokens|compaction_tokens|image_input|prices",
        "input|cached_input|output|cache_write|long_above|long_multiplier",
    ];
    chk(Some(top), "providers", "at the top level");
    for (name, p) in top.get("providers").and_then(Value::as_object).into_iter().flatten() {
        let Some(p) = p.as_object() else { continue };
        chk(Some(p), K[0], &format!("in provider '{name}'"));
        chk(p.get("compat").and_then(Value::as_object), K[1], &format!("in provider '{name}' compat"));
        for m in p.get("models").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            let id = m.get("id").and_then(Value::as_str).unwrap_or("?");
            chk(Some(m), K[2], &format!("in provider '{name}' model '{id}'"));
            chk(m.get("prices").and_then(Value::as_object), K[3], &format!("in provider '{name}' model '{id}' prices"));
        }
    }
    out
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    MissingEndpoint,
    MissingModel,
    MissingContextTokens,
    Unconfigured { endpoint: bool, model: bool, context_tokens: bool, provider: bool },
    UnknownProvider(String),
    InvalidProvidersFile(String),
    Authentication(String),
    ReasoningEffort(String),
}
const CONNECT: &str = "connect a provider with /login in a session or openmax --login from a shell, or choose a connected one with /model";
impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authentication(m) | Self::ReasoningEffort(m) => f.write_str(m),
            Self::MissingEndpoint => write!(f, "no model endpoint configured: {CONNECT}; or pass --base-url or set base_url in ~/.openmax/settings.json"),
            Self::MissingModel => write!(f, "no model configured: pass --model or set model in ~/.openmax/settings.json"),
            Self::MissingContextTokens => write!(f, "no context window configured: pass --context-tokens or set context_tokens in ~/.openmax/settings.json (read at launch; restart after editing) or in the model's entry in ~/.openmax/providers.json (hot) to what the endpoint actually serves; nothing is queried from the server"),
            Self::Unconfigured { endpoint, model, context_tokens, provider } => {
                let (mut what, mut cmd) = (Vec::new(), vec!["openmax"]);
                for (on, w, a) in [
                    (*endpoint, Some("endpoint"), "--base-url URL"),
                    (*model, Some("model"), "--model MODEL"),
                    (*endpoint, None, "--api-key '$MY_API_KEY'"),
                    (*context_tokens, Some("context window"), "--context-tokens TOKENS"),
                ] {
                    if on {
                        what.extend(w);
                        cmd.push(a);
                    }
                }
                writeln!(f, "no {} configured: {CONNECT}.", join_list(&what, "or"))?;
                write!(f, "To set it by hand, start openmax with your server's values for the capitals, which are written to ~/.openmax/settings.json where it leaves them unset:\n  {}", cmd.join(" "))?;
                if *endpoint {
                    write!(f, "\nPass --api-key only for a server that checks one; '$NAME' reads that environment variable when a request is sent.")?;
                }
                if *provider {
                    write!(f, "\nA model's context_tokens can instead go in its entry in ~/.openmax/providers.json, which is read hot.")?;
                }
                Ok(())
            }
            Self::UnknownProvider(n) => write!(f, "unknown provider '{n}': add it to ~/.openmax/providers.json or clear settings.provider"),
            Self::InvalidProvidersFile(e) => write!(f, "~/.openmax/providers.json is invalid JSON: {e} — every provider is unavailable until it parses; fix the file (openmax --check names problems) or clear settings.provider"),
        }
    }
}
fn join_list(items: &[&str], last: &str) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [head @ .., tail] => format!("{} {last} {tail}", head.join(", ")),
    }
}
pub fn resolve(settings: &Settings, data_dir: &Path) -> Result<ActiveEndpoint, ResolveError> {
    let ep = resolve_endpoint(settings, data_dir)?;
    crate::tools::IMAGE_INPUT.store(ep.image_input, std::sync::atomic::Ordering::Relaxed);
    Ok(ep)
}
pub fn resolve_endpoint(settings: &Settings, data_dir: &Path) -> Result<ActiveEndpoint, ResolveError> {
    let entry = load_entry(data_dir);
    let provider = settings.provider.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let model = settings.model.trim();
    let p = match &provider {
        Some(name) => match entry.as_ref().map(|(e, _)| e.as_ref()) {
            Some(Ok(map)) => Some(map.get(name).ok_or_else(|| ResolveError::UnknownProvider(name.clone()))?),
            Some(Err(e)) => return Err(ResolveError::InvalidProvidersFile(e.clone())),
            None => return Err(ResolveError::UnknownProvider(name.clone())),
        },
        None => None,
    };
    let chatgpt = match p.and_then(|p| p.chatgpt_account.as_deref().map(|a| (p, a))) {
        Some((p, acct)) => {
            let extra = p.api_key.is_some() || !p.api_key_env.is_empty() || !p.headers.is_empty();
            validate_chatgpt(&p.base_url, p.wire_api, extra).map_err(ResolveError::Authentication)?;
            Some(crate::chatgpt::connection(data_dir, acct).map_err(ResolveError::Authentication)?)
        }
        None => None,
    };
    let (base, wire_api) = p.map_or((settings.base_url.trim(), WireApi::ChatCompletions), |p| (p.base_url.trim(), p.wire_api));
    if p.is_some() && base.is_empty() {
        return Err(ResolveError::MissingEndpoint);
    }
    validate_reasoning_effort(base, wire_api, model, settings.reasoning_effort).map_err(ResolveError::ReasoningEffort)?;
    let no_ctx = settings.context_tokens.is_none() && p.is_none_or(|p| p.models.iter().all(|m| m.context_tokens.is_none()));
    match [base.is_empty(), model.is_empty(), no_ctx] {
        m @ ([true, true, _] | [true, _, true] | [_, true, true]) => {
            return Err(ResolveError::Unconfigured { endpoint: m[0], model: m[1], context_tokens: m[2], provider: p.is_some() });
        }
        [true, false, false] => return Err(ResolveError::MissingEndpoint),
        [false, true, false] => return Err(ResolveError::MissingModel),
        _ => {}
    }
    let (api_key, key_hint) = if chatgpt.is_some() {
        (None, None)
    } else if let Some(k) = p.and_then(|p| provider_key(p.api_key.as_deref(), &p.api_key_env)) {
        (Some(k), None)
    } else {
        match (settings_key(settings.api_key.as_deref()), p) {
            (Some(_), Some(p)) if !same_server(base, &settings.base_url) => {
                (None, Some(withheld_key_hint(provider.as_deref().unwrap(), p)))
            }
            (k, _) => (k, None),
        }
    };
    let me = p.and_then(|p| p.models.iter().find(|m| m.id == model));
    let compat = p.map_or_else(CompatFlags::default, |p| p.compat.clone());
    let ctx = me.and_then(|m| m.context_tokens).or(settings.context_tokens).ok_or(ResolveError::MissingContextTokens)?.max(1);
    let reports_cuts = p.is_some() && chatgpt.is_none() && wire_api.reports_cuts(base, compat.reports_cuts);
    let rfloor = reasoning_step_down_floor_for(ctx, model, settings.reasoning_effort, compat.prefer_reasoning_details);
    let (mut max_tokens, reply_reserve, mut reply_room, mut reply_ceiling) =
        reply_asks(ctx, settings, me.and_then(|m| m.max_tokens), reports_cuts, rfloor);
    if let Some(c) = remembered_ceiling(base, model).map(|c| c.max(reply_reserve.max(rfloor.min(8_192)))) {
        (max_tokens, reply_room, reply_ceiling) = (max_tokens.min(c), reply_room.min(c), reply_ceiling.min(c));
    }
    Ok(ActiveEndpoint {
        wire_api,
        chatgpt,
        provider,
        base_url: base.to_string(),
        api_key,
        headers: p.map_or_else(Vec::new, |p| expand_headers(&p.headers)),
        model: model.to_string(),
        context_tokens: ctx,
        max_tokens,
        reply_reserve,
        reply_room,
        reply_ceiling,
        reports_cuts,
        compaction_tokens: settings.compaction_tokens.or_else(|| me.and_then(|m| m.compaction_tokens)).unwrap_or_else(|| ctx.saturating_mul(4) / 5),
        temperature: (!compat.omit_temperature).then_some(settings.temperature).flatten(),
        reasoning_effort: settings.reasoning_effort,
        compat,
        idle_timeout_secs: p.and_then(|p| p.idle_timeout_secs),
        key_hint,
        image_input: settings.image_input.unwrap_or(me.is_some_and(|m| m.image_input)),
        prices: me.and_then(|m| m.prices),
    })
}
pub const CACHE_ROUTES: &[(&str, &str, &str)] = &[
    ("api.x.ai", "grok-", "x-grok-conv-id"),
    ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key"),
];
pub(crate) fn is_modal_or_deepseek_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    "modal.run|modal.direct|modal.com|deepseek.com"
        .split('|')
        .any(|d| h == d || h.strip_suffix(d).is_some_and(|p| p.ends_with('.')))
}
pub(crate) fn cache_route_header(base: &str, model: &str) -> Option<&'static str> {
    if let Some((.., name)) = CACHE_ROUTES.iter().find(|(h, p, _)| serves(base, model, h, p)) {
        return Some(*name);
    }
    let m = model.to_ascii_lowercase();
    let is_ds = m.starts_with("deepseek/deepseek-") || m.starts_with("deepseek-");
    (is_ds && url_host(base).is_some_and(|h| is_modal_or_deepseek_host(&h))).then_some("modal-routing-affinity-key")
}
pub const CACHE_MARKS: &[(&str, &str)] = &[("openrouter.ai", "anthropic/"), ("openrouter.ai", "google/gemini-")];
pub const TOOLS_FIELD: &[(&str, &str)] = &[("api.x.ai", "grok-")];
pub(crate) fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim()).ok()?.host_str().map(str::to_owned)
}
pub(crate) fn is_loopback_host(host: &str, any: bool) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(|i| i.to_canonical().is_loopback() || (any && i.to_canonical().is_unspecified()))
}
pub const EFFORT_UPDATES: &[(WireApi, &str)] = &[
    (WireApi::Responses, "gpt-6"), (WireApi::Anthropic, "claude-opus-5"), (WireApi::Anthropic, "claude-sonnet-5-5"),
    (WireApi::Anthropic, "claude-haiku-5-5"), (WireApi::Anthropic, "claude-fable-5-1"), (WireApi::Anthropic, "claude-mythos-5-1"),
];
pub const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";
pub(crate) fn route_supports_effort_updates(wire: WireApi, model: &str, chatgpt: bool) -> bool {
    let m = model_tail(model);
    !chatgpt && EFFORT_UPDATES.iter().any(|(w, p)| *w == wire && m.starts_with(p))
}
pub(crate) fn route_supports_text_verbosity(model: &str) -> bool {
    let m = model_tail(model);
    m.starts_with("gpt-5") || m.starts_with("gpt-6")
}
pub const EFFORT_LEVELS: &[(&str, &str, &[&str])] = &[("api.x.ai", "grok-4.", &["default", "low", "medium", "high", "xhigh"])];
pub fn effort_levels(base: &str, wire: WireApi, model: &str) -> &'static [&'static str] {
    match EFFORT_LEVELS.iter().find(|(h, p, _)| serves(base, model, h, p)) {
        Some((.., levels)) => levels,
        None if wire == WireApi::Anthropic => &["default", "low", "medium", "high", "xhigh", "max"],
        None if url_host(base).as_deref() == Some("api.anthropic.com") => &["default"],
        None => &ReasoningEffort::LEVELS,
    }
}
pub fn validate_reasoning_effort(base: &str, wire: WireApi, model: &str, effort: Option<ReasoningEffort>) -> Result<(), String> {
    let levels = effort_levels(base, wire, model);
    match effort.map(ReasoningEffort::as_str) {
        Some(_) if levels == ["default"] => Err("this endpoint ignores reasoning effort; choose /effort default or --effort default".into()),
        Some(l) if !levels.contains(&l) => Err(format!("this endpoint does not take reasoning effort {l}; choose {}", join_list(levels, "or"))),
        _ => Ok(()),
    }
}
pub(crate) fn serves(base: &str, model: &str, host: &str, prefix: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let tail = if prefix.contains('/') { m.as_str() } else { m.rsplit('/').next().unwrap_or_default() };
    (!host.is_empty() && url_host(base).as_deref() == Some(host)) || tail.starts_with(prefix)
}
fn validate_chatgpt(base: &str, wire: WireApi, extra: bool) -> Result<(), String> {
    if base != crate::chatgpt::API || wire != WireApi::Responses || extra {
        return Err("ChatGPT requires wire_api responses, base_url https://api.openai.com/v1, and no api_key, api_key_env or headers".into());
    }
    Ok(())
}
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}
fn provider_key(key: Option<&str>, env: &[impl AsRef<str>]) -> Option<String> {
    key.and_then(expand_secret).or_else(|| env.iter().find_map(|n| env_nonempty(n.as_ref())))
}
fn settings_key(key: Option<&str>) -> Option<String> {
    provider_key(key, &["OPENMAX_API_KEY"])
}
fn push_url_creds(found: &mut Vec<(String, String)>, label: &str, raw_url: &str) {
    if !raw_url.contains('@') {
        return;
    }
    let Ok(u) = reqwest::Url::parse(raw_url.trim()) else {
        return;
    };
    let user = u.username();
    if let Some(pass) = u.password() {
        if !pass.is_empty() {
            found.push((format!("{label} password"), pass.into()));
        }
        if !user.is_empty() {
            found.push((format!("{label} username"), user.into()));
            if !pass.is_empty() {
                found.push((format!("{label} userinfo"), format!("{user}:{pass}")));
            }
        }
    } else if !user.is_empty() {
        found.push((format!("{label} username"), user.into()));
    }
}
pub(crate) fn credentials(settings_api_key: Option<&str>, data_dir: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = std::env::vars_os()
        .filter_map(|(n, v)| Some((n.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(n, _)| secret_name(n))
        .collect();
    found.extend(settings_key(settings_api_key).map(|k| ("settings api_key".into(), k)));
    if let Ok(Some((entry, _))) = crate::config::load_cached(data_dir) {
        if let Ok(disk) = entry.as_ref() {
            found.extend(
                disk.api_key
                    .as_deref()
                    .and_then(expand_secret)
                    .map(|k| ("settings api_key".into(), k)),
            );
            push_url_creds(&mut found, "settings base_url", &disk.base_url);
        }
    }
    found.extend(crate::chatgpt::stored_tokens(data_dir));
    if let Some((e, _)) = load_entry(data_dir) {
        for (name, p) in e.iter().flatten() {
            found.extend(p.api_key.as_deref().and_then(expand_secret).map(|k| (format!("provider {name} api_key"), k)));
            found.extend(p.api_key_env.iter().filter_map(|v| Some((v.clone(), std::env::var(v).ok()?))));
            push_url_creds(&mut found, &format!("provider {name} base_url"), &p.base_url);
            for (h, v) in expand_headers(&p.headers) {
                let lbl = format!("provider {name} header {h}");
                if let Some((_, tok)) = v.split_once(' ') {
                    found.push((lbl.clone(), tok.into()));
                }
                found.push((lbl, v));
            }
        }
    }
    found
}
fn secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    matches!(up.as_str(), "PASSWORD" | "TOKEN" | "SECRET")
        || "API_KEY|APIKEY|ACCESS_KEY|SECRET_KEY|PRIVATE_KEY|PGPASSWORD|_TOKEN|_SECRET|_PASSWORD"
            .split('|')
            .any(|e| up.ends_with(e))
}
pub(crate) struct Redactor {
    raw: Vec<(String, String)>,
    entries: Vec<(String, String)>,
    regex: Option<regex::bytes::Regex>,
}
impl Redactor {
    pub(crate) fn new(raw: Vec<(String, String)>) -> Self {
        let mut pairs: Vec<_> = raw.iter().flat_map(|(l, v)| {
            std::iter::once(v.trim())
                .chain(v.split(['\n', '\r']).map(str::trim))
                .filter(|p| p.len() >= 12)
                .map(move |p| (l.as_str(), p))
        }).collect();
        pairs.sort_by_key(|(_, p)| std::cmp::Reverse(p.len()));
        let mut seen = std::collections::HashSet::with_capacity(pairs.len());
        let entries: Vec<_> = pairs.into_iter().filter(|(_, p)| seen.insert(*p))
            .map(|(l, p)| (p.to_owned(), format!("[redacted {}]", crate::text::one_line(l)))).collect();
        let pat = entries.iter().map(|(s, _)| regex::escape(s)).collect::<Vec<_>>().join("|");
        let regex = (!pat.is_empty())
            .then(|| regex::bytes::RegexBuilder::new(&pat).unicode(false).build().ok())
            .flatten();
        Self { raw, entries, regex }
    }
    pub(crate) fn credentials_vec(&self) -> Vec<(String, String)> {
        self.raw.clone()
    }
    pub(crate) fn redact<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        if self.entries.is_empty()
            || text.len() < 12
            || self.regex.as_ref().is_some_and(|re| !re.is_match(text.as_bytes()))
        {
            return text.into();
        }
        self.entries
            .iter()
            .fold(None::<String>, |out, (s, r)| {
                let cur = out.as_deref().unwrap_or(text);
                cur.contains(s.as_str()).then(|| cur.replace(s.as_str(), r)).or(out)
            })
            .map_or_else(|| text.into(), Into::into)
    }
}
static REDACTOR_CACHE: OnceLock<Mutex<Vec<Arc<Redactor>>>> = OnceLock::new();
pub(crate) fn redact<'a>(text: &'a str, found: &[(String, String)]) -> std::borrow::Cow<'a, str> {
    if found.is_empty() || text.len() < 12 {
        return text.into();
    }
    let redactor = {
        let mut cache = crate::lock(REDACTOR_CACHE.get_or_init(Default::default));
        if let Some(hit) = cache.iter().find(|r| r.raw.as_slice() == found) {
            Arc::clone(hit)
        } else {
            let r = Arc::new(Redactor::new(found.to_vec()));
            if cache.len() >= 4 {
                cache.remove(0);
            }
            cache.push(Arc::clone(&r));
            r
        }
    };
    redactor.redact(text)
}
pub(crate) fn same_server(a: &str, b: &str) -> bool {
    let o = |u: &str| reqwest::Url::parse(u.trim()).ok().map(|u| u.origin());
    o(a).is_some_and(|x| x.is_tuple() && o(b) == Some(x))
}
fn withheld_key_hint(name: &str, p: &ProviderConfig) -> String {
    let fix = match p.api_key_env.first() {
        Some(v) => format!("export {v}, which provider '{name}' reads its key from"),
        None => format!("give provider '{name}' its own key with api_key_env in ~/.openmax/providers.json"),
    };
    format!(" (the key in settings.json or OPENMAX_API_KEY was not sent: it goes only to the server settings.base_url names, by scheme, host, and port; {fix})")
}
pub(crate) fn expand_secret(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        None
    } else if let Some(rest) = s.strip_prefix("$$") {
        Some(format!("${rest}"))
    } else if let Some(n) = s.strip_prefix('$').map(str::trim) {
        (!n.is_empty()).then(|| env_nonempty(n)).flatten()
    } else {
        Some(s.into())
    }
}
pub fn expand_headers(map: &BTreeMap<String, String>) -> Vec<(String, String)> {
    map.iter().filter(|(k, _)| !k.trim().is_empty()).filter_map(|(k, v)| Some((k.trim().to_string(), expand_secret(v)?))).collect()
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{ReasoningEffort, Settings};

    pub(crate) fn remember_ceiling_for_test(base_url: &str, model: &str, cap: usize) {
        remember_ceiling(base_url, model, cap);
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-prov-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
        fn write_providers(&self, json: &str) {
            std::fs::write(providers_path(&self.0), json).unwrap();
            invalidate_providers_cache();
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn check_file_validates_schema_and_names_unknown_keys() {
        let dir = TempDir::new();
        let path = dir.path().join("providers.json");

        for valid in [
            r#"{"providers":{"local":{"base_url":"http://127.0.0.1:11434/v1","models":[{"id":"coder"}]}}}"#.to_string(),
            serde_json::json!({"providers":{"plan":{"base_url":crate::chatgpt::API,"wire_api":"responses","chatgpt_account":"work"}}}).to_string(),
        ] {
            std::fs::write(&path, valid).unwrap();
            assert_eq!(check_file(&path).unwrap().unwrap(), (1, Vec::new()));
        }

        for bad in [
            r#"{"providers":{"local":{"base_url":"not a url"}}}"#.to_string(),
            r#"{"providers":{" local ":{"base_url":"http://localhost/v1"}}}"#.to_string(),
            "{not json".to_string(),
            r#"{"providers":{"slow":{"base_url":"http://localhost/v1","idle_timeout_secs":0}}}"#.to_string(),
            serde_json::json!({"providers":{"p":{"base_url":crate::chatgpt::API,"wire_api":"responses","chatgpt_account":"w","api_key":"k"}}}).to_string(),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(check_file(&path).unwrap().is_err());
        }
        std::fs::write(&path, r#"{"providers":{"orl":{"base_url":"http://localhost/v1","modles":[]}}}"#).unwrap();
        assert_eq!(check_file(&path).unwrap().unwrap().1.len(), 1);
    }

    #[test]
    fn resolve_cache_invalidation_and_fail_closed_errors() {
        let dir = TempDir::new();
        let flat = Settings { base_url: "http://127.0.0.1:11434/v1".into(), model: "qwen".into(), api_key: Some("k".into()), context_tokens: Some(32_768), ..Default::default() };
        let ep = resolve(&flat, dir.path()).unwrap();
        assert!(ep.compat.send_stream_options && !ep.image_input);
        assert!(matches!(resolve(&Settings { base_url: String::new(), ..flat.clone() }, dir.path()), Err(ResolveError::MissingEndpoint)));
        assert!(matches!(resolve(&Settings { model: String::new(), ..flat.clone() }, dir.path()), Err(ResolveError::MissingModel)));
        assert!(matches!(resolve(&Settings { context_tokens: None, ..flat }, dir.path()), Err(ResolveError::MissingContextTokens)));
        assert!(matches!(resolve(&Settings::default(), dir.path()), Err(ResolveError::Unconfigured { .. })));

        // Malformed file fails as InvalidProvidersFile (not UnknownProvider).
        dir.write_providers(r#"{"providers":{"xai":{"base_url": }"#);
        let s = Settings { provider: Some("xai".into()), model: "m".into(), ..Default::default() };
        assert!(matches!(resolve(&s, dir.path()), Err(ResolveError::InvalidProvidersFile(_))));
        dir.write_providers(r#"{"providers":{}}"#);
        assert!(matches!(resolve(&s, dir.path()), Err(ResolveError::UnknownProvider(_))));

        // Same-length same-mtime edit invalidates cache.
        dir.write_providers(r#"{"providers":{"aa":{"base_url":"http://a/v1","models":[{"id":"m"}]}}}"#);
        let ppath = providers_path(dir.path());
        let mtime = std::fs::metadata(&ppath).unwrap().modified().unwrap();
        assert!(load_providers(dir.path()).contains_key("aa"));
        std::fs::write(&ppath, r#"{"providers":{"bb":{"base_url":"http://b/v1","models":[{"id":"m"}]}}}"#).unwrap();
        std::fs::File::options().write(true).open(&ppath).unwrap().set_modified(mtime).unwrap();
        assert!(load_providers(dir.path()).contains_key("bb"));

        dir.write_providers(r#"{"providers":{"or":{"base_url":"https://openrouter.ai/api/v1","api_key":"sk","models":[{"id":"sees","context_tokens":64000,"max_tokens":2048,"image_input":true},{"id":"unsized"}]}}}"#);
        let s_or = Settings { provider: Some("or".into()), model: "sees".into(), ..Default::default() };
        assert!(resolve_endpoint(&s_or, dir.path()).unwrap().image_input);
        assert!(!resolve_endpoint(&Settings { image_input: Some(false), ..s_or }, dir.path()).unwrap().image_input);
        assert!(matches!(resolve(&Settings { provider: Some("or".into()), model: "unsized".into(), ..Default::default() }, dir.path()), Err(ResolveError::MissingContextTokens)));
    }

    #[test]
    fn credential_host_isolation_and_redaction() {
        let dir = TempDir::new();
        let var = format!("OPENMAX_TEST_KEY_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&var, "from-env");
        let sized = r#""models":[{"id":"m","context_tokens":8192}]"#;
        dir.write_providers(&format!(
            r#"{{"providers":{{"same":{{"base_url":"https://API.example.com:443/v2",{sized}}},"other":{{"base_url":"https://other.net/v1",{sized}}},"plain":{{"base_url":"http://api.example.com/v1",{sized}}},"env":{{"base_url":"http://a/v1","api_key_env":"{var}","headers":{{"Authorization":"Bearer hdr-secret"}},{sized}}}}}}}"#
        ));
        let mut s = Settings { base_url: "https://api.example.com/v1".into(), api_key: Some("sk-s".into()), model: "m".into(), provider: Some("same".into()), ..Default::default() };
        assert_eq!(resolve(&s, dir.path()).unwrap().api_key.as_deref(), Some("sk-s"));
        for other in ["other", "plain"] {
            s.provider = Some(other.into());
            assert_eq!(resolve(&s, dir.path()).unwrap().api_key, None);
        }
        s.provider = Some("env".into());
        assert_eq!(resolve(&s, dir.path()).unwrap().api_key.as_deref(), Some("from-env"));
        let creds = credentials(Some("lit-key"), dir.path());
        for expect in ["lit-key", "from-env", "hdr-secret"] {
            assert!(creds.iter().any(|(_, v)| v == expect));
        }
        std::env::remove_var(&var);

        assert_eq!(expand_secret("$$secret").as_deref(), Some("$secret"));
        assert!(secret_name("OPENAI_API_KEY") && !secret_name("OPENMAX_CONTEXT_TOKENS") && !secret_name("SSH_AUTH_SOCK"));
        let found: Vec<(String, String)> = [("SHORT_TOKEN", "true"), ("A_API_KEY", "sk-abcdef123456"), ("B_API_KEY", "sk-abcdef123456-longer\n")]
            .into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        assert_eq!(redact("A=sk-abcdef123456 B=sk-abcdef123456-longer S=true", &found), "A=[redacted A_API_KEY] B=[redacted B_API_KEY] S=true");
    }

    #[test]
    fn default_compaction_ceiling_and_prices_validation() {
        let dir = TempDir::new();
        dir.write_providers(r#"{"providers":{"p":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"w1m","context_tokens":1048576},{"id":"pinned","context_tokens":1048576,"compaction_tokens":220000,"prices":{"input":9.0,"cached_input":1.0,"output":25.0,"cache_write":11.25}}]}}}"#);
        let ceil = |m: &str, c: Option<usize>| resolve(&Settings { provider: Some("p".into()), model: m.into(), compaction_tokens: c, ..Default::default() }, dir.path()).unwrap().compaction_tokens;
        assert_eq!((ceil("w1m", None), ceil("pinned", None), ceil("pinned", Some(180_000))), (838_860, 220_000, 180_000));
        let ep = resolve_endpoint(&Settings { provider: Some("p".into()), model: "pinned".into(), ..Default::default() }, dir.path()).unwrap();
        let pr = ep.prices.unwrap();
        assert!((pr.cache_ratio() - 11.25).abs() < 1e-9 && (pr.output_cache_ratio() - 25.0).abs() < 1e-9);
        assert!(!Prices { input: 1.0, cached_input: 0.0, output: 2.0, cache_write: None, long_above: None, long_multiplier: None }.is_valid());
        assert!(!Prices { input: 0.1, cached_input: 0.03, output: 0.5, cache_write: None, long_above: None, long_multiplier: Some(0.9) }.is_valid());
    }

    #[test]
    fn the_reply_reserve_is_at_most_an_eighth_of_the_window() {
        let dir = TempDir::new();
        dir.write_providers(r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":1048576,"max_tokens":393216},{"id":"tiny","context_tokens":4096,"max_tokens":100000}]}}}"#);
        let tiny = resolve(&Settings { provider: Some("p".into()), model: "tiny".into(), ..Default::default() }, dir.path()).unwrap();
        assert_eq!((tiny.max_tokens, tiny.reply_reserve), (2048, 2048));
        let entry = resolve(&Settings { provider: Some("p".into()), model: "m".into(), ..Default::default() }, dir.path()).unwrap();
        assert_eq!((entry.max_tokens, entry.reply_reserve, entry.reply_room, entry.reply_ceiling), (4096, 4096, 16_384, 393_216));
        assert_eq!((1..=7).map(|r| entry.raised_limit(1_000, r)).collect::<Vec<_>>(), [8192, 16_384, 32_768, 65_536, 131_072, 262_144, 393_216]);

        for effort in [ReasoningEffort::Low, ReasoningEffort::Medium, ReasoningEffort::High, ReasoningEffort::XHigh, ReasoningEffort::Max] {
            let ep = resolve(&Settings { provider: Some("p".into()), model: "m".into(), reasoning_effort: Some(effort), ..Default::default() }, dir.path()).unwrap();
            assert_eq!((ep.max_tokens, ep.reply_ceiling, ep.keeps_base_ask()), (393_216, 393_216, false));
        }
        // L0.1 + H5: undeclared soft-effort endpoints start at 65_536 (safe under 64K-output servers)
        // with full ceiling (131_072 / validated context/4) available on cut step-up; declared entries start at ceiling.
        let undecl = resolve(&Settings { base_url: "http://t/v1".into(), model: "unknown".into(), context_tokens: Some(1_048_576), reasoning_effort: Some(ReasoningEffort::High), ..Default::default() }, &dir.path().join("none")).unwrap();
        assert_eq!((undecl.max_tokens, undecl.reply_reserve, undecl.reply_ceiling, undecl.keeps_base_ask()), (65_536, 4096, 131_072, true));
        dir.write_providers(r#"{"providers":{"ant":{"base_url":"https://api.anthropic.com/v1","wire_api":"anthropic"}}}"#);
        let ant_u = resolve(&Settings { provider: Some("ant".into()), model: "claude-x".into(), context_tokens: Some(1_048_576), reasoning_effort: Some(ReasoningEffort::High), ..Default::default() }, dir.path()).unwrap();
        assert_eq!((ant_u.max_tokens, ant_u.reply_ceiling, ant_u.keeps_base_ask()), (65_536, 262_144, true));
        assert_eq!((tiny.headroom(), ant_u.headroom()), (1024, 8192));
        // step_down_half remembers lowered ceiling across subsequent resolve() calls for the same (base_url, model).
        let mut stepped = resolve(&Settings { base_url: "http://step-test.invalid/v1".into(), model: "cap32k".into(), context_tokens: Some(1_048_576), reasoning_effort: Some(ReasoningEffort::High), ..Default::default() }, &dir.path().join("none")).unwrap();
        let mut bnd = stepped.reply_ceiling;
        assert!(stepped.step_down_half(65_536, &mut bnd));
        assert_eq!((stepped.max_tokens, stepped.reply_ceiling, bnd), (32_768, 32_768, 32_768));
        let re_resolved = resolve(&Settings { base_url: "http://step-test.invalid/v1".into(), model: "cap32k".into(), context_tokens: Some(1_048_576), reasoning_effort: Some(ReasoningEffort::High), ..Default::default() }, &dir.path().join("none")).unwrap();
        assert_eq!((re_resolved.max_tokens, re_resolved.reply_ceiling), (32_768, 32_768));
        dir.write_providers(r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":1048576,"max_tokens":393216},{"id":"tiny","context_tokens":4096,"max_tokens":100000}]}}}"#);
        // Synthetic keeps_base_ask endpoint still exercises CutState step-up up to THOUGHT_MAX_ASK (131_072) and sticky base_raise latch.
        let mut ep = resolve(&Settings { provider: Some("p".into()), model: "m".into(), reasoning_effort: Some(ReasoningEffort::High), ..Default::default() }, dir.path()).unwrap();
        ep.max_tokens = 16_384;
        ep.reply_room = 32_768;
        let mut single = CutState::default();
        single.on_cut();
        single.cuts = 1;
        assert_eq!(single.advance(&ep, 1_000, true, true, false, true), Some(1));
        single.on_uncut(false, ep.keeps_base_ask());
        assert_eq!((single.base_raise, single.raise), (1, 1));

        let mut cs = CutState::default();
        assert!(!cs.note_thought_cut(true, 16_384, ep.reply_ceiling));
        cs.on_cut();
        cs.cuts = 1;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(1));
        assert!(cs.note_thought_cut(true, 32_768, ep.reply_ceiling));
        cs.on_cut();
        cs.cuts = 2;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(2));
        assert!(cs.note_thought_cut(true, 65_536, ep.reply_ceiling));
        cs.on_cut();
        cs.cuts = 3;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(3));
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (131_072, 1));
        cs.on_uncut(false, ep.keeps_base_ask());
        assert_eq!((cs.base_raise, cs.raise, cs.stalled), (3, 3, 0));
        cs.on_uncut(true, ep.keeps_base_ask());
        assert_eq!((cs.base_raise, cs.raise, cs.stalled), (0, 0, 0));

        // Flat settings reserve formula + docs/configuration.md pin.
        for (ctx, max, want) in [(4096, 100_000, (2048, 2048)), (262_144, 262_144, (260_096, 32_768)), (1_048_576, 393_216, (393_216, 131_072))] {
            let e = resolve(&Settings { base_url: "http://t/v1".into(), model: "m".into(), context_tokens: Some(ctx), max_tokens: max, ..Default::default() }, &dir.path().join("none")).unwrap();
            assert_eq!((e.max_tokens, e.reply_reserve), want);
        }
        let docs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/configuration.md")).unwrap();
        for formula in [
            "reply_reserve = min(max_tokens, max(4096, context_tokens / 8))",
            "limit = clamp(context_tokens - 1024 - prompt, reply_reserve, max_tokens)",
            "`context_tokens - (reply_reserve + 1024)`",
        ] {
            assert!(docs.contains(formula), "docs/configuration.md missing {formula}");
        }
    }

    #[test]
    fn route_reasoning_effort_levels() {
        use ReasoningEffort as E;
        assert_eq!(effort_levels("https://api.x.ai/v1", WireApi::Responses, "grok-4.7"), ["default", "low", "medium", "high", "xhigh"]);
        assert!(validate_reasoning_effort("https://api.x.ai/v1", WireApi::Responses, "grok-4.7", Some(E::Max)).is_err());
        assert!(validate_reasoning_effort("http://127.0.0.1:8080/v1", WireApi::Anthropic, "m", Some(E::Max)).is_ok());
        assert!(validate_reasoning_effort("http://127.0.0.1:8080/v1", WireApi::Anthropic, "m", Some(E::Minimal)).is_err());
        assert!(validate_reasoning_effort("https://api.anthropic.com/v1", WireApi::ChatCompletions, "m", Some(E::Low)).is_err());
        assert_eq!(effort_levels("http://127.0.0.1:8080/v1", WireApi::Responses, "grok-3-mini"), ReasoningEffort::LEVELS);
    }

    #[test]
    fn apex_v14b_tariff_cliff_and_reasoning_step_down_floor() {
        let dir = TempDir::new();
        let mk = |url: &str, model: &str, ctx: usize, eff: Option<ReasoningEffort>| {
            resolve(&Settings { base_url: url.into(), model: model.into(), context_tokens: Some(ctx), reasoning_effort: eff, ..Default::default() }, &dir.path().join("none")).unwrap()
        };

        // 1. tariff_cliff_tokens() auto-detects 272k for gpt-6* even without declared prices; explicit long_above wins.
        for m in ["gpt-6-luna", "gpt-6.2-sol", "gpt-6.2-astra", "openai/GPT-6-luna"] {
            let ep = mk("https://api.openai.com/v1", m, 1_000_000, Some(ReasoningEffort::High));
            assert_eq!(ep.tariff_cliff_tokens(), Some(272_000), "{m}");
        }
        let mut custom = mk("https://api.openai.com/v1", "gpt-6-luna", 1_000_000, None);
        custom.prices = Some(Prices { input: 2.0, cached_input: 0.2, output: 8.0, cache_write: None, long_above: Some(200_000), long_multiplier: Some(2.0) });
        assert_eq!(custom.tariff_cliff_tokens(), Some(200_000));
        assert_eq!(mk("https://api.example/v1", "zai-org/GLM-5.3", 200_000, None).tariff_cliff_tokens(), None);
        assert_eq!(mk("https://api.example/v1", "deepseek-v4.1", 1_000_000, None).tariff_cliff_tokens(), None);

        // 2. Reasoning models with context_tokens >= 128_000 keep 16_384 floor on CutState::step_down,
        //    and on explicit limit-400 refusal at 16_384 (step_down_half) step down ONCE to 8_192 and remember it (Blind Challenger #14).
        let mut glm = mk("http://v14b-glm-floor.invalid/v1", "zai-org/GLM-5.3", 200_000, Some(ReasoningEffort::High));
        assert_eq!(glm.reasoning_step_down_floor(), 16_384);
        let mut bnd = glm.reply_ceiling;
        assert!(glm.step_down_half(65_536, &mut bnd) && glm.max_tokens == 32_768 && bnd == 32_768);
        assert!(glm.step_down_half(24_000, &mut bnd) && glm.max_tokens == 16_384 && bnd == 16_384);
        assert!(glm.step_down_half(16_384, &mut bnd), "explicit 400 at 16_384 steps down once to 8_192");
        assert_eq!((glm.max_tokens, glm.reply_ceiling, glm.reply_room, bnd), (8_192, 8_192, 8_192, 8_192));
        assert!(!glm.step_down_half(8_192, &mut bnd), "must never step below 8_192 hard floor on reasoning >=128k");
        let re = mk("http://v14b-glm-floor.invalid/v1", "zai-org/GLM-5.3", 200_000, Some(ReasoningEffort::High));
        assert_eq!((re.max_tokens, re.reply_ceiling), (8_192, 8_192));

        // Always-on open-weight reasoning model (reasoning_effort == None, >=128k) starts at 16_384 ask
        // and keeps >=16_384 floor in CutState::step_down even when user pinned max_tokens = 4_096.
        let mut glm_auto = mk("http://v14b-glm-cut.invalid/v1", "zai-org/GLM-5.3", 128_000, None);
        assert_eq!(glm_auto.max_tokens, 16_384);
        glm_auto.max_tokens = 4_096;
        glm_auto.reply_ceiling = 65_536;
        let mut cs = CutState { raise: 3, base_raise: 3, ..Default::default() };
        assert_eq!(cs.step_down(&mut glm_auto, 1_000, 32_768, 4_096), Some(16_384));
        assert_eq!(cs.step_down(&mut glm_auto, 1_000, 16_384, 4_096), None, "CutState::step_down must not drop reasoning >=128k route to 8_192");
        assert!(glm_auto.reply_ceiling >= 16_384);

        // Small context (<128k) or non-reasoning routes keep floor = 0.
        assert_eq!(mk("http://v14b-sm.invalid/v1", "zai-org/GLM-5.3", 64_000, Some(ReasoningEffort::High)).reasoning_step_down_floor(), 0);
        assert_eq!(mk("http://v14b-nr.invalid/v1", "llama-3-8b", 200_000, None).reasoning_step_down_floor(), 0);
    }

    #[test]
    fn v15_qwen4_default_ask_ce2f_secret_names_and_redactor_simd() {
        let dir = TempDir::new();
        let mk = |url: &str, model: &str, ctx: usize, eff: Option<ReasoningEffort>, max_tok: usize| {
            resolve(&Settings { base_url: url.into(), model: model.into(), context_tokens: Some(ctx), reasoning_effort: eff, max_tokens: max_tok, ..Default::default() }, &dir.path().join("none")).unwrap()
        };

        // 1. qwen4 added to reasoning_step_down_floor() and thinking-by-default models floor initial ask at 16_384.
        for model in ["Qwen/Qwen4-72B", "qwen4-coder", "zai-org/GLM-5.3", "deepseek-v4"] {
            let ep = mk("http://v15-qwen4.invalid/v1", model, 256_000, None, Settings::default().max_tokens);
            assert_eq!(ep.reasoning_step_down_floor(), 16_384, "{model}");
            assert_eq!(ep.max_tokens, 16_384, "{model} unpinned default ask should start at 16_384");
        }
        // User-pinned max_tokens or explicit ReasoningEffort::None is respected.
        let pinned = mk("http://v15-qwen4-pin.invalid/v1", "qwen4-max", 256_000, None, 6_000);
        assert_eq!(pinned.max_tokens, 6_000);
        let eff_none = mk("http://v15-qwen4-none.invalid/v1", "qwen4-max", 256_000, Some(ReasoningEffort::None), Settings::default().max_tokens);
        assert_eq!(eff_none.max_tokens, 4_096);
        // Non-thinking model stays at default 4096.
        let llama = mk("http://v15-llama.invalid/v1", "llama-3-70b", 256_000, None, Settings::default().max_tokens);
        assert_eq!(llama.max_tokens, 4_096);

        // 2. CE-2F: exact PASSWORD/TOKEN/SECRET and PGPASSWORD suffix match; ordinary env vars do not.
        for secret in ["PASSWORD", "TOKEN", "SECRET", "PGPASSWORD", "APP_PGPASSWORD", "DB_PASSWORD", "AUTH_TOKEN"] {
            assert!(secret_name(secret), "expected secret_name({secret}) == true");
        }
        for plain in ["PATH", "HOME", "SHELL", "CARGO_HOME", "RUST_LOG", "TOKENIZER_MODE", "SECRETARY_PATH"] {
            assert!(!secret_name(plain), "expected secret_name({plain}) == false");
        }

        // 3. Compiled Redactor (Teddy SIMD single-pass): exact parity on metachars, longest-first, and zero-copy miss.
        let creds = vec![
            ("SHORT".to_string(), "short-secret-val".to_string()),
            ("LONG".to_string(), "short-secret-val-longer+regex*[a](b)?".to_string()),
            ("PGPASSWORD".to_string(), "pgpass-super-secret-99".to_string()),
        ];
        let red = Redactor::new(creds.clone());
        assert!(matches!(red.redact("clean output without secrets"), std::borrow::Cow::Borrowed(_)));
        let dirty = "url=short-secret-val-longer+regex*[a](b)? and short-secret-val and pgpass-super-secret-99";
        let got = red.redact(dirty);
        assert_eq!(got, "url=[redacted LONG] and [redacted SHORT] and [redacted PGPASSWORD]");
        assert_eq!(redact(dirty, &creds), got);
        assert!(matches!(redact("clean", &creds), std::borrow::Cow::Borrowed(_)));
    }

    #[tokio::test]
    async fn credentials_redacts_disk_settings_key_and_url_userinfo_and_setup_dir_0700() {
        let base = TempDir::new();
        let data = base.path().join("fresh-data");
        // Disk settings.json with both api_key and URL userinfo.
        let disk = Settings {
            base_url: "https://svcuser_123456:settings-url-secret-pass@api.example.com/v1".into(),
            api_key: Some("sk-disk-primary-key-999999".into()),
            ..Default::default()
        };
        crate::config::save(&data, &disk).unwrap();
        // Providers catalog with URL userinfo via edit_catalog (also tests H-16 dir mode).
        let setup_dir = base.path().join("setup-data");
        edit_catalog(&setup_dir, |m| {
            m.insert(
                "p1".into(),
                serde_json::json!({
                    "base_url": "https://provuser_987654:prov-url-secret-pass@proxy.example.com/v1"
                }),
            );
            Ok(())
        })
        .await
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dmode = std::fs::metadata(&setup_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dmode, 0o700, "setup data dir must be 0700, got {dmode:o}");
        }
        std::fs::copy(providers_path(&setup_dir), providers_path(&data)).unwrap();
        invalidate_providers_cache();

        // Even when settings_api_key is None (withheld by --base-url), disk key and URL creds are registered.
        let creds = credentials(None, &data);
        let sample = "disk=sk-disk-primary-key-999999 su=svcuser_123456 sp=settings-url-secret-pass pu=provuser_987654 pp=prov-url-secret-pass";
        let red = redact(sample, &creds);
        for leak in [
            "sk-disk-primary-key-999999",
            "svcuser_123456",
            "settings-url-secret-pass",
            "provuser_987654",
            "prov-url-secret-pass",
        ] {
            assert!(!red.contains(leak), "leaked {leak} in {red}");
        }
        // Overridden run key is ALSO registered alongside disk key.
        let creds2 = credentials(Some("sk-override-run-key-888888"), &data);
        let red2 = redact("a=sk-disk-primary-key-999999 b=sk-override-run-key-888888", &creds2);
        assert!(
            !red2.contains("sk-disk-primary-key-999999") && !red2.contains("sk-override-run-key-888888"),
            "{red2}"
        );
    }
}
