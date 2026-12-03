//! Named OpenAI-compatible providers (`~/.openmax/providers.json`).
//! Missing file is free: the flat `base_url` / `api_key` / `model` settings path
//! continues to work unchanged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Settings;

mod setup;
pub use setup::{edit_catalog, read_catalog};

/// Default soft compaction ceiling: four fifths of the context window (override via `compaction_tokens`).
fn default_compaction_tokens(context_tokens: usize) -> usize {
    context_tokens.saturating_mul(4) / 5
}

/// Wire quirks for picky OpenAI-compatible servers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CompatFlags {
    /// When true, send `max_completion_tokens` instead of `max_tokens`.
    #[serde(deserialize_with = "flag::<false, _>")]
    pub use_max_completion_tokens: bool,
    /// When false, omit `stream_options` (some local servers reject unknown fields).
    #[serde(deserialize_with = "flag::<true, _>")]
    pub send_stream_options: bool,
    /// When true, omit temperature for servers that choose it themselves.
    #[serde(deserialize_with = "flag::<false, _>")]
    pub omit_temperature: bool,
    /// Omit duplicate plaintext reasoning on compatible Chat Completions routes.
    #[serde(deserialize_with = "flag::<false, _>")]
    pub prefer_reasoning_details: bool,
    /// Declares that this Responses or native Messages server, such as a pass-through proxy, reports every cut like the vendor's own.
    #[serde(deserialize_with = "flag::<false, _>")]
    pub reports_cuts: bool,
}

/// A flag the file sets to `null` reads as one it leaves out, `OMITTED`.
fn flag<'de, const OMITTED: bool, D: serde::Deserializer<'de>>(flag: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(flag)?.unwrap_or(OMITTED))
}

/// An omitted flag is off, except `send_stream_options`, which is on.
impl Default for CompatFlags {
    fn default() -> Self {
        Self {
            use_max_completion_tokens: false,
            send_stream_options: true,
            omit_temperature: false,
            prefer_reasoning_details: false,
            reports_cuts: false,
        }
    }
}

/// Request protocol; omitted catalogs retain the original Chat Completions behavior.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireApi {
    #[default]
    ChatCompletions,
    Responses,
    Anthropic,
}

impl WireApi {
    /// Whether `base` is this wire's vendor's own server, which reports every reply it cuts and refuses a limit over the model's, or one `declared` to behave so; never on Chat Completions, where some servers stop at the limit silently.
    fn reports_cuts(self, base: &str, declared: bool) -> bool {
        (declared && self != Self::ChatCompletions)
            || same_server(
                base,
                match self {
                    Self::Responses => crate::chatgpt::API,
                    Self::Anthropic => "https://api.anthropic.com",
                    Self::ChatCompletions => return false,
                },
            )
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
    /// The model takes images: `image_input` is on for it unless settings
    /// turn it off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_input: bool,
    /// Declared token prices for this model (optional; EOQ compaction uses
    /// `new_input / cached_input` when set, otherwise the universal `10.0` ratio).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<Prices>,
}

/// Universal cache-write/cache-read cost ratio when `prices` is not declared.
pub(crate) const DEFAULT_CACHE_RATIO: f64 = 10.0;

/// A model's prices per million tokens, in any one currency.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
    /// A prompt prefix written to the cache; unset bills it as input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    /// Context size in tokens above which long-context pricing applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_above: Option<usize>,
    /// Multiplier applied above `long_above` (defaults to 2.0 when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_multiplier: Option<f64>,
}

impl Prices {
    pub(crate) fn is_valid(&self) -> bool {
        self.input.is_finite()
            && self.input >= 0.0
            && self.cached_input.is_finite()
            && self.cached_input > 0.0
            && self.output.is_finite()
            && self.output >= 0.0
            && self.cache_write.is_none_or(|c| c.is_finite() && c >= 0.0)
            && self
                .long_multiplier
                .is_none_or(|m| m.is_finite() && m >= 1.0)
    }

    pub(crate) fn new_input(&self) -> f64 {
        self.cache_write.unwrap_or(self.input)
    }

    pub(crate) fn cache_ratio(&self) -> f64 {
        if self.is_valid() {
            (self.new_input() / self.cached_input).max(1.0)
        } else {
            DEFAULT_CACHE_RATIO
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ApiKeyEnv {
    One(String),
    Many(Vec<String>),
}

/// `api_key_env` as the file writes it, an env var name or a list of names, trimmed, with the empty ones dropped.
fn api_key_env<'de, D: serde::Deserializer<'de>>(names: D) -> Result<Vec<String>, D::Error> {
    let names = match Option::<ApiKeyEnv>::deserialize(names)? {
        Some(ApiKeyEnv::One(s)) => vec![s],
        Some(ApiKeyEnv::Many(v)) => v,
        None => Vec::new(),
    };
    Ok(names
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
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
    /// Env var names; the first non-empty one wins.
    #[serde(default, deserialize_with = "api_key_env")]
    pub api_key_env: Vec<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub models: Vec<ProviderModel>,
    #[serde(default)]
    pub compat: CompatFlags,
    /// Seconds the endpoint may send nothing before an attempt is given up;
    /// unset means the client's default.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ProvidersFile {
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
}

/// Resolved endpoint used for one completion request.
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
    /// The limit of the one request after a reply the limit cut inside a tool call or its text (see `reply_room`).
    pub reply_room: usize,
    /// The longest reply a request may ask for: the most that replies cut in a row raise the limit to (see `reply_asks`).
    pub reply_ceiling: usize,
    pub(crate) reports_cuts: bool, // Set off the subscription route by `WireApi::reports_cuts`.
    /// Compaction ceiling in real tokens, before the window cap and calibration.
    pub compaction_tokens: usize,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<crate::config::ReasoningEffort>,
    pub compat: CompatFlags,
    /// The provider's `idle_timeout_secs`, when it sets one.
    pub idle_timeout_secs: Option<u64>,
    /// Hint for 401 responses when a settings API key was withheld from this named provider.
    pub key_hint: Option<String>,
    /// Whether tool results show this model images: settings' `image_input`
    /// when set, else what the model entry declares, else off.
    pub image_input: bool,
    /// Declared token prices (optional; EOQ defaults to `DEFAULT_CACHE_RATIO` when unset).
    pub prices: Option<Prices>,
}

/// The reply limit (leaving 2048 tokens of window) and the input budget's reserve: it, at most max(4096, window/8).
pub(crate) fn reply_limits(context: usize, max_tokens: usize) -> (usize, usize) {
    let limit = max_tokens.max(1).min(context.saturating_sub(2048).max(1));
    (limit, limit.min((context / 8).max(4096)))
}

/// Non-sticky soft-checkpoint first reply ask for Low..Max reasoning effort when `settings.max_tokens` is at its default.
const SOFT_CHECKPOINT_FIRST_ASK_CAP: usize = 4_096;
/// Cumulative pure-thought tokens spent before consecutive pure-thought cuts evict circular reasoning (`4k + 16k + 32k`).
const THOUGHT_LOOP_EVICT_TOKENS: usize = 28_672;
/// Maximum single-request limit for pure-thought continuations and evicted recovery retries.
const THOUGHT_MAX_ASK: usize = 32_768;

/// First ask, reserve, room after a cut call or text (four times the ask, within the ceiling) and ceiling, each within what a `context`-token window leaves (`reply_limits`). The entry's `max_tokens`, the model's longest reply, is the ceiling, and the first ask only where under settings'; one chosen in settings is both, within the entry's. When `settings.max_tokens` is at its default, Low, Medium, High, XHigh, and Max start at `SOFT_CHECKPOINT_FIRST_ASK_CAP` (4,096) within the ceiling while `reply_reserve` keeps the default fallback floor.
/// With neither, the ceiling bounds a thought that never ends: four times the default (or at least `THOUGHT_MAX_ASK` for Low..Max effort so cuts escalate `4,096 -> 16,384 -> 32,768`), or on a vendor's own server a quarter of the window if larger (setup's cap on a maximum a catalog reports).
fn reply_asks(
    context: usize,
    settings: &Settings,
    entry: Option<usize>,
    validated: bool,
) -> (usize, usize, usize, usize) {
    let default = Settings::default().max_tokens;
    let pinned = settings.max_tokens != default;
    let cap = settings
        .max_tokens
        .min(entry.unwrap_or(settings.max_tokens));
    let (base_ask, reserve) = reply_limits(context, cap);
    use crate::config::ReasoningEffort as E;
    let soft_checkpoint = matches!(
        settings.reasoning_effort,
        Some(E::Low | E::Medium | E::High | E::XHigh | E::Max)
    );
    let default_ceiling = if soft_checkpoint {
        (default * 8).max(THOUGHT_MAX_ASK)
    } else {
        default * 4
    };
    let ceiling = if !pinned {
        reply_limits(
            context,
            entry.unwrap_or(if validated {
                (context / 4).max(default_ceiling)
            } else {
                default_ceiling
            }),
        )
        .0
    } else {
        base_ask
    };
    let ask = if pinned {
        base_ask
    } else if soft_checkpoint {
        ceiling.min(SOFT_CHECKPOINT_FIRST_ASK_CAP)
    } else {
        base_ask
    };
    (ask, reserve, ceiling.min(ask.saturating_mul(4)), ceiling)
}

impl ActiveEndpoint {
    /// The limit a request with a `prompt`-token prompt carries: the room it leaves, within the reserve and max_tokens.
    pub(crate) fn reply_limit(&self, prompt: usize) -> usize {
        self.raised_limit(prompt, 0)
    }
    /// [`Self::reply_limit`] with max_tokens doubled `raise` times, within the ceiling: the limit after replies cut in a row.
    pub(crate) fn raised_limit(&self, prompt: usize, raise: u32) -> usize {
        let ask = self
            .max_tokens
            .saturating_mul(1usize.checked_shl(raise).unwrap_or(usize::MAX))
            .min(self.reply_ceiling)
            .max(self.max_tokens);
        self.context_tokens
            .saturating_sub(1024 + prompt)
            .clamp(self.reply_reserve, ask)
    }
    /// The limit of the one request after a reply the limit cut inside a tool call or its text: the room, within what a `prompt`-token prompt leaves.
    pub(crate) fn reply_room(&self, prompt: usize) -> usize {
        self.context_tokens.saturating_sub(1024 + prompt).clamp(
            self.reply_limit(prompt),
            self.reply_room.max(self.max_tokens),
        )
    }
    /// True when Low or higher effort holds its base ask across uncut turns.
    pub(crate) fn keeps_base_ask(&self) -> bool {
        use crate::config::ReasoningEffort as E;
        matches!(
            self.reasoning_effort,
            Some(E::Low | E::Medium | E::High | E::XHigh | E::Max)
        ) && self.reply_ceiling > self.max_tokens
    }
    /// Turn-scoped compaction ceiling (doubles per automatic cut; waits up to 2x before the first edit on a fresh turn).
    pub(crate) fn turn_ceiling(&self, resets: u32, pre_edit: bool) -> usize {
        crate::compaction::turn_ceiling(
            self.compaction_tokens,
            self.context_tokens,
            resets,
            pre_edit,
        )
    }
}

/// Turn-scoped state for reply-limit cuts and adaptive escalation.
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
    pub cooldown: u8,
}

impl CutState {
    pub fn on_cut(&mut self) {
        self.total_cuts += 1;
        self.cooldown = 0;
    }
    fn is_thought_loop(&self, ceiling: usize) -> bool {
        self.thought_cuts >= 2 && self.thought_tokens >= ceiling.clamp(1, THOUGHT_LOOP_EVICT_TOKENS)
    }
    /// Track consecutive pure-thought cuts and cumulative token spend; returns
    /// true once >= 2 consecutive cuts spend `min(ceiling, THOUGHT_LOOP_EVICT_TOKENS)`.
    pub fn note_thought_cut(&mut self, pure_thought: bool, limit: usize, ceiling: usize) -> bool {
        if pure_thought {
            self.thought_cuts += 1;
            self.thought_tokens = self.thought_tokens.saturating_add(limit);
            if self.is_thought_loop(ceiling) {
                self.thought_evictions += 1;
            }
        } else {
            (
                self.thought_cuts,
                self.thought_tokens,
                self.thought_evictions,
            ) = (0, 0, 0);
        }
        self.is_thought_loop(ceiling)
    }
    pub fn on_uncut(&mut self, ep: &ActiveEndpoint, no_room: bool, from_room: bool, out_toks: u64) {
        let was_cut = self.cuts > 0 || self.floor > 0 || from_room;
        let next = if no_room {
            (self.base_raise, self.cooldown) = (0, 0);
            0
        } else if ep.keeps_base_ask() {
            (self.base_raise, self.cooldown) = if was_cut && out_toks > ep.max_tokens as u64 {
                (0, 2)
            } else if !was_cut && self.cooldown > 0 && out_toks > (ep.max_tokens / 2) as u64 {
                (0, self.cooldown - 1)
            } else {
                (0, 0)
            };
            u32::from(self.cooldown > 0)
        } else {
            let up = u32::from(self.total_cuts >= 2)
                .max(u32::from(self.cuts > 1 || self.total_cuts >= 3) * 2);
            (self.base_raise, self.cooldown) = (self.base_raise.max(up), 0);
            self.base_raise
        };
        (
            self.cuts,
            self.thought_cuts,
            self.thought_tokens,
            self.thought_evictions,
            self.stalled,
            self.raise,
            self.floor,
        ) = (0, 0, 0, 0, 0, next, 0);
    }
    pub fn advance(
        &mut self,
        ep: &ActiveEndpoint,
        prompt: usize,
        capped: bool,
        thought: bool,
        no_room: bool,
        kept_thought: bool,
    ) -> Option<u32> {
        let keeps = ep.keeps_base_ask();
        let cap = thought && keeps;
        let evicted = self.is_thought_loop(ep.reply_ceiling);
        let limit = if cap {
            ep.max_tokens
                .saturating_mul(8)
                .min(THOUGHT_MAX_ASK)
                .min(ep.reply_ceiling)
        } else {
            usize::MAX
        };
        if capped && cap {
            let max_raise = (0..=3u32)
                .rfind(|&r| ep.max_tokens.saturating_mul(1 << r).min(ep.reply_ceiling) <= limit)
                .unwrap_or(0);
            self.raise = self.raise.min(max_raise);
        }
        let first_jump = self.raise == 0 && if keeps { self.cuts >= 1 } else { self.cuts > 1 };
        let jump = usize::from(first_jump) * ep.reply_room(prompt).min(limit).saturating_sub(1);
        let min = ep
            .raised_limit(prompt, self.raise)
            .max(if thought { 0 } else { self.floor })
            .max(jump);
        let allow = capped
            && !no_room
            && (self.cuts > 1
                || (self.cuts >= 1 && keeps)
                || self.base_raise > 0
                || self.floor > 0 && !thought);
        let up = allow
            .then(|| {
                (self.raise + 1..self.raise + 32)
                    .find(|&r| (min + 1..=limit).contains(&ep.raised_limit(prompt, r)))
            })
            .flatten();
        self.raise = up.unwrap_or(self.raise);
        let stalled = if cap && kept_thought && self.thought_cuts > 0 {
            self.thought_evictions > 1 || (!evicted && up.is_none() && self.cuts > 3)
        } else {
            up.is_none() && self.cuts > 1
        };
        self.stalled += usize::from(capped && stalled);
        up
    }
    pub fn on_refused(&mut self) {
        (self.raise, self.base_raise, self.cooldown) = (0, 0, 0);
    }
    /// When a multi-step jump is refused, step down to an untried intermediate
    /// raise before abandoning raised limits for the turn.
    pub fn step_down(
        &mut self,
        endpoint: &mut ActiveEndpoint,
        prompt: usize,
        limit: usize,
        accepted: usize,
    ) -> Option<usize> {
        let lower = (self.raise > 1).then(|| endpoint.raised_limit(prompt, self.raise - 1))?;
        (lower < limit && lower > accepted.max(endpoint.reply_limit(prompt))).then(|| {
            self.raise -= 1;
            (self.base_raise, self.cooldown) = (self.base_raise.min(self.raise), 0);
            endpoint.reply_ceiling = endpoint.reply_ceiling.min(lower);
            lower
        })
    }
}

pub fn providers_path(data_dir: &Path) -> PathBuf {
    data_dir.join("providers.json")
}

use std::sync::{Mutex, OnceLock};
#[derive(Default)]
struct ProvidersCache {
    data_dir: PathBuf,
    /// None when the file was missing or unreadable at last load.
    content_hash: Option<u64>,
    map: BTreeMap<String, ProviderConfig>,
    /// The parse error when the file existed but was not valid JSON. Kept so
    /// resolve() and receipts can say "the file is broken" instead of the
    /// misleading "unknown provider" an empty map produces.
    parse_error: Option<String>,
}

/// What the last providers.json read actually found, for receipts and
/// diagnostics: how many providers loaded, whether the file failed to
/// parse (and why), and the content identity of the bytes read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvidersStatus {
    pub count: usize,
    pub names: Vec<String>,
    pub parse_error: Option<String>,
    pub content_hash: Option<u64>,
}

static PROVIDERS_CACHE: OnceLock<Mutex<ProvidersCache>> = OnceLock::new();

/// Drop cached providers so the next load re-reads disk (settings/provider edits).
pub fn invalidate_providers_cache() {
    if let Some(lock) = PROVIDERS_CACHE.get() {
        if let Ok(mut cache) = lock.lock() {
            *cache = ProvidersCache::default();
        }
    }
}

fn content_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn parse_providers_file(text: &str) -> Result<BTreeMap<String, ProviderConfig>, String> {
    // Preserve JSON parse errors so broken `providers.json` isn't misreported as unknown provider.
    let file = serde_json::from_str::<ProvidersFile>(text).map_err(|e| e.to_string())?;
    // A provider with an empty base_url is kept, not dropped: it still shows
    // up in listings and fails loudly at resolve time (MissingEndpoint)
    // instead of silently vanishing from the picker.
    let mut map = file.providers;
    for provider in map.values_mut() {
        provider.base_url = provider.base_url.trim().to_string();
    }
    Ok(map)
}

/// Diagnose `providers.json` for `openmax --check`, reporting parse errors and unknown keys.
pub(crate) fn check_file(path: &Path) -> Option<Result<(usize, Vec<String>), String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(format!("cannot read: {e}"))),
    };
    let file = match serde_json::from_str::<ProvidersFile>(&text) {
        Ok(file) => file,
        Err(e) => return Some(Err(format!("invalid JSON: {e}"))),
    };
    // Any `api_key_env` the file writes, an empty one too, is a credential to judge here.
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    for (name, provider) in &file.providers {
        if name.trim().is_empty() {
            return Some(Err("provider name cannot be empty".into()));
        }
        if name != name.trim() {
            return Some(Err(format!(
                "provider name '{name}' cannot have surrounding whitespace"
            )));
        }
        if provider.chatgpt_account.is_some() {
            if let Err(e) = validate_chatgpt(
                &provider.base_url,
                provider.wire_api,
                provider.api_key.is_some()
                    || !raw["providers"][name]["api_key_env"].is_null()
                    || !provider.headers.is_empty(),
            ) {
                return Some(Err(e));
            }
        }
        let base_url = provider.base_url.trim();
        if base_url.is_empty() {
            return Some(Err(format!("provider '{name}' has an empty base_url")));
        }
        match reqwest::Url::parse(base_url) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => {}
            Ok(_) => {
                return Some(Err(format!(
                    "provider '{name}' base_url must use http or https"
                )))
            }
            Err(e) => {
                return Some(Err(format!(
                    "provider '{name}' has an invalid base_url: {e}"
                )))
            }
        }
        if provider.idle_timeout_secs == Some(0) {
            return Some(Err(format!("provider '{name}' has zero idle_timeout_secs")));
        }
        for (header, value) in &provider.headers {
            if reqwest::header::HeaderName::from_bytes(header.as_bytes()).is_err() {
                return Some(Err(format!(
                    "provider '{name}' has an invalid header name '{header}'"
                )));
            }
            if reqwest::header::HeaderValue::from_str(value).is_err() {
                return Some(Err(format!(
                    "provider '{name}' header '{header}' has an invalid value"
                )));
            }
        }
        for model in &provider.models {
            if model.id.trim().is_empty() {
                return Some(Err(format!(
                    "provider '{name}' contains a model with an empty id"
                )));
            }
            if model.id != model.id.trim() {
                return Some(Err(format!(
                    "provider '{name}' model id '{}' cannot have surrounding whitespace",
                    model.id
                )));
            }
            if model.context_tokens == Some(0) {
                return Some(Err(format!(
                    "provider '{name}' model '{}' has zero context_tokens",
                    model.id
                )));
            }
            if model.max_tokens == Some(0) {
                return Some(Err(format!(
                    "provider '{name}' model '{}' has zero max_tokens",
                    model.id
                )));
            }
        }
    }
    Some(Ok((file.providers.len(), unknown_key_warnings(&text))))
}

