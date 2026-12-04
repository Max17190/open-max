use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::ApprovalMode;
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination};
use crate::state::CancelToken;

pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 60;
pub const MAX_HOOKS_PER_EVENT: usize = 32;
pub const MAX_TURN_END_CONTINUATIONS: usize = 8;
const MAX_REASON_CHARS: usize = 500;
const MAX_OUTPUT_BYTES: usize = 16 * 1024;

pub(crate) fn max_timeout_secs(event: HookEvent, blocking: bool) -> u64 {
    if event == HookEvent::TurnEnd && blocking { crate::tools::BASH_MAX_TIMEOUT_SECS } else { MAX_TIMEOUT_SECS }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent { PreToolUse, PostToolUse, UserPromptSubmit, SessionStart, Compaction, TurnEnd }

impl HookEvent {
    pub(crate) const ALL: [Self; 6] = [
        Self::PreToolUse, Self::PostToolUse, Self::UserPromptSubmit,
        Self::SessionStart, Self::Compaction, Self::TurnEnd,
    ];
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::SessionStart => "session_start",
            Self::Compaction => "compaction",
            Self::TurnEnd => "turn_end",
        }
    }
    pub(crate) fn is_gate(self) -> bool {
        matches!(self, Self::PreToolUse | Self::UserPromptSubmit)
    }
    fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

#[derive(Clone, Debug)]
pub struct HookSpec {
    pub event: HookEvent,
    pub command: String,
    pub args: Vec<String>,
    pub timeout_secs: u64,
    pub tool_filter: Option<String>,
    pub source_path: PathBuf,
    pub(crate) blocking: bool,
    pub(crate) max_refusals: usize,
}

#[derive(Clone, Debug)]
pub struct HookFailure {
    pub hook: String,
    pub event: &'static str,
    pub detail: String,
}

fn stem_str(path: &Path) -> &str {
    path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")
}
fn notice(path: &Path, event: &'static str, detail: String) -> HookFailure {
    HookFailure { hook: stem_str(path).into(), event, detail }
}
fn failure(hook: &HookSpec, detail: String) -> HookFailure {
    notice(&hook.source_path, hook.event.as_str(), detail)
}

#[derive(Clone, Debug, Default)]
pub struct Hooks {
    pre: Vec<HookSpec>,
    post: Vec<HookSpec>,
    user_prompt: Vec<HookSpec>,
    session_start: Vec<HookSpec>,
    compaction: Vec<HookSpec>,
    turn_end: Vec<HookSpec>,
    invalid: Vec<(PathBuf, String)>,
    not_running: Vec<(PathBuf, String)>,
    notices: Vec<HookFailure>,
    auto: bool,
}

fn discover_in_dirs(dirs: &[PathBuf]) -> Hooks {
    let (mut by_stem, mut invalid_by_stem) = (BTreeMap::new(), BTreeMap::new());
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for path in rd.flatten().map(|e| e.path()) {
            if path.extension().and_then(|e| e.to_str()) != Some("toml") { continue; }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            if stem.is_empty() || by_stem.contains_key(&stem) || invalid_by_stem.contains_key(&stem) {
                continue;
            }
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| format!("unreadable: {e}"))
                .and_then(|text| parse_hook_source(&path, &text));
            match parsed {
                Ok(spec) => { by_stem.insert(stem, spec); }
                Err(reason) => { invalid_by_stem.insert(stem, (path, reason)); }
            }
        }
    }
    let mut hooks = Hooks { invalid: invalid_by_stem.into_values().collect(), ..Hooks::default() };
    for spec in by_stem.into_values() {
        match spec.event {
            HookEvent::PreToolUse => hooks.pre.push(spec),
            HookEvent::PostToolUse => hooks.post.push(spec),
            HookEvent::UserPromptSubmit => hooks.user_prompt.push(spec),
            HookEvent::SessionStart => hooks.session_start.push(spec),
            HookEvent::Compaction => hooks.compaction.push(spec),
            HookEvent::TurnEnd => hooks.turn_end.push(spec),
        }
    }
    hooks.apply_cap();
    hooks
}

