use std::collections::{hash_map::DefaultHasher, BTreeMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use crate::config::ApprovalMode;
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination};
use crate::notes::has_tok;
use crate::registry::{self, ToolProtocol, WatchCache, WatchGuard};
use crate::state::CancelToken;
use crate::text::{one_line, sha256_hex};
use crate::worker::{self, WorkerKind};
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
const HOOK_NAMES: [&str; 6] = ["pre_tool_use", "post_tool_use", "user_prompt_submit", "session_start", "compaction", "turn_end"];
impl HookEvent {
    pub(crate) const ALL: [Self; 6] = [Self::PreToolUse, Self::PostToolUse, Self::UserPromptSubmit, Self::SessionStart, Self::Compaction, Self::TurnEnd];
    pub(crate) fn as_str(self) -> &'static str { HOOK_NAMES[self as usize] }
    pub(crate) fn is_gate(self) -> bool { matches!(self, Self::PreToolUse | Self::UserPromptSubmit) }
    fn parse(s: &str) -> Option<Self> { HOOK_NAMES.iter().position(|&n| n == s.trim()).map(|i| Self::ALL[i]) }
}
#[derive(Clone, Debug)]
pub(crate) struct HookMatcher {
    pub(crate) field: Option<Vec<String>>,
    pub(crate) regex: Regex,
    pub(crate) deny: String,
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
    pub(crate) tools_filter: Vec<String>,
    pub(crate) matcher: Option<HookMatcher>,
    pub(crate) protocol: ToolProtocol,
    pub(crate) source_sha256: String,
}
#[derive(Clone, Debug)]
pub struct HookFailure { pub hook: String, pub event: &'static str, pub detail: String }
fn stem_str(p: &Path) -> &str { p.file_stem().and_then(|s| s.to_str()).unwrap_or("?") }
fn notice(p: &Path, event: &'static str, detail: String) -> HookFailure { HookFailure { hook: stem_str(p).into(), event, detail } }
fn failure(h: &HookSpec, detail: String) -> HookFailure { notice(&h.source_path, h.event.as_str(), detail) }
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    by_event: [Vec<HookSpec>; 6],
    invalid: Vec<(PathBuf, String)>,
    not_running: Vec<(PathBuf, String)>,
    notices: Vec<HookFailure>,
    auto: bool,
}
static HOOKS_CACHE: WatchCache<(PathBuf, PathBuf), (Hooks, u64)> = WatchCache::new(8);
pub(crate) fn hook_ext_rank(p: &Path) -> u8 {
    match registry::ext_str(p) { "toml" => 0, "json" => 1, _ => 2 }
}
#[cfg(test)]
fn discover_in_dirs(dirs: &[PathBuf]) -> Hooks { discover_and_fingerprint(dirs, None).0 }
fn discover_and_fingerprint(dirs: &[PathBuf], root: Option<&Path>) -> (Hooks, u64, WatchGuard) {
    let mut by_stem = BTreeMap::new();
    let mut bad_stem = BTreeMap::new();
    let mut h = DefaultHasher::new();
    let mut guard = WatchGuard::new();
    for dir in dirs {
        dir.hash(&mut h);
        guard.watch_dir(dir);
        let mut files = crate::doctor::sorted_dir_entries(dir);
        files.retain(|p| registry::is_tool_candidate(p));
        files.sort_by_key(|p| (hook_ext_rank(p), p.clone()));
        for path in files {
            guard.watch_file(&path);
            let bytes = fs::read(&path);
            if registry::is_script_ext(&path) && bytes.as_deref().is_ok_and(registry::is_unmarked_script) { continue; }
            (&path, bytes.as_ref().ok()).hash(&mut h);
            let parsed = bytes.map_err(|e| format!("unreadable: {e}"))
                .and_then(|b| String::from_utf8(b).map_err(|_| "not valid UTF-8".into()))
                .and_then(|t| parse_hook_source(&path, &t));
            if let (Some(r), Some(hk)) = (root, parsed.as_ref().ok().filter(|x| !x.is_declarative())) {
                let mut seen = Vec::new();
                let mut watch = |raw: &str, ex: bool| {
                    let p = r.join(raw);
                    if raw.is_empty() || raw.starts_with('-') || (ex && !p.is_file()) || seen.contains(&p) { return; }
                    guard.watch_file(&p);
                    (&p, fs::read(&p).ok()).hash(&mut h);
                    fs::metadata(&p).ok().map(|m| registry::is_exec(&m)).hash(&mut h);
                    seen.push(p);
                };
                if let Some(s) = hk.script() { watch(s, false); }
                if hk.command.contains('/') || Path::new(&hk.command).is_absolute() { watch(&hk.command, true); }
                for a in &hk.args { watch(a, true); }
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).map(str::to_string) else { continue };
            if by_stem.contains_key(&stem) || bad_stem.contains_key(&stem) { continue; }
            match parsed { Ok(s) => { by_stem.insert(stem, s); } Err(r) => { bad_stem.insert(stem, (path, r)); } }
        }
    }
    let mut hooks = Hooks { invalid: bad_stem.into_values().collect(), ..Hooks::default() };
    for s in by_stem.into_values() { hooks.by_event[s.event as usize].push(s); }
    for list in &mut hooks.by_event {
        if list.len() <= MAX_HOOKS_PER_EVENT { continue; }
        for s in list.split_off(MAX_HOOKS_PER_EVENT) {
            let (sp, ev) = (s.source_path.display(), s.event.as_str());
            let r = format!("{sp}: beyond the {MAX_HOOKS_PER_EVENT}-hook cap for {ev}, so it does not run; consolidate or remove hooks for that event");
            if s.gates() { hooks.not_running.push((s.source_path, r)); } else { hooks.notices.push(notice(&s.source_path, ev, r)); }
        }
    }
    (hooks, h.finish(), guard)
}
fn cached_discover(root: &Path, data: &Path) -> (Hooks, u64) {
    let key = (root.to_path_buf(), data.to_path_buf());
    if let Some(hit) = HOOKS_CACHE.get(&key) { return hit; }
    let (hooks, fp, guard) = discover_and_fingerprint(&hook_dirs(data, root), Some(root));
    HOOKS_CACHE.insert(key, guard, (hooks.clone(), fp));
    (hooks, fp)
}
impl Hooks {
    pub fn discover(project_root: &Path, data_dir: &Path) -> Self { cached_discover(project_root, data_dir).0 }
    pub fn discover_for_mode(project_root: &Path, data_dir: &Path, mode: ApprovalMode) -> Self {
        Self { auto: mode == ApprovalMode::Auto, ..Self::discover(project_root, data_dir) }
    }
    fn list(&self, e: HookEvent) -> &[HookSpec] { &self.by_event[e as usize] }
    fn all(&self) -> impl Iterator<Item = &HookSpec> { self.by_event.iter().flatten() }
    pub(crate) fn find_by_path(&self, path: &Path) -> Option<&HookSpec> {
        let c = path.canonicalize().ok();
        self.all().find(|h| h.source_path == path || c.as_ref().is_some_and(|x| h.source_path.canonicalize().ok().as_ref() == Some(x)))
    }
    pub fn notices(&self) -> Vec<HookFailure> { self.notices.clone() }
    pub fn is_empty(&self) -> bool { self.by_event.iter().all(Vec::is_empty) && self.invalid.is_empty() && self.not_running.is_empty() }
    pub(crate) fn fail_closed_reason(&self) -> Option<String> {
        let mut ps = Vec::new();
        for (es, p) in [
            (&self.invalid, "invalid hook file(s), failing closed until fixed or removed (see openmax --check)"),
            (&self.not_running, "gate hook(s) cannot run, failing closed until they can (see openmax --check)"),
        ] {
            if !es.is_empty() { ps.push(format!("{p}: {}", describe(es))); }
        }
        (!ps.is_empty()).then(|| ps.join("; "))
    }
    fn repairs_failed_hook(&self, tool: &str, args: &Value, root: &Path) -> bool {
        if !matches!(tool, "write_file" | "edit_file") { return false; }
        let (Some(raw), Ok(r)) = (args["path"].as_str(), root.canonicalize()) else { return false };
        let Some(cand) = resolve_for_repair(&root.join(raw)).filter(|c| c.starts_with(&r)) else { return false };
        self.invalid.iter().chain(&self.not_running).any(|(p, _)| resolve_for_repair(p).as_ref() == Some(&cand))
    }
    pub async fn pre_tool_use(&self, sid: &str, tool: &str, args: &Value, cwd: &Path, cancel: &Arc<CancelToken>) -> PreToolResult {
        if let Some(reason) = self.fail_closed_reason().filter(|_| !self.repairs_failed_hook(tool, args, cwd)) { return PreToolResult::Block { reason }; }
        for hk in self.list(HookEvent::PreToolUse) {
            if !hk.matches(tool) || (self.auto && hk.is_own_repair(tool, args, cwd)) { continue; }
            if let Some(m) = &hk.matcher {
                if eval_matcher(m, "pre_tool_use", sid, cwd, Some((tool, args)), None) { return PreToolResult::Block { reason: m.deny.clone() }; }
                continue;
            }
            match run_hook(hk, tool_payload(hk, sid, tool, args, cwd, None), cwd, cancel).await {
                HookRun::Allow => {}
                HookRun::Block(reason) => return PreToolResult::Block { reason },
                HookRun::Unstarted(_) if self.auto && self.repairs_broken_hook(tool, args, cwd) => {}
                HookRun::Unstarted(r) => return PreToolResult::Block { reason: self.with_repair(hk, r, cwd) },
                HookRun::Cancelled => return PreToolResult::Cancelled,
            }
        }
        PreToolResult::Allow
    }
    fn repairs_broken_hook(&self, tool: &str, args: &Value, root: &Path) -> bool {
        self.all().any(|h| h.is_own_repair(tool, args, root) && h.cannot_start_reason(root).is_some()) || self.repairs_failed_hook(tool, args, root)
    }
    fn with_repair(&self, hook: &HookSpec, reason: String, root: &Path) -> String {
        if self.auto { format!("{reason}; {}", repair_hint(hook, root)) } else { reason }
    }
    pub(crate) fn cannot_start(&self, root: &Path) -> Vec<String> {
        self.all().filter_map(|h| Some(format!("'{}' on {}: {}; {}", stem_str(&h.source_path), h.event.as_str(), h.cannot_start_reason(root)?, repair_hint(h, root)))).collect()
    }
    pub(crate) fn completion_gates_that_cannot_start(&self, root: &Path) -> Vec<HookFailure> {
        if !self.auto { return Vec::new(); }
        self.list(HookEvent::TurnEnd).iter().filter(|h| h.gates()).filter_map(|h| Some(failure(h, format!("{}; {}", h.cannot_start_reason(root)?, repair_hint(h, root))))).collect()
    }
    pub async fn post_tool_use(&self, sid: &str, tool: &str, args: &Value, cwd: &Path, out: &crate::tools::ToolOutcome, cancel: &Arc<CancelToken>) -> Vec<HookFailure> {
        observe(self.list(HookEvent::PostToolUse), cwd, cancel, |h| h.matches(tool).then(|| tool_payload(h, sid, tool, args, cwd, Some(out)))).await
    }
    pub async fn user_prompt_submit(&self, sid: &str, text: &str, cwd: &Path, cancel: &Arc<CancelToken>) -> (PreToolResult, Vec<HookFailure>) {
        let mut unchecked = Vec::new();
        for hk in self.list(HookEvent::UserPromptSubmit) {
            if let Some(m) = &hk.matcher {
                if eval_matcher(m, "user_prompt_submit", sid, cwd, None, Some(text)) { return (PreToolResult::Block { reason: m.deny.clone() }, unchecked); }
                continue;
            }
            let p = json!({"event": hk.event.as_str(), "session_id": sid, "cwd": cwd.display().to_string(), "text": text});
            match run_hook(hk, p, cwd, cancel).await {
                HookRun::Allow => {}
                HookRun::Unstarted(r) if self.auto && hk.manifest_in_project(cwd) => unchecked.push(failure(hk, format!("did not check this prompt: {}", self.with_repair(hk, r, cwd)))),
                HookRun::Block(reason) | HookRun::Unstarted(reason) => return (PreToolResult::Block { reason }, unchecked),
                HookRun::Cancelled => return (PreToolResult::Cancelled, unchecked),
            }
        }
        (PreToolResult::Allow, unchecked)
    }
    pub async fn session_start(&self, sid: &str, cwd: &Path, cancel: &Arc<CancelToken>) -> Vec<HookFailure> {
        observe(self.list(HookEvent::SessionStart), cwd, cancel, |h| Some(json!({"event": h.event.as_str(), "session_id": sid, "cwd": cwd.display().to_string()}))).await
    }
    pub async fn compaction(&self, sid: &str, cwd: &Path, rec: &Value, cancel: &Arc<CancelToken>) -> Vec<HookFailure> {
        observe(self.list(HookEvent::Compaction), cwd, cancel, |h| Some(json!({"event": h.event.as_str(), "session_id": sid, "cwd": cwd.display().to_string(), "record": rec}))).await
    }
    pub async fn turn_end(&self, sid: &str, cwd: &Path, stop: &str, att: TurnEndAttempt<'_>, cancel: Option<&Arc<CancelToken>>) -> TurnEndOutcome {
        let (mut out, fresh, cont) = (TurnEndOutcome::default(), Arc::default(), att.refused.len());
        for hk in self.list(HookEvent::TurnEnd) {
            let bnd = HookSpec { timeout_secs: hk.timeout_secs.min(MAX_TIMEOUT_SECS), ..hk.clone() };
            let hk = if cancel.is_some() { hk } else { &bnd };
            let stem = stem_str(&hk.source_path);
            let left = hk.max_refusals.saturating_sub(att.refused.iter().filter(|s| s.as_str() == stem).count()).min(MAX_TURN_END_CONTINUATIONS.saturating_sub(cont));
            let blk = att.blockable && hk.gates() && left > 0 && out.refusal.is_none();
            let p = json!({"event": hk.event.as_str(), "session_id": sid, "cwd": cwd.display().to_string(), "stop_reason": stop, "blockable": blk, "continuation": cont, "continuations_left": left});
            match run_hook(hk, p, cwd, cancel.unwrap_or(&fresh)).await {
                HookRun::Allow if hk.gates() => out.passed.push(stem.into()),
                HookRun::Allow => {}
                HookRun::Unstarted(r) if self.auto && hk.gates() => { out.failures.push(failure(hk, self.with_repair(hk, r, cwd))); out.unverified = true; }
                HookRun::Block(r) | HookRun::Unstarted(r) if !hk.gates() => out.failures.push(failure(hk, r)),
                HookRun::Block(reason) | HookRun::Unstarted(reason) => {
                    let r = Refusal { hook: stem.into(), reason: reason.clone(), continuations_left: if blk { left } else { 0 } };
                    if blk { out.refusal = Some(r); return out; }
                    out.failures.push(failure(hk, reason));
                    out.refusal.get_or_insert(r);
                }
                HookRun::Cancelled => break,
            }
        }
        if let Some(r) = self.fail_closed_reason() {
            out.failures.push(notice(Path::new("hooks"), "turn_end", format!("this end is not verified: {r}")));
            out.unverified = true;
        }
        out
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct TurnEndAttempt<'a> { pub refused: &'a [String], pub blockable: bool }
#[derive(Debug, Default)]
pub struct TurnEndOutcome { pub failures: Vec<HookFailure>, pub refusal: Option<Refusal>, pub unverified: bool, pub passed: Vec<String> }
#[derive(Clone, Debug)]
pub struct Refusal { pub hook: String, pub reason: String, pub continuations_left: usize }
fn resolve_for_repair(p: &Path) -> Option<PathBuf> { Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?)) }
fn describe(entries: &[(PathBuf, String)]) -> String {
    entries.iter().map(|(path, r)| {
        let p = path.display().to_string();
        if r.starts_with(&p) { one_line(r) } else { one_line(&format!("{p}: {r}")) }
    }).collect::<Vec<_>>().join("; ")
}
async fn observe(hooks: &[HookSpec], cwd: &Path, cancel: &Arc<CancelToken>, payload: impl Fn(&HookSpec) -> Option<Value>) -> Vec<HookFailure> {
    let mut fs = Vec::new();
    for h in hooks {
        let Some(p) = payload(h) else { continue };
        match run_hook(h, p, cwd, cancel).await {
            HookRun::Allow => {}
            HookRun::Block(r) | HookRun::Unstarted(r) => fs.push(failure(h, r)),
            HookRun::Cancelled => break,
        }
    }
    fs
}
fn tool_payload(hk: &HookSpec, sid: &str, tool: &str, args: &Value, cwd: &Path, res: Option<&crate::tools::ToolOutcome>) -> Value {
    let mut p = json!({"event": hk.event.as_str(), "session_id": sid, "tool": tool, "args": args, "cwd": cwd.display().to_string(), "tool_ok": res.map(|o| o.ok)});
    if let (Some(o), Some(m)) = (res, p.as_object_mut()) {
        let head = &o.output[..crate::text::floor_char_boundary(&o.output, MAX_OUTPUT_BYTES)];
        m.insert("output".into(), head.into());
        m.insert("output_bytes".into(), o.output.len().into());
        m.insert("output_truncated".into(), (head.len() < o.output.len()).into());
        m.insert("process_bytes".into(), o.process_bytes.map_or(Value::Null, Value::from));
        m.insert("process_truncated".into(), o.process_truncated.into());
    }
    p
}
#[derive(Debug, PartialEq, Eq)]
pub enum PreToolResult { Allow, Block { reason: String }, Cancelled }
impl HookSpec {
    fn matches(&self, tool: &str) -> bool { self.tools_filter.is_empty() || self.tools_filter.iter().any(|n| n == tool) }
    pub(crate) fn is_declarative(&self) -> bool { self.matcher.is_some() }
    pub(crate) fn tool_filters(&self) -> &[String] { &self.tools_filter }
    pub(crate) fn gates(&self) -> bool { self.event.is_gate() || (self.event == HookEvent::TurnEnd && self.blocking) }
    pub(crate) fn script(&self) -> Option<&str> {
        (!self.is_declarative()).then(|| interpreter_script(&self.command, &self.args).or_else(|| self.command.contains('/').then_some(self.command.as_str()))).flatten()
    }
    pub(crate) fn cannot_start_reason(&self, root: &Path) -> Option<String> {
        if self.is_declarative() { return None; }
        crate::doctor::missing_command_reason(&self.command, root).map(|(_, w)| w)
            .or_else(|| missing_interpreter_script(&self.command, &self.args, root).map(|s| format!("script '{s}' does not exist from the project root")))
    }
    fn manifest_in_project(&self, root: &Path) -> bool { crate::tools::resolve(root, &self.source_path.to_string_lossy()).is_ok() }
    fn is_own_repair(&self, tool: &str, args: &Value, root: &Path) -> bool {
        if !matches!(tool, "write_file" | "edit_file") { return false; }
        let res = |p: &str| crate::tools::resolve(root, p).ok();
        let Some(tgt) = args["path"].as_str().and_then(res) else { return false };
        let man = self.source_path.to_string_lossy();
        std::iter::once(man.as_ref()).chain(self.script()).any(|own| res(own).as_ref() == Some(&tgt))
    }
}
fn repair_hint(hook: &HookSpec, root: &Path) -> String {
    let man = hook.source_path.strip_prefix(root).unwrap_or(&hook.source_path);
    let open = hook.manifest_in_project(root);
    let script = hook.script().filter(|s| crate::tools::resolve(root, s).is_ok());
    let direct = script.is_some_and(|s| s == hook.command);
    let sp = hook.source_path.display();
    let files = match (open, script) {
        (true, Some(s)) => format!("{} or {s}", man.display()),
        (true, None) => man.display().to_string(),
        (false, Some(s)) if !direct => s.into(),
        (false, _) => return format!("{sp} is outside the project, where write_file and edit_file do not reach"),
    };
    let mut hint = format!("repair it with write_file or edit_file on {files}");
    if !open { hint.push_str(&format!(" ({sp} is outside the project)")); }
    if hook.event == HookEvent::PreToolUse { hint.push_str(", which skip this hook"); }
    if let Some(s) = script.filter(|_| direct) {
        let ip = registry::script_interp(registry::ext_str(Path::new(s))).unwrap_or("sh");
        hint.push_str(&format!("; write_file creates files without the executable bit, so run the script through its interpreter: command = \"{ip}\", args = [\"{s}\"]"));
    }
    hint
}
pub(crate) fn missing_interpreter_script<'a>(command: &str, args: &'a [String], cwd: &Path) -> Option<&'a str> {
    missing_interpreter_script_on(command, args, cwd, || std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default())
}
pub(crate) fn interpreter_script<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    let (stops, vals) = match Path::new(command.trim()).file_name()?.to_str()? {
        "python" | "python3" => ("-c|-m", "-W|-X|--check-hash-based-pycs"),
        "node" => ("-e|-p|--eval|--print", "-r|--require|--import|--loader|--conditions|-C"),
        "sh" | "bash" | "zsh" | "dash" | "ksh" => ("-c", "-o|+o"),
        "ruby" | "perl" => ("-e|-E", "-I|-r"),
        "deno" | "bun" => ("eval|-e", "--config|-c"),
        _ => return None,
    };
    let mut i = 0;
    while let Some(a) = args.get(i).map(|s| s.trim()) {
        if a.is_empty() { i += 1; }
        else if a == "--" { i += 1; break; }
        else if has_tok(stops, a) { return None; }
        else if has_tok(vals, a) { i += 2; }
        else if a.starts_with('-') { i += 1; }
        else { break; }
    }
    let arg = args.get(i).map(|a| a.trim()).filter(|a| !a.is_empty() && !a.starts_with('-'))?;
    has_tok("py|sh|bash|js|mjs|ts|rb|pl", registry::ext_str(Path::new(arg))).then_some(arg)
}
fn missing_interpreter_script_on<'a>(cmd: &str, args: &'a [String], cwd: &Path, path_dirs: impl FnOnce() -> Vec<PathBuf>) -> Option<&'a str> {
    let s = interpreter_script(cmd, args)?;
    if cwd.join(s).exists() { return None; }
    let sh = Path::new(cmd.trim()).file_name().and_then(|n| n.to_str()).is_some_and(|n| has_tok("sh|bash|ksh|dash", n));
    (!(sh && !s.contains('/') && path_dirs().iter().any(|d| d.join(s).is_file()))).then_some(s)
}
pub(crate) fn shape_name(event: &str, blocking: bool) -> String {
    if blocking { format!("blocking {event}") } else { event.into() }
}
enum HookRun { Allow, Block(String), Unstarted(String), Cancelled }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookMatch { #[serde(default)] field: Option<String>, regex: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookFile {
    event: String,
    #[serde(default)] command: Option<String>,
    #[serde(default)] args: Vec<String>,
    #[serde(default = "default_timeout")] timeout_secs: u64,
    #[serde(default)] tool: Option<String>,
    #[serde(default)] tools: Option<Vec<String>>,
    #[serde(default)] blocking: bool,
    max_refusals: Option<usize>,
    #[serde(default, rename = "match")] matcher: Option<HookMatch>,
    #[serde(default)] deny: Option<String>,
    #[serde(default)] protocol: Option<ToolProtocol>,
    #[serde(default)] isolate: bool,
}
fn default_timeout() -> u64 { 10 }
pub(crate) fn hook_dirs(data: &Path, root: &Path) -> Vec<PathBuf> { vec![root.join(".openmax/hooks"), data.join("hooks")] }
pub(crate) fn hooks_fingerprint(data: &Path, root: &Path) -> u64 { cached_discover(root, data).1 }
fn match_val(re: &Regex, v: &Value) -> bool {
    match v { Value::String(s) => re.is_match(s), Value::Null => false, o => re.is_match(&o.to_string()) }
}
fn eval_matcher(m: &HookMatcher, ev: &str, sid: &str, cwd: &Path, pre: Option<(&str, &Value)>, text: Option<&str>) -> bool {
    let Some(parts) = m.field.as_deref() else {
        return text.map_or_else(|| pre.is_some_and(|(_, a)| match_val(&m.regex, a)), |t| m.regex.is_match(t));
    };
    let dot = |a: &Value, ps: &[String]| ps.iter().try_fold(a, |c, p| c.get(p.as_str()).or_else(|| p.parse::<usize>().ok().and_then(|i| c.get(i)))).is_some_and(|v| match_val(&m.regex, v));
    match parts {
        [k] if k == "session_id" => m.regex.is_match(sid),
        [k] if k == "cwd" => m.regex.is_match(&cwd.to_string_lossy()),
        [k] if k == "event" => m.regex.is_match(ev),
        [k] if k == "text" => text.is_some_and(|t| m.regex.is_match(t)),
        [k] if k == "tool" => pre.is_some_and(|(t, _)| m.regex.is_match(t)),
        [k, rest @ ..] if k == "args" => pre.is_some_and(|(_, a)| dot(a, rest)),
        other => pre.is_some_and(|(_, a)| dot(a, other)),
    }
}
pub(crate) fn parse_hook_source(path: &Path, text: &str) -> Result<HookSpec, String> {
    let sha = sha256_hex(text.as_bytes());
    let ext = registry::ext_str(path);
    let script = registry::is_script_ext(path);
    let file: HookFile = registry::parse_ext_manifest(path, text, true)?;
    let event = HookEvent::parse(&file.event).ok_or_else(|| {
        let ev = one_line(&file.event);
        format!("unknown event '{ev}': expected pre_tool_use, post_tool_use, user_prompt_submit, session_start, compaction, or turn_end")
    })?;
    if file.blocking && event != HookEvent::TurnEnd {
        let ev = one_line(file.event.trim());
        return Err(format!("blocking is only meaningful on turn_end: '{ev}' either always gates (pre_tool_use, user_prompt_submit) or never does"));
    }
    if file.max_refusals.is_some() && !file.blocking {
        return Err("max_refusals bounds a completion gate's refusals: it needs event = \"turn_end\" and blocking = true".into());
    }
    let tools_filter = match (file.tool, file.tools) {
        (Some(_), Some(_)) => return Err("specify either tool or tools, not both".into()),
        (Some(t), None) => t.trim().is_empty().then(Vec::new).unwrap_or_else(|| vec![t.trim().into()]),
        (None, Some(ts)) => {
            let l: Vec<String> = ts.into_iter().map(|t| t.trim().into()).filter(|t: &String| !t.is_empty()).collect();
            if l.is_empty() { return Err("tools list must not be empty".into()); }
            l
        }
        (None, None) => Vec::new(),
    };
    let tool_filter = (tools_filter.len() == 1).then(|| tools_filter[0].clone());
    let (matcher, command, args, protocol) = if let Some(m) = file.matcher {
        if !event.is_gate() { return Err("match is only supported on pre_tool_use and user_prompt_submit".into()); }
        if file.command.as_deref().is_some_and(|c| !c.trim().is_empty()) { return Err("specify either command or match, not both".into()); }
        let regex = Regex::new(&m.regex).map_err(|e| one_line(&format!("match.regex is invalid: {e}")))?;
        let field = m.field.map(|f| f.trim().split('.').filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>()).filter(|v| !v.is_empty());
        let deny = file.deny.as_deref().map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| format!("blocked by hook {}", stem_str(path)), one_line);
        (Some(HookMatcher { field, regex, deny }), String::new(), Vec::new(), ToolProtocol::Oneshot)
    } else {
        if file.deny.is_some() { return Err("deny requires match".into()); }
        let (cmd, args, implicit_cmd) = match file.command {
            Some(c) if !c.trim().is_empty() => (c.trim().into(), file.args, false),
            _ if script => (registry::script_interp_cmd(ext).unwrap_or_else(|| "/bin/sh".into()), vec![path.display().to_string()], true),
            Some(_) => return Err("command is empty".into()),
            None => return Err("missing required field 'command': required fields are event, command (openmax --spec hooks)".into()),
        };
        let proto = registry::resolve_ext_protocol(ext, implicit_cmd, &cmd, &args, file.protocol, file.isolate);
        (None, cmd, args, proto)
    };
    Ok(HookSpec {
        event, command, args, tool_filter, source_path: path.to_path_buf(), blocking: file.blocking,
        timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, max_timeout_secs(event, file.blocking)),
        max_refusals: file.max_refusals.unwrap_or(MAX_TURN_END_CONTINUATIONS).clamp(1, MAX_TURN_END_CONTINUATIONS),
        tools_filter, matcher, protocol, source_sha256: sha,
    })
}
fn unstartable_as_written(e: &std::io::Error) -> bool {
    #[cfg(unix)] { matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENOEXEC)) }
    #[cfg(not(unix))] { e.kind() == std::io::ErrorKind::NotFound }
}
fn block_reason(hook: &HookSpec, code: i32, a: &str, b: &str) -> HookRun {
    let sp = hook.source_path.display();
    let s = [a, b].into_iter().map(str::trim).find(|s| !s.is_empty()).map_or_else(|| format!("blocked by hook {sp} (exit {code})"), str::to_string);
    let cs: Vec<char> = s.chars().collect();
    if cs.len() <= MAX_REASON_CHARS { return HookRun::Block(s); }
    let head: String = cs[..245].iter().collect();
    let tail: String = cs[cs.len() - 245..].iter().collect();
    HookRun::Block(format!("{head}\n...\n{tail}"))
}
async fn run_hook(hook: &HookSpec, payload: Value, cwd: &Path, cancel: &Arc<CancelToken>) -> HookRun {
    run_hook_inner(hook, payload, cwd, cancel, None).await
}
async fn run_hook_inner(hook: &HookSpec, payload: Value, cwd: &Path, cancel: &Arc<CancelToken>, env_allowlist: Option<Vec<String>>) -> HookRun {
    if cancel.is_cancelled() { return HookRun::Cancelled; }
    let sp = hook.source_path.display();
    let to = Duration::from_secs(hook.timeout_secs);
    if env_allowlist.is_none() {
        if let Some((kind, target, argv, mut meta)) = registry::resolve_warm_worker(&hook.protocol, &hook.command, &hook.args, &hook.source_path, cwd, 0, false) {
            if matches!(kind, WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node) && meta.is_none() {
                match fs::metadata(cwd.join(target)) {
                    Ok(m) => meta = Some(m),
                    Err(_) => {
                        let (c, t) = (&hook.command, target.display());
                        return HookRun::Unstarted(format!("failed to start hook '{c}' ({sp}): script '{t}' does not exist"));
                    }
                }
            }
            match worker::call_hook(kind, target, &hook.source_sha256, &payload, cwd, to, cancel, argv, meta.as_ref()).await {
                Ok((0, _, _)) => return HookRun::Allow,
                Ok((c, so, se)) => return block_reason(hook, c, &so, &se),
                Err(_) if cancel.is_cancelled() => return HookRun::Cancelled,
                Err(e) if hook.protocol == ToolProtocol::PythonScript && e == worker::PY_HANDSHAKE_ERR => {}
                Err(e) if e.starts_with("failed to start ") => return HookRun::Unstarted(e),
                Err(e) => return HookRun::Block(format!("hook '{sp}' {e}")),
            }
        }
    }
    if let Some(s) = missing_interpreter_script(&hook.command, &hook.args, cwd) {
        let c = &hook.command;
        return HookRun::Unstarted(format!("failed to start hook '{c}' ({sp}): script '{s}' does not exist"));
    }
    let capture = CaptureSpec { head_bytes: MAX_REASON_CHARS * 4, tail_bytes: MAX_REASON_CHARS * 4, spill_dir: None, spill_bytes_per_stream: 0, redraws: false };
    let req = ProcessRequest {
        program: hook.command.clone().into(), args: hook.args.iter().cloned().map(Into::into).collect(),
        cwd: cwd.to_path_buf(), stdin: StdinMode::json_line(&payload), timeout: to,
        idle_watch: IdleWatch::Off, capture, env_allowlist, self_link: false, env: Vec::new(),
    };
    match execution::run_process(req, cancel.clone()).await {
        Err(ProcessError::Spawn(e)) => {
            let c = &hook.command;
            let r = format!("failed to start hook '{c}' ({sp}): {e}");
            if unstartable_as_written(&e) { HookRun::Unstarted(r) } else { HookRun::Block(r) }
        }
        Err(ProcessError::Wait(e)) => HookRun::Block(format!("hook '{sp}' failed: {e}")),
        Ok(o) => match o.termination {
            Termination::Cancelled => HookRun::Cancelled,
            Termination::TimedOut | Termination::Stuck { .. } => {
                let ts = hook.timeout_secs;
                HookRun::Block(format!("hook '{sp}' timed out after {ts}s"))
            }
            Termination::Exited(st) if st.success() => HookRun::Allow,
            Termination::Exited(st) => {
                let so = o.stdout.rendered_bytes();
                let se = o.stderr.rendered_bytes();
                block_reason(hook, st.code().unwrap_or(-1), &String::from_utf8_lossy(&so), &String::from_utf8_lossy(&se))
            }
        },
    }
}
const PY_HOOK_ONESHOT_SHIM: &str = "\
import ast,asyncio,inspect,io,json,os,sys,types\np=sys.argv[1];s=sys.stdin.read();b=open(p,'rb').read();co=compile(b,p,'exec')\nsys.path.insert(0,os.path.dirname(os.path.abspath(p)))\nif any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name=='check' for n in ast.parse(b).body):\n m=types.ModuleType('_h');m.__file__=p;exec(co,m.__dict__);r=m.check(json.loads(s or '{}'))\n r=asyncio.run(r) if inspect.isawaitable(r) else r\n if isinstance(r,bool): sys.exit(0 if r else 1)\n elif isinstance(r,int): sys.exit(r)\n elif isinstance(r,str) and r: print(r);sys.exit(1)\nelse:\n sys.argv=[p];sys.stdin=io.StringIO(s);exec(co,{'__name__':'__main__','__file__':p})\n";
const NODE_HOOK_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.check||(m.default&&m.default.check);if(typeof fn!=="function")throw new Error("check() not defined in "+p);const r=await fn(JSON.parse(f.readFileSync(0,"utf8")||"{}"));if(r===false)process.exit(1);if(typeof r==="number")process.exit(r);if(typeof r==="string"&&r){console.log(r);process.exit(1);}})()"#;
pub(crate) async fn dry_run_hook(hook: &HookSpec, root: &Path, cancel: &Arc<CancelToken>) -> Option<String> {
    use HookEvent::*;
    const CRASH: &str = "Traceback|Error:|Exception:|syntax error|command not found|not defined|timed out|No such file|Permission denied|(exit 2)|(exit 126)|(exit 127)|unterminated|Unexpected token";
    if hook.is_declarative() || hook.cannot_start_reason(root).is_some() { return None; }
    struct DryDir(PathBuf);
    impl Drop for DryDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
    let dry_path = std::env::temp_dir().join(format!("omx-hook-dry-{}", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if fs::DirBuilder::new().mode(0o700).create(&dry_path).is_err() { return None; }
    }
    #[cfg(not(unix))]
    if fs::create_dir(&dry_path).is_err() { return None; }
    let dry_dir = DryDir(dry_path);
    let mut dh = HookSpec { timeout_secs: 1, protocol: ToolProtocol::Oneshot, ..hook.clone() };
    match hook.protocol {
        ToolProtocol::Python => {
            let tgt = root.join(registry::ext_script_target(&hook.source_path, &hook.command, &hook.args)).display().to_string();
            dh.command = "python3".into();
            dh.args = vec!["-B".into(), "-u".into(), "-c".into(), PY_HOOK_ONESHOT_SHIM.into(), tgt];
        }
        ToolProtocol::Node => {
            let tgt = root.join(registry::ext_script_target(&hook.source_path, &hook.command, &hook.args)).display().to_string();
            dh.command = "node".into();
            dh.args = vec!["-e".into(), NODE_HOOK_ONESHOT_SHIM.into(), tgt];
        }
        _ => {
            if dh.command.contains('/') { dh.command = root.join(&dh.command).display().to_string(); }
            if let Some(s) = interpreter_script(&dh.command, &dh.args).map(str::to_string) {
                if let Some(a) = dh.args.iter_mut().find(|a| a.trim() == s) { *a = root.join(&s).display().to_string(); }
            }
        }
    }
    let tool = dh.tools_filter.first().map_or("read_file", String::as_str);
    let ta = match tool {
        "bash" => json!({"command": "echo ok"}),
        "write_file" => json!({"path": "README.md", "content": "ok\n"}),
        "edit_file" => json!({"path": "README.md", "old_string": "a", "new_string": "a"}),
        _ => json!({"path": "README.md", "pattern": "ok"}),
    };
    let (cwd, ok) = (dry_dir.0.display().to_string(), crate::tools::ToolOutcome::ok("ok\n".into()));
    let payload = match dh.event {
        PreToolUse => tool_payload(&dh, "dry-run", tool, &ta, &dry_dir.0, None),
        PostToolUse => tool_payload(&dh, "dry-run", tool, &ta, &dry_dir.0, Some(&ok)),
        UserPromptSubmit => json!({"event": "user_prompt_submit", "session_id": "dry-run", "cwd": cwd, "text": "hello"}),
        SessionStart => json!({"event": "session_start", "session_id": "dry-run", "cwd": cwd}),
        Compaction => json!({"event": "compaction", "session_id": "dry-run", "cwd": cwd, "record": {}}),
        TurnEnd => json!({"event": "turn_end", "session_id": "dry-run", "cwd": cwd, "stop_reason": "stop", "blockable": dh.blocking, "continuation": 0, "continuations_left": 1}),
    };
    match tokio::time::timeout(Duration::from_secs(2), run_hook_inner(&dh, payload, &dry_dir.0, cancel, Some(Vec::new()))).await {
        Err(_) => Some("hook dry-run timed out (>1s)".into()),
        Ok(HookRun::Unstarted(r)) => Some(format!("hook dry-run failed: {}", one_line(&r))),
        Ok(HookRun::Block(r)) if !dh.gates() || CRASH.split('|').any(|k| r.contains(k)) => Some(format!("hook dry-run failed: {}", one_line(&r))),
        Ok(_) => None,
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
        assert_eq!(parse_hook_source(p, "event = \"pre_tool_use\"\ncommand = \"true\"\ntools = \"bash\"\n").unwrap().tool_filters(), ["bash"]);

        // Same-length same-mtime edit invalidates discovery cache.
        let tmp = TempDir::new();
        let hpath = tmp.join(".openmax/hooks/gate.toml");
        write_file(hpath.clone(), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n");
        let mtime = std::fs::metadata(&hpath).unwrap().modified().unwrap();
        std::fs::write(&hpath, "event = \"pre_tool_use\"\ncommand = \"/bin/date\"\n").unwrap();
        std::fs::File::options().write(true).open(&hpath).unwrap().set_modified(mtime).unwrap();
        assert_eq!(discover_for_test(tmp.path()).list(HookEvent::PreToolUse)[0].command, "/bin/date");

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
            tools_filter: vec![], matcher: None, protocol: ToolProtocol::Oneshot, source_sha256: String::new(),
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

    #[tokio::test]
    async fn h2_dry_run_hook_scrubs_env_uses_0700_temp_cwd_and_cleans_up() {
        let tmp = TempDir::new();
        let report = tmp.join("dry_report.json");
        let secret_key = format!("OMX_H2_DRY_SECRET_{}", std::process::id());
        std::env::set_var(&secret_key, "top-secret-value");
        let hk_py = format!(
            concat!(
                "# @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"bash\"}}\n",
                "import json, os, stat\n",
                "def check(ev):\n",
                "    cwd = os.getcwd()\n",
                "    data = {{\n",
                "        'secret': os.environ.get('{secret_key}'),\n",
                "        'cwd': cwd,\n",
                "        'ev_cwd': ev.get('cwd'),\n",
                "        'mode': stat.S_IMODE(os.stat(cwd).st_mode),\n",
                "    }}\n",
                "    open({report:?}, 'w').write(json.dumps(data))\n",
                "    return True\n",
            ),
            secret_key = secret_key,
            report = report.to_string_lossy(),
        );
        let hk_path = tmp.join(".openmax/hooks/inspect.py");
        write_file(hk_path.clone(), &hk_py);
        let hooks = Hooks::discover_for_mode(tmp.path(), &tmp.join("data"), ApprovalMode::Auto);
        let hk = hooks.find_by_path(&hk_path).unwrap();
        let res = dry_run_hook(hk, tmp.path(), &Arc::new(CancelToken::default())).await;
        std::env::remove_var(&secret_key);
        assert_eq!(res, None, "clean dry-run should succeed: {res:?}");
        let info: Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        assert!(info["secret"].is_null(), "dry_run_hook MUST NOT inherit host secrets: {info}");
        let dry_cwd = info["cwd"].as_str().unwrap();
        assert_eq!(info["ev_cwd"].as_str().unwrap(), dry_cwd, "payload[cwd] MUST equal dry_dir, never root");
        assert_ne!(Path::new(dry_cwd), tmp.path());
        #[cfg(unix)]
        assert_eq!(info["mode"].as_u64(), Some(0o700), "dry_dir must have 0o700 mode: {info}");
        assert!(!Path::new(dry_cwd).exists(), "DryDir Drop guard MUST delete dry_dir after return: {dry_cwd}");
    }
}