/// One warning per key the typed parse silently drops, at every level the
/// file has: top level, provider, model, and compat. Walked from the raw
/// JSON because serde discards the unknown keys it skips.
fn unknown_key_warnings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return out;
    };
    let Some(top) = value.as_object() else {
        return out;
    };
    unknown_keys(top, &["providers"], "at the top level", &mut out);
    let Some(providers) = top.get("providers").and_then(|v| v.as_object()) else {
        return out;
    };
    for (name, provider) in providers {
        let Some(provider) = provider.as_object() else {
            continue;
        };
        unknown_keys(
            provider,
            &[
                "base_url",
                "api_key",
                "api_key_env",
                "headers",
                "models",
                "compat",
                "idle_timeout_secs",
                "wire_api",
                "chatgpt_account",
            ],
            &format!("in provider '{name}'"),
            &mut out,
        );
        if let Some(compat) = provider.get("compat").and_then(|v| v.as_object()) {
            unknown_keys(
                compat,
                &[
                    "use_max_completion_tokens",
                    "send_stream_options",
                    "omit_temperature",
                    "prefer_reasoning_details",
                    "reports_cuts",
                ],
                &format!("in provider '{name}' compat"),
                &mut out,
            );
        }
        for model in provider
            .get("models")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(model) = model.as_object() else {
                continue;
            };
            let id = model.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            unknown_keys(
                model,
                &[
                    "id",
                    "name",
                    "context_tokens",
                    "max_tokens",
                    "compaction_tokens",
                    "image_input",
                    "prices",
                ],
                &format!("in provider '{name}' model '{id}'"),
                &mut out,
            );
            if let Some(prices) = model.get("prices").and_then(|v| v.as_object()) {
                unknown_keys(
                    prices,
                    &[
                        "input",
                        "cached_input",
                        "output",
                        "cache_write",
                        "long_above",
                        "long_multiplier",
                    ],
                    &format!("in provider '{name}' model '{id}' prices"),
                    &mut out,
                );
            }
        }
    }
    out
}

fn unknown_keys(
    obj: &serde_json::Map<String, serde_json::Value>,
    known: &[&str],
    place: &str,
    out: &mut Vec<String>,
) {
    for key in obj.keys() {
        if known.contains(&key.as_str()) {
            continue;
        }
        let hint = known
            .iter()
            .find(|k| crate::doctor::near(k, key))
            .map(|k| format!(", did you mean '{k}'"))
            .unwrap_or_default();
        out.push(format!(
            "unknown key '{key}' {place} configures nothing{hint}"
        ));
    }
}

/// Load named providers (empty map if missing/invalid), cached by `(data_dir, content hash)` under the cache mutex.
pub fn load_providers(data_dir: &Path) -> BTreeMap<String, ProviderConfig> {
    load_snapshot(data_dir).0
}

/// Read catalog and parse status from one consistent cache generation under a single lock hold.
fn load_snapshot(data_dir: &Path) -> (BTreeMap<String, ProviderConfig>, Option<String>) {
    let cache = refreshed_cache(data_dir);
    (cache.map.clone(), cache.parse_error.clone())
}

/// The locked cache, re-read from disk when the content moved. The read runs
/// under the cache mutex; both `load_providers` and `providers_status` go
/// through here so the catalog and its status can never disagree.
fn refreshed_cache(data_dir: &Path) -> std::sync::MutexGuard<'static, ProvidersCache> {
    let path = providers_path(data_dir);
    let mut cache = PROVIDERS_CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let text = std::fs::read_to_string(path).ok();
    let hash = text.as_deref().map(content_hash);
    if cache.data_dir == data_dir && cache.content_hash == hash {
        return cache;
    }
    let (map, parse_error) = match text {
        None => (BTreeMap::new(), None),
        Some(t) => match parse_providers_file(&t) {
            Ok(map) => (map, None),
            Err(e) => (BTreeMap::new(), Some(e)),
        },
    };
    cache.data_dir = data_dir.to_path_buf();
    cache.content_hash = hash;
    cache.map = map;
    cache.parse_error = parse_error;
    cache
}