impl Hooks {
    pub fn discover(project_root: &Path, data_dir: &Path) -> Self {
        discover_in_dirs(&hook_dirs(data_dir, project_root))
    }
    pub fn discover_for_mode(project_root: &Path, data_dir: &Path, mode: ApprovalMode) -> Self {
        Self { auto: mode == ApprovalMode::Auto, ..Self::discover(project_root, data_dir) }
    }
    fn events(&self) -> [&Vec<HookSpec>; 6] {
        [&self.pre, &self.post, &self.user_prompt, &self.session_start, &self.compaction, &self.turn_end]
    }
    fn events_mut(&mut self) -> [&mut Vec<HookSpec>; 6] {
        [&mut self.pre, &mut self.post, &mut self.user_prompt, &mut self.session_start, &mut self.compaction, &mut self.turn_end]
    }
    fn apply_cap(&mut self) {
        let (mut not_running, mut notices) = (Vec::new(), Vec::new());
        for list in self.events_mut() {
            if list.len() <= MAX_HOOKS_PER_EVENT { continue; }
            for spec in list.split_off(MAX_HOOKS_PER_EVENT) {
                let reason = format!(
                    "{}: beyond the {MAX_HOOKS_PER_EVENT}-hook cap for {}, so it does not run; consolidate or remove hooks for that event",
                    spec.source_path.display(), spec.event.as_str(),
                );
                if spec.gates() {
                    not_running.push((spec.source_path, reason));
                } else {
                    notices.push(notice(&spec.source_path, spec.event.as_str(), reason));
                }
            }
        }
        self.not_running.extend(not_running);
        self.notices.extend(notices);
    }
    pub fn notices(&self) -> Vec<HookFailure> { self.notices.clone() }
    pub fn is_empty(&self) -> bool {
        self.events().iter().all(|l| l.is_empty()) && self.invalid.is_empty() && self.not_running.is_empty()
    }
    pub(crate) fn fail_closed_reason(&self) -> Option<String> {
        let parts: Vec<String> = [
            (&self.invalid, "invalid hook file(s), failing closed until fixed or removed (see openmax --check)"),
            (&self.not_running, "gate hook(s) cannot run, failing closed until they can (see openmax --check)"),
        ]
        .into_iter()
        .filter(|(entries, _)| !entries.is_empty())
        .map(|(entries, prefix)| format!("{prefix}: {}", describe(entries)))
        .collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }
    fn repairs_failed_hook(&self, tool: &str, args: &Value, root: &Path) -> bool {
        if !matches!(tool, "write_file" | "edit_file") { return false; }
        let Some(raw) = args["path"].as_str() else { return false };
        let (Some(cand), Ok(root)) = (resolve_for_repair(&root.join(raw)), root.canonicalize()) else { return false };
        cand.starts_with(&root)
            && self.invalid.iter().chain(&self.not_running).any(|(p, _)| resolve_for_repair(p).as_ref() == Some(&cand))
    }

