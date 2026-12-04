use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    Auto,
    Ask,
    Readonly,
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::Auto => "auto",
            ApprovalMode::Ask => "ask",
            ApprovalMode::Readonly => "readonly",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "auto" => Some(ApprovalMode::Auto),
            "ask" => Some(ApprovalMode::Ask),
            "readonly" => Some(ApprovalMode::Readonly),
            _ => None,
        }
    }

    // Explicit rather than derived from discriminant order so reordering cannot loosen gates.
    pub fn stricter(self, other: Self) -> Self {
        match (self, other) {
            (ApprovalMode::Readonly, _) | (_, ApprovalMode::Readonly) => ApprovalMode::Readonly,
            (ApprovalMode::Ask, _) | (_, ApprovalMode::Ask) => ApprovalMode::Ask,
            _ => ApprovalMode::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const LEVELS: [&'static str; 8] =
        ["default", "none", "minimal", "low", "medium", "high", "xhigh", "max"];

    pub fn parse(value: &str) -> Result<Option<Self>, String> {
        if value == "default" {
            return Ok(None);
        }
        serde_json::from_value(serde_json::Value::String(value.into())).map(Some).map_err(|_| {
            format!("invalid reasoning effort {value:?}; choose {}", Self::LEVELS.join(", "))
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub provider: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub approval_mode: ApprovalMode,
    pub context_tokens: Option<usize>,
    pub max_tokens: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_output_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_keep_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_max_resets: Option<u32>,
    pub max_agent_tokens: Option<usize>,
    #[serde(skip)]
    pub max_agent_output_tokens: Option<(usize, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
    #[serde(default = "default_max_agent_iterations")]
    pub max_agent_iterations: usize,
    #[serde(default = "default_max_parallel_tools")]
    pub max_parallel_tools: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_budget: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_budget_cycles: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents_md_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stuck_command_secs: Option<u64>,
}

fn default_max_agent_iterations() -> usize {
    300
}

fn default_max_parallel_tools() -> usize {
    12
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: None,
            base_url: String::new(),
            api_key: None,
            model: String::new(),
            approval_mode: ApprovalMode::Ask,
            context_tokens: None,
            max_tokens: 4096,
            temperature: None,
            reasoning_effort: None,
            max_output_bytes: None,
            image_input: None,
            image_bytes: None,
            compaction_tokens: None,
            compaction_keep_tokens: None,
            compaction_max_resets: None,
            max_agent_tokens: None,
            max_agent_output_tokens: None,
            max_agent_iterations: default_max_agent_iterations(),
            max_parallel_tools: default_max_parallel_tools(),
            request_budget: None,
            request_budget_cycles: None,
            agents_md_bytes: None,
            stuck_command_secs: None,
        }
    }
}

pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyFlags {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub context_tokens: Option<usize>,
    pub reasoning_effort: Option<Option<ReasoningEffort>>,
    pub max_agent_tokens: Option<usize>,
    pub max_agent_iterations: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub written: Vec<&'static str>,
    pub overridden: Vec<&'static str>,
    pub withheld_key: bool,
}

fn selected(provider: &Option<String>) -> Option<&str> {
    provider.as_deref().map(str::trim).filter(|p| !p.is_empty())
}

impl KeyFlags {
    pub fn problem(&self) -> Option<String> {
        if let Some(url) = &self.base_url {
            let http =
                reqwest::Url::parse(url.trim()).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
            if !http {
                return Some(format!(
                    "--base-url takes the http or https root of the model server's API, such as http://127.0.0.1:11434/v1 (got '{url}')"
                ));
            }
        }
        for (flag, value) in [("--provider", &self.provider), ("--api-key", &self.api_key), ("--model", &self.model)] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Some(format!("{flag} takes a non-empty value"));
            }
        }
        if self.model.as_deref() == Some("MODEL") {
            return Some("--model takes the model id the server expects, not the placeholder MODEL".into());
        }
        if let Some(key) = self.api_key.as_deref().filter(|k| crate::providers::expand_secret(k).is_none()) {
            return Some(format!(
                "--api-key '{key}' reads an environment variable that is not set here: export it first, or leave --api-key out for a server that checks no key"
            ));
        }
        if self.context_tokens == Some(0) {
            return Some("--context-tokens takes the model's context window, a positive number of tokens".into());
        }
        if let Some((flag, _)) = [
            ("--max-agent-tokens", self.max_agent_tokens),
            ("--max-agent-iterations", self.max_agent_iterations),
        ]
        .iter()
        .find(|(_, v)| *v == Some(0))
        {
            return Some(format!("{flag} takes a positive number"));
        }
        None
    }

    pub fn conflict(&self, file: &Settings) -> Option<String> {
        if self.api_key.is_none() || self.base_url.is_some() {
            return None;
        }
        let provider = selected(&self.provider).or(selected(&file.provider))?;
        Some(format!(
            "--api-key is the key for settings.json's base_url, but this run uses provider '{provider}', whose key is in ~/.openmax/providers.json; pass --base-url as well to use the key with that server instead"
        ))
    }

    pub fn apply(&self, file: &mut Settings) -> (Settings, Applied) {
        let mut run = file.clone();
        let mut applied = Applied::default();
        match (&self.provider, &self.base_url) {
            (Some(name), _) => run.provider = Some(name.clone()),
            (None, Some(_)) => run.provider = None,
            (None, None) => {}
        }
        let same_provider = selected(&run.provider) == selected(&file.provider);
        if !same_provider {
            applied.overridden.push("provider");
        }
        let same_server = self
            .base_url
            .as_ref()
            .is_none_or(|url| file.base_url.trim().is_empty() || file.base_url == *url);
        let write = same_provider && same_server;
        let blank = |v: &String| v.trim().is_empty();
        place(&mut applied, "base_url", self.base_url.clone(), write, blank, &mut file.base_url, &mut run.base_url);
        let withheld = self.api_key.is_none()
            && file.api_key.as_deref().is_some_and(|k| !k.trim().is_empty())
            && self.base_url.as_ref().is_some_and(|url| !crate::providers::same_server(url, &file.base_url));
        applied.withheld_key = withheld;
        place(
            &mut applied,
            "api_key",
            self.api_key.clone().map(Some).or(withheld.then_some(None)),
            write,
            |v| v.as_deref().is_none_or(|k| k.trim().is_empty()),
            &mut file.api_key,
            &mut run.api_key,
        );
        place(&mut applied, "model", self.model.clone(), write, blank, &mut file.model, &mut run.model);
        place(&mut applied, "context_tokens", self.context_tokens.map(Some), write, Option::is_none, &mut file.context_tokens, &mut run.context_tokens);
        place(
            &mut applied,
            "reasoning_effort",
            self.reasoning_effort.filter(|v| *v != file.reasoning_effort),
            write,
            Option::is_none,
            &mut file.reasoning_effort,
            &mut run.reasoning_effort,
        );
        if let Some(cap) = self.max_agent_tokens {
            run.max_agent_tokens = Some(cap);
            applied.overridden.push("max_agent_tokens");
        }
        if let Some(cap) = self.max_agent_iterations {
            run.max_agent_iterations = cap;
            applied.overridden.push("max_agent_iterations");
        }
        (run, applied)
    }
}

fn place<T: Clone + PartialEq>(
    applied: &mut Applied,
    key: &'static str,
    flag: Option<T>,
    write: bool,
    unset: impl Fn(&T) -> bool,
    file: &mut T,
    run: &mut T,
) {
    let Some(value) = flag else { return };
    if write && unset(file) {
        *file = value.clone();
        applied.written.push(key);
    } else if *file != value {
        applied.overridden.push(key);
    }
    *run = value;
}

#[derive(Clone, Debug)]
pub struct RunOnly {
    file: Settings,
    run: Settings,
    pub(crate) keys: Vec<&'static str>,
    session_effort: Option<Option<ReasoningEffort>>,
}

impl RunOnly {
    pub fn new(file: Settings, run: Settings, applied: &Applied) -> Option<Self> {
        (!applied.overridden.is_empty()).then(|| RunOnly {
            file,
            run,
            keys: applied.overridden.clone(),
            session_effort: None,
        })
    }

    pub(crate) fn holds_endpoint(&self, settings: &Settings) -> bool {
        self.keys.contains(&"provider")
            || (selected(&settings.provider).is_none() && self.keys.contains(&"base_url"))
    }

    pub(crate) fn hold_session_effort(held: &mut Option<RunOnly>, live: &Settings) {
        let run_only = held.get_or_insert_with(|| RunOnly {
            file: live.clone(),
            run: live.clone(),
            keys: Vec::new(),
            session_effort: None,
        });
        run_only.session_effort.get_or_insert(live.reasoning_effort);
    }

    pub(crate) fn reset_session_effort(&mut self, live: &mut Settings) {
        if let Some(effort) = self.session_effort.take() {
            live.reasoning_effort = effort;
        }
    }

    pub(crate) fn select_effort(&self, settings: &Settings) -> (Settings, RunOnly) {
        let mut selected = self.clone();
        selected.session_effort = None;
        selected.keys.retain(|key| *key != "reasoning_effort");
        let (saved, mut next) = selected.save(settings);
        if next.holds_endpoint(settings) {
            next.run.reasoning_effort = settings.reasoning_effort;
            next.keys.push("reasoning_effort");
        }
        (saved, next)
    }

    pub fn save(&self, settings: &Settings) -> (Settings, RunOnly) {
        let mut saved = settings.clone();
        let mut next = RunOnly { keys: Vec::new(), ..self.clone() };
        macro_rules! keep {
            ($($key:ident),*) => {$(
                if self.keys.contains(&stringify!($key)) && settings.$key == self.run.$key {
                    saved.$key = self.file.$key.clone();
                    next.keys.push(stringify!($key));
                }
            )*};
        }
        keep!(provider, base_url, api_key, model, context_tokens, max_agent_tokens, max_agent_iterations);
        let effort = self.session_effort.unwrap_or(settings.reasoning_effort);
        if self.keys.contains(&"reasoning_effort") && effort == self.run.reasoning_effort {
            saved.reasoning_effort = self.file.reasoning_effort;
            next.keys.push("reasoning_effort");
        } else {
            saved.reasoning_effort = effort;
        }
        if next.holds_endpoint(settings) {
            saved.model = self.file.model.clone();
            saved.reasoning_effort = self.file.reasoning_effort;
        }
        if selected(&settings.provider) != selected(&self.run.provider) {
            saved.model = settings.model.clone();
            next.keys.retain(|key| *key != "model");
        }
        (saved, next)
    }
}

pub fn load(data_dir: &Path) -> Result<Settings, String> {
    let path = settings_path(data_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let settings: Settings = serde_json::from_str(&text)
        .map_err(|e| format!("invalid settings file {}: {e}", path.display()))?;
    // Primes provider image_input cache for registries built later.
    let _ = crate::providers::resolve(&settings, data_dir);
    Ok(settings)
}

pub fn save(data_dir: &Path, settings: &Settings) -> Result<(), String> {
    save_bytes(data_dir, settings).map(|_| ())
}

pub(crate) fn save_bytes(data_dir: &Path, settings: &Settings) -> Result<Vec<u8>, String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    crate::sessions::write_atomic(&settings_path(data_dir), json.clone())?;
    crate::providers::invalidate_providers_cache();
    Ok(json.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-cfg-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn flags(base_url: Option<&str>, model: Option<&str>) -> KeyFlags {
        KeyFlags {
            base_url: base_url.map(Into::into),
            model: model.map(Into::into),
            ..KeyFlags::default()
        }
    }

    #[test]
    fn load_validation_omitted_defaults_and_atomic_save() {
        let dir = temp_dir("load");
        let missing = load(&dir).unwrap();
        assert_eq!((missing.max_agent_iterations, missing.max_parallel_tools), (300, 12));
        let bytes = save_bytes(&dir, &Settings { model: "one".into(), ..Settings::default() }).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for key in ["temperature", "request_budget", "compaction_tokens", "compaction_keep_tokens", "compaction_max_resets"] {
            assert!(written.get(key).is_none(), "unset {key} must stay unwritten: {written}");
        }
        save_bytes(&dir, &Settings { model: "vendor/two".into(), ..Settings::default() }).unwrap();
        assert_eq!(load(&dir).unwrap().model, "vendor/two");
        assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")));

        for bad in [
            r#"{"model":"m",}"#,
            r#"{"approval_mode":"read-only"}"#,
            r#"{"approval_mod":"readonly"}"#,
            r#"{"compaction_keep_tokens":-1}"#,
            r#"{"compaction_max_resets":-1}"#,
        ] {
            std::fs::write(dir.join("settings.json"), bad).unwrap();
            assert!(load(&dir).is_err(), "must reject {bad}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn key_flags_apply_ceilings_endpoints_and_cross_host_key_withholding() {
        let mut file = Settings::default();
        let all = KeyFlags {
            base_url: Some("http://127.0.0.1:1/v1".into()),
            api_key: Some("$KEY".into()),
            model: Some("m".into()),
            context_tokens: Some(8192),
            ..KeyFlags::default()
        };
        let (run, applied) = all.apply(&mut file);
        assert_eq!(applied.written, ["base_url", "api_key", "model", "context_tokens"]);
        assert!(applied.overridden.is_empty());
        assert_eq!(serde_json::to_value(&run).unwrap(), serde_json::to_value(&file).unwrap());

        // Blank api_key counts as unset; ceiling flags are run-only and never saved.
        let mut file = Settings { base_url: "http://a/v1".into(), api_key: Some(" ".into()), context_tokens: Some(1), ..Settings::default() };
        let (mut run, applied) = KeyFlags {
            api_key: Some("k".into()),
            context_tokens: Some(2),
            max_agent_tokens: Some(9_000),
            max_agent_iterations: Some(2),
            ..flags(None, Some("m"))
        }
        .apply(&mut file);
        assert_eq!(applied.written, ["api_key", "model"]);
        assert_eq!(applied.overridden, ["context_tokens", "max_agent_tokens", "max_agent_iterations"]);
        assert_eq!((file.context_tokens, file.max_agent_tokens, file.max_agent_iterations), (Some(1), None, 300));
        run.model = "chosen".into();
        let (saved, _) = RunOnly::new(file.clone(), run.clone(), &applied).unwrap().save(&run);
        assert_eq!((saved.max_agent_tokens, saved.max_agent_iterations, saved.model.as_str()), (None, 300, "chosen"));
        assert_eq!(flags(Some("http://a/v1"), Some("m")).apply(&mut file.clone()).1, Applied::default());

        // Another endpoint writes nothing to disk.
        let mut pfile = Settings { provider: Some("p".into()), ..Settings::default() };
        let (run, applied) = flags(Some("http://b/v1"), Some("m")).apply(&mut pfile);
        assert!(applied.written.is_empty() && run.provider.is_none() && pfile.provider.as_deref() == Some("p"));
        let mut sfile = Settings { base_url: "http://a/v1".into(), ..Settings::default() };
        let (_, applied) = KeyFlags { api_key: Some("$B".into()), ..flags(Some("http://b/v1"), Some("m")) }.apply(&mut sfile);
        assert!(applied.written.is_empty() && sfile.api_key.is_none() && sfile.model.is_empty());

        // Cross-origin --base-url withholds settings.json api_key; same origin keeps it.
        let authed = Settings { base_url: "http://a:8080/v1".into(), api_key: Some("$A_KEY".into()), ..Settings::default() };
        for other in ["http://b:8080/v1", "https://a:8080/v1", "http://a:8081/v1"] {
            let (run, applied) = flags(Some(other), None).apply(&mut authed.clone());
            assert_eq!((run.api_key, applied.withheld_key), (None, true), "{other}");
            assert_eq!(applied.overridden, ["base_url", "api_key"]);
        }
        let (same_host, applied) = flags(Some("http://a:8080/v2"), None).apply(&mut authed.clone());
        assert_eq!((same_host.api_key.as_deref(), applied.withheld_key), (Some("$A_KEY"), false));
        let own = KeyFlags { api_key: Some("$B".into()), ..flags(Some("http://b:8080/v1"), None) };
        assert_eq!(own.apply(&mut authed.clone()).0.api_key.as_deref(), Some("$B"));
        let beside = Settings { provider: Some("p".into()), base_url: String::new(), ..authed };
        assert!(flags(Some("http://b:8080/v1"), None).apply(&mut beside.clone()).1.withheld_key);
    }

    #[test]
    fn effort_overrides_and_temporary_endpoints_do_not_leak_on_save() {
        assert_eq!(KeyFlags { reasoning_effort: Some(None), ..KeyFlags::default() }.apply(&mut Settings::default()).1, Applied::default());
        for selected in [None, Some(ReasoningEffort::None), Some(ReasoningEffort::Max)] {
            let orig = Settings { reasoning_effort: Some(ReasoningEffort::High), ..Settings::default() };
            let mut file = orig.clone();
            let (mut run, applied) = KeyFlags { reasoning_effort: Some(selected), ..KeyFlags::default() }.apply(&mut file);
            assert_eq!((run.reasoning_effort, file.reasoning_effort), (selected, orig.reasoning_effort));
            let ov = RunOnly::new(file, run.clone(), &applied).unwrap();
            run.model = "m2".into();
            let (saved, ov) = ov.save(&run);
            assert_eq!((saved.reasoning_effort, saved.model.as_str()), (orig.reasoning_effort, "m2"));
            run.reasoning_effort = Some(ReasoningEffort::Low);
            assert_eq!(ov.save(&run).0.reasoning_effort, Some(ReasoningEffort::Low));
        }
        for fl in [
            KeyFlags { provider: Some("tmp".into()), ..KeyFlags::default() },
            KeyFlags { base_url: Some("http://tmp/v1".into()), ..KeyFlags::default() },
        ] {
            let mut file = Settings { base_url: "http://saved/v1".into(), ..Settings::default() };
            let (mut run, applied) = fl.apply(&mut file);
            run.reasoning_effort = Some(ReasoningEffort::High);
            let (saved, next) = RunOnly::new(file, run.clone(), &applied).unwrap().select_effort(&run);
            assert!(saved.reasoning_effort.is_none() && next.holds_endpoint(&run));
            run.provider = None;
            run.base_url = "http://saved/v1".into();
            let (saved, next) = next.save(&run);
            assert!(saved.reasoning_effort.is_none() && next.save(&run).0.reasoning_effort.is_none());
        }
    }

    #[test]
    fn key_flags_problem_and_provider_conflict() {
        for bad_url in ["URL", "", "localhost:8080/v1", "ftp://host/v1"] {
            assert!(flags(Some(bad_url), None).problem().is_some(), "{bad_url}");
        }
        assert_eq!(flags(Some(" https://host/v1 "), Some("model")).problem(), None);
        assert!(flags(None, Some(" ")).problem().is_some());
        assert!(flags(None, Some("MODEL")).problem().is_some());
        assert!(KeyFlags { api_key: Some(String::new()), ..KeyFlags::default() }.problem().is_some());
        assert!(KeyFlags { provider: Some(String::new()), ..KeyFlags::default() }.problem().is_some());
        assert!(KeyFlags { context_tokens: Some(0), ..KeyFlags::default() }.problem().is_some());
        assert_eq!(KeyFlags { context_tokens: Some(1), ..KeyFlags::default() }.problem(), None);

        let key = |k: &str| KeyFlags { api_key: Some(k.into()), ..KeyFlags::default() }.problem();
        assert!(key(&format!("$OMX_UNSET_{}", uuid::Uuid::new_v4().simple())).is_some());
        assert!(key("$").is_some());
        for ok in ["$PATH", "sk-literal", "$$literal"] {
            assert_eq!(key(ok), None, "{ok}");
        }

        let kflag = KeyFlags { api_key: Some("$K".into()), ..KeyFlags::default() };
        let pfile = Settings { provider: Some("p".into()), ..Settings::default() };
        assert!(kflag.conflict(&pfile).is_some_and(|r| r.contains("provider 'p'")));
        assert!(KeyFlags { provider: Some("q".into()), ..kflag.clone() }.conflict(&Settings::default()).is_some());
        assert_eq!(kflag.conflict(&Settings { provider: Some(" ".into()), ..Settings::default() }), None);
        assert_eq!(KeyFlags { base_url: Some("http://h/v1".into()), ..kflag }.conflict(&pfile), None);
    }
}