/// The current read's outcome, through the same cache (and mutex) as
/// [`load_providers`].
pub fn providers_status(data_dir: &Path) -> ProvidersStatus {
    let cache = refreshed_cache(data_dir);
    ProvidersStatus {
        count: cache.map.len(),
        names: cache.map.keys().cloned().collect(),
        parse_error: cache.parse_error.clone(),
        content_hash: cache.content_hash,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// No endpoint configured anywhere; there is no default to fall back to.
    MissingEndpoint,
    /// No model id configured for the resolved endpoint.
    MissingModel,
    /// No context window configured for the resolved model: neither the
    /// provider's model entry nor settings.json says how large it is, and the
    /// harness never guesses one.
    MissingContextTokens,
    /// Fresh-install error naming all missing setup fields (endpoint, model, context window) at once.
    Unconfigured {
        endpoint: bool,
        model: bool,
        context_tokens: bool,
        provider: bool,
    },
    /// Settings named a provider that is not in providers.json.
    UnknownProvider(String),
    /// `providers.json` exists but is invalid JSON (distinct from `UnknownProvider`).
    InvalidProvidersFile(String),
    Authentication(String),
    ReasoningEffort(String),
}

/// How a session or a shell connects a model: what a refusal for a missing
/// endpoint names first.
const CONNECT: &str = "connect a provider with /login in a session or openmax --login from a shell, or choose a connected one with /model";

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::Authentication(message) | ResolveError::ReasoningEffort(message) => f.write_str(message),
            ResolveError::MissingEndpoint => write!(
                f,
                "no model endpoint configured: {CONNECT}; or pass --base-url or set base_url in ~/.openmax/settings.json"
            ),
            ResolveError::MissingModel => write!(
                f,
                "no model configured: pass --model or set model in ~/.openmax/settings.json"
            ),
            ResolveError::MissingContextTokens => write!(
                f,
                "no context window configured: pass --context-tokens or set context_tokens in ~/.openmax/settings.json (read at launch; restart after editing) or in the model's entry in ~/.openmax/providers.json (hot) to what the endpoint actually serves; nothing is queried from the server"
            ),
            ResolveError::Unconfigured { endpoint, model, context_tokens, provider } => {
                let mut what = Vec::new();
                let mut command = vec!["openmax"];
                if *endpoint {
                    what.push("endpoint");
                    command.push("--base-url URL");
                }
                if *model {
                    what.push("model");
                    command.push("--model MODEL");
                }
                if *endpoint {
                    command.push("--api-key '$MY_API_KEY'");
                }
                if *context_tokens {
                    what.push("context window");
                    command.push("--context-tokens TOKENS");
                }
                // First line stands alone for one-line `/status` and `--check`; examples use placeholder values rejected by the parser.
                writeln!(f, "no {} configured: {CONNECT}.", join_list(&what, "or"))?;
                write!(f, "To set it by hand, start openmax with your server's values for the capitals, which are written to ~/.openmax/settings.json where it leaves them unset:\n  {}", command.join(" "))?;
                if *endpoint {
                    write!(f, "\nPass --api-key only for a server that checks one; '$NAME' reads that environment variable when a request is sent.")?;
                }
                if *provider {
                    write!(f, "\nA model's context_tokens can instead go in its entry in ~/.openmax/providers.json, which is read hot.")?;
                }
                Ok(())
            }
            ResolveError::UnknownProvider(name) => write!(
                f,
                "unknown provider '{name}': add it to ~/.openmax/providers.json or clear settings.provider"
            ),
            ResolveError::InvalidProvidersFile(err) => write!(
                f,
                "~/.openmax/providers.json is invalid JSON: {err} — every provider is unavailable until it parses; fix the file (openmax --check names problems) or clear settings.provider"
            ),
        }
    }
}

/// The multi-missing error. A single missing field has its own variant with
/// its own guidance, so this refuses to stand in for one.
fn unconfigured(endpoint: bool, model: bool, context_tokens: bool, provider: bool) -> ResolveError {
    debug_assert!(
        [endpoint, model, context_tokens]
            .iter()
            .filter(|m| **m)
            .count()
            > 1,
        "one missing field has its own variant"
    );
    ResolveError::Unconfigured {
        endpoint,
        model,
        context_tokens,
        provider,
    }
}

/// "a", "a or b", "a, b or c": the missing settings as a sentence reads them.
fn join_list(items: &[&str], last: &str) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_string(),
        [head @ .., tail] => format!("{} {last} {tail}", head.join(", ")),
    }
}

/// Resolve the active endpoint from `settings` + `providers.json` (never silently falls back from a named provider).
pub fn resolve(settings: &Settings, data_dir: &Path) -> Result<ActiveEndpoint, ResolveError> {
    let endpoint = resolve_endpoint(settings, data_dir)?;
    // Registries built from here on tell the model read_file shows images
    // (`tools::IMAGE_INPUT`): a run's first resolve comes before its session's.
    crate::tools::IMAGE_INPUT.store(endpoint.image_input, std::sync::atomic::Ordering::Relaxed);
    Ok(endpoint)
}

/// Resolve without changing the tool registry's image-input default.
pub fn resolve_endpoint(
    settings: &Settings,
    data_dir: &Path,
) -> Result<ActiveEndpoint, ResolveError> {
    let (providers, parse_error) = load_snapshot(data_dir);
    let provider_name = settings
        .provider
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref name) = provider_name {
        let Some(p) = providers.get(name) else {
            // An empty catalog because the file failed to parse is the
            // file's fault, not the name's: say so - from the same snapshot
            // the lookup used.
            if let Some(err) = parse_error {
                return Err(ResolveError::InvalidProvidersFile(err));
            }
            return Err(ResolveError::UnknownProvider(name.clone()));
        };
        let chatgpt = match &p.chatgpt_account {
            Some(account) => {
                validate_chatgpt(
                    &p.base_url,
                    p.wire_api,
                    p.api_key.is_some() || !p.api_key_env.is_empty() || !p.headers.is_empty(),
                )
                .map_err(ResolveError::Authentication)?;
                Some(
                    crate::chatgpt::connection(data_dir, account)
                        .map_err(ResolveError::Authentication)?,
                )
            }
            None => None,
        };
        let base_url = p.base_url.trim();
        if base_url.is_empty() {
            return Err(ResolveError::MissingEndpoint);
        }
        validate_reasoning_effort(
            base_url,
            p.wire_api,
            settings.model.trim(),
            settings.reasoning_effort,
        )
        .map_err(ResolveError::ReasoningEffort)?;
        let model = settings.model.trim();
        if model.is_empty() {
            // A catalog that sizes its models only lacks the choice; when
            // nothing sizes any model, the window is missing as well.
            let nothing_sized = settings.context_tokens.is_none()
                && p.models.iter().all(|m| m.context_tokens.is_none());
            if nothing_sized {
                return Err(unconfigured(false, true, true, true));
            }
            return Err(ResolveError::MissingModel);
        }
        let model_entry = p.models.iter().find(|m| m.id == model);
        let context_tokens = model_entry
            .and_then(|m| m.context_tokens)
            .or(settings.context_tokens)
            .ok_or(ResolveError::MissingContextTokens)?
            .max(1);
        let reports_cuts =
            chatgpt.is_none() && p.wire_api.reports_cuts(base_url, p.compat.reports_cuts);
        let (max_tokens, reply_reserve, reply_room, reply_ceiling) = reply_asks(
            context_tokens,
            settings,
            model_entry.and_then(|m| m.max_tokens),
            reports_cuts,
        );
        // The settings key was configured for settings.base_url: a provider
        // with no key of its own inherits it only when it is that server.
        // Sent anywhere else, it hands one server's credential to another.
        let (api_key, key_hint) = if chatgpt.is_some() {
            (None, None)
        } else {
            match provider_key(p.api_key.as_deref(), &p.api_key_env) {
                Some(key) => (Some(key), None),
                None => match settings_key(settings.api_key.as_deref()) {
                    Some(key) if same_server(base_url, &settings.base_url) => (Some(key), None),
                    Some(_) => (None, Some(withheld_key_hint(name, p))),
                    None => (None, None),
                },
            }
        };
        let headers = expand_headers(&p.headers);
        return Ok(ActiveEndpoint {
            wire_api: p.wire_api,
            chatgpt,
            provider: Some(name.clone()),
            base_url: base_url.to_string(),
            api_key,
            headers,
            model: model.to_string(),
            context_tokens,
            max_tokens,
            reply_reserve,
            reply_room,
            reply_ceiling,
            reports_cuts,
            compaction_tokens: settings
                .compaction_tokens
                .or_else(|| model_entry.and_then(|m| m.compaction_tokens))
                .unwrap_or_else(|| default_compaction_tokens(context_tokens)),
            temperature: if p.compat.omit_temperature {
                None
            } else {
                settings.temperature
            },
            reasoning_effort: settings.reasoning_effort,
            compat: p.compat.clone(),
            idle_timeout_secs: p.idle_timeout_secs,
            key_hint,
            image_input: settings
                .image_input
                .unwrap_or(model_entry.is_some_and(|m| m.image_input)),
            prices: model_entry.and_then(|m| m.prices),
        });
    }

    // Flat settings path when no provider is selected. No endpoint or model
    // means no request: there is no default server to guess at.
    let base_url = settings.base_url.trim();
    validate_reasoning_effort(
        base_url,
        WireApi::ChatCompletions,
        settings.model.trim(),
        settings.reasoning_effort,
    )
    .map_err(ResolveError::ReasoningEffort)?;
    let model = settings.model.trim();
    let missing = [
        base_url.is_empty(),
        model.is_empty(),
        settings.context_tokens.is_none(),
    ];
    if missing.iter().filter(|m| **m).count() > 1 {
        return Err(unconfigured(missing[0], missing[1], missing[2], false));
    }
    if base_url.is_empty() {
        return Err(ResolveError::MissingEndpoint);
    }
    if model.is_empty() {
        return Err(ResolveError::MissingModel);
    }
    let context_tokens = settings
        .context_tokens
        .ok_or(ResolveError::MissingContextTokens)?
        .max(1);
    let (max_tokens, reply_reserve, reply_room, reply_ceiling) =
        reply_asks(context_tokens, settings, None, false);
    Ok(ActiveEndpoint {
        wire_api: WireApi::ChatCompletions,
        chatgpt: None,
        provider: None,
        base_url: base_url.to_string(),
        api_key: settings_key(settings.api_key.as_deref()),
        headers: Vec::new(),
        model: model.to_string(),
        context_tokens,
        max_tokens,
        reply_reserve,
        reply_room,
        reply_ceiling,
        reports_cuts: false,
        compaction_tokens: settings
            .compaction_tokens
            .unwrap_or_else(|| default_compaction_tokens(context_tokens)),
        temperature: settings.temperature,
        reasoning_effort: settings.reasoning_effort,
        compat: CompatFlags::default(),
        idle_timeout_secs: None,
        key_hint: None,
        image_input: settings.image_input.unwrap_or(false),
        prices: None,
    })
}

/// Chat Completions providers that keep a prompt cache per server and send a
/// conversation's requests to one server by a header: host ("" for none), model
/// id prefix (see `serves`), header. Modal's GLM NVFP4 caches without its key.
pub const CACHE_ROUTES: &[(&str, &str, &str)] = &[
    ("api.x.ai", "grok-", "x-grok-conv-id"),
    ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key"),
];

/// Chat Completions routes needing `cache_control` markers: host, model prefix.
pub const CACHE_MARKS: &[(&str, &str)] = &[
    ("openrouter.ai", "anthropic/"),
    ("openrouter.ai", "google/gemini-"),
];

/// Responses servers that refuse `additional_tools` in `input`: host, model prefix.
pub const TOOLS_FIELD: &[(&str, &str)] = &[("api.x.ai", "grok-")];

pub(crate) fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim())
        .ok()?
        .host_str()
        .map(str::to_owned)
}

pub(crate) fn is_loopback_host(host: &str, any: bool) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(|i| {
            i.to_canonical().is_loopback() || (any && i.to_canonical().is_unspecified())
        })
}

/// Models supporting mid-conversation reasoning effort updates (GPT-6+ via `configuration_update`; Claude via `EFFORT_BETA`).
pub const EFFORT_UPDATES: &[(WireApi, &str)] = &[
    (WireApi::Responses, "gpt-6"),
    (WireApi::Anthropic, "claude-opus-5"),
    (WireApi::Anthropic, "claude-sonnet-5-5"),
    (WireApi::Anthropic, "claude-haiku-5-5"),
    (WireApi::Anthropic, "claude-fable-5-1"),
    (WireApi::Anthropic, "claude-mythos-5-1"),
];
pub const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";

/// Whether a wire/model route supports mid-conversation effort updates without changing top-level effort.
pub(crate) fn route_supports_effort_updates(wire: WireApi, model: &str, chatgpt: bool) -> bool {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !chatgpt
        && EFFORT_UPDATES
            .iter()
            .any(|(w, prefix)| *w == wire && model.starts_with(prefix))
}

/// Whether a Responses API model accepts OpenAI's `text.verbosity` control.
pub(crate) fn route_supports_text_verbosity(model: &str) -> bool {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    model.starts_with("gpt-5") || model.starts_with("gpt-6")
}

/// Routes that reject unsupported reasoning effort levels with 400 (e.g. xAI grok-4.5+: low..xhigh).
pub const EFFORT_LEVELS: &[(&str, &str, &[&str])] = &[(
    "api.x.ai",
    "grok-4.",
    &["default", "low", "medium", "high", "xhigh"],
)];

/// Supported reasoning effort levels for a route (`"default"` first; empty on Anthropic's compat route).
pub fn effort_levels(base: &str, wire: WireApi, model: &str) -> &'static [&'static str] {
    match EFFORT_LEVELS
        .iter()
        .find(|(host, prefix, _)| serves(base, model, host, prefix))
    {
        Some((.., levels)) => levels,
        None if wire == WireApi::Anthropic => &["default", "low", "medium", "high", "xhigh", "max"],
        None if url_host(base).as_deref() == Some("api.anthropic.com") => &["default"],
        None => &crate::config::ReasoningEffort::LEVELS,
    }
}

/// Refuse a level the route does not take before a request is spent on it.
pub fn validate_reasoning_effort(
    base: &str,
    wire: WireApi,
    model: &str,
    effort: Option<crate::config::ReasoningEffort>,
) -> Result<(), String> {
    let levels = effort_levels(base, wire, model);
    match effort.map(crate::config::ReasoningEffort::as_str) {
        Some(_) if levels == ["default"] => Err(
            "this endpoint ignores reasoning effort; choose /effort default or --effort default"
                .into(),
        ),
        Some(level) if !levels.contains(&level) => Err(format!(
            "this endpoint does not take reasoning effort {level}; choose {}",
            join_list(levels, "or")
        )),
        _ => Ok(()),
    }
}