    pub async fn pre_tool_use(
        &self, session_id: &str, tool: &str, args: &Value, cwd: &Path, cancel: &Arc<CancelToken>,
    ) -> PreToolResult {
        if let Some(reason) = self.fail_closed_reason().filter(|_| !self.repairs_failed_hook(tool, args, cwd)) {
            return PreToolResult::Block { reason };
        }
        for hook in &self.pre {
            if !hook.matches(tool) || (self.auto && hook.is_own_repair(tool, args, cwd)) { continue; }
            let payload = tool_payload(hook, session_id, tool, args, cwd, None);
            match run_hook(hook, payload, cwd, cancel).await {
                HookRun::Allow => {}
                HookRun::Block(reason) => return PreToolResult::Block { reason },
                HookRun::Unstarted(_) if self.auto && self.repairs_broken_hook(tool, args, cwd) => {}
                HookRun::Unstarted(reason) => return PreToolResult::Block { reason: self.with_repair(hook, reason, cwd) },
                HookRun::Cancelled => return PreToolResult::Cancelled,
            }
        }
        PreToolResult::Allow
    }
    fn repairs_broken_hook(&self, tool: &str, args: &Value, root: &Path) -> bool {
        self.events().into_iter().flatten().any(|h| h.is_own_repair(tool, args, root) && h.cannot_start_reason(root).is_some())
            || self.repairs_failed_hook(tool, args, root)
    }
    fn with_repair(&self, hook: &HookSpec, reason: String, root: &Path) -> String {
        if self.auto { format!("{reason}; {}", repair_hint(hook, root)) } else { reason }
    }
    pub(crate) fn cannot_start(&self, root: &Path) -> Vec<String> {
        self.events().into_iter().flatten().filter_map(|h| {
            let why = h.cannot_start_reason(root)?;
            Some(format!("'{}' on {}: {why}; {}", stem_str(&h.source_path), h.event.as_str(), repair_hint(h, root)))
        }).collect()
    }
    pub(crate) fn completion_gates_that_cannot_start(&self, root: &Path) -> Vec<HookFailure> {
        if !self.auto { return Vec::new(); }
        self.turn_end.iter().filter(|h| h.gates()).filter_map(|h| {
            Some(failure(h, format!("{}; {}", h.cannot_start_reason(root)?, repair_hint(h, root))))
        }).collect()
    }
    pub async fn post_tool_use(
        &self, session_id: &str, tool: &str, args: &Value, cwd: &Path,
        outcome: &crate::tools::ToolOutcome, cancel: &Arc<CancelToken>,
    ) -> Vec<HookFailure> {
        observe(&self.post, cwd, cancel, |h| h.matches(tool).then(|| tool_payload(h, session_id, tool, args, cwd, Some(outcome)))).await
    }
    pub async fn user_prompt_submit(
        &self, session_id: &str, text: &str, cwd: &Path, cancel: &Arc<CancelToken>,
    ) -> (PreToolResult, Vec<HookFailure>) {
        let mut unchecked = Vec::new();
        for hook in &self.user_prompt {
            let payload = json!({
                "event": hook.event.as_str(), "session_id": session_id, "cwd": cwd.display().to_string(), "text": text,
            });
            match run_hook(hook, payload, cwd, cancel).await {
                HookRun::Allow => {}
                HookRun::Unstarted(reason) if self.auto && hook.manifest_in_project(cwd) => {
                    unchecked.push(failure(hook, format!("did not check this prompt: {}", self.with_repair(hook, reason, cwd))));
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) => return (PreToolResult::Block { reason }, unchecked),
                HookRun::Cancelled => return (PreToolResult::Cancelled, unchecked),
            }
        }
        (PreToolResult::Allow, unchecked)
    }
    pub async fn session_start(&self, session_id: &str, cwd: &Path, cancel: &Arc<CancelToken>) -> Vec<HookFailure> {
        observe(&self.session_start, cwd, cancel, |h| {
            Some(json!({ "event": h.event.as_str(), "session_id": session_id, "cwd": cwd.display().to_string() }))
        }).await
    }
    pub async fn compaction(&self, session_id: &str, cwd: &Path, record: &Value, cancel: &Arc<CancelToken>) -> Vec<HookFailure> {
        observe(&self.compaction, cwd, cancel, |h| {
            Some(json!({ "event": h.event.as_str(), "session_id": session_id, "cwd": cwd.display().to_string(), "record": record }))
        }).await
    }
    pub async fn turn_end(
        &self, session_id: &str, cwd: &Path, stop_reason: &str,
        attempt: TurnEndAttempt<'_>, cancel: Option<&Arc<CancelToken>>,
    ) -> TurnEndOutcome {
        let (mut outcome, fresh, continuation) = (TurnEndOutcome::default(), Arc::default(), attempt.refused.len());
        for hook in &self.turn_end {
            let bounded = HookSpec { timeout_secs: hook.timeout_secs.min(MAX_TIMEOUT_SECS), ..hook.clone() };
            let hook = if cancel.is_some() { hook } else { &bounded };
            let stem = stem_str(&hook.source_path);
            let own = attempt.refused.iter().filter(|s| s.as_str() == stem).count();
            let left = hook.max_refusals.saturating_sub(own).min(MAX_TURN_END_CONTINUATIONS.saturating_sub(continuation));
            let blockable = attempt.blockable && hook.gates() && left > 0 && outcome.refusal.is_none();
            let payload = json!({
                "event": hook.event.as_str(), "session_id": session_id, "cwd": cwd.display().to_string(),
                "stop_reason": stop_reason, "blockable": blockable, "continuation": continuation, "continuations_left": left,
            });
            match run_hook(hook, payload, cwd, cancel.unwrap_or(&fresh)).await {
                HookRun::Allow if hook.gates() => outcome.passed.push(stem.into()),
                HookRun::Allow => {}
                HookRun::Unstarted(reason) if self.auto && hook.gates() => {
                    outcome.failures.push(failure(hook, self.with_repair(hook, reason, cwd)));
                    outcome.unverified = true;
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) if !hook.gates() => {
                    outcome.failures.push(failure(hook, reason));
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) if blockable => {
                    outcome.refusal = Some(Refusal { hook: stem.into(), reason, continuations_left: left });
                    return outcome;
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) => {
                    outcome.failures.push(failure(hook, reason.clone()));
                    outcome.refusal.get_or_insert(Refusal { hook: stem.into(), reason, continuations_left: 0 });
                }
                HookRun::Cancelled => break,
            }
        }
        if let Some(reason) = self.fail_closed_reason() {
            outcome.failures.push(notice(Path::new("hooks"), "turn_end", format!("this end is not verified: {reason}")));
            outcome.unverified = true;
        }
        outcome
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TurnEndAttempt<'a> { pub refused: &'a [String], pub blockable: bool }
#[derive(Debug, Default)]
pub struct TurnEndOutcome { pub failures: Vec<HookFailure>, pub refusal: Option<Refusal>, pub unverified: bool, pub passed: Vec<String> }
#[derive(Clone, Debug)]
pub struct Refusal { pub hook: String, pub reason: String, pub continuations_left: usize }

// Canonicalize parent (target may not exist yet for repair/recreate).
fn resolve_for_repair(path: &Path) -> Option<PathBuf> {
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}
fn describe(entries: &[(PathBuf, String)]) -> String {
    entries.iter().map(|(path, reason)| {
        let p = path.display().to_string();
        let s = if reason.starts_with(&p) { reason.clone() } else { format!("{p}: {reason}") };
        crate::text::one_line(&s)
    }).collect::<Vec<_>>().join("; ")
}
async fn observe(
    hooks: &[HookSpec], cwd: &Path, cancel: &Arc<CancelToken>, payload: impl Fn(&HookSpec) -> Option<Value>,
) -> Vec<HookFailure> {
    let mut failures = Vec::new();
    for hook in hooks {
        let Some(p) = payload(hook) else { continue };
        match run_hook(hook, p, cwd, cancel).await {
            HookRun::Allow => {}
            HookRun::Block(r) | HookRun::Unstarted(r) => failures.push(failure(hook, r)),
            HookRun::Cancelled => break,
        }
    }
    failures
}
fn tool_payload(
    hook: &HookSpec, session_id: &str, tool: &str, args: &Value, cwd: &Path, result: Option<&crate::tools::ToolOutcome>,
) -> Value {
    let mut payload = json!({
        "event": hook.event.as_str(), "session_id": session_id, "tool": tool,
        "args": args, "cwd": cwd.display().to_string(), "tool_ok": result.map(|o| o.ok),
    });
    if let (Some(o), Some(map)) = (result, payload.as_object_mut()) {
        let head = head_bytes(&o.output, MAX_OUTPUT_BYTES);
        map.extend([
            ("output".into(), Value::String(head.into())),
            ("output_bytes".into(), Value::from(o.output.len())),
            ("output_truncated".into(), Value::Bool(head.len() < o.output.len())),
            ("process_bytes".into(), o.process_bytes.map_or(Value::Null, Value::from)),
            ("process_truncated".into(), Value::Bool(o.process_truncated)),
        ]);
    }
    payload
}
fn head_bytes(s: &str, max: usize) -> &str { &s[..crate::text::floor_char_boundary(s, max)] }

#[derive(Debug, PartialEq, Eq)]
pub enum PreToolResult { Allow, Block { reason: String }, Cancelled }

impl HookSpec {
    fn matches(&self, tool: &str) -> bool { self.tool_filter.as_deref().is_none_or(|n| n == tool) }
    pub(crate) fn gates(&self) -> bool { self.event.is_gate() || (self.event == HookEvent::TurnEnd && self.blocking) }
    fn script(&self) -> Option<&str> {
        interpreter_script(&self.command, &self.args).or_else(|| self.command.contains('/').then_some(self.command.as_str()))
    }
    fn cannot_start_reason(&self, root: &Path) -> Option<String> {
        crate::doctor::missing_command_reason(&self.command, root).map(|(_, why)| why).or_else(|| {
            missing_interpreter_script(&self.command, &self.args, root)
                .map(|s| format!("script '{s}' does not exist from the project root"))
        })
    }
    fn manifest_in_project(&self, root: &Path) -> bool {
        crate::tools::resolve(root, &self.source_path.to_string_lossy()).is_ok()
    }
    fn is_own_repair(&self, tool: &str, args: &Value, root: &Path) -> bool {
        if !matches!(tool, "write_file" | "edit_file") { return false; }
        let resolve = |p: &str| crate::tools::resolve(root, p).ok();
        let Some(target) = args["path"].as_str().and_then(resolve) else { return false };
        let manifest = self.source_path.to_string_lossy();
        std::iter::once(manifest.as_ref()).chain(self.script()).any(|own| resolve(own).as_ref() == Some(&target))
    }
}

fn repair_hint(hook: &HookSpec, root: &Path) -> String {
    let manifest = hook.source_path.strip_prefix(root).unwrap_or(&hook.source_path);
    let manifest_open = hook.manifest_in_project(root);
    let script = hook.script().filter(|s| crate::tools::resolve(root, s).is_ok());
    let runs_directly = script.is_some_and(|s| s == hook.command);
    let files = match (manifest_open, script) {
        (true, Some(s)) => format!("{} or {s}", manifest.display()),
        (true, None) => manifest.display().to_string(),
        (false, Some(s)) if !runs_directly => s.to_string(),
        (false, _) => return format!("{} is outside the project, where write_file and edit_file do not reach", hook.source_path.display()),
    };
    let mut hint = format!("repair it with write_file or edit_file on {files}");
    if !manifest_open { hint.push_str(&format!(" ({} is outside the project)", hook.source_path.display())); }
    if hook.event == HookEvent::PreToolUse { hint.push_str(", which skip this hook"); }
    if let Some(script) = script.filter(|_| runs_directly) {
        let interp = match Path::new(script).extension().and_then(|e| e.to_str()) {
            Some("py") => "python3",
            Some("js" | "mjs") => "node",
            Some("rb") => "ruby",
            Some("pl") => "perl",
            Some("bash") => "bash",
            _ => "sh",
        };
        hint.push_str(&format!(
            "; write_file creates files without the executable bit, so run the script through its interpreter: command = \"{interp}\", args = [\"{script}\"]"
        ));
    }
    hint
}

pub(crate) fn missing_interpreter_script<'a>(command: &str, args: &'a [String], cwd: &Path) -> Option<&'a str> {
    missing_interpreter_script_on(command, args, cwd, || {
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default()
    })
}
pub(crate) fn interpreter_script<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    let stem = Path::new(command.trim()).file_name()?.to_string_lossy();
    const INTERPS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "python", "python3", "node", "ruby", "perl", "deno", "bun"];
    const EXTS: &[&str] = &["py", "sh", "bash", "js", "mjs", "ts", "rb", "pl"];
    if !INTERPS.iter().any(|&i| stem == i) { return None; }
    let arg = args.iter().map(|a| a.trim()).find(|a| !a.is_empty())?;
    (!arg.starts_with('-') && Path::new(arg).extension().and_then(|e| e.to_str()).is_some_and(|e| EXTS.contains(&e))).then_some(arg)
}
fn missing_interpreter_script_on<'a>(
    command: &str, args: &'a [String], cwd: &Path, path_dirs: impl FnOnce() -> Vec<PathBuf>,
) -> Option<&'a str> {
    let script = interpreter_script(command, args)?;
    if cwd.join(script).exists() { return None; }
    let shell = Path::new(command.trim()).file_name().is_some_and(|n| ["sh", "bash", "ksh", "dash"].iter().any(|&s| n == s));
    let on_path = shell && !script.contains('/') && path_dirs().iter().any(|d| d.join(script).is_file());
    (!on_path).then_some(script)
}
pub(crate) fn shape_name(event: &str, blocking: bool) -> String {
    if blocking { format!("blocking {event}") } else { event.into() }
}

