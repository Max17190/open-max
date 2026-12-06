use crate::config::Settings;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
mod setup;
pub use setup::{edit_catalog, read_catalog};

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
}
fn flag<'de, const OMITTED: bool, D: serde::Deserializer<'de>>(flag: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(flag)?.unwrap_or(OMITTED))
}
impl Default for CompatFlags {
    fn default() -> Self {
        Self { use_max_completion_tokens: false, send_stream_options: true, omit_temperature: false, prefer_reasoning_details: false, reports_cuts: false }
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
        (declared && self != Self::ChatCompletions)
            || same_server(base, match self {
                Self::Responses => crate::chatgpt::API,
                Self::Anthropic => "https://api.anthropic.com",
                Self::ChatCompletions => return false,
            })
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
        fin(self.input, 0.0) && self.cached_input.is_finite() && self.cached_input > 0.0 && fin(self.output, 0.0)
            && self.cache_write.is_none_or(|c| fin(c, 0.0)) && self.long_multiplier.is_none_or(|m| fin(m, 1.0))
    }
    pub(crate) fn new_input(&self) -> f64 { self.cache_write.unwrap_or(self.input) }
    pub(crate) fn cache_ratio(&self) -> f64 {
        if self.is_valid() { (self.new_input() / self.cached_input).max(1.0) } else { DEFAULT_CACHE_RATIO }
    }
    pub(crate) fn output_cache_ratio(&self) -> f64 {
        if self.is_valid() { (self.output / self.cached_input.max(1e-9)).clamp(1.0, 200.0) } else { DEFAULT_OUTPUT_CACHE_RATIO }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ApiKeyEnv { One(String), Many(Vec<String>) }
fn api_key_env<'de, D: serde::Deserializer<'de>>(names: D) -> Result<Vec<String>, D::Error> {
    let names = match Option::<ApiKeyEnv>::deserialize(names)? {
        Some(ApiKeyEnv::One(s)) => vec![s],
        Some(ApiKeyEnv::Many(v)) => v,
        None => Vec::new(),
    };
    Ok(names.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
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
    pub reasoning_effort: Option<crate::config::ReasoningEffort>,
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
pub(crate) fn is_soft_effort(effort: Option<crate::config::ReasoningEffort>) -> bool {
    use crate::config::ReasoningEffort as E;
    matches!(effort, Some(E::Low | E::Medium | E::High | E::XHigh | E::Max))
}
fn reasoning_step_down_floor_for(
    context_tokens: usize,
    model: &str,
    effort: Option<crate::config::ReasoningEffort>,
    prefer_reasoning_details: bool,
) -> usize {
    if context_tokens < 128_000 { return 0; }
    let m = model.to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or("");
    const PFX: &str = "gpt-5|gpt-6|glm-5|glm-4.5|glm-z|deepseek-r|deepseek-v3.2|deepseek-v4|claude-opus-4|claude-opus-5|claude-sonnet-4|claude-sonnet-5|claude-haiku-5|claude-fable|claude-mythos|grok-4|grok-3-mini|qwen3|qwen4|qwq|kimi-k2|gemini-2.5|gemini-3|gemini-4|o1-|o3-|o4-";
    let r = is_soft_effort(effort) || prefer_reasoning_details
        || PFX.split('|').any(|p| m.starts_with(p))
        || matches!(m, "o1" | "o3" | "o4") || m.contains("reasoner") || m.contains("thinking");
    usize::from(r) * 16_384
}
fn reply_asks(context: usize, settings: &Settings, entry: Option<usize>, validated: bool, reasoning_floor: usize) -> (usize, usize, usize, usize) {
    let default = Settings::default().max_tokens;
    let pinned = settings.max_tokens != default;
    let (base_ask, reserve) = reply_limits(context, settings.max_tokens.min(entry.unwrap_or(settings.max_tokens)));
    let soft = is_soft_effort(settings.reasoning_effort);
    let default_ceiling = if soft { (default * 8).max(THOUGHT_MAX_ASK) } else { default * 4 };
    let ceiling = if pinned {
        base_ask
    } else {
        reply_limits(context, entry.unwrap_or(if validated { (context / 4).max(default_ceiling) } else { default_ceiling })).0
    };
    let ask = if !pinned && soft {
        if entry.is_some() { ceiling } else { ceiling.min(65_536) }
    } else if !pinned && settings.reasoning_effort.is_none() && reasoning_floor >= 16_384 {
        base_ask.max(16_384).min(ceiling)
    } else {
        base_ask
    };
    let mult = if !pinned && soft { 2 } else { 4 };
    (ask, reserve, ceiling.min(ask.saturating_mul(mult)), ceiling)
}
pub(crate) fn is_limit_400(err: &str) -> bool {
    let lo = err.to_ascii_lowercase();
    ["max_tokens", "max_completion_tokens", "max_output_tokens", "output token", "token limit", "maximum", "too large", "exceed", "at most", "range", "context", "length"]
        .iter()
        .any(|k| lo.contains(k))
}
static STEPPED_DOWN_CEILINGS: OnceLock<Mutex<HashMap<(String, String), usize>>> = OnceLock::new();
pub(crate) fn remembered_ceiling(base_url: &str, model: &str) -> Option<usize> {
    STEPPED_DOWN_CEILINGS.get()?.lock().ok()?.get(&(base_url.to_string(), model.to_string())).copied()
}
fn remember_ceiling(base_url: &str, model: &str, cap: usize) {
    let m = STEPPED_DOWN_CEILINGS.get_or_init(Default::default);
    if let Ok(mut g) = m.lock() {
        if g.len() >= 128 { g.clear(); }
        let e = g.entry((base_url.to_string(), model.to_string())).or_insert(cap);
        *e = (*e).min(cap);
    }
}
impl ActiveEndpoint {
    fn headroom(&self) -> usize { (self.context_tokens / 32).clamp(1024, 8192) }
    pub(crate) fn tariff_cliff_tokens(&self) -> Option<usize> {
        let lo = self.prices.and_then(|p| p.long_above).filter(|&t| t > 28_000);
        lo.or_else(|| self.model.to_ascii_lowercase().contains("gpt-6").then_some(272_000))
    }
    pub(crate) fn reasoning_step_down_floor(&self) -> usize {
        reasoning_step_down_floor_for(
            self.context_tokens,
            &self.model,
            self.reasoning_effort,
            self.compat.prefer_reasoning_details,
        )
    }
    pub(crate) fn reply_limit(&self, prompt: usize) -> usize { self.raised_limit(prompt, 0) }
    pub(crate) fn raised_limit(&self, prompt: usize, raise: u32) -> usize {
        let ask = self.max_tokens.saturating_mul(1usize.checked_shl(raise).unwrap_or(usize::MAX)).min(self.reply_ceiling).max(self.max_tokens);
        self.context_tokens.saturating_sub(self.headroom() + prompt).clamp(self.reply_reserve, ask)
    }
    pub(crate) fn reply_room(&self, prompt: usize) -> usize {
        self.context_tokens.saturating_sub(self.headroom() + prompt).clamp(self.reply_limit(prompt), self.reply_room.max(self.max_tokens))
    }
    pub(crate) fn keeps_base_ask(&self) -> bool { is_soft_effort(self.reasoning_effort) && self.reply_ceiling > self.max_tokens }
    pub(crate) fn turn_ceiling(&self, resets: u32, pre_edit: bool) -> usize {
        crate::compaction::turn_ceiling(self.compaction_tokens, self.context_tokens, resets, pre_edit)
    }
    pub(crate) fn step_down_half(&mut self, limit: usize, bound: &mut usize) -> bool {
        let rfloor = self.reasoning_step_down_floor();
        let soft_floor = self.reply_reserve.max(rfloor);
        let hard_floor = self.reply_reserve.max(rfloor.min(8_192));
        if limit < 16_384 || limit <= hard_floor { return false; }
        let half = if limit > soft_floor { (limit / 2).max(soft_floor) } else { (limit / 2).max(hard_floor) };
        if half >= limit { return false; }
        (self.max_tokens, self.reply_ceiling, self.reply_room, *bound) = (self.max_tokens.min(half), self.reply_ceiling.min(half), self.reply_room.min(half), (*bound).min(half));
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
    pub fn on_cut(&mut self) { self.total_cuts += 1; }
    fn is_thought_loop(&self, ceiling: usize) -> bool {
        self.thought_cuts >= 2 && self.thought_tokens >= ceiling.clamp(1, THOUGHT_LOOP_EVICT_TOKENS)
    }
    pub fn note_thought_cut(&mut self, pure_thought: bool, limit: usize, ceiling: usize) -> bool {
        if pure_thought {
            self.thought_cuts += 1;
            self.thought_tokens = self.thought_tokens.saturating_add(limit);
            self.thought_evictions += usize::from(self.is_thought_loop(ceiling));
        } else {
            (self.thought_cuts, self.thought_tokens, self.thought_evictions) = (0, 0, 0);
        }
        self.is_thought_loop(ceiling)
    }
    pub fn on_uncut(&mut self, no_room: bool, keeps_base: bool) {
        let next = if keeps_base {
            u32::from(self.total_cuts >= 2)
        } else {
            u32::from(self.total_cuts >= 2).max(u32::from(self.cuts > 1 || self.total_cuts >= 3) * 2)
        };
        let base_raise = if no_room { 0 } else { self.base_raise.max(self.raise).max(next) };
        *self = Self { total_cuts: self.total_cuts, base_raise, raise: base_raise, ..Self::default() };
    }
    pub fn advance(&mut self, ep: &ActiveEndpoint, prompt: usize, capped: bool, thought: bool, no_room: bool, kept_thought: bool) -> Option<u32> {
        let (keeps, evicted) = (ep.keeps_base_ask(), self.is_thought_loop(ep.reply_ceiling));
        let cap = thought && keeps;
        let limit = if cap { ep.max_tokens.saturating_mul(8).min(THOUGHT_MAX_ASK).min(ep.reply_ceiling) } else { usize::MAX };
        if capped && cap {
            self.raise = self.raise.min((0..=3u32).rfind(|&r| ep.max_tokens.saturating_mul(1 << r).min(ep.reply_ceiling) <= limit).unwrap_or(0));
        }
        let first_jump = self.raise == 0 && if keeps { self.cuts >= 1 } else { self.cuts > 1 };
        let jump = usize::from(first_jump) * ep.reply_room(prompt).min(limit).saturating_sub(1);
        let min = ep.raised_limit(prompt, self.raise).max(if thought { 0 } else { self.floor }).max(jump);
        let allow = capped && !no_room && (self.cuts > 1 || (self.cuts >= 1 && keeps) || self.base_raise > 0 || (self.floor > 0 && !thought));
        let up = allow.then(|| (self.raise + 1..self.raise + 32).find(|&r| (min + 1..=limit).contains(&ep.raised_limit(prompt, r)))).flatten();
        self.raise = up.unwrap_or(self.raise);
        let stalled = if cap && kept_thought && self.thought_cuts > 0 {
            self.thought_evictions > 1 || (!evicted && up.is_none() && self.cuts > 3)
        } else {
            up.is_none() && self.cuts > 1
        };
        self.stalled += usize::from(capped && stalled);
        up
    }
    pub fn on_refused(&mut self) { (self.raise, self.base_raise) = (0, 0); }
    pub fn step_down(&mut self, endpoint: &mut ActiveEndpoint, prompt: usize, limit: usize, accepted: usize) -> Option<usize> {
        let lower = (self.raise > 1).then(|| endpoint.raised_limit(prompt, self.raise - 1))?;
        let lo = accepted.max(endpoint.reply_limit(prompt));
        (lower < limit && lower > lo && lower >= endpoint.reasoning_step_down_floor()).then(|| {
            self.raise -= 1;
            self.base_raise = self.base_raise.min(self.raise);
            endpoint.reply_ceiling = endpoint.reply_ceiling.min(lower);
            endpoint.reply_room = endpoint.reply_room.min(lower);
            lower
        })
    }
}

pub fn providers_path(data_dir: &Path) -> PathBuf { data_dir.join("providers.json") }
use std::sync::{Arc, Mutex, OnceLock};
#[derive(Default)]
struct ProvidersCache {
    data_dir: Option<PathBuf>,
    stat: Option<crate::tools::StatStamp>,
    content_hash: Option<u64>,
    map: Arc<BTreeMap<String, ProviderConfig>>,
    parse_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvidersStatus {
    pub count: usize,
    pub names: Vec<String>,
    pub parse_error: Option<String>,
    pub content_hash: Option<u64>,
}
static PROVIDERS_CACHE: OnceLock<Mutex<ProvidersCache>> = OnceLock::new();
pub fn invalidate_providers_cache() {
    if let Some(Ok(mut cache)) = PROVIDERS_CACHE.get().map(|l| l.lock()) { *cache = ProvidersCache::default(); }
}
fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}
fn parse_providers_file(text: &str) -> Result<BTreeMap<String, ProviderConfig>, String> {
    let mut map = serde_json::from_str::<ProvidersFile>(text).map_err(|e| e.to_string())?.providers;
    for p in map.values_mut() { p.base_url = p.base_url.trim().to_string(); }
    Ok(map)
}
pub(crate) fn check_file(path: &Path) -> Option<Result<(usize, Vec<String>), String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(format!("cannot read: {e}"))),
    };
    Some(check_providers_text(&text))
}
fn check_providers_text(text: &str) -> Result<(usize, Vec<String>), String> {
    let file = serde_json::from_str::<ProvidersFile>(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let raw: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let bail = |cond: bool, msg: String| if cond { Err(msg) } else { Ok(()) };
    for (n, p) in &file.providers {
        bail(n.trim().is_empty(), "provider name cannot be empty".into())?;
        bail(n != n.trim(), format!("provider name '{n}' cannot have surrounding whitespace"))?;
        if p.chatgpt_account.is_some() {
            let extra = p.api_key.is_some() || !raw["providers"][n]["api_key_env"].is_null() || !p.headers.is_empty();
            validate_chatgpt(&p.base_url, p.wire_api, extra)?;
        }
        let u = p.base_url.trim();
        bail(u.is_empty(), format!("provider '{n}' has an empty base_url"))?;
        let parsed = reqwest::Url::parse(u).map_err(|e| format!("provider '{n}' has an invalid base_url: {e}"))?;
        bail(!matches!(parsed.scheme(), "http" | "https"), format!("provider '{n}' base_url must use http or https"))?;
        bail(p.idle_timeout_secs == Some(0), format!("provider '{n}' has zero idle_timeout_secs"))?;
        for (h, v) in &p.headers {
            bail(reqwest::header::HeaderName::from_bytes(h.as_bytes()).is_err(), format!("provider '{n}' has an invalid header name '{h}'"))?;
            bail(reqwest::header::HeaderValue::from_str(v).is_err(), format!("provider '{n}' header '{h}' has an invalid value"))?;
        }
        for m in &p.models {
            let id = &m.id;
            bail(id.trim().is_empty(), format!("provider '{n}' contains a model with an empty id"))?;
            bail(id != id.trim(), format!("provider '{n}' model id '{id}' cannot have surrounding whitespace"))?;
            bail(m.context_tokens == Some(0), format!("provider '{n}' model '{id}' has zero context_tokens"))?;
            bail(m.max_tokens == Some(0), format!("provider '{n}' model '{id}' has zero max_tokens"))?;
        }
    }
    Ok((file.providers.len(), unknown_key_warnings(&raw)))
}
fn unknown_key_warnings(val: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(top) = val.as_object() else { return out };
    let mut chk = |obj: &serde_json::Map<String, serde_json::Value>, known: &str, place: &str| {
        for key in obj.keys().filter(|k| !known.split('|').any(|n| n == *k)) {
            let hint = known.split('|').find(|k| crate::doctor::near(k, key)).map_or(String::new(), |k| format!(", did you mean '{k}'"));
            out.push(format!("unknown key '{key}' {place} configures nothing{hint}"));
        }
    };
    chk(top, "providers", "at the top level");
    const PROV: &str = "base_url|api_key|api_key_env|headers|models|compat|idle_timeout_secs|wire_api|chatgpt_account";
    const COMPAT: &str = "use_max_completion_tokens|send_stream_options|omit_temperature|prefer_reasoning_details|reports_cuts";
    const MODEL: &str = "id|name|context_tokens|max_tokens|compaction_tokens|image_input|prices";
    const PRICES: &str = "input|cached_input|output|cache_write|long_above|long_multiplier";
    for (name, p) in top.get("providers").and_then(|v| v.as_object()).into_iter().flatten() {
        let Some(p) = p.as_object() else { continue };
        chk(p, PROV, &format!("in provider '{name}'"));
        if let Some(c) = p.get("compat").and_then(|v| v.as_object()) { chk(c, COMPAT, &format!("in provider '{name}' compat")); }
        for m in p.get("models").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_object()) {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            chk(m, MODEL, &format!("in provider '{name}' model '{id}'"));
            if let Some(pr) = m.get("prices").and_then(|v| v.as_object()) { chk(pr, PRICES, &format!("in provider '{name}' model '{id}' prices")); }
        }
    }
    out
}
pub fn load_providers(data_dir: &Path) -> BTreeMap<String, ProviderConfig> { (*load_snapshot(data_dir).0).clone() }
fn load_snapshot(data_dir: &Path) -> (Arc<BTreeMap<String, ProviderConfig>>, Option<String>) {
    let cache = refreshed_cache(data_dir);
    (Arc::clone(&cache.map), cache.parse_error.clone())
}
fn refreshed_cache(data_dir: &Path) -> std::sync::MutexGuard<'static, ProvidersCache> {
    let mut cache = PROVIDERS_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let path = providers_path(data_dir);
    let meta = std::fs::metadata(&path);
    let cur_stat = meta.as_ref().ok().and_then(crate::tools::stat_stamp);
    if cache.data_dir.as_deref() == Some(data_dir) {
        if let Some(st) = cur_stat {
            if cache.stat == Some(st) { return cache; }
        } else if matches!(&meta, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            && cache.stat.is_none()
            && cache.content_hash.is_none()
            && cache.parse_error.is_none()
        {
            return cache;
        }
    }
    let (bytes, post_stat) = match meta {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
        _ => match std::fs::File::open(&path) {
            Ok(mut f) => {
                let pre = f.metadata().ok().as_ref().and_then(crate::tools::stat_stamp);
                let mut b = Vec::new();
                if std::io::Read::read_to_end(&mut f, &mut b).is_ok() {
                    let st = pre.filter(|s| f.metadata().ok().as_ref().and_then(crate::tools::stat_stamp) == Some(*s));
                    (Some(b), st)
                } else {
                    (None, None)
                }
            }
            Err(_) => (None, None),
        },
    };
    let hash = bytes.as_deref().map(content_hash);
    if cache.data_dir.as_deref() == Some(data_dir) && cache.content_hash == hash {
        cache.stat = post_stat;
        return cache;
    }
    let (map, parse_error) = match bytes {
        None => (BTreeMap::new(), None),
        Some(b) => match std::str::from_utf8(&b).map_err(|e| e.to_string()).and_then(parse_providers_file) {
            Ok(m) => (m, None),
            Err(e) => (BTreeMap::new(), Some(e)),
        },
    };
    (cache.data_dir, cache.stat, cache.content_hash, cache.map, cache.parse_error) =
        (Some(data_dir.to_path_buf()), post_stat, hash, Arc::new(map), parse_error);
    cache
}
pub fn providers_status(data_dir: &Path) -> ProvidersStatus {
    let c = refreshed_cache(data_dir);
    ProvidersStatus { count: c.map.len(), names: c.map.keys().cloned().collect(), parse_error: c.parse_error.clone(), content_hash: c.content_hash }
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
                if *endpoint { what.push("endpoint"); cmd.push("--base-url URL"); }
                if *model { what.push("model"); cmd.push("--model MODEL"); }
                if *endpoint { cmd.push("--api-key '$MY_API_KEY'"); }
                if *context_tokens { what.push("context window"); cmd.push("--context-tokens TOKENS"); }
                writeln!(f, "no {} configured: {CONNECT}.", join_list(&what, "or"))?;
                write!(f, "To set it by hand, start openmax with your server's values for the capitals, which are written to ~/.openmax/settings.json where it leaves them unset:\n  {}", cmd.join(" "))?;
                if *endpoint { write!(f, "\nPass --api-key only for a server that checks one; '$NAME' reads that environment variable when a request is sent.")?; }
                if *provider { write!(f, "\nA model's context_tokens can instead go in its entry in ~/.openmax/providers.json, which is read hot.")?; }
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
    let (providers, parse_error) = load_snapshot(data_dir);
    let provider = settings.provider.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let model = settings.model.trim();
    let (wire_api, chatgpt, base_url, api_key, key_hint, headers, compat, idle_timeout_secs, me) =
        if let Some(ref name) = provider {
            let p = providers.get(name).ok_or_else(|| {
                parse_error.map_or_else(|| ResolveError::UnknownProvider(name.clone()), ResolveError::InvalidProvidersFile)
            })?;
            let chatgpt = match &p.chatgpt_account {
                Some(acct) => {
                    validate_chatgpt(&p.base_url, p.wire_api, p.api_key.is_some() || !p.api_key_env.is_empty() || !p.headers.is_empty()).map_err(ResolveError::Authentication)?;
                    Some(crate::chatgpt::connection(data_dir, acct).map_err(ResolveError::Authentication)?)
                }
                None => None,
            };
            let base = p.base_url.trim();
            if base.is_empty() { return Err(ResolveError::MissingEndpoint); }
            validate_reasoning_effort(base, p.wire_api, model, settings.reasoning_effort).map_err(ResolveError::ReasoningEffort)?;
            if model.is_empty() {
                return Err(if settings.context_tokens.is_none() && p.models.iter().all(|m| m.context_tokens.is_none()) {
                    ResolveError::Unconfigured { endpoint: false, model: true, context_tokens: true, provider: true }
                } else {
                    ResolveError::MissingModel
                });
            }
            let (key, hint) = if chatgpt.is_some() {
                (None, None)
            } else if let Some(k) = provider_key(p.api_key.as_deref(), &p.api_key_env) {
                (Some(k), None)
            } else {
                match settings_key(settings.api_key.as_deref()) {
                    Some(k) if same_server(base, &settings.base_url) => (Some(k), None),
                    Some(_) => (None, Some(withheld_key_hint(name, p))),
                    None => (None, None),
                }
            };
            let me = p.models.iter().find(|m| m.id == model).cloned();
            (p.wire_api, chatgpt, base.to_string(), key, hint, expand_headers(&p.headers), p.compat.clone(), p.idle_timeout_secs, me)
        } else {
            let base = settings.base_url.trim();
            validate_reasoning_effort(base, WireApi::ChatCompletions, model, settings.reasoning_effort).map_err(ResolveError::ReasoningEffort)?;
            let missing = [base.is_empty(), model.is_empty(), settings.context_tokens.is_none()];
            if missing.iter().filter(|m| **m).count() > 1 {
                return Err(ResolveError::Unconfigured { endpoint: missing[0], model: missing[1], context_tokens: missing[2], provider: false });
            }
            if base.is_empty() { return Err(ResolveError::MissingEndpoint); }
            if model.is_empty() { return Err(ResolveError::MissingModel); }
            (WireApi::ChatCompletions, None, base.to_string(), settings_key(settings.api_key.as_deref()), None, Vec::new(), CompatFlags::default(), None, None)
        };
    let me = me.as_ref();
    let context_tokens = me.and_then(|m| m.context_tokens).or(settings.context_tokens).ok_or(ResolveError::MissingContextTokens)?.max(1);
    let reports_cuts = provider.is_some() && chatgpt.is_none() && wire_api.reports_cuts(&base_url, compat.reports_cuts);
    let rfloor = reasoning_step_down_floor_for(context_tokens, model, settings.reasoning_effort, compat.prefer_reasoning_details);
    let (max_tokens, reply_reserve, reply_room, reply_ceiling) = reply_asks(context_tokens, settings, me.and_then(|m| m.max_tokens), reports_cuts, rfloor);
    let mut ep = ActiveEndpoint {
        wire_api, chatgpt, provider, base_url, api_key, headers, model: model.to_string(),
        context_tokens, max_tokens, reply_reserve, reply_room, reply_ceiling, reports_cuts,
        compaction_tokens: settings.compaction_tokens.or_else(|| me.and_then(|m| m.compaction_tokens)).unwrap_or_else(|| context_tokens.saturating_mul(4) / 5),
        temperature: (!compat.omit_temperature).then_some(settings.temperature).flatten(),
        reasoning_effort: settings.reasoning_effort, compat, idle_timeout_secs, key_hint,
        image_input: settings.image_input.unwrap_or(me.is_some_and(|m| m.image_input)),
        prices: me.and_then(|m| m.prices),
    };
    if let Some(cap) = remembered_ceiling(&ep.base_url, &ep.model) {
        let floor = ep.reply_reserve.max(ep.reasoning_step_down_floor().min(8_192));
        let cap = cap.max(floor);
        (ep.max_tokens, ep.reply_room, ep.reply_ceiling) = (ep.max_tokens.min(cap), ep.reply_room.min(cap), ep.reply_ceiling.min(cap));
    }
    Ok(ep)
}
pub const CACHE_ROUTES: &[(&str, &str, &str)] = &[
    ("api.x.ai", "grok-", "x-grok-conv-id"),
    ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key"),
];
pub(crate) fn is_modal_or_deepseek_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    matches!(h.as_str(), "modal.run" | "modal.direct" | "modal.com" | "deepseek.com")
        || h.ends_with(".modal.run")
        || h.ends_with(".modal.direct")
        || h.ends_with(".modal.com")
        || h.ends_with(".deepseek.com")
}
pub(crate) fn cache_route_header(base: &str, model: &str) -> Option<&'static str> {
    if let Some((.., name)) = CACHE_ROUTES.iter().find(|(h, p, _)| serves(base, model, h, p)) {
        return Some(*name);
    }
    let m = model.to_ascii_lowercase();
    let is_ds = m.starts_with("deepseek/deepseek-") || m.starts_with("deepseek-");
    (is_ds && url_host(base).is_some_and(|h| is_modal_or_deepseek_host(&h)))
        .then_some("modal-routing-affinity-key")
}
pub const CACHE_MARKS: &[(&str, &str)] = &[("openrouter.ai", "anthropic/"), ("openrouter.ai", "google/gemini-")];
pub const TOOLS_FIELD: &[(&str, &str)] = &[("api.x.ai", "grok-")];
pub(crate) fn url_host(url: &str) -> Option<String> { reqwest::Url::parse(url.trim()).ok()?.host_str().map(str::to_owned) }
pub(crate) fn is_loopback_host(host: &str, any: bool) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost") || h.parse::<std::net::IpAddr>().is_ok_and(|i| i.to_canonical().is_loopback() || (any && i.to_canonical().is_unspecified()))
}
pub const EFFORT_UPDATES: &[(WireApi, &str)] = &[
    (WireApi::Responses, "gpt-6"), (WireApi::Anthropic, "claude-opus-5"), (WireApi::Anthropic, "claude-sonnet-5-5"),
    (WireApi::Anthropic, "claude-haiku-5-5"), (WireApi::Anthropic, "claude-fable-5-1"), (WireApi::Anthropic, "claude-mythos-5-1"),
];
pub const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";
pub(crate) fn route_supports_effort_updates(wire: WireApi, model: &str, chatgpt: bool) -> bool {
    let m = model.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    !chatgpt && EFFORT_UPDATES.iter().any(|(w, p)| *w == wire && m.starts_with(p))
}
pub(crate) fn route_supports_text_verbosity(model: &str) -> bool {
    let m = model.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    m.starts_with("gpt-5") || m.starts_with("gpt-6")
}
pub const EFFORT_LEVELS: &[(&str, &str, &[&str])] = &[("api.x.ai", "grok-4.", &["default", "low", "medium", "high", "xhigh"])];
pub fn effort_levels(base: &str, wire: WireApi, model: &str) -> &'static [&'static str] {
    match EFFORT_LEVELS.iter().find(|(h, p, _)| serves(base, model, h, p)) {
        Some((.., levels)) => levels,
        None if wire == WireApi::Anthropic => &["default", "low", "medium", "high", "xhigh", "max"],
        None if url_host(base).as_deref() == Some("api.anthropic.com") => &["default"],
        None => &crate::config::ReasoningEffort::LEVELS,
    }
}
pub fn validate_reasoning_effort(base: &str, wire: WireApi, model: &str, effort: Option<crate::config::ReasoningEffort>) -> Result<(), String> {
    let levels = effort_levels(base, wire, model);
    match effort.map(crate::config::ReasoningEffort::as_str) {
        Some(_) if levels == ["default"] => Err("this endpoint ignores reasoning effort; choose /effort default or --effort default".into()),
        Some(level) if !levels.contains(&level) => Err(format!("this endpoint does not take reasoning effort {level}; choose {}", join_list(levels, "or"))),
        _ => Ok(()),
    }
}
pub(crate) fn serves(base: &str, model: &str, host: &str, prefix: &str) -> bool {
    let (m, whole) = (model.to_ascii_lowercase(), prefix.contains('/'));
    (!host.is_empty() && url_host(base).as_deref() == Some(host))
        || (if whole { m.as_str() } else { m.rsplit('/').next().unwrap_or_default() }).starts_with(prefix)
}
fn validate_chatgpt(base: &str, wire: WireApi, extra: bool) -> Result<(), String> {
    if base != crate::chatgpt::API || wire != WireApi::Responses || extra {
        return Err("ChatGPT requires wire_api responses, base_url https://api.openai.com/v1, and no api_key, api_key_env or headers".into());
    }
    Ok(())
}
fn provider_key(key: Option<&str>, env: &[String]) -> Option<String> {
    key.and_then(expand_secret).filter(|v| !v.is_empty()).or_else(|| {
        env.iter().find_map(|n| std::env::var(n).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))
    })
}
fn settings_key(key: Option<&str>) -> Option<String> { provider_key(key, &["OPENMAX_API_KEY".into()]) }
pub(crate) fn credentials(settings_api_key: Option<&str>, data_dir: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = std::env::vars_os()
        .filter_map(|(n, v)| Some((n.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(n, _)| secret_name(n))
        .collect();
    found.extend(settings_key(settings_api_key).map(|k| ("settings api_key".into(), k)));
    found.extend(crate::chatgpt::stored_tokens(data_dir));
    for (name, p) in load_snapshot(data_dir).0.iter() {
        found.extend(p.api_key.as_deref().and_then(expand_secret).map(|k| (format!("provider {name} api_key"), k)));
        found.extend(p.api_key_env.iter().filter_map(|v| Some((v.clone(), std::env::var(v).ok()?))));
        for (h, v) in expand_headers(&p.headers) {
            let lbl = format!("provider {name} header {h}");
            if let Some((_, tok)) = v.split_once(' ') { found.push((lbl.clone(), tok.into())); }
            found.push((lbl, v));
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
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        for (l, v) in &raw {
            let w = v.trim();
            if w.len() >= 12 { pairs.push((l.as_str(), w)); }
            for p in v.split(['\n', '\r']).map(str::trim) {
                if p != w && p.len() >= 12 { pairs.push((l.as_str(), p)); }
            }
        }
        pairs.sort_by_key(|(_, p)| std::cmp::Reverse(p.len()));
        let mut seen = std::collections::HashSet::with_capacity(pairs.len());
        let entries: Vec<(String, String)> = pairs
            .into_iter()
            .filter(|(_, p)| seen.insert(*p))
            .map(|(l, p)| (p.to_owned(), format!("[redacted {}]", crate::text::one_line(l))))
            .collect();
        let regex = if entries.is_empty() {
            None
        } else {
            let mut pat = String::with_capacity(entries.iter().map(|(s, _)| s.len() + 4).sum());
            for (i, (s, _)) in entries.iter().enumerate() {
                if i > 0 { pat.push('|'); }
                pat.push_str(&regex::escape(s));
            }
            regex::bytes::RegexBuilder::new(&pat).unicode(false).build().ok()
        };
        Self { raw, entries, regex }
    }
    pub(crate) fn credentials_vec(&self) -> Vec<(String, String)> { self.raw.clone() }
    pub(crate) fn redact<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        if self.entries.is_empty() || text.len() < 12 { return text.into(); }
        if let Some(re) = &self.regex {
            if !re.is_match(text.as_bytes()) { return text.into(); }
        }
        let mut out: Option<String> = None;
        for (secret, repl) in &self.entries {
            let cur = out.as_deref().unwrap_or(text);
            if cur.contains(secret.as_str()) {
                out = Some(cur.replace(secret.as_str(), repl));
            }
        }
        match out {
            Some(s) => s.into(),
            None => text.into(),
        }
    }
}
static REDACTOR_CACHE: OnceLock<Mutex<Vec<Arc<Redactor>>>> = OnceLock::new();
pub(crate) fn redact<'a>(text: &'a str, found: &[(String, String)]) -> std::borrow::Cow<'a, str> {
    if found.is_empty() || text.len() < 12 { return text.into(); }
    let redactor = {
        let mut cache = REDACTOR_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.iter().find(|r| r.raw.as_slice() == found) {
            Arc::clone(hit)
        } else {
            let r = Arc::new(Redactor::new(found.to_vec()));
            if cache.len() >= 4 { cache.remove(0); }
            cache.push(Arc::clone(&r));
            r
        }
    };
    redactor.redact(text)
}
pub(crate) fn same_server(a: &str, b: &str) -> bool {
    let srv = |u: &str| { let u = reqwest::Url::parse(u.trim()).ok()?; Some((u.scheme().to_string(), u.host_str()?.to_string(), u.port_or_known_default()?)) };
    srv(a).is_some_and(|x| srv(b) == Some(x))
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
    if s.is_empty() { return None; }
    if let Some(rest) = s.strip_prefix("$$") { return Some(format!("${rest}")); }
    if let Some(rest) = s.strip_prefix('$') {
        let n = rest.trim();
        return (!n.is_empty()).then(|| std::env::var(n).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())).flatten();
    }
    Some(s.to_string())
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
}