/// Whether a request to `base` for `model` reaches the provider known by
/// `host` (unless empty), or by a model id `prefix` (so behind a proxy or
/// gateway too): over the whole id if it names a vendor, else after any `vendor/`.
pub(crate) fn serves(base: &str, model: &str, host: &str, prefix: &str) -> bool {
    let (model, whole) = (model.to_ascii_lowercase(), prefix.contains('/'));
    (!host.is_empty() && url_host(base).as_deref() == Some(host))
        || (if whole {
            model.as_str()
        } else {
            model.rsplit('/').next().unwrap_or_default()
        })
        .starts_with(prefix)
}

fn validate_chatgpt(base: &str, wire: WireApi, extra_credentials: bool) -> Result<(), String> {
    if base != crate::chatgpt::API || wire != WireApi::Responses || extra_credentials {
        return Err("ChatGPT requires wire_api responses, base_url https://api.openai.com/v1, and no api_key, api_key_env or headers".into());
    }
    Ok(())
}

/// A provider's own key: its `api_key`, else the first non-empty variable
/// its `api_key_env` names.
fn provider_key(key: Option<&str>, env: &[String]) -> Option<String> {
    if let Some(v) = key.and_then(expand_secret).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    for name in env {
        if let Ok(v) = std::env::var(name) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// The key configured for settings.base_url: settings.api_key, else
/// `OPENMAX_API_KEY`.
fn settings_key(key: Option<&str>) -> Option<String> {
    provider_key(key, &["OPENMAX_API_KEY".into()])
}

/// Collect labelled credential values from env, settings, `providers.json` keys/headers, and ChatGPT tokens.
pub(crate) fn credentials(
    settings_api_key: Option<&str>,
    data_dir: &Path,
) -> Vec<(String, String)> {
    let env = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    let mut found: Vec<_> = env.filter(|(name, _)| secret_name(name)).collect();
    found.extend(settings_key(settings_api_key).map(|key| ("settings api_key".into(), key)));
    found.extend(crate::chatgpt::stored_tokens(data_dir));
    for (name, p) in load_snapshot(data_dir).0 {
        found.extend(
            p.api_key
                .as_deref()
                .and_then(expand_secret)
                .map(|key| (format!("provider {name} api_key"), key)),
        );
        found.extend(
            p.api_key_env
                .iter()
                .filter_map(|var| Some((var.clone(), std::env::var(var).ok()?))),
        );
        for (header, value) in expand_headers(&p.headers) {
            found.extend(
                value
                    .split_once(' ')
                    .map(|(_, token)| (format!("provider {name} header {header}"), token.into())),
            );
            found.push((format!("provider {name} header {header}"), value));
        }
    }
    found
}

/// Whether a variable's name marks its value as a credential, by its end
/// only: `GITHUB_TOKEN` does, `GITHUB_TOKEN_PATH` and `CONTEXT_TOKENS` do not.
fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "SECRET_KEY",
        "PRIVATE_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
    ]
    .iter()
    .any(|end| name.ends_with(end))
}

/// Replace exact credential values (>= 12 bytes, longest first) with `[redacted <label>]`.
pub(crate) fn redact<'a>(text: &'a str, found: &[(String, String)]) -> std::borrow::Cow<'a, str> {
    let values = found.iter().flat_map(|(label, value)| {
        value
            .split(['\n', '\r'])
            .chain([value.as_str()])
            .map(move |v| (label, v))
    });
    let mut found: Vec<_> = values
        .map(|(label, value)| (label, value.trim()))
        .filter(|(_, v)| v.len() >= 12)
        .collect();
    found.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    let mut text = std::borrow::Cow::Borrowed(text);
    for (label, value) in found {
        if text.contains(value) {
            text = text
                .replace(
                    value,
                    &format!("[redacted {}]", crate::text::one_line(label)),
                )
                .into();
        }
    }
    text
}

/// Whether two base URLs name the same server: scheme, host, and port
/// (explicit or the scheme's default) all match. The path does not count.
/// A URL that does not parse matches nothing.
pub(crate) fn same_server(a: &str, b: &str) -> bool {
    let server = |url: &str| {
        let url = reqwest::Url::parse(url.trim()).ok()?;
        Some((
            url.scheme().to_string(),
            url.host_str()?.to_string(),
            url.port_or_known_default()?,
        ))
    };
    server(a).is_some_and(|a| server(b) == Some(a))
}

/// What a 401 from provider `name` adds when the settings key was withheld
/// from it: that the settings key was not sent, and how to give the provider
/// its own. It must hold however the provider authenticates, since one that
/// sends a credential through its own `headers` gets this hint too.
fn withheld_key_hint(name: &str, p: &ProviderConfig) -> String {
    let fix = match p.api_key_env.first() {
        Some(var) => format!("export {var}, which provider '{name}' reads its key from"),
        None => format!(
            "give provider '{name}' its own key with api_key_env in ~/.openmax/providers.json"
        ),
    };
    format!(
        " (the key in settings.json or OPENMAX_API_KEY was not sent: it goes only to the server settings.base_url names, by scheme, host, and port; {fix})"
    )
}

/// Expand secrets:
/// - `$$...` → literal starting with `$` (escape)
/// - `$ENV_VAR` → environment value
/// - otherwise literal (trimmed). Empty → None.
pub(crate) fn expand_secret(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("$$") {
        return Some(format!("${rest}"));
    }
    if let Some(rest) = s.strip_prefix('$') {
        let name = rest.trim();
        if name.is_empty() {
            return None;
        }
        return std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
    }
    Some(s.to_string())
}