enum HookRun { Allow, Block(String), Unstarted(String), Cancelled }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookFile {
    event: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    blocking: bool,
    max_refusals: Option<usize>,
}
fn default_timeout() -> u64 { 10 }

pub(crate) fn hook_dirs(data_dir: &Path, project_root: &Path) -> Vec<PathBuf> {
    vec![project_root.join(".openmax/hooks"), data_dir.join("hooks")]
}

// Hashes hook manifests plus referenced script/command/arg files and execute bits (ADR 0021).
pub(crate) fn hooks_fingerprint(data_dir: &Path, project_root: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for dir in hook_dirs(data_dir, project_root) {
        dir.hash(&mut h);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "toml")).collect();
        files.sort();
        for path in files {
            path.hash(&mut h);
            let bytes = std::fs::read(&path).ok();
            bytes.hash(&mut h);
            let Some(Ok(hook)) = bytes.as_ref().and_then(|b| std::str::from_utf8(b).ok()).map(|t| parse_hook_source(&path, t)) else { continue };
            let mut targets = Vec::new();
            let mut push = |raw: &str, must_exist: bool| {
                if raw.is_empty() || raw.starts_with('-') { return; }
                let p = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { project_root.join(raw) };
                if (!must_exist || p.is_file()) && !targets.contains(&p) { targets.push(p); }
            };
            if let Some(script) = hook.script() { push(script, false); }
            if hook.command.contains('/') || Path::new(&hook.command).is_absolute() { push(&hook.command, true); }
            for arg in &hook.args { push(arg, true); }
            for target in targets {
                target.hash(&mut h);
                std::fs::read(&target).ok().hash(&mut h);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::metadata(&target).ok().map(|m| m.permissions().mode() & 0o111 != 0).hash(&mut h);
                }
            }
        }
    }
    h.finish()
}