/// The headers to send: each named one whose value expands (`expand_secret`
/// never yields an empty one), so a header whose secret env is unset is
/// skipped rather than sent empty.
pub fn expand_headers(map: &BTreeMap<String, String>) -> Vec<(String, String)> {
    map.iter()
        .filter(|(k, _)| !k.trim().is_empty())
        .filter_map(|(k, v)| Some((k.trim().to_string(), expand_secret(v)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;

    fn write_providers(dir: &Path, json: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(providers_path(dir), json).unwrap();
    }

    /// Image input follows the model entry: on for a model that declares it,
    /// off for one that does not and on the flat path, and `image_input` in
    /// settings overrides either way. Read through `resolve_endpoint`, so
    /// the process-wide description switch stays as other tests expect it.
    #[test]
    fn image_input_follows_the_model_entry_unless_settings_set_it() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://127.0.0.1:9/v1","models":[
            {"id":"sees","context_tokens":65536,"image_input":true},{"id":"blind","context_tokens":65536}]}}}"#,
        );
        invalidate_providers_cache();
        let on = |model: &str, setting: Option<bool>| {
            let s = Settings {
                provider: Some("p".into()),
                model: model.into(),
                image_input: setting,
                ..Default::default()
            };
            resolve_endpoint(&s, &dir).unwrap().image_input
        };
        assert_eq!(
            [
                on("sees", None),
                on("sees", Some(false)),
                on("blind", None),
                on("blind", Some(true))
            ],
            [true, false, false, true]
        );
        let flat = |setting| Settings {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "m".into(),
            context_tokens: Some(65_536),
            image_input: setting,
            ..Default::default()
        };
        assert!(!resolve_endpoint(&flat(None), &dir).unwrap().image_input);
        assert!(
            resolve_endpoint(&flat(Some(true)), &dir)
                .unwrap()
                .image_input
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_providers_file_uses_flat_settings() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        invalidate_providers_cache();
        let s = Settings {
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen".into(),
            api_key: Some("k".into()),
            context_tokens: Some(32_768),
            ..Default::default()
        };
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(ep.model, "qwen");
        assert_eq!(ep.api_key.as_deref(), Some("k"));
        assert!(ep.provider.is_none());
        assert!(ep.compat.send_stream_options);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn check_file_reports_valid_and_invalid_provider_documents() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("providers.json");
        std::fs::write(
            &path,
            r#"{"providers":{"local":{"base_url":"http://127.0.0.1:11434/v1","models":[{"id":"coder"}]}}}"#,
        )
        .unwrap();
        assert_eq!(check_file(&path).unwrap().unwrap(), (1, Vec::new()));

        let plan = serde_json::json!({"base_url":crate::chatgpt::API,"wire_api":"responses","chatgpt_account":"work"});
        std::fs::write(
            &path,
            serde_json::json!({"providers":{"plan":plan}}).to_string(),
        )
        .unwrap();
        assert_eq!(check_file(&path).unwrap().unwrap(), (1, Vec::new()));
        for (key, value) in [
            ("api_key", serde_json::json!("fixture")),
            ("api_key_env", serde_json::json!("PLAN_KEY")),
            ("headers", serde_json::json!({"X-Key":"fixture"})),
        ] {
            let mut invalid = plan.clone();
            invalid[key] = value;
            std::fs::write(
                &path,
                serde_json::json!({"providers":{"plan":invalid}}).to_string(),
            )
            .unwrap();
            assert!(
                check_file(&path).unwrap().is_err(),
                "accepted {key} on a plan provider"
            );
        }

        std::fs::write(&path, r#"{"providers":{"local":{"base_url":"not a url"}}}"#).unwrap();
        assert!(check_file(&path)
            .unwrap()
            .unwrap_err()
            .contains("invalid base_url"));

        std::fs::write(
            &path,
            r#"{"providers":{" local ":{"base_url":"http://localhost/v1"}}}"#,
        )
        .unwrap();
        assert!(check_file(&path)
            .unwrap()
            .unwrap_err()
            .contains("provider name ' local '"));

        std::fs::write(
            &path,
            r#"{"providers":{"local":{"base_url":"http://localhost/v1","models":[{"id":" coder "}]}}}"#,
        )
        .unwrap();
        assert!(check_file(&path)
            .unwrap()
            .unwrap_err()
            .contains("model id ' coder '"));

        std::fs::write(&path, "{not json").unwrap();
        assert!(check_file(&path)
            .unwrap()
            .unwrap_err()
            .contains("invalid JSON"));

        // An idle interval is a known key; zero would end every attempt at once.
        std::fs::write(
            &path,
            r#"{"providers":{"slow":{"base_url":"http://localhost/v1","idle_timeout_secs":1800}}}"#,
        )
        .unwrap();
        assert_eq!(check_file(&path).unwrap().unwrap(), (1, Vec::new()));
        std::fs::write(
            &path,
            r#"{"providers":{"slow":{"base_url":"http://localhost/v1","idle_timeout_secs":0}}}"#,
        )
        .unwrap();
        assert!(check_file(&path)
            .unwrap()
            .unwrap_err()
            .contains("zero idle_timeout_secs"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Serde skips keys it does not know, so "modles" deserializes cleanly
    /// and the models list it was meant to be stays empty, with nothing
    /// anywhere saying why. The validator must name each ignored key, at
    /// every level of the file, with the near-miss it was probably meant
    /// to be - the same suggestion shape rules and hook filters get.
    #[test]
    fn check_file_names_unknown_keys_at_every_level() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("providers.json");

        std::fs::write(
            &path,
            r#"{"provider":{"local":{"base_url":"http://localhost/v1"}}}"#,
        )
        .unwrap();
        let (count, warnings) = check_file(&path).unwrap().unwrap();
        assert_eq!(count, 0, "the typo'd top-level key configures no providers");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("'provider'"), "{}", warnings[0]);
        assert!(
            warnings[0].contains("did you mean 'providers'"),
            "{}",
            warnings[0]
        );

        std::fs::write(
            &path,
            concat!(
                r#"{"providers":{"orl":{"base_url":"http://localhost/v1","modles":[],"#,
                r#""compat":{"use_max_completion_token":true},"#,
                r#""models":[{"id":"m","contex_tokens":9000,"compaction_tokens":30000}]}}}"#,
            ),
        )
        .unwrap();
        let (count, warnings) = check_file(&path).unwrap().unwrap();
        assert_eq!(count, 1);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("'modles' in provider 'orl'")
                    && w.contains("did you mean 'models'")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("'use_max_completion_token'")
                    && w.contains("compat")
                    && w.contains("did you mean 'use_max_completion_tokens'")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("'contex_tokens'")
                && w.contains("model 'm'")
                && w.contains("did you mean 'context_tokens'")),
            "{warnings:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn load_providers_cache_hits_second_call() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"x":{"base_url":"http://x/v1","models":[{"id":"m"}]}}}"#,
        );
        invalidate_providers_cache();
        let a = load_providers(&dir);
        let b = load_providers(&dir);
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert!(a.contains_key("x") && b.contains_key("x"));
        // After invalidate, still correct.
        invalidate_providers_cache();
        let c = load_providers(&dir);
        assert!(c.contains_key("x"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn load_providers_detects_same_length_same_mtime_edit() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"aa":{"base_url":"http://a/v1","models":[{"id":"m"}]}}}"#,
        );
        invalidate_providers_cache();
        let path = providers_path(&dir);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let a = load_providers(&dir);
        assert!(a.contains_key("aa"));

        // Same byte length, pinned mtime: only the bytes differ. An
        // mtime-keyed cache would keep serving the old endpoint map.
        write_providers(
            &dir,
            r#"{"providers":{"bb":{"base_url":"http://b/v1","models":[{"id":"m"}]}}}"#,
        );
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(mtime).unwrap();
        drop(f);

        let b = load_providers(&dir);
        assert!(
            b.contains_key("bb"),
            "same-tick edit must invalidate the cache"
        );
        assert!(!b.contains_key("aa"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn named_provider_overrides_base_url_and_headers() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{
              "providers": {
                "or": {
                  "base_url": "https://openrouter.ai/api/v1",
                  "api_key": "sk-test",
                  "headers": { "X-Title": "Open Max" },
                  "models": [{ "id": "m1", "context_tokens": 64000, "max_tokens": 2048 }]
                }
              }
            }"#,
        );
        let s = Settings {
            provider: Some("or".into()),
            model: "m1".into(),
            base_url: "http://ignored".into(),
            ..Default::default()
        };
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.provider.as_deref(), Some("or"));
        assert_eq!(ep.base_url, "https://openrouter.ai/api/v1");
        assert!(ep.compat.send_stream_options && !ep.compat.omit_temperature);
        // A flag written as null reads as one left out.
        let nulls = r#"{"providers":{"p":{"base_url":"http://x/v1","compat":{"send_stream_options":null,"omit_temperature":null}}}}"#;
        let compat = &parse_providers_file(nulls).unwrap()["p"].compat;
        assert!(
            compat.send_stream_options && !compat.omit_temperature,
            "{compat:?}"
        );
        assert_eq!(ep.api_key.as_deref(), Some("sk-test"));
        assert_eq!(ep.context_tokens, 64000);
        assert_eq!(ep.max_tokens, 2048);
        assert_eq!(
            (ep.reply_room, ep.reply_room(0)),
            (2048, 2048),
            "a limit the model's entry sets is a ceiling for the request after a cut too"
        );
        assert!(ep
            .headers
            .iter()
            .any(|(k, v)| k == "X-Title" && v == "Open Max"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// With `compaction_tokens` unset in settings and in the model entry, the
    /// soft ceiling is four fifths of the window, whatever its size. An
    /// explicit setting wins over the model entry's value, and both win over
    /// the window default. The input budget still caps the trigger.
    #[test]
    fn the_default_compaction_ceiling_follows_the_context_window() {
        let expected = |window: usize| window * 4 / 5;
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://127.0.0.1:9/v1","models":[
                {"id":"w131k","context_tokens":131072},
                {"id":"w1000k","context_tokens":1000000},
                {"id":"w200k","context_tokens":200000},
                {"id":"w400k","context_tokens":400000},
                {"id":"w600k","context_tokens":600000},
                {"id":"w1m","context_tokens":1048576},
                {"id":"pinned","context_tokens":1048576,"compaction_tokens":220000},
                {"id":"unsized"}
            ]}}}"#,
        );
        invalidate_providers_cache();
        let resolve_with = |model: &str, setting: Option<usize>, window: Option<usize>| {
            let s = Settings {
                provider: Some("p".into()),
                model: model.into(),
                compaction_tokens: setting,
                context_tokens: window,
                ..Default::default()
            };
            resolve(&s, &dir)
        };
        let ceiling = |model: &str, setting: Option<usize>, window: Option<usize>| {
            resolve_with(model, setting, window)
                .unwrap()
                .compaction_tokens
        };
        for (model, window) in [
            ("w131k", 131_072),
            ("w200k", 200_000),
            ("w400k", 400_000),
            ("w600k", 600_000),
            ("w1000k", 1_000_000),
            ("w1m", 1_048_576),
        ] {
            assert_eq!(ceiling(model, None, None), expected(window), "{model}");
        }
        assert_eq!(ceiling("w131k", None, None), 104_857);
        assert_eq!(ceiling("w200k", None, None), 160_000);
        assert_eq!(ceiling("w1000k", None, None), 800_000);
        assert_eq!(ceiling("w1m", None, None), 838_860);
        // The trigger is the ceiling capped by the input budget (the window
        // less the reply reserve and 1,024): under it on these windows,
        // binding on a tiny one.
        let trigger = |window: usize| {
            let s = Settings {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "m".into(),
                context_tokens: Some(window),
                ..Default::default()
            };
            let ep = resolve(&s, &dir).unwrap();
            crate::compaction::requested_trigger(
                ep.compaction_tokens,
                None,
                window - ep.reply_reserve - 1024,
            )
        };
        assert_eq!(
            trigger(131_072),
            104_857,
            "the budget, 125,952, does not bind"
        );
        assert_eq!(
            trigger(1_048_576),
            838_860,
            "the budget, 1,043,456, does not bind"
        );
        assert_eq!(
            trigger(16_384),
            16_384 - 4_096 - 1_024,
            "the budget binds on a tiny window"
        );
        // An entry without a window takes the settings window, and the
        // ceiling follows that; with no window anywhere nothing resolves.
        assert_eq!(
            ceiling("unsized", None, Some(1_048_576)),
            expected(1_048_576)
        );
        assert!(matches!(
            resolve_with("unsized", None, None),
            Err(ResolveError::MissingContextTokens)
        ));
        // The model entry's value beats the window default; the setting
        // beats both.
        assert_eq!(ceiling("pinned", None, None), 220_000);
        assert_eq!(ceiling("pinned", Some(180_000), None), 180_000);
        assert_eq!(ceiling("w1m", Some(100_000), None), 100_000);

        // The flat settings path, with no provider selected, follows the
        // same rule.
        let flat = |setting: Option<usize>, window: usize| {
            let s = Settings {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "m".into(),
                compaction_tokens: setting,
                context_tokens: Some(window),
                ..Default::default()
            };
            resolve(&s, &dir).unwrap().compaction_tokens
        };
        for window in [131_072, 200_000, 400_000, 600_000, 1_000_000, 1_048_576] {
            assert_eq!(flat(None, window), expected(window), "flat {window}");
        }
        assert_eq!(flat(Some(120_000), 1_048_576), 120_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn api_key_env_and_dollar_expansion() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        let var = format!("OPENMAX_TEST_KEY_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&var, "from-env");
        write_providers(
            &dir,
            &format!(
                r#"{{
              "providers": {{
                "a": {{
                  "base_url": "http://a/v1",
                  "api_key_env": "{var}"
                }},
                "b": {{
                  "base_url": "http://b/v1",
                  "api_key": "${var}"
                }}
              }}
            }}"#
            ),
        );
        let mut s = Settings {
            provider: Some("a".into()),
            model: "m".into(),
            context_tokens: Some(32_768),
            ..Default::default()
        };
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.api_key.as_deref(), Some("from-env"));
        s.provider = Some("b".into());
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.api_key.as_deref(), Some("from-env"));
        std::env::remove_var(&var);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The bug this guards: a provider with no key of its own was handed the
    /// key settings.json holds for settings.base_url, whatever host the
    /// provider names, so one server's credential went to another. Only the
    /// same scheme, host, and port inherits it (the path does not matter);
    /// any other provider resolves with no key and a hint for the 401 it
    /// will get, naming how to give it its own.
    #[test]
    fn a_settings_key_is_inherited_only_by_its_own_host() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        let unset = format!("OPENMAX_TEST_UNSET_{}", uuid::Uuid::new_v4().simple());
        let sized = r#""models": [{"id": "m", "context_tokens": 8192}]"#;
        write_providers(
            &dir,
            &format!(
                r#"{{"providers": {{
                  "same": {{"base_url": "https://API.example.com:443/v2", {sized}}},
                  "other_host": {{"base_url": "https://other.example.net/v1", {sized}}},
                  "other_port": {{"base_url": "https://api.example.com:8443/v1", {sized}}},
                  "plain": {{"base_url": "http://api.example.com/v1", {sized}}},
                  "unset_env": {{"base_url": "https://other.example.net/v1", "api_key_env": "{unset}", {sized}}}
                }}}}"#
            ),
        );
        let mut s = Settings {
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-settings".into()),
            model: "m".into(),
            provider: Some("same".into()),
            ..Default::default()
        };
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.api_key.as_deref(), Some("sk-settings"));
        assert_eq!(ep.key_hint, None);

        for name in ["other_host", "other_port", "plain"] {
            s.provider = Some(name.into());
            let ep = resolve(&s, &dir).unwrap();
            assert_eq!(ep.api_key, None, "{name} is another server");
            let hint = ep
                .key_hint
                .expect("a withheld key explains the 401 it causes");
            assert!(
                hint.contains(&format!("provider '{name}'")) && hint.contains("api_key_env"),
                "{hint}"
            );
        }
        // A provider whose own variable is unset is told to set that one.
        s.provider = Some("unset_env".into());
        let ep = resolve(&s, &dir).unwrap();
        assert_eq!(ep.api_key, None);
        assert!(ep.key_hint.is_some_and(|hint| hint.contains(&unset)));

        // With no settings.base_url, the key belongs to no provider's host.
        s.provider = Some("same".into());
        s.base_url.clear();
        assert_eq!(resolve(&s, &dir).unwrap().api_key, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_provider_errors() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(&dir, r#"{"providers":{}}"#);
        let s = Settings {
            provider: Some("missing".into()),
            base_url: "http://flat/v1".into(),
            ..Default::default()
        };
        let err = resolve(&s, &dir).unwrap_err();
        assert!(matches!(err, ResolveError::UnknownProvider(_)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A providers.json that is not valid JSON parsed to an EMPTY catalog
    /// silently, so a named provider surfaced as "unknown provider" - a
    /// repair pointed at the wrong problem. The parse error must survive to
    /// both the status surface and the resolve error.
    #[test]
    fn a_malformed_providers_file_fails_loudly_not_as_unknown_provider() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(&dir, r#"{"providers": {"xai": {"base_url": }"#);
        let status = providers_status(&dir);
        assert_eq!(status.count, 0);
        let err = status
            .parse_error
            .expect("the parse error is kept, not swallowed");
        assert!(!err.is_empty());

        let s = Settings {
            provider: Some("xai".into()),
            model: "m".into(),
            ..Default::default()
        };
        let resolved = resolve(&s, &dir).unwrap_err();
        assert!(
            matches!(resolved, ResolveError::InvalidProvidersFile(_)),
            "a broken file is the file's fault, not the name's: {resolved:?}"
        );
        assert!(resolved.to_string().contains("invalid JSON"), "{resolved}");

        // A genuinely unknown name in a VALID file keeps the old error.
        write_providers(&dir, r#"{"providers":{}}"#);
        let resolved = resolve(&s, &dir).unwrap_err();
        assert!(matches!(resolved, ResolveError::UnknownProvider(_)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dollar_escape_and_skip_empty_header_env() {
        assert_eq!(expand_secret("$$secret").as_deref(), Some("$secret"));
        let mut map = BTreeMap::new();
        map.insert("X-A".into(), "$NO_SUCH_OPENMAX_ENV_VAR_ZZZ".into());
        map.insert("X-B".into(), "ok".into());
        map.insert(" X-C ".into(), " padded ".into());
        map.insert("  ".into(), "nameless".into());
        map.insert("X-D".into(), "  ".into());
        let headers = expand_headers(&map);
        assert_eq!(
            headers,
            vec![("X-C".into(), "padded".into()), ("X-B".into(), "ok".into())]
        );
    }

    #[test]
    fn empty_flat_settings_fail_closed() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = resolve(&Settings::default(), &dir).unwrap_err();
        assert!(
            matches!(
                err,
                ResolveError::Unconfigured {
                    endpoint: true,
                    model: true,
                    context_tokens: true,
                    ..
                }
            ),
            "{err:?}"
        );
        let s = Settings {
            base_url: "http://127.0.0.1:11434/v1".into(),
            context_tokens: Some(8192),
            ..Default::default()
        };
        let err = resolve(&s, &dir).unwrap_err();
        assert!(matches!(err, ResolveError::MissingModel), "{err:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A fresh install is missing all three settings. Settings are read at
    /// launch, so an error that named one field at a time cost an edit and a
    /// restart per field; one error names them all in a few lines: the
    /// commands that connect a model first, then an example command with the
    /// flag of each missing key, plus --api-key when the endpoint is missing.
    /// A single missing field keeps its own error. A provider whose catalog sizes its models only lacks the model
    /// choice; one that sizes nothing lacks the window too.
    #[test]
    fn a_fresh_install_gets_one_error_naming_every_missing_setting() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        invalidate_providers_cache();
        for case in 0..8u8 {
            let (endpoint, model, window) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
            let s = Settings {
                base_url: if endpoint {
                    String::new()
                } else {
                    "http://127.0.0.1:11434/v1".into()
                },
                model: if model { String::new() } else { "m".into() },
                context_tokens: if window { None } else { Some(8192) },
                ..Default::default()
            };
            let result = resolve(&s, &dir);
            match [endpoint, model, window].iter().filter(|m| **m).count() {
                0 => assert!(result.is_ok(), "{result:?}"),
                1 if endpoint => assert!(
                    matches!(result, Err(ResolveError::MissingEndpoint)),
                    "{result:?}"
                ),
                1 if model => assert!(
                    matches!(result, Err(ResolveError::MissingModel)),
                    "{result:?}"
                ),
                1 => assert!(
                    matches!(result, Err(ResolveError::MissingContextTokens)),
                    "{result:?}"
                ),
                _ => {
                    let err = result.unwrap_err();
                    assert!(
                        matches!(err, ResolveError::Unconfigured { endpoint: e, model: m, context_tokens: c, provider: false }
                            if e == endpoint && m == model && c == window),
                        "{err:?}"
                    );
                    let text = err.to_string();
                    let first = text.lines().next().unwrap();
                    assert!(
                        first.ends_with("or choose a connected one with /model."),
                        "the first line stands alone: {first}"
                    );
                    assert!(
                        first.contains("/login") && first.contains("openmax --login"),
                        "{first}"
                    );
                    // The manual route second: an example command holding
                    // each missing key's flag.
                    let command = text
                        .lines()
                        .find(|l| l.starts_with("  openmax "))
                        .unwrap_or_else(|| panic!("no example command: {text}"));
                    for (missing, flag) in [
                        (endpoint, "--base-url"),
                        (model, "--model"),
                        (window, "--context-tokens"),
                    ] {
                        assert_eq!(
                            command.contains(&format!("{flag} ")),
                            missing,
                            "{flag}: {command}"
                        );
                    }
                    assert_eq!(
                        command.contains("--api-key '$MY_API_KEY'"),
                        endpoint,
                        "{command}"
                    );
                    // Pasted unchanged, the command is refused before it can
                    // write a placeholder: each one alone is refused.
                    let words: Vec<&str> = command.split_whitespace().collect();
                    for pair in words[1..].chunks(2) {
                        let (flag, value) = (pair[0], pair[1].trim_matches('\''));
                        let flags = match flag {
                            "--base-url" => crate::config::KeyFlags {
                                base_url: Some(value.into()),
                                ..Default::default()
                            },
                            "--model" => crate::config::KeyFlags {
                                model: Some(value.into()),
                                ..Default::default()
                            },
                            "--api-key" if std::env::var_os("MY_API_KEY").is_some() => continue,
                            "--api-key" => crate::config::KeyFlags {
                                api_key: Some(value.into()),
                                ..Default::default()
                            },
                            "--context-tokens" => {
                                assert!(
                                    value.parse::<usize>().is_err(),
                                    "{value} parses as a window"
                                );
                                continue;
                            }
                            other => panic!("{other} in {command}"),
                        };
                        assert!(
                            flags.problem().is_some(),
                            "{flag} {value} pasted unchanged is written: {command}"
                        );
                    }
                    assert_eq!(
                        text.contains("--api-key only for a server that checks one"),
                        endpoint,
                        "{text}"
                    );
                    assert!(text.lines().count() <= 4, "{text}");
                }
            }
        }
        let text = resolve(&Settings::default(), &dir).unwrap_err().to_string();
        assert!(
            text.starts_with("no endpoint, model or context window configured: connect a provider with /login in a session or openmax --login from a shell, or choose a connected one with /model.\nTo set it by hand, start openmax with your server's values for the capitals, which are written to ~/.openmax/settings.json where it leaves them unset:\n  openmax --base-url URL --model MODEL --api-key '$MY_API_KEY' --context-tokens TOKENS\n"),
            "{text}"
        );

        write_providers(
            &dir,
            r#"{"providers":{"sized":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":32768}]},"bare":{"base_url":"http://t/v1","models":[{"id":"m"}]}}}"#,
        );
        invalidate_providers_cache();
        let sized = resolve(
            &Settings {
                provider: Some("sized".into()),
                ..Default::default()
            },
            &dir,
        );
        assert!(
            matches!(sized, Err(ResolveError::MissingModel)),
            "a sized catalog only lacks the choice: {sized:?}"
        );
        let err = resolve(
            &Settings {
                provider: Some("bare".into()),
                ..Default::default()
            },
            &dir,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                ResolveError::Unconfigured {
                    endpoint: false,
                    model: true,
                    context_tokens: true,
                    provider: true
                }
            ),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(
            text.starts_with(
                "no model or context window configured: connect a provider with /login"
            ),
            "{text}"
        );
        assert!(
            text.contains("providers.json, which is read hot")
                && text.contains("  openmax --model MODEL --context-tokens TOKENS\n"),
            "{text}"
        );
        assert!(
            !text.contains("--base-url") && !text.contains("--api-key"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn named_provider_without_endpoint_fails_closed() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"empty":{"base_url":"","models":[{"id":"m"}]}}}"#,
        );
        let settings = Settings {
            provider: Some("empty".into()),
            model: "m".into(),
            ..Default::default()
        };
        let err = resolve(&settings, &dir).unwrap_err();
        assert!(matches!(err, ResolveError::MissingEndpoint));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The reserve held back from the input budget is the reply limit up to
    /// the larger of 4096 and an eighth of the window, on a model entry and in
    /// flat settings alike; a small window still leaves 2048 tokens of input
    /// whatever the limit. docs/configuration.md states both formulas.
    #[test]
    fn the_reply_reserve_is_at_most_an_eighth_of_the_window() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":4096,"max_tokens":100000}]}}}"#,
        );
        let entry = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!((entry.max_tokens, entry.reply_reserve), (2048, 2048));
        // A declared longest reply is the ceiling cut replies are raised to, not the first ask.
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":1048576,"max_tokens":393216}]}}}"#,
        );
        let entry = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            (
                entry.max_tokens,
                entry.reply_reserve,
                entry.reply_room,
                entry.reply_ceiling
            ),
            (4096, 4096, 16_384, 393_216)
        );
        assert_eq!(
            (1..=7)
                .map(|raise| entry.raised_limit(1_000, raise))
                .collect::<Vec<_>>(),
            [8192, 16_384, 32_768, 65_536, 131_072, 262_144, 393_216]
        );
        let chosen = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                max_tokens: 8000,
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            (chosen.max_tokens, chosen.reply_ceiling),
            (8000, 8000),
            "a limit chosen in settings is its own ceiling"
        );
        // Low, Medium, High, XHigh, and Max all start at the non-sticky 4,096 soft checkpoint
        // within the ceiling (4x reply_room = 16,384 on Cut #1) with reply_reserve = 4,096
        // and keeps_base_ask() == true so every uncut turn snaps back to 4,096.
        for effort in [
            crate::config::ReasoningEffort::Low,
            crate::config::ReasoningEffort::Medium,
            crate::config::ReasoningEffort::High,
            crate::config::ReasoningEffort::XHigh,
            crate::config::ReasoningEffort::Max,
        ] {
            let ep = resolve(
                &Settings {
                    provider: Some("p".into()),
                    model: "m".into(),
                    reasoning_effort: Some(effort),
                    ..Default::default()
                },
                &dir,
            )
            .unwrap();
            assert_eq!(
                (
                    ep.max_tokens,
                    ep.reply_reserve,
                    ep.reply_room,
                    ep.reply_ceiling
                ),
                (4_096, 4_096, 16_384, 393_216),
                "{effort:?}"
            );
            assert!(ep.keeps_base_ask(), "{effort:?}");
            // Pure-thought ladder:
            // Cut #1 (4k) jumps immediately to 16,384 keeping reasoning (stalled=0);
            // Cut #2 (16k, cumulative 20,480 < 28,672) escalates to 32,768 keeping reasoning (stalled=0);
            // Cut #3 (32k, cumulative 53,248 >= 28,672) evicts circular thought and stays at 32,768 for evicted retry #1 (stalled=0);
            // Cut #4 (32k) stays at 32,768 (stalled=1, evicted retry #2); Cut #5 (32k) hits stalled=2 (MAX_THOUGHT_LOOP_STALLS);
            // any uncut reply immediately snaps raise & base_raise back to 0 (4,096).
            let mut cs = CutState::default();
            assert!(
                !cs.note_thought_cut(true, 4_096, ep.reply_ceiling),
                "cut #1 keeps reasoning"
            );
            assert_eq!(cs.thought_tokens, 4_096);
            cs.cuts = 1;
            assert_eq!(
                cs.advance(&ep, 1_000, true, true, false, true),
                Some(2),
                "cut #1 jumps immediately 4,096 -> 16,384"
            );
            assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (16_384, 0));
            assert!(
                !cs.note_thought_cut(true, 16_384, ep.reply_ceiling),
                "cut #2 (20,480 < 28,672) keeps reasoning"
            );
            assert_eq!((cs.thought_tokens, cs.thought_evictions), (20_480, 0));
            cs.cuts = 2;
            assert_eq!(
                cs.advance(&ep, 1_000, true, true, false, true),
                Some(3),
                "cut #2 escalates 16,384 -> 32,768"
            );
            assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 0));
            assert!(
                cs.note_thought_cut(true, 32_768, ep.reply_ceiling),
                "cut #3 (53,248 >= 28,672) evicts circular thought"
            );
            assert_eq!((cs.thought_tokens, cs.thought_evictions), (53_248, 1));
            cs.cuts = 3;
            assert_eq!(
                cs.advance(&ep, 1_000, true, true, false, true),
                None,
                "cut #3 stays capped at 32,768 for evicted retry #1"
            );
            assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 0));
            assert!(
                cs.note_thought_cut(true, 32_768, ep.reply_ceiling),
                "cut #4 keeps evicting"
            );
            assert_eq!(cs.thought_evictions, 2);
            cs.cuts = 4;
            assert_eq!(
                cs.advance(&ep, 1_000, true, true, false, true),
                None,
                "cut #4 stays capped at 32,768"
            );
            assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 1));
            assert!(
                cs.note_thought_cut(true, 32_768, ep.reply_ceiling),
                "cut #5 keeps evicting"
            );
            assert_eq!(cs.thought_evictions, 3);
            cs.cuts = 5;
            assert_eq!(
                cs.advance(&ep, 1_000, true, true, false, true),
                None,
                "cut #5 stays capped at 32,768"
            );
            assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 2));
            cs.on_uncut(&ep, false, false, 0);
            assert_eq!(
                (
                    cs.raise,
                    cs.base_raise,
                    cs.thought_cuts,
                    cs.thought_tokens,
                    cs.thought_evictions,
                    cs.stalled
                ),
                (0, 0, 0, 0, 0, 0)
            );
            assert_eq!(
                ep.raised_limit(1_000, cs.raise),
                4_096,
                "uncut reply snaps back to 4,096"
            );
            // Non-pure-thought cut resets thought_cuts, thought_tokens, and thought_evictions.
            assert!(!cs.note_thought_cut(true, 4_096, ep.reply_ceiling));
            assert!(!cs.note_thought_cut(false, 4_096, ep.reply_ceiling));
            assert_eq!(
                (cs.thought_cuts, cs.thought_tokens, cs.thought_evictions),
                (0, 0, 0)
            );
            // Switching from a higher escalated raise (65k) back to pure-thought cut clamps to 32,768 (never 65k).
            let mut clamp_cs = CutState {
                cuts: 3,
                raise: 4,
                ..Default::default()
            };
            assert!(!clamp_cs.note_thought_cut(true, 65_536, ep.reply_ceiling));
            assert_eq!(clamp_cs.advance(&ep, 1_000, true, true, false, true), None);
            assert_eq!(
                clamp_cs.raise, 3,
                "switching to kept pure thought clamps saved raise to 32,768"
            );
            // Unkept pure-thought cuts jump 4k -> 16k on cut #1, 16k -> 32k on cut #2, and stay capped at 32k.
            let mut unkept = CutState {
                cuts: 1,
                ..Default::default()
            };
            assert_eq!(
                unkept.advance(&ep, 1_000, true, true, false, false),
                Some(2),
                "unkept cut #1 jumps 4,096 -> 16,384"
            );
            assert_eq!(ep.raised_limit(1_000, unkept.raise), 16_384);
            unkept.cuts = 2;
            assert_eq!(
                unkept.advance(&ep, 1_000, true, true, false, false),
                Some(3),
                "unkept cut #2 steps 16,384 -> 32,768"
            );
            assert_eq!(ep.raised_limit(1_000, unkept.raise), 32_768);
            unkept.cuts = 3;
            assert_eq!(
                unkept.advance(&ep, 1_000, true, true, false, false),
                None,
                "unkept stays capped at 32,768"
            );
            unkept.raise = 4;
            assert_eq!(unkept.advance(&ep, 1_000, true, true, false, false), None);
            assert_eq!(
                unkept.raise, 3,
                "switching to unkept pure thought clamps higher saved raise to 32,768"
            );
            // Non-thought cuts jump directly 4k -> 16k on cut #1, then 32k -> 64k, and snap back to 4,096 on uncut.
            let mut text_cs = CutState {
                cuts: 1,
                ..Default::default()
            };
            assert_eq!(
                text_cs.advance(&ep, 1_000, true, false, false, false),
                Some(2)
            );
            assert_eq!(ep.raised_limit(1_000, text_cs.raise), 16_384);
            text_cs.cuts = 2;
            text_cs.floor = 16_384;
            assert_eq!(
                text_cs.advance(&ep, 1_000, true, false, false, false),
                Some(3)
            );
            assert_eq!(ep.raised_limit(1_000, text_cs.raise), 32_768);
            text_cs.cuts = 3;
            assert_eq!(
                text_cs.advance(&ep, 1_000, true, false, false, false),
                Some(4)
            );
            assert_eq!(ep.raised_limit(1_000, text_cs.raise), 65_536);
            text_cs.on_uncut(&ep, false, false, 0);
            assert_eq!(
                (text_cs.base_raise, ep.raised_limit(1_000, text_cs.raise)),
                (0, 4_096)
            );
            // Explicit user-pinned max_tokens != 4,096 is still respected and keeps_base_ask() == false.
            let pinned = resolve(
                &Settings {
                    provider: Some("p".into()),
                    model: "m".into(),
                    max_tokens: 8_000,
                    reasoning_effort: Some(effort),
                    ..Default::default()
                },
                &dir,
            )
            .unwrap();
            assert_eq!(
                (
                    pinned.max_tokens,
                    pinned.reply_reserve,
                    pinned.reply_ceiling
                ),
                (8_000, 8_000, 8_000)
            );
            assert!(!pinned.keeps_base_ask());
        }

        for effort in [
            crate::config::ReasoningEffort::None,
            crate::config::ReasoningEffort::Minimal,
        ] {
            let low = resolve(
                &Settings {
                    provider: Some("p".into()),
                    model: "m".into(),
                    reasoning_effort: Some(effort),
                    ..Default::default()
                },
                &dir,
            )
            .unwrap();
            assert_eq!(
                (
                    low.max_tokens,
                    low.reply_reserve,
                    low.reply_room,
                    low.reply_ceiling
                ),
                (4096, 4096, 16_384, 393_216)
            );
            assert!(!low.keeps_base_ask());
            let mut cs = CutState {
                cuts: 1,
                ..Default::default()
            };
            assert!(!cs.note_thought_cut(true, 4096, low.reply_ceiling));
            assert_eq!(
                cs.advance(&low, 1_000, true, true, false, false),
                None,
                "default base ask still waits for cut 2"
            );
            assert!(
                !cs.note_thought_cut(true, 4096, low.reply_ceiling),
                "4k cut #2 (8,192 < 28,672) keeps reasoning"
            );
            cs.cuts = 2;
            assert_eq!(
                cs.advance(&low, 1_000, true, true, false, true),
                Some(2),
                "4k cut #2 jumps to 16,384"
            );
            assert_eq!(low.raised_limit(1_000, cs.raise), 16_384);
            assert!(
                !cs.note_thought_cut(true, 16_384, low.reply_ceiling),
                "4k cut #3 (24,576 < 28,672) keeps reasoning"
            );
            assert!(
                cs.note_thought_cut(true, 32_768, low.reply_ceiling),
                "4k cut #4 (57,344 >= 28,672) evicts"
            );
        }
        // Tiny ceiling respects min(ceiling, 28,672).max(1) on cut #2+.
        let mut tiny_cs = CutState::default();
        assert!(
            !tiny_cs.note_thought_cut(true, 1024, 1024),
            "cut #1 never evicts even at tiny ceiling"
        );
        assert!(
            tiny_cs.note_thought_cut(true, 1024, 1024),
            "cut #2 evicts once >= tiny ceiling"
        );
        // Without a declared model max_tokens on an unvalidated server, Low..High open at 4,096 with 32,768 ceiling,
        // jump immediately to 16,384 on cut #1, step to 32,768 on cut #2, evict at 53,248 >= 28,672 on cut #3, and snap back to 4,096 on uncut.
        for effort in [
            crate::config::ReasoningEffort::Low,
            crate::config::ReasoningEffort::Medium,
            crate::config::ReasoningEffort::High,
        ] {
            let unval = resolve(
                &Settings {
                    base_url: "http://t/v1".into(),
                    model: "m".into(),
                    context_tokens: Some(131_072),
                    reasoning_effort: Some(effort),
                    ..Default::default()
                },
                &dir.join("none"),
            )
            .unwrap();
            assert_eq!(
                (
                    unval.max_tokens,
                    unval.reply_reserve,
                    unval.reply_room,
                    unval.reply_ceiling
                ),
                (4_096, 4_096, 16_384, 32_768)
            );
            assert!(unval.keeps_base_ask());
            let mut ucs = CutState::default();
            assert!(!ucs.note_thought_cut(true, 4_096, unval.reply_ceiling));
            ucs.cuts = 1;
            assert_eq!(ucs.advance(&unval, 1_000, true, true, false, true), Some(2));
            assert_eq!(unval.raised_limit(1_000, ucs.raise), 16_384);
            assert!(!ucs.note_thought_cut(true, 16_384, unval.reply_ceiling));
            ucs.cuts = 2;
            assert_eq!(ucs.advance(&unval, 1_000, true, true, false, true), Some(3));
            assert_eq!(unval.raised_limit(1_000, ucs.raise), 32_768);
            assert!(
                ucs.note_thought_cut(true, 32_768, unval.reply_ceiling),
                "53,248 >= 28,672 evicts"
            );
            ucs.cuts = 3;
            assert_eq!(ucs.advance(&unval, 1_000, true, true, false, true), None);
            assert_eq!(
                (unval.raised_limit(1_000, ucs.raise), ucs.stalled),
                (32_768, 0)
            );
            ucs.on_uncut(&unval, false, false, 0);
            assert_eq!(
                (ucs.raise, ucs.base_raise, unval.raised_limit(1_000, ucs.raise)),
                (0, 0, 4_096)
            );
        }
        let flat = |context_tokens: usize, max_tokens: usize| {
            let s = Settings {
                base_url: "http://t/v1".into(),
                model: "m".into(),
                context_tokens: Some(context_tokens),
                max_tokens,
                ..Default::default()
            };
            let ep = resolve(&s, &dir.join("none")).unwrap();
            (ep.max_tokens, ep.reply_reserve)
        };
        assert_eq!(flat(4096, 100_000), (2048, 2048));
        assert_eq!(flat(262_144, 262_144), (260_096, 32_768));
        assert_eq!(flat(1_048_576, 393_216), (393_216, 131_072));
        assert_eq!(flat(1_048_576, 4096), (4096, 4096));
        assert_eq!(flat(32_768, 4096), (4096, 4096));
        assert_eq!(flat(32_768, 8000), (8000, 4096));
        let docs = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/configuration.md"
        ))
        .unwrap();
        for formula in [
            "reply_reserve = min(max_tokens, max(4096, context_tokens / 8))",
            "limit = clamp(context_tokens - 1024 - prompt, reply_reserve, max_tokens)",
            "`context_tokens - (reply_reserve + 1024)`",
        ] {
            assert!(
                docs.contains(formula),
                "docs/configuration.md does not state {formula}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clamps_max_tokens_below_context() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{
              "providers": {
                "tiny": {
                  "base_url": "http://t/v1",
                  "models": [{ "id": "m", "context_tokens": 2048, "max_tokens": 100000 }]
                }
              }
            }"#,
        );
        let s = Settings {
            provider: Some("tiny".into()),
            model: "m".into(),
            ..Default::default()
        };
        let ep = resolve(&s, &dir).unwrap();
        assert!(ep.max_tokens + 1024 < ep.context_tokens || ep.context_tokens <= 2048);
        assert!(ep.max_tokens <= ep.context_tokens.saturating_sub(2048).max(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The window is never guessed. Absent everywhere it is a resolve error
    /// that names both places it can be set; a per-model entry satisfies it
    /// on its own, and settings.json satisfies it for a model the catalog
    /// does not size.
    #[test]
    fn a_context_window_is_required_from_settings_or_the_model_entry() {
        let dir = std::env::temp_dir().join(format!("openmax-prov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        invalidate_providers_cache();

        let flat = Settings {
            base_url: "http://127.0.0.1:11434/v1".into(),
            model: "qwen".into(),
            ..Default::default()
        };
        let err = resolve(&flat, &dir).unwrap_err();
        assert!(matches!(err, ResolveError::MissingContextTokens), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("context_tokens"), "{text}");
        assert!(
            text.contains("settings.json") && text.contains("providers.json"),
            "{text}"
        );

        write_providers(
            &dir,
            r#"{
              "providers": {
                "sized": {
                  "base_url": "http://s/v1",
                  "models": [{ "id": "big", "context_tokens": 200000 }, { "id": "unsized" }]
                }
              }
            }"#,
        );
        let mut named = Settings {
            provider: Some("sized".into()),
            model: "big".into(),
            ..Default::default()
        };
        assert_eq!(resolve(&named, &dir).unwrap().context_tokens, 200_000);

        named.model = "unsized".into();
        let err = resolve(&named, &dir).unwrap_err();
        assert!(matches!(err, ResolveError::MissingContextTokens), "{err:?}");
        named.context_tokens = Some(32_768);
        assert_eq!(resolve(&named, &dir).unwrap().context_tokens, 32_768);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// xAI documents reasoning effort low to xhigh for grok-4.5 and later
    /// (docs.x.ai, model capabilities, reasoning) and refuses none and max
    /// with a 400 once the request is spent. Every wire to that route, known
    /// by its host or by the model id behind a proxy or gateway, takes those
    /// levels and refuses the others before a request; other routes keep theirs.
    #[test]
    fn each_route_takes_the_reasoning_effort_levels_its_vendor_documents() {
        use crate::config::ReasoningEffort as E;
        let xai = ["default", "low", "medium", "high", "xhigh"];
        assert_eq!(EFFORT_LEVELS, [("api.x.ai", "grok-4.", &xai[..])]);
        for wire in [
            WireApi::ChatCompletions,
            WireApi::Responses,
            WireApi::Anthropic,
        ] {
            for (base, model) in [
                ("https://api.x.ai/v1", "grok-4.7"),
                (" https://api.x.ai/v1", "other"),
                ("http://127.0.0.1:8080/v1", "x-ai/Grok-4.20-multi-agent"),
            ] {
                assert_eq!(
                    effort_levels(base, wire, model),
                    xai,
                    "{wire:?} {base} {model}"
                );
                for level in [E::None, E::Minimal, E::Max] {
                    let refused =
                        validate_reasoning_effort(base, wire, model, Some(level)).unwrap_err();
                    assert_eq!(refused, format!("this endpoint does not take reasoning effort {}; choose default, low, medium, high or xhigh", level.as_str()));
                }
                for level in [
                    None,
                    Some(E::Low),
                    Some(E::Medium),
                    Some(E::High),
                    Some(E::XHigh),
                ] {
                    assert!(
                        validate_reasoning_effort(base, wire, model, level).is_ok(),
                        "{level:?}"
                    );
                }
            }
        }
        let local = "http://127.0.0.1:8080/v1";
        assert_eq!(
            effort_levels(local, WireApi::Anthropic, "model"),
            ["default", "low", "medium", "high", "xhigh", "max"]
        );
        assert!(
            validate_reasoning_effort(local, WireApi::Anthropic, "model", Some(E::Minimal))
                .unwrap_err()
                .ends_with("xhigh or max")
        );
        assert!(
            validate_reasoning_effort(local, WireApi::Anthropic, "model", Some(E::Max)).is_ok()
        );
        let compat = "https://api.anthropic.com/v1";
        assert_eq!(
            effort_levels(compat, WireApi::ChatCompletions, "model"),
            ["default"]
        );
        assert!(
            validate_reasoning_effort(compat, WireApi::ChatCompletions, "model", Some(E::Low))
                .unwrap_err()
                .contains("ignores reasoning effort")
        );
        assert_eq!(
            effort_levels(local, WireApi::Responses, "grok-3-mini"),
            crate::config::ReasoningEffort::LEVELS
        );
        assert!(validate_reasoning_effort(
            local,
            WireApi::ChatCompletions,
            "grok-3-mini",
            Some(E::None)
        )
        .is_ok());
    }

    #[test]
    fn credential_names_are_told_by_their_end() {
        for name in [
            "OPENAI_API_KEY",
            "OPENMAX_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "client_secret",
            "DB_PASSWORD",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "PATH",
            "OPENMAX_CONTEXT_TOKENS",
            "GITHUB_TOKEN_PATH",
            "KEYBOARD",
            "SSH_AUTH_SOCK",
        ] {
            assert!(!secret_name(name), "{name}");
        }
    }

    #[test]
    fn redaction_replaces_values_whole_and_leaves_short_ones() {
        let found = [
            ("SHORT_TOKEN", "true"),
            ("A_API_KEY", "sk-abcdef123456"),
            ("B_API_KEY", "sk-abcdef123456-longer\n"),
            ("C_API_KEY", "sk-abcdef123456"),
        ];
        let found: Vec<_> = found
            .iter()
            .map(|(label, value)| (label.to_string(), value.to_string()))
            .collect();
        let text =
            "A_API_KEY=sk-abcdef123456\nB_API_KEY=sk-abcdef123456-longer\nSHORT_TOKEN=true\n";
        let expected =
            "A_API_KEY=[redacted A_API_KEY]\nB_API_KEY=[redacted B_API_KEY]\nSHORT_TOKEN=true\n";
        assert_eq!(redact(text, &found), expected);
        assert!(matches!(
            redact("nothing here", &found),
            std::borrow::Cow::Borrowed(_)
        ));
        // A value that spans lines goes whole, and each of its lines goes printed alone.
        let pem = vec![(
            "PEM_PRIVATE_KEY".to_string(),
            "first-secret-half\nsecond-secret-half".to_string(),
        )];
        assert_eq!(
            redact("first-secret-half\nsecond-secret-half", &pem),
            "[redacted PEM_PRIVATE_KEY]"
        );
        assert_eq!(
            redact("got second-secret-half here", &pem),
            "got [redacted PEM_PRIVATE_KEY] here"
        );
    }

    /// Every key the configuration names is collected, wherever its value
    /// comes from, and a header's bearer token also on its own.
    #[test]
    fn credentials_cover_settings_and_every_provider() {
        let dir = std::env::temp_dir().join(format!("omx-credentials-{}", uuid::Uuid::new_v4()));
        let var = format!("OMX_CREDENTIALS_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&var, "key-from-api-key-env");
        let providers = serde_json::json!({ "providers": { "p": {
            "base_url": "https://example.invalid/v1",
            "api_key": "literal-provider-key",
            "api_key_env": [var],
            "headers": { "Authorization": "Bearer header-bearer-token" },
        } } });
        write_providers(&dir, &providers.to_string());
        let found = credentials(Some("literal-settings-key"), &dir);
        for (label, value) in [
            ("settings api_key", "literal-settings-key"),
            ("provider p api_key", "literal-provider-key"),
            (var.as_str(), "key-from-api-key-env"),
            ("provider p header Authorization", "header-bearer-token"),
            (
                "provider p header Authorization",
                "Bearer header-bearer-token",
            ),
        ] {
            assert!(
                found.contains(&(label.to_string(), value.to_string())),
                "{label}={value} missing from {found:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prices_validate_scale_and_warn_on_unknown_nested_keys() {
        let base = Prices {
            input: 0.15,
            cached_input: 0.03,
            output: 0.5,
            cache_write: None,
            long_above: Some(200_000),
            long_multiplier: None,
        };
        assert!(base.is_valid());
        assert_eq!(base.new_input(), 0.15);
        assert!((base.cache_ratio() - 5.0).abs() < 1e-9);
        let tiered = Prices {
            cache_write: Some(0.2),
            long_multiplier: Some(1.5),
            ..base
        };
        assert!(tiered.is_valid());
        assert_eq!(tiered.new_input(), 0.2);
        assert!((tiered.cache_ratio() - (0.2 / 0.03)).abs() < 1e-9);
        for bad in [
            Prices {
                cached_input: 0.0,
                ..base
            },
            Prices {
                input: -0.1,
                ..base
            },
            Prices {
                output: f64::NAN,
                ..base
            },
            Prices {
                cache_write: Some(-1.0),
                ..base
            },
            Prices {
                long_multiplier: Some(0.9),
                ..base
            },
        ] {
            assert!(!bad.is_valid(), "{bad:?}");
        }
        let dir = std::env::temp_dir().join(format!("omx-prices-check-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("providers.json");
        std::fs::write(
            &path,
            r#"{"providers":{"p":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"m","context_tokens":131072,"prices":{"input":0.15,"cached_input":0.03,"output":0.5,"cache_writ":0.15}}]}}}"#,
        ).unwrap();
        let (count, warnings) = check_file(&path).unwrap().unwrap();
        assert_eq!(count, 1);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("'cache_writ'")
                && warnings[0].contains("did you mean 'cache_write'"),
            "{}",
            warnings[0]
        );
        let s = Settings {
            provider: Some("p".into()),
            model: "m".into(),
            ..Default::default()
        };
        let ep = resolve_endpoint(&s, &dir).unwrap();
        assert_eq!(
            ep.prices,
            Some(Prices {
                input: 0.15,
                cached_input: 0.03,
                output: 0.5,
                cache_write: None,
                long_above: None,
                long_multiplier: None
            })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn declared_prices_propagate_without_hardcoded_lookup_table() {
        let dir =
            std::env::temp_dir().join(format!("omx-declared-prices-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let flat = Settings {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "claude-opus-5-5".into(),
            context_tokens: Some(200_000),
            ..Default::default()
        };
        assert_eq!(resolve_endpoint(&flat, &dir).unwrap().prices, None);
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://127.0.0.1:9/v1","models":[
            {"id":"claude-opus-5-5","context_tokens":200000,"prices":{"input":9.0,"cached_input":1.0,"output":25.0,"cache_write":11.25}},
            {"id":"glm-5","context_tokens":131072}
        ]}}}"#,
        );
        let custom = resolve_endpoint(
            &Settings {
                provider: Some("p".into()),
                model: "claude-opus-5-5".into(),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        let prices = custom.prices.expect("declared prices preserved");
        assert_eq!(
            prices,
            Prices {
                input: 9.0,
                cached_input: 1.0,
                output: 25.0,
                cache_write: Some(11.25),
                long_above: None,
                long_multiplier: None
            }
        );
        assert!((prices.cache_ratio() - 11.25).abs() < 1e-9);
        let undeclared = resolve_endpoint(
            &Settings {
                provider: Some("p".into()),
                model: "glm-5".into(),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(undeclared.prices, None);
        let invalid = Prices {
            input: 1.0,
            cached_input: 0.0,
            output: 2.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        };
        assert!((invalid.cache_ratio() - DEFAULT_CACHE_RATIO).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn soft_checkpoint_4k_pure_thought_jumps_to_16k_then_32k_evicts_and_snaps_back() {
        let dir = std::env::temp_dir().join(format!("omx-cut-escalate-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":262144,"max_tokens":131072}]}}}"#,
        );
        let ep = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                reasoning_effort: Some(crate::config::ReasoningEffort::High),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!((ep.max_tokens, ep.reply_room), (4_096, 16_384));
        assert!(ep.keeps_base_ask());
        let mut cs = CutState::default();
        // Cut #1 jumps immediately 4,096 -> 16,384; Cut #2 steps 16,384 -> 32,768; Cut #3 evicts at 53,248 >= 28,672.
        assert!(!cs.note_thought_cut(true, 4_096, ep.reply_ceiling));
        cs.cuts = 1;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(2));
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (16_384, 0));
        assert!(!cs.note_thought_cut(true, 16_384, ep.reply_ceiling));
        cs.cuts = 2;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(3));
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 0));
        assert!(cs.note_thought_cut(true, 32_768, ep.reply_ceiling));
        cs.cuts = 3;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), None);
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 0));
        // Even if base_raise had been bumped, on_uncut() in soft-checkpoint mode always zeroes base_raise.
        cs.base_raise = 2;
        cs.on_uncut(&ep, false, false, 0);
        assert_eq!(
            (cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)),
            (0, 0, 4_096)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_thought_cuts_jump_to_16k_on_cut_one_double_cleanly_and_snap_back_to_4k() {
        let dir =
            std::env::temp_dir().join(format!("omx-non-thought-cut-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":262144,"max_tokens":131072}]}}}"#,
        );
        let ep = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                reasoning_effort: Some(crate::config::ReasoningEffort::Medium),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!(
            (ep.max_tokens, ep.reply_room, ep.reply_ceiling),
            (4_096, 16_384, 131_072)
        );
        let mut cs = CutState::default();
        // Cut #1 (Lost/Unseen/Text): jumps directly 4,096 -> 16,384 (raise = 2) with stalled = 0.
        cs.on_cut();
        cs.cuts = 1;
        assert_eq!(cs.advance(&ep, 1_000, true, false, false, false), Some(2));
        assert_eq!(
            (ep.raised_limit(1_000, cs.raise), ep.reply_room(1_000), cs.stalled),
            (16_384, 16_384, 0)
        );
        // Cut #2 (at 16,384 room): floor=16,384 -> doubles cleanly to 32,768 (raise = 3).
        cs.on_cut();
        cs.floor = 16_384;
        cs.cuts = 2;
        assert_eq!(cs.advance(&ep, 1_000, true, false, false, false), Some(3));
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (32_768, 0));
        // Cut #3: doubles cleanly to 65,536 (raise = 4), uncapped by THOUGHT_MAX_ASK.
        cs.on_cut();
        cs.cuts = 3;
        assert_eq!(cs.advance(&ep, 1_000, true, false, false, false), Some(4));
        assert_eq!((ep.raised_limit(1_000, cs.raise), cs.stalled), (65_536, 0));
        // Uncut turn immediately snaps back to 4,096 without ratcheting base_raise.
        cs.on_uncut(&ep, false, false, 0);
        assert_eq!(
            (cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)),
            (0, 0, 4_096)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn soft_checkpoint_cut_hysteresis_cooldown_and_guards() {
        let dir =
            std::env::temp_dir().join(format!("omx-cut-hysteresis-{}", uuid::Uuid::new_v4()));
        write_providers(
            &dir,
            r#"{"providers":{"p":{"base_url":"http://t/v1","models":[{"id":"m","context_tokens":262144,"max_tokens":131072}]}}}"#,
        );
        let ep = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                reasoning_effort: Some(crate::config::ReasoningEffort::High),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert_eq!((ep.max_tokens, ep.reply_room), (4_096, 16_384));
        assert!(ep.keeps_base_ask());

        // 1. Rambling cut (recovery <= 4,096, including exact boundary 4,096) snaps straight to 4,096.
        for used in [0, 2_200, 4_096] {
            let mut cs = CutState { cuts: 1, raise: 2, ..Default::default() };
            cs.on_uncut(&ep, false, false, used);
            assert_eq!((cs.cooldown, cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)), (0, 0, 0, 4_096), "used={used}");
        }

        // 2. Genuine deep-reasoning cut (recovery > 4,096) holds 8,192 for strictly 2 turns then drops to 4,096
        // even if cooldown turns themselves exceed 4,096 (ZERO sticky latch).
        for burst_used in [2_049, 3_200, 5_500] {
            let mut cs = CutState { cuts: 1, raise: 2, ..Default::default() };
            cs.on_uncut(&ep, false, false, 4_097);
            assert_eq!((cs.cooldown, cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)), (2, 1, 0, 8_192));
            cs.on_uncut(&ep, false, false, burst_used);
            assert_eq!((cs.cooldown, cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)), (1, 1, 0, 8_192));
            cs.on_uncut(&ep, false, false, burst_used);
            assert_eq!((cs.cooldown, cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)), (0, 0, 0, 4_096));
            cs.on_uncut(&ep, false, false, burst_used);
            assert_eq!((cs.cooldown, cs.raise, cs.base_raise, ep.raised_limit(1_000, cs.raise)), (0, 0, 0, 4_096));
        }

        // 3. Early exit on quick tool turn (<= 2,048, including exact boundary 2,048).
        for quick in [0, 800, 2_048] {
            let mut cs = CutState { cuts: 1, raise: 2, ..Default::default() };
            cs.on_uncut(&ep, false, false, 5_500);
            assert_eq!((cs.cooldown, cs.raise), (2, 1));
            cs.on_uncut(&ep, false, false, quick);
            assert_eq!((cs.cooldown, cs.raise, ep.raised_limit(1_000, cs.raise)), (0, 0, 4_096), "quick={quick}");
        }

        // 4. Cut during cooldown clears cooldown so a subsequent rambling recovery snaps to 4,096.
        let mut cs = CutState { cuts: 1, raise: 2, ..Default::default() };
        cs.on_uncut(&ep, false, false, 5_500);
        assert_eq!((cs.cooldown, cs.raise), (2, 1));
        cs.on_cut();
        assert_eq!(cs.cooldown, 0);
        cs.cuts = 1;
        assert_eq!(cs.advance(&ep, 1_000, true, true, false, true), Some(2));
        assert_eq!(ep.raised_limit(1_000, cs.raise), 16_384);
        cs.on_uncut(&ep, false, false, 2_200);
        assert_eq!((cs.cooldown, cs.raise, ep.raised_limit(1_000, cs.raise)), (0, 0, 4_096));

        // 5. Cut tool-call recovery (from_room=true, cuts=0) also arms cooldown when > 4,096 and snaps back when <= 4,096.
        let mut room_cs = CutState::default();
        room_cs.on_cut();
        room_cs.on_uncut(&ep, false, true, 5_500);
        assert_eq!((room_cs.cooldown, room_cs.raise, ep.raised_limit(1_000, room_cs.raise)), (2, 1, 8_192));
        room_cs.on_uncut(&ep, false, true, 2_200);
        assert_eq!((room_cs.cooldown, room_cs.raise, ep.raised_limit(1_000, room_cs.raise)), (0, 0, 4_096));

        // 6. Provider refusal safety: no_room=true, on_refused(), and step_down() all clear cooldown and never raise.
        let mut ref_cs = CutState { cuts: 1, raise: 2, cooldown: 2, ..Default::default() };
        ref_cs.on_uncut(&ep, true, false, 5_500);
        assert_eq!((ref_cs.cooldown, ref_cs.raise, ref_cs.base_raise), (0, 0, 0));
        ref_cs = CutState { raise: 2, base_raise: 1, cooldown: 2, ..Default::default() };
        ref_cs.on_refused();
        assert_eq!((ref_cs.cooldown, ref_cs.raise, ref_cs.base_raise), (0, 0, 0));
        let mut ep_step = ep.clone();
        ref_cs = CutState { raise: 2, base_raise: 2, cooldown: 2, ..Default::default() };
        assert_eq!(ref_cs.step_down(&mut ep_step, 1_000, 16_384, 4_096), Some(8_192));
        assert_eq!((ref_cs.cooldown, ref_cs.raise, ep_step.reply_ceiling), (0, 1, 8_192));

        // 7. Non-soft-checkpoint mode preserves existing base_raise logic and keeps cooldown = 0.
        let non_soft = resolve(
            &Settings {
                provider: Some("p".into()),
                model: "m".into(),
                ..Default::default()
            },
            &dir,
        )
        .unwrap();
        assert!(!non_soft.keeps_base_ask());
        let mut plain = CutState { cuts: 2, total_cuts: 2, raise: 2, cooldown: 2, ..Default::default() };
        plain.on_uncut(&non_soft, false, false, 5_500);
        assert_eq!((plain.cooldown, plain.base_raise, plain.raise), (0, 2, 2));

        let _ = std::fs::remove_dir_all(dir);
    }
}