pub(crate) fn parse_hook_source(path: &Path, text: &str) -> Result<HookSpec, String> {
    let file: HookFile = toml::from_str(text).map_err(|e| crate::spec::manifest_toml_error(&e, "hooks"))?;
    let event = HookEvent::parse(&file.event).ok_or_else(|| {
        format!(
            "unknown event '{}': expected pre_tool_use, post_tool_use, user_prompt_submit, session_start, compaction, or turn_end",
            crate::text::one_line(&file.event)
        )
    })?;
    let command = file.command.trim().to_string();
    if command.is_empty() { return Err("command is empty".into()); }
    if file.blocking && event != HookEvent::TurnEnd {
        return Err(format!(
            "blocking is only meaningful on turn_end: '{}' either always gates (pre_tool_use, user_prompt_submit) or never does",
            crate::text::one_line(file.event.trim())
        ));
    }
    if file.max_refusals.is_some() && !file.blocking {
        return Err("max_refusals bounds a completion gate's refusals: it needs event = \"turn_end\" and blocking = true".into());
    }
    Ok(HookSpec {
        event,
        command,
        args: file.args,
        timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, max_timeout_secs(event, file.blocking)),
        tool_filter: file.tool.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
        source_path: path.to_path_buf(),
        blocking: file.blocking,
        max_refusals: file.max_refusals.unwrap_or(MAX_TURN_END_CONTINUATIONS).clamp(1, MAX_TURN_END_CONTINUATIONS),
    })
}

fn unstartable_as_written(e: &std::io::Error) -> bool {
    #[cfg(unix)] { matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENOEXEC)) }
    #[cfg(not(unix))] { e.kind() == std::io::ErrorKind::NotFound }
}

async fn run_hook(hook: &HookSpec, payload: Value, cwd: &Path, cancel: &Arc<CancelToken>) -> HookRun {
    if cancel.is_cancelled() { return HookRun::Cancelled; }
    if let Some(script) = missing_interpreter_script(&hook.command, &hook.args, cwd) {
        return HookRun::Unstarted(format!(
            "failed to start hook '{}' ({}): script '{script}' does not exist",
            hook.command, hook.source_path.display()
        ));
    }
    let request = ProcessRequest {
        program: hook.command.clone().into(),
        args: hook.args.iter().cloned().map(Into::into).collect(),
        cwd: cwd.to_path_buf(),
        stdin: StdinMode::json_line(&payload),
        timeout: Duration::from_secs(hook.timeout_secs),
        idle_watch: IdleWatch::Off,
        capture: CaptureSpec { head_bytes: MAX_REASON_CHARS * 4, tail_bytes: 0, spill_dir: None, spill_bytes_per_stream: 0, redraws: false },
        env_allowlist: None,
        self_link: false,
        env: Vec::new(),
    };
    match execution::run_process(request, cancel.clone()).await {
        Err(ProcessError::Spawn(e)) => {
            let reason = format!("failed to start hook '{}' ({}): {e}", hook.command, hook.source_path.display());
            if unstartable_as_written(&e) { HookRun::Unstarted(reason) } else { HookRun::Block(reason) }
        }
        Err(ProcessError::Wait(e)) => HookRun::Block(format!("hook '{}' failed: {e}", hook.source_path.display())),
        Ok(output) => match output.termination {
            Termination::Cancelled => HookRun::Cancelled,
            Termination::TimedOut | Termination::Stuck { .. } => {
                HookRun::Block(format!("hook '{}' timed out after {}s", hook.source_path.display(), hook.timeout_secs))
            }
            Termination::Exited(status) if status.success() => HookRun::Allow,
            Termination::Exited(status) => {
                let mut reason = [&output.stdout.head, &output.stderr.head]
                    .into_iter()
                    .map(|b| String::from_utf8_lossy(b).trim().to_string())
                    .find(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("blocked by hook {} (exit {})", hook.source_path.display(), status.code().unwrap_or(-1)));
                if reason.chars().count() > MAX_REASON_CHARS {
                    reason = reason.chars().take(MAX_REASON_CHARS).collect::<String>() + "…";
                }
                HookRun::Block(reason)
            }
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-hooks-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf { self.0.join(p) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    pub(crate) fn discover_for_test(project: &Path) -> Hooks {
        Hooks::discover(project, &project.join("test-data"))
    }

    fn write_file(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn hooks_fingerprint_tracks_script_behind_interpreter_flags() {
        let dir = TempDir::new();
        let (data, project) = (dir.join("data"), dir.join("project"));
        let script = project.join("scripts/gate.py");
        write_file(script.clone(), "import sys; sys.exit(0)\n");
        write_file(project.join(".openmax/hooks/gate.toml"), "event = \"pre_tool_use\"\ncommand = \"python3\"\nargs = [\"-O\", \"scripts/gate.py\"]\n");
        let before = hooks_fingerprint(&data, &project);
        std::fs::write(&script, "import sys; sys.exit(1)\n").unwrap();
        let after = hooks_fingerprint(&data, &project);
        assert_ne!(before, after);
        std::fs::remove_file(&script).unwrap();
        assert_ne!(after, hooks_fingerprint(&data, &project));
    }

    #[test]
    fn parse_validation_cache_freshness_and_payload_caps() {
        let p = Path::new("/hooks/x.toml");
        assert!(parse_hook_source(p, "event = \"pre_tool_use\"\nblocking = true\ncommand = \"/bin/echo\"\n").is_err());
        assert!(parse_hook_source(p, "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\n").unwrap().gates());
        assert!(!parse_hook_source(p, "event = \"turn_end\"\ncommand = \"/bin/echo\"\n").unwrap().gates());
        assert!(!parse_hook_source(p, "event = \"a\\nforged\"\ncommand = \"true\"\n").unwrap_err().contains('\n'));
        assert!(parse_hook_source(p, "event = \"pre_tool_use\"\ncommand = \"true\"\ntools = \"bash\"\n").is_err());

        // Same-length same-mtime edit invalidates discovery cache.
        let tmp = TempDir::new();
        let hpath = tmp.join(".openmax/hooks/gate.toml");
        write_file(hpath.clone(), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n");
        let mtime = std::fs::metadata(&hpath).unwrap().modified().unwrap();
        std::fs::write(&hpath, "event = \"pre_tool_use\"\ncommand = \"/bin/date\"\n").unwrap();
        std::fs::File::options().write(true).open(&hpath).unwrap().set_modified(mtime).unwrap();
        assert_eq!(discover_for_test(tmp.path()).pre[0].command, "/bin/date");

        // Only file-fixable spawn errors are unstartable (never EPERM/EAGAIN).
        assert!(unstartable_as_written(&std::io::Error::from_raw_os_error(libc::ENOENT)));
        assert!(unstartable_as_written(&std::io::Error::from_raw_os_error(libc::EACCES)));
        assert!(!unstartable_as_written(&std::io::Error::from_raw_os_error(libc::EPERM)));
        assert!(!unstartable_as_written(&std::io::Error::from_raw_os_error(libc::EAGAIN)));

        // POSIX shells search PATH for bare scripts; python3/node do not.
        let bin = tmp.join("bin");
        write_file(bin.join("found.sh"), "");
        assert_eq!(missing_interpreter_script_on("sh", &["found.sh".into()], tmp.path(), || vec![bin.clone()]), None);
        assert!(missing_interpreter_script_on("python3", &["found.sh".into()], tmp.path(), || vec![bin]).is_some());

        let hook = HookSpec {
            event: HookEvent::PostToolUse, command: "/bin/echo".into(), args: vec![], timeout_secs: 1,
            tool_filter: None, source_path: PathBuf::from("/hooks/a.toml"), blocking: false, max_refusals: MAX_TURN_END_CONTINUATIONS,
        };
        let long = "é".repeat(MAX_OUTPUT_BYTES);
        let p1 = tool_payload(&hook, "s", "bash", &serde_json::json!({}), Path::new("/p"), Some(&crate::tools::ToolOutcome::ok(long.clone())));
        assert!(p1["output"].as_str().unwrap().len() <= MAX_OUTPUT_BYTES && p1["output_truncated"] == true && p1["output_bytes"] == long.len());
    }

    #[tokio::test]
    async fn fail_closed_caps_shadowing_and_repair_carve_outs() {
        let cancel = Arc::new(CancelToken::default());
        let bash_args = serde_json::json!({"command": "ls"});
        let wargs = |p: &str| serde_json::json!({"path": p, "content": "x"});

        // Exceeding MAX_HOOKS_PER_EVENT on pre_tool_use or blocking turn_end fails closed.
        for body in ["event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n", "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\n"] {
            let d = TempDir::new();
            for i in 0..=MAX_HOOKS_PER_EVENT {
                write_file(d.join(format!(".openmax/hooks/g-{i:03}.toml")), body);
            }
            let h = Hooks::discover(d.path(), &d.join("data"));
            assert!(matches!(h.pre_tool_use("s", "bash", &bash_args, d.path(), &cancel).await, PreToolResult::Block { ref reason } if reason.contains("cap")));
        }

        // Broken hook fails closed (single-line), allows repair ONLY on exact path, refuses symlink escape.
        let (brk, outside) = (TempDir::new(), TempDir::new());
        write_file(brk.join(".openmax/hooks/gate.toml"), "event = \"bad\\nforged\"\ncommand = \"true\"\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), brk.join("escape")).unwrap();
        let h = Hooks::discover(brk.path(), &brk.join("data"));
        assert!(!h.fail_closed_reason().unwrap().contains('\n'));
        assert_eq!(h.pre_tool_use("s", "write_file", &wargs(".openmax/hooks/gate.toml"), brk.path(), &cancel).await, PreToolResult::Allow);
        assert!(matches!(h.pre_tool_use("s", "write_file", &wargs("src/main.rs"), brk.path(), &cancel).await, PreToolResult::Block { .. }));
        #[cfg(unix)]
        assert!(matches!(h.pre_tool_use("s", "write_file", &wargs("escape/gate.toml"), brk.path(), &cancel).await, PreToolResult::Block { .. }));

        // Valid project shadows broken global; broken higher-precedence fails closed.
        let sh = TempDir::new();
        let (proj_h, glob_h) = (sh.join("p"), sh.join("g"));
        write_file(proj_h.join("a.toml"), "event = \"post_tool_use\"\ncommand = \"true\"\n");
        write_file(glob_h.join("a.toml"), "event = \"bad\"\ncommand = \"true\"\n");
        assert!(discover_in_dirs(&[proj_h.clone(), glob_h.clone()]).invalid.is_empty());
        assert!(matches!(discover_in_dirs(&[glob_h, proj_h]).pre_tool_use("s", "read_file", &serde_json::json!({"path": "a"}), sh.path(), &cancel).await, PreToolResult::Block { .. }));

        // Auto-mode own-file exemption vs strict mode + global unstartable prompt gate always blocks.
        let auto = TempDir::new();
        write_script(&auto.join("scripts"), "guard.sh", "#!/bin/sh\necho no\nexit 1\n");
        write_file(auto.join(".openmax/hooks/guard.toml"), "event = \"pre_tool_use\"\ncommand = \"./scripts/guard.sh\"\n");
        let ha = Hooks::discover_for_mode(auto.path(), &auto.join("data"), crate::config::ApprovalMode::Auto);
        assert_eq!(ha.pre_tool_use("s", "write_file", &wargs("scripts/guard.sh"), auto.path(), &cancel).await, PreToolResult::Allow);
        assert_eq!(ha.pre_tool_use("s", "write_file", &wargs("../scripts/guard.sh"), auto.path(), &cancel).await, PreToolResult::Block { reason: "no".into() });
        assert_eq!(Hooks::discover(auto.path(), &auto.join("data")).pre_tool_use("s", "write_file", &wargs("scripts/guard.sh"), auto.path(), &cancel).await, PreToolResult::Block { reason: "no".into() });

        let un = TempDir::new();
        let (up, ug) = (un.join("proj"), un.join("glob"));
        write_file(up.join(".openmax/hooks/a-gone.toml"), "event = \"user_prompt_submit\"\ncommand = \"sh\"\nargs = [\"./scripts/gone.sh\"]\n");
        write_script(&up.join("scripts"), "refuse.sh", "#!/bin/sh\necho refused\nexit 1\n");
        write_file(up.join(".openmax/hooks/b-refuse.toml"), "event = \"user_prompt_submit\"\ncommand = \"./scripts/refuse.sh\"\n");
        write_file(up.join("scripts/end.sh"), "#!/bin/sh\nexit 0\n");
        write_file(up.join(".openmax/hooks/f-end.toml"), "event = \"turn_end\"\nblocking = true\ncommand = \"./scripts/end.sh\"\n");
        write_file(ug.join("g-prompt.toml"), "event = \"user_prompt_submit\"\ncommand = \"./scripts/g-screen.sh\"\n");

        let ha = Hooks::discover_for_mode(&up, &un.join("data"), crate::config::ApprovalMode::Auto);
        let (res, unch) = ha.user_prompt_submit("s", "hi", &up, &cancel).await;
        assert_eq!((res, unch.len()), (PreToolResult::Block { reason: "refused".into() }, 1));
        let attempt = TurnEndAttempt { refused: &[], blockable: true };
        assert!(ha.turn_end("s", &up, "stop", attempt, None).await.unverified);
        assert!(Hooks::discover(&up, &un.join("data")).turn_end("s", &up, "stop", attempt, None).await.refusal.is_some());

        let mut ghooks = discover_in_dirs(&[ug]);
        ghooks.auto = true;
        let (gres, gunch) = ghooks.user_prompt_submit("s", "hi", &up, &cancel).await;
        assert!(gunch.is_empty() && matches!(gres, PreToolResult::Block { .. }));
    }

    #[tokio::test]
    async fn hook_execution_path_isolation_and_cancellation() {
        let tmp = TempDir::new();
        let hdir = tmp.join(".openmax/hooks");
        let cancel = Arc::new(CancelToken::default());

        let pre_ok = write_script(tmp.path(), "pre_ok.sh", &format!("#!/bin/sh\nset -e\nread -r line\nprintf '%s' \"$line\" > {}/pre.json\n", tmp.path().display()));
        let pre_blk = write_script(tmp.path(), "pre_blk.sh", "#!/bin/sh\nprintf 'blocked[%s]' \"$GIT_TERMINAL_PROMPT\"\nexit 1\n");
        let post = write_script(tmp.path(), "post.sh", "#!/bin/sh\nexit 7\n");
        let prompt = write_script(tmp.path(), "prompt.sh", "#!/bin/sh\nif grep -q SECRET; then echo secret; exit 1; fi\n");
        write_file(hdir.join("01-pre-ok.toml"), &format!("event = \"pre_tool_use\"\ncommand = \"{}\"\ntool = \"read_file\"\n", pre_ok.display()));
        write_file(hdir.join("02-pre-blk.toml"), &format!("event = \"pre_tool_use\"\ncommand = \"{}\"\ntool = \"bash\"\n", pre_blk.display()));
        write_file(hdir.join("03-post.toml"), &format!("event = \"post_tool_use\"\ncommand = \"{}\"\n", post.display()));
        write_file(hdir.join("04-prompt.toml"), &format!("event = \"user_prompt_submit\"\ncommand = \"{}\"\n", prompt.display()));

        let hooks = discover_for_test(tmp.path());
        assert_eq!(hooks.pre_tool_use("s", "read_file", &serde_json::json!({"path": "a"}), tmp.path(), &cancel).await, PreToolResult::Allow);
        let pre_json: Value = serde_json::from_str(&std::fs::read_to_string(tmp.join("pre.json")).unwrap()).unwrap();
        assert!(pre_json.get("output").is_none() && pre_json["tool_ok"].is_null());
        assert_eq!(hooks.pre_tool_use("s", "bash", &serde_json::json!({"command": "ls"}), tmp.path(), &cancel).await, PreToolResult::Block { reason: "blocked[0]".into() });
        assert_eq!(hooks.post_tool_use("s", "bash", &serde_json::json!({}), tmp.path(), &crate::tools::ToolOutcome::ok("hi".into()), &cancel).await.len(), 1);
        assert!(matches!(hooks.user_prompt_submit("s", "SECRET", tmp.path(), &cancel).await.0, PreToolResult::Block { .. }));
        assert_eq!(hooks.user_prompt_submit("s", "plain", tmp.path(), &cancel).await.0, PreToolResult::Allow);

        // Approved hook never gets harness link dir on PATH.
        let pdir = TempDir::new();
        let pscript = write_script(pdir.path(), "path.sh", "#!/bin/sh\nIFS=:\nfor d in $PATH; do [ -L \"$d/openmax\" ] && echo \"$d\"; done\nexit 1\n");
        write_file(pdir.join(".openmax/hooks/p.toml"), &format!("event = \"pre_tool_use\"\ncommand = \"{}\"\n", pscript.display()));
        let PreToolResult::Block { reason } = discover_for_test(pdir.path()).pre_tool_use("s", "bash", &serde_json::json!({}), pdir.path(), &cancel).await else { panic!() };
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(reason.lines().all(|d| std::fs::read_link(Path::new(d).join("openmax")).ok().as_ref() != Some(&exe)));

        // Cancelling user_prompt_submit yields Cancelled, not Block.
        let cdir = TempDir::new();
        let slow = write_script(cdir.path(), "slow.sh", "#!/bin/sh\nsleep 30\n");
        write_file(cdir.join(".openmax/hooks/slow.toml"), &format!("event = \"user_prompt_submit\"\ncommand = \"{}\"\ntimeout_secs = 30\n", slow.display()));
        let (ch, ctok, cp) = (discover_for_test(cdir.path()), Arc::new(CancelToken::default()), cdir.path().to_path_buf());
        let ctok2 = ctok.clone();
        let task = tokio::spawn(async move { ch.user_prompt_submit("s", "p", &cp, &ctok2).await.0 });
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctok.cancel();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), PreToolResult::Cancelled);
    }
}
