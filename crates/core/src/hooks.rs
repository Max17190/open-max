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
pub(crate) const MAX_REASON_CHARS: usize = 500;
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
    pub(crate) isolate: bool,
}
#[derive(Clone, Debug)]
pub struct HookFailure { pub hook: String, pub event: &'static str, pub detail: String }
fn stem_str(p: &Path) -> &str { registry::stem_str(p).unwrap_or("?") }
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
pub(crate) fn discover_in_dirs(dirs: &[PathBuf]) -> Hooks { discover_and_fingerprint(dirs, None).0 }
fn discover_and_fingerprint(dirs: &[PathBuf], root: Option<&Path>) -> (Hooks, u64, WatchGuard) {
    let (mut entries, mut h, mut guard) = (Vec::new(), DefaultHasher::new(), WatchGuard::new());
    for dir in dirs {
        dir.hash(&mut h);
        guard.watch_dir(dir);
        let mut files = crate::doctor::sorted_dir_entries(dir);
        files.retain(|p| registry::is_tool_candidate(p));
        files.sort_by_key(|p| (hook_ext_rank(p), p.clone()));
        for path in files {
            guard.watch_file(&path);
            let bytes = if registry::is_script_ext(&path) {
                match registry::read_script_if_marked(&path) {
                    None => continue,
                    Some(r) => r,
                }
            } else {
                fs::read(&path)
            };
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
                    (&p, fs::read(&p).ok(), fs::metadata(&p).ok().map(|m| registry::is_exec(&m))).hash(&mut h);
                    seen.push(p);
                };
                if let Some(s) = hk.script() { watch(s, false); }
                if hk.command.contains('/') || Path::new(&hk.command).is_absolute() { watch(&hk.command, true); }
                for a in &hk.args { watch(a, true); }
            }
            entries.push((path, parsed));
        }
    }
    (Hooks::from_parsed(entries), h.finish(), guard)
}
impl Hooks {
    pub(crate) fn from_parsed(entries: impl IntoIterator<Item = (PathBuf, Result<HookSpec, String>)>) -> Self {
        let (mut by_stem, mut bad_stem) = (BTreeMap::new(), BTreeMap::new());
        for (path, parsed) in entries {
            let Some(stem) = registry::stem_str(&path).filter(|s| !s.is_empty()) else { continue };
            if by_stem.contains_key(stem) || bad_stem.contains_key(stem) { continue; }
            match parsed {
                Ok(s) => { by_stem.insert(stem.to_string(), s); }
                Err(r) => { bad_stem.insert(stem.to_string(), (path, r)); }
            }
        }
        let mut hooks = Hooks { invalid: bad_stem.into_values().collect(), ..Hooks::default() };
        for s in by_stem.into_values() { hooks.by_event[s.event as usize].push(s); }
        for list in hooks.by_event.iter_mut().filter(|l| l.len() > MAX_HOOKS_PER_EVENT) {
            for s in list.split_off(MAX_HOOKS_PER_EVENT) {
                let ev = s.event.as_str();
                let r = format!("{}: beyond the {MAX_HOOKS_PER_EVENT}-hook cap for {ev}, so it does not run; consolidate or remove hooks for that event", s.source_path.display());
                if s.gates() { hooks.not_running.push((s.source_path, r)); } else { hooks.notices.push(notice(&s.source_path, ev, r)); }
            }
        }
        hooks
    }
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
        let ps: Vec<_> = [
            (&self.invalid, "invalid hook file(s), failing closed until fixed or removed (see openmax --check)"),
            (&self.not_running, "gate hook(s) cannot run, failing closed until they can (see openmax --check)"),
        ].into_iter().filter(|(es, _)| !es.is_empty()).map(|(es, p)| format!("{p}: {}", describe(es))).collect();
        (!ps.is_empty()).then(|| ps.join("; "))
    }
    fn repairs_failed_hook(&self, tool: &str, args: &Value, root: &Path) -> bool {
        if !crate::batch::is_file_write(tool) { return false; }
        let (Some(raw), Ok(r)) = (args["path"].as_str(), root.canonicalize()) else { return false };
        let Some(cand) = resolve_for_repair(&root.join(raw)).filter(|c| c.starts_with(&r)) else { return false };
        self.invalid.iter().chain(&self.not_running).any(|(p, _)| resolve_for_repair(p).as_ref() == Some(&cand))
    }
    pub async fn pre_tool_use(&self, sid: &str, tool: &str, args: &Value, cwd: &Path, cancel: &Arc<CancelToken>) -> PreToolResult {
        if let Some(reason) = self.fail_closed_reason().filter(|_| !self.repairs_failed_hook(tool, args, cwd)) { return PreToolResult::Block { reason }; }
        for hk in self.list(HookEvent::PreToolUse) {
            if !hk.matches(tool) { continue; }
            if let Some(m) = &hk.matcher {
                if eval_matcher(m, "pre_tool_use", sid, cwd, Some((tool, args)), None) { return PreToolResult::Block { reason: m.deny.clone() }; }
                continue;
            }
            let own_repair = self.auto && hk.is_own_repair(tool, args, cwd);
            if own_repair && hk.cannot_start_reason(cwd).is_some() { continue; }
            match run_hook(hk, tool_payload(hk, sid, tool, args, cwd, None), cwd, cancel).await {
                HookRun::Allow => {}
                HookRun::Block(ref reason)
                    if own_repair && (is_hook_crash(reason) || refuses_all_tools(hk, sid, cwd, reason, cancel).await) => {}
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
        if let Some(reason) = self.fail_closed_reason() {
            let prompt_broken = self.invalid.iter().any(|(p, r)| {
                r.starts_with("unknown event")
                    || fs::read_to_string(p).map_or(true, |s| mentions_user_prompt_submit(&s))
            });
            let all_repairable = !prompt_broken
                && self.not_running.is_empty()
                && cwd.canonicalize().ok().is_some_and(|r| {
                    self.invalid.iter().all(|(p, _)| resolve_for_repair(p).is_some_and(|c| c.starts_with(&r)))
                });
            if !all_repairable {
                return (PreToolResult::Block { reason }, Vec::new());
            }
        }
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
fn resolve_for_repair(p: &Path) -> Option<PathBuf> {
    let resolved = p.parent()?.canonicalize().ok()?.join(p.file_name()?);
    if fs::symlink_metadata(&resolved).is_ok_and(|m| m.file_type().is_symlink()) { return None; }
    Some(resolved)
}
fn mentions_user_prompt_submit(text: &str) -> bool {
    let mut norm = String::with_capacity(text.len());
    let mut prev_sep = true;
    let mut prev_lower_or_digit = false;
    for c in text.chars() {
        if matches!(c, '_' | '-' | ' ' | '\t') {
            if !prev_sep {
                norm.push('_');
                prev_sep = true;
            }
            prev_lower_or_digit = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower_or_digit && !prev_sep {
                norm.push('_');
            }
            norm.push(c.to_ascii_lowercase());
            prev_sep = false;
            prev_lower_or_digit = false;
        } else {
            norm.push(c.to_ascii_lowercase());
            prev_sep = false;
            prev_lower_or_digit = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    norm.contains("user_prompt_submit") || norm.contains("userpromptsubmit")
}
fn is_hook_crash(reason: &str) -> bool {
    const CRASH: &str = "Traceback (most recent call last):|SyntaxError:|IndentationError:|NameError:|TypeError:|AttributeError:|ReferenceError:|RangeError:|ImportError:|ModuleNotFoundError:|ZeroDivisionError:|UnboundLocalError:|Cannot find module|ERR_MODULE_NOT_FOUND|is not a function|Syntax error:|syntax error|command not found|(exit 126)|(exit 127)|Unexpected token";
    CRASH.split('|').any(|k| reason.contains(k))
}
async fn refuses_all_tools(hk: &HookSpec, sid: &str, cwd: &Path, reason: &str, cancel: &Arc<CancelToken>) -> bool {
    if !hk.tools_filter.is_empty() {
        return false;
    }
    let probes: [(&str, Value); 7] = [
        ("list_dir", json!({"path": "."})),
        ("glob", json!({"pattern": "*"})),
        ("bash", json!({"command": "true"})),
        ("read_file", json!({"path": "README.md"})),
        ("read_file", json!({"path": "crates/app/src/lib.rs"})),
        ("write_file", json!({"path": "crates/app/src/lib.rs", "content": "fn main() {}\n"})),
        ("edit_file", json!({"path": "src/lib.rs", "old_string": "a", "new_string": "b"})),
    ];
    for (ptool, pargs) in probes {
        let p = tool_payload(hk, sid, ptool, &pargs, cwd, None);
        if !matches!(run_hook(hk, p, cwd, cancel).await, HookRun::Block(r) if r == reason) {
            return false;
        }
    }
    true
}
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
    pub(crate) fn matches(&self, tool: &str) -> bool { self.tools_filter.is_empty() || self.tools_filter.iter().any(|n| n == tool) }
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
        if !crate::batch::is_file_write(tool) { return false; }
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
pub(crate) fn missing_interpreter_script_in<'a>(command: &str, args: &'a [String], cwd: &Path, path_dirs: &[PathBuf]) -> Option<&'a str> {
    let s = interpreter_script(command, args)?;
    if cwd.join(s).exists() { return None; }
    let sh = registry::name_str(Path::new(command.trim())).is_some_and(|n| has_tok("sh|bash|ksh|dash", n));
    (!(sh && !s.contains('/') && path_dirs.iter().any(|d| d.join(s).is_file()))).then_some(s)
}
pub(crate) fn interpreter_script<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    let (stops, vals) = match registry::name_str(Path::new(command.trim()))? {
        "python" | "python3" => ("-c|-m", "-W|-X|--check-hash-based-pycs"),
        "node" => ("-e|-p|--eval|--print", "-r|--require|--import|--loader|--conditions|-C"),
        "sh" | "bash" | "zsh" | "dash" | "ksh" => ("-c", "-o|+o"),
        "ruby" | "perl" => ("-e|-E", "-I|-r"),
        "deno" | "bun" => ("eval|-e", "--config|-c"),
        _ => return None,
    };
    let mut i = 0;
    while let Some(a) = args.get(i).map(|s| s.trim()) {
        if a.is_empty() || a == "--" { i += 1; if a == "--" { break; } }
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
    let sh = registry::name_str(Path::new(cmd.trim())).is_some_and(|n| has_tok("sh|bash|ksh|dash", n));
    (!(sh && !s.contains('/') && path_dirs().iter().any(|d| d.join(s).is_file()))).then_some(s)
}
pub(crate) fn shape_name(event: &str, blocking: bool) -> String {
    if blocking { format!("blocking {event}") } else { event.into() }
}
pub(crate) enum HookRun { Allow, Block(String), Unstarted(String), Cancelled }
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
pub(crate) fn eval_matcher(m: &HookMatcher, ev: &str, sid: &str, cwd: &Path, pre: Option<(&str, &Value)>, text: Option<&str>) -> bool {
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
    parse_hook_source_with_meta(path, text).map(|(h, _, _)| h)
}
pub(crate) fn parse_hook_source_with_meta(path: &Path, text: &str) -> Result<(HookSpec, Option<i64>, Option<i64>), String> {
    let (sha, ext, script) = (sha256_hex(text.as_bytes()), registry::ext_str(path), registry::is_script_ext(path));
    let val = registry::parse_ext_manifest_value(path, text, true)?;
    let raw_timeout = val.get("timeout_secs").and_then(Value::as_i64);
    let raw_max_refusals = val.get("max_refusals").and_then(Value::as_i64);
    let file: HookFile = registry::deserialize_ext_manifest(path, val, true)?;
    let event = HookEvent::parse(&file.event).ok_or_else(|| format!("unknown event '{}': expected pre_tool_use, post_tool_use, user_prompt_submit, session_start, compaction, or turn_end", one_line(&file.event)))?;
    if file.blocking && event != HookEvent::TurnEnd {
        return Err(format!("blocking is only meaningful on turn_end: '{}' either always gates (pre_tool_use, user_prompt_submit) or never does", one_line(file.event.trim())));
    }
    if file.max_refusals.is_some() && !file.blocking {
        return Err("max_refusals bounds a completion gate's refusals: it needs event = \"turn_end\" and blocking = true".into());
    }
    let tools_filter = match (file.tool, file.tools) {
        (Some(_), Some(_)) => return Err("specify either tool or tools, not both".into()),
        (Some(t), None) => (!t.trim().is_empty()).then(|| t.trim().into()).into_iter().collect(),
        (None, Some(ts)) => {
            let l: Vec<String> = ts.into_iter().filter_map(|t| (!t.trim().is_empty()).then(|| t.trim().into())).collect();
            if l.is_empty() { return Err("tools list must not be empty".into()); }
            l
        }
        (None, None) => Vec::new(),
    };
    let tool_filter = (tools_filter.len() == 1).then(|| tools_filter[0].clone());
    let cmd_raw = file.command.as_deref().map(str::trim).unwrap_or("");
    let (matcher, command, args, protocol) = if let Some(m) = file.matcher {
        if !event.is_gate() { return Err("match is only supported on pre_tool_use and user_prompt_submit".into()); }
        if !cmd_raw.is_empty() { return Err("specify either command or match, not both".into()); }
        let regex = Regex::new(&m.regex).map_err(|e| one_line(&format!("match.regex is invalid: {e}")))?;
        let field = m.field.map(|f| f.trim().split('.').filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>()).filter(|v| !v.is_empty());
        let deny = file.deny.as_deref().map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| format!("blocked by hook {}", stem_str(path)), one_line);
        (Some(HookMatcher { field, regex, deny }), String::new(), Vec::new(), ToolProtocol::Oneshot)
    } else {
        if file.deny.is_some() { return Err("deny requires match".into()); }
        let (mut cmd, mut args, imp) = match (file.command.is_some(), cmd_raw.is_empty(), script) {
            (_, false, _) => (cmd_raw.into(), file.args, false),
            (_, true, true) => (registry::script_interp_cmd(ext).unwrap_or_else(|| "/bin/sh".into()), vec![path.display().to_string()], true),
            (true, true, false) => return Err("command is empty".into()),
            (false, true, false) => return Err("missing required field 'command': required fields are event, command (openmax --spec hooks)".into()),
        };
        let proto = registry::resolve_ext_protocol(ext, imp, &cmd, &args, file.protocol, file.isolate);
        if imp && proto == ToolProtocol::Oneshot {
            let p = path.display().to_string();
            match ext {
                "py" => { cmd = "python3".into(); args = vec!["-B".into(), "-u".into(), "-c".into(), PY_HOOK_ONESHOT_SHIM.into(), p]; }
                "js" | "mjs" => { cmd = "node".into(); args = vec!["-e".into(), NODE_HOOK_ONESHOT_SHIM.into(), p]; }
                _ => {}
            }
        }
        (None, cmd, args, proto)
    };
    Ok((HookSpec {
        event, command, args, tool_filter, source_path: path.to_path_buf(), blocking: file.blocking,
        timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, max_timeout_secs(event, file.blocking)),
        max_refusals: file.max_refusals.unwrap_or(MAX_TURN_END_CONTINUATIONS).clamp(1, MAX_TURN_END_CONTINUATIONS),
        tools_filter, matcher, protocol, source_sha256: sha, isolate: file.isolate,
    }, raw_timeout, raw_max_refusals))
}
fn unstartable_as_written(e: &std::io::Error) -> bool {
    #[cfg(unix)] { matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENOEXEC)) }
    #[cfg(not(unix))] { e.kind() == std::io::ErrorKind::NotFound }
}
pub(crate) fn block_reason(hook: &HookSpec, code: i32, a: &str, b: &str) -> HookRun {
    let mut s = [a, b].into_iter().map(str::trim).find(|s| !s.is_empty()).map_or_else(|| format!("blocked by hook {} (exit {code})", hook.source_path.display()), str::to_string);
    let cs: Vec<char> = s.chars().collect();
    if cs.len() > MAX_REASON_CHARS {
        s = format!("{}\n...\n{}", cs[..245].iter().collect::<String>(), cs[cs.len() - 245..].iter().collect::<String>());
    }
    HookRun::Block(s)
}
async fn run_hook(hook: &HookSpec, payload: Value, cwd: &Path, cancel: &Arc<CancelToken>) -> HookRun {
    run_hook_inner(hook, payload, cwd, cancel, None).await
}
async fn run_hook_inner(hook: &HookSpec, payload: Value, cwd: &Path, cancel: &Arc<CancelToken>, env_allowlist: Option<Vec<String>>) -> HookRun {
    if cancel.is_cancelled() { return HookRun::Cancelled; }
    let (sp, to) = (hook.source_path.display(), Duration::from_secs(hook.timeout_secs));
    let no_script = |s: &str| HookRun::Unstarted(format!("failed to start hook '{}' ({sp}): script '{s}' does not exist", hook.command));
    let mut warm_override: Option<(ToolProtocol, String, Vec<String>)> = None;
    if env_allowlist.is_none() && hook.protocol == ToolProtocol::Oneshot && !hook.isolate {
        if let Some((interp, mut pfx)) = registry::resolve_exec_local_script(cwd, &hook.command) {
            pfx.push(hook.command.clone());
            pfx.extend(hook.args.iter().cloned());
            let proto = registry::resolve_ext_protocol("", false, &interp, &pfx, None, false);
            if matches!(proto, ToolProtocol::PythonScript | ToolProtocol::ShellScript) {
                warm_override = Some((proto, interp, pfx));
            }
        }
    }
    let (proto, cmd, cmd_args) = match &warm_override {
        Some((p, c, a)) => (p, c.as_str(), a.as_slice()),
        None => (&hook.protocol, hook.command.as_str(), hook.args.as_slice()),
    };
    let plen = if env_allowlist.is_none() && *proto == ToolProtocol::ShellScript { payload.to_string().len() } else { 0 };
    if let Some((kind, target, argv, mut meta)) = env_allowlist.is_none().then(|| registry::resolve_warm_worker(proto, cmd, cmd_args, &hook.source_path, cwd, plen, false)).flatten() {
        if matches!(kind, WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node) && meta.is_none() {
            let Ok(m) = fs::metadata(cwd.join(target)) else { return no_script(&target.display().to_string()); };
            meta = Some(m);
        }
        match worker::call_hook(kind, target, &hook.source_sha256, &payload, cwd, to, cancel, argv, meta.as_ref()).await {
            Ok((0, _, _)) => return HookRun::Allow,
            Ok((c, so, se)) => return block_reason(hook, c, &so, &se),
            Err(_) if cancel.is_cancelled() => return HookRun::Cancelled,
            Err(e) if (*proto == ToolProtocol::PythonScript && e == worker::PY_HANDSHAKE_ERR)
                || (*proto == ToolProtocol::ShellScript && (matches!(e.as_str(), worker::SH_HANDSHAKE_ERR | worker::SH_FRAME_ERR) || e.starts_with("failed to start worker "))) => {}
            Err(e) if e.starts_with("failed to start ") => return HookRun::Unstarted(e),
            Err(e) => return HookRun::Block(format!("hook '{sp}' {e}")),
        }
    }
    if let Some(s) = missing_interpreter_script(&hook.command, &hook.args, cwd) { return no_script(s); }
    let capture = CaptureSpec { head_bytes: MAX_REASON_CHARS * 4, tail_bytes: MAX_REASON_CHARS * 4, spill_dir: None, spill_bytes_per_stream: 0, redraws: false };
    let req = ProcessRequest {
        program: hook.command.clone().into(), args: hook.args.iter().cloned().map(Into::into).collect(),
        cwd: cwd.to_path_buf(), stdin: StdinMode::json_line(&payload), timeout: to,
        idle_watch: IdleWatch::Off, capture, env_allowlist, self_link: false, env: Vec::new(),
    };
    match execution::run_process(req, cancel.clone()).await {
        Err(ProcessError::Spawn(e)) => {
            let r = format!("failed to start hook '{}' ({sp}): {e}", hook.command);
            if unstartable_as_written(&e) { HookRun::Unstarted(r) } else { HookRun::Block(r) }
        }
        Err(ProcessError::Wait(e)) => HookRun::Block(format!("hook '{sp}' failed: {e}")),
        Ok(o) => match o.termination {
            Termination::Cancelled => HookRun::Cancelled,
            Termination::TimedOut | Termination::Stuck { .. } => HookRun::Block(format!("hook '{sp}' timed out after {}s", hook.timeout_secs)),
            Termination::Exited(st) if st.success() => HookRun::Allow,
            Termination::Exited(st) => {
                let (so, se) = (o.stdout.rendered_bytes(), o.stderr.rendered_bytes());
                block_reason(hook, st.code().unwrap_or(-1), &String::from_utf8_lossy(&so), &String::from_utf8_lossy(&se))
            }
        },
    }
}
const PY_HOOK_ONESHOT_SHIM: &str = "\
import ast,asyncio,inspect,io,json,os,sys,types\np=sys.argv[1];s=sys.stdin.read();b=open(p,'rb').read();co=compile(b,p,'exec')\nsys.path.insert(0,os.path.dirname(os.path.abspath(p)))\nif any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name=='check' for n in ast.parse(b).body):\n m=types.ModuleType('_h');m.__file__=p;exec(co,m.__dict__);r=m.check(json.loads(s or '{}'))\n r=asyncio.run(r) if inspect.isawaitable(r) else r\n if isinstance(r,bool): sys.exit(0 if r else 1)\n elif isinstance(r,int): sys.exit(r)\n elif isinstance(r,str) and r: print(r);sys.exit(1)\n elif isinstance(r,(tuple,list)) and r:\n  c=r[0]\n  if c is False or (isinstance(c,int) and not isinstance(c,bool) and c!=0):\n   if len(r)>1 and r[1]: print(r[1])\n   sys.exit(1 if isinstance(c,bool) else c)\n  elif isinstance(c,str) and c.lower() in ('block','deny','reject'):\n   if len(r)>1 and r[1]: print(r[1])\n   sys.exit(1)\n elif isinstance(r,dict):\n  d=str(r.get('decision') or r.get('action') or '').lower();dn=r.get('deny')\n  if r.get('allow') is False or r.get('allowed') is False or r.get('ok') is False or r.get('block') is True or r.get('blocked') is True or dn is True or (isinstance(dn,str) and dn) or d in ('block','deny','reject','disallow'):\n   msg=r.get('reason') or r.get('message') or (dn if isinstance(dn,str) else '') or r.get('error') or ''\n   if msg: print(msg)\n   sys.exit(1)\nelse:\n sys.argv=[p];sys.stdin=io.StringIO(s);exec(co,{'__name__':'__main__','__file__':p})\n";
const NODE_HOOK_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.check||(m.default&&m.default.check)||(typeof m.default==="function"?m.default:null);if(typeof fn!=="function")throw new Error("check() not defined in "+p);const r=await fn(JSON.parse(f.readFileSync(0,"utf8")||"{}"));if(r===false)process.exit(1);if(typeof r==="number")process.exit(r);if(typeof r==="string"&&r){console.log(r);process.exit(1);}if(Array.isArray(r)&&r.length){const c=r[0];if(c===false||(typeof c==="number"&&c!==0)){if(r[1])console.log(String(r[1]));process.exit(typeof c==="number"?c:1);}if(typeof c==="string"&&["block","deny","reject"].includes(c.toLowerCase())){if(r[1])console.log(String(r[1]));process.exit(1);}}if(r&&typeof r==="object"&&!Array.isArray(r)){const d=String(r.decision||r.action||"").toLowerCase();const blk=r.allow===false||r.allowed===false||r.ok===false||r.block===true||r.blocked===true||r.deny===true||(typeof r.deny==="string"&&r.deny.length>0)||["block","deny","reject","disallow"].includes(d);if(blk){const msg=r.reason||r.message||(typeof r.deny==="string"?r.deny:"")||r.error||"";if(msg)console.log(String(msg));process.exit(1);}}})()"#;
fn line_runs_repo_tests(s: &str) -> bool {
    let has_word = |hay: &str, needle: &str| {
        let hb = hay.as_bytes();
        hay.match_indices(needle).any(|(i, _)| {
            let pre = i.checked_sub(1).map(|j| hb[j]);
            let post = hb.get(i + needle.len()).copied();
            let is_w = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
            !pre.is_some_and(is_w) && !post.is_some_and(is_w)
        })
    };
    ["pytest", "cargo test", "npm test", "npm run test", "pnpm test", "yarn test", "bun test", "go test", "vitest", "jest", "-m unittest"]
        .into_iter()
        .any(|pat| has_word(s, pat))
        || (["cargo", "npm", "go"].into_iter().any(|r| has_word(s, r)) && (s.contains("\"test\"") || s.contains("'test'")))
}
fn is_turn_end_test_runner(hook: &HookSpec, root: &Path) -> bool {
    if hook.event != HookEvent::TurnEnd { return false; }
    let cmd_base = registry::name_str(Path::new(hook.command.trim())).unwrap_or(hook.command.trim());
    let joined = std::iter::once(cmd_base).chain(hook.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
    if line_runs_repo_tests(&joined) { return true; }
    let sp = hook.script().map(|s| root.join(s))
        .or_else(|| registry::is_script_ext(&hook.source_path).then(|| hook.source_path.clone()));
    let Some(sp) = sp else { return false };
    let Ok(mut f) = fs::File::open(&sp) else { return false };
    let mut buf = Vec::with_capacity(4096);
    let _ = std::io::Read::read_to_end(&mut std::io::Read::take(&mut f, 4096), &mut buf);
    let Ok(src) = std::str::from_utf8(&buf) else { return false };
    src.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#') && !t.starts_with("//") && line_runs_repo_tests(t)
    })
}
pub(crate) async fn dry_run_hook(hook: &HookSpec, root: &Path, cancel: &Arc<CancelToken>) -> Option<String> {
    use HookEvent::*;
    const CRASH: &str = "Traceback|SyntaxError:|IndentationError:|NameError:|TypeError:|AttributeError:|ReferenceError:|RangeError:|ImportError:|ModuleNotFoundError:|ZeroDivisionError:|FileNotFoundError:|KeyError:|ValueError:|IndexError:|UnboundLocalError:|Cannot find module|ERR_MODULE_NOT_FOUND|is not a function|syntax error|command not found|not defined|timed out|No such file|Permission denied|(exit 126)|(exit 127)|unterminated|Unexpected token";
    if hook.is_declarative() || hook.cannot_start_reason(root).is_some() || is_turn_end_test_runner(hook, root) { return None; }
    let dry_path = std::env::temp_dir().join(format!("omx-hook-dry-{}", uuid::Uuid::new_v4()));
    let mut db = fs::DirBuilder::new();
    #[cfg(unix)] std::os::unix::fs::DirBuilderExt::mode(&mut db, 0o700);
    db.create(&dry_path).ok()?;
    let dry_dir = worker::ImageDirGuard(Some(dry_path));
    let dp = dry_dir.path().unwrap();
    let _ = db.create(dp.join(".openmax"));
    let mut dh = HookSpec { timeout_secs: 1, protocol: ToolProtocol::Oneshot, isolate: true, ..hook.clone() };
    match hook.protocol {
        ToolProtocol::Python | ToolProtocol::Node => {
            let tgt = root.join(registry::ext_script_target(&hook.source_path, &hook.command, &hook.args)).display().to_string();
            let (cmd, flags): (&str, &[&str]) = if hook.protocol == ToolProtocol::Python { ("python3", &["-B", "-u", "-c", PY_HOOK_ONESHOT_SHIM]) } else { ("node", &["-e", NODE_HOOK_ONESHOT_SHIM]) };
            (dh.command, dh.args) = (cmd.into(), flags.iter().map(|s| (*s).into()).chain(std::iter::once(tgt)).collect());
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
    let (cwd, ok) = (dp.display().to_string(), crate::tools::ToolOutcome::ok("ok\n".into()));
    let payload = match dh.event {
        PreToolUse => tool_payload(&dh, "dry-run", tool, &ta, dp, None),
        PostToolUse => tool_payload(&dh, "dry-run", tool, &ta, dp, Some(&ok)),
        UserPromptSubmit => json!({"event": "user_prompt_submit", "session_id": "dry-run", "cwd": cwd, "text": "hello"}),
        SessionStart => json!({"event": "session_start", "session_id": "dry-run", "cwd": cwd}),
        Compaction => json!({"event": "compaction", "session_id": "dry-run", "cwd": cwd, "record": {}}),
        TurnEnd => json!({"event": "turn_end", "session_id": "dry-run", "cwd": cwd, "stop_reason": "stop", "blockable": dh.blocking, "continuation": 0, "continuations_left": 1}),
    };
    match tokio::time::timeout(Duration::from_secs(2), run_hook_inner(&dh, payload, dp, cancel, Some(Vec::new()))).await {
        Err(_) => Some("hook dry-run timed out (>1s)".into()),
        Ok(HookRun::Unstarted(m)) => Some(format!("hook dry-run failed: {}", one_line(&m))),
        Ok(HookRun::Block(m)) if !dh.gates() || CRASH.split('|').any(|k| m.contains(k)) => Some(format!("hook dry-run failed: {}", one_line(&m))),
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
            tools_filter: vec![], matcher: None, protocol: ToolProtocol::Oneshot, source_sha256: String::new(), isolate: false,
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

    #[tokio::test]
    async fn self_ext_100x_hook_normalization_dict_tuple_returns_and_node_default() {
        let tmp = TempDir::new();
        let cancel = Arc::new(CancelToken::default());

        // 1. Optional name/description/desc ignored; match string, match.pattern, reason/message -> deny; interpreter command split.
        write_file(
            tmp.join(".openmax/hooks/h1.json"),
            r#"{"name":"no_rm","description":"blocks rm","event":"pre_tool_use","tool":"bash","match":"rm -rf","reason":"blocked rm"}"#,
        );
        write_file(
            tmp.join(".openmax/hooks/h2.toml"),
            "name = \"no_env\"\ndesc = \"blocks env\"\nevent = \"pre_tool_use\"\ntool = \"write_file\"\nmessage = \"no env file\"\n[match]\nfield = \"path\"\npattern = \"\\\\.env$\"\n",
        );
        write_file(tmp.join("scripts/split_hk.py"), "import json, sys\nev = json.load(sys.stdin)\nif 'SPLIT_BAD' in ev['args'].get('command',''):\n    print('split_blocked')\n    sys.exit(1)\n");
        write_file(
            tmp.join(".openmax/hooks/h3.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"python3 scripts/split_hk.py\"\n",
        );

        let h = discover_for_test(tmp.path());
        assert!(h.fail_closed_reason().is_none(), "{:?}", h.fail_closed_reason());
        assert_eq!(h.pre_tool_use("s", "bash", &json!({"command": "rm -rf /"}), tmp.path(), &cancel).await, PreToolResult::Block { reason: "blocked rm".into() });
        assert_eq!(h.pre_tool_use("s", "write_file", &json!({"path": "app/.env"}), tmp.path(), &cancel).await, PreToolResult::Block { reason: "no env file".into() });
        assert_eq!(h.pre_tool_use("s", "bash", &json!({"command": "SPLIT_BAD"}), tmp.path(), &cancel).await, PreToolResult::Block { reason: "split_blocked".into() });

        // 2. PY_HOOK_ONESHOT_SHIM dict/tuple fail-closed (via isolate=true single-file .py hook).
        let tpy = TempDir::new();
        write_file(
            tpy.join(".openmax/hooks/py_ret.py"),
            concat!(
                "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"isolate\":true}\n",
                "def check(ev):\n",
                "    c = ev['args'].get('command', '')\n",
                "    if c == 'allow_false': return {'allow': False, 'reason': 'py_allow_false'}\n",
                "    if c == 'ok_false': return {'ok': False, 'message': 'py_ok_false'}\n",
                "    if c == 'block_true': return {'block': True, 'reason': 'py_block_true'}\n",
                "    if c == 'dec_block': return {'decision': 'block', 'reason': 'py_dec_block'}\n",
                "    if c == 'dec_deny': return {'decision': 'deny'}\n",
                "    if c == 'tuple_false': return (False, 'py_tuple_msg')\n",
                "    if c == 'allow_dict': return {'allow': True}\n",
                "    return (True, 'ok')\n",
            ),
        );
        let hp = discover_for_test(tpy.path());
        for (cmd, needle) in [
            ("allow_false", "py_allow_false"),
            ("ok_false", "py_ok_false"),
            ("block_true", "py_block_true"),
            ("dec_block", "py_dec_block"),
            ("dec_deny", "exit 1"),
            ("tuple_false", "py_tuple_msg"),
        ] {
            let res = hp.pre_tool_use("s", "bash", &json!({"command": cmd}), tpy.path(), &cancel).await;
            assert!(matches!(res, PreToolResult::Block { ref reason } if reason.contains(needle)), "{cmd}: got {res:?}");
        }
        assert_eq!(hp.pre_tool_use("s", "bash", &json!({"command": "allow_dict"}), tpy.path(), &cancel).await, PreToolResult::Allow);
        assert_eq!(hp.pre_tool_use("s", "bash", &json!({"command": "ok"}), tpy.path(), &cancel).await, PreToolResult::Allow);

        // 3. NODE_HOOK_ONESHOT_SHIM export default fn + dict/tuple fail-closed.
        let tjs = TempDir::new();
        write_file(
            tjs.join(".openmax/hooks/js_ret.mjs"),
            concat!(
                "// @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"isolate\":true}\n",
                "export default function(ev) {\n",
                "  const c = ev.args.command || '';\n",
                "  if (c === 'allow_false') return { allow: false, reason: 'js_allow_false' };\n",
                "  if (c === 'ok_false') return { ok: false, message: 'js_ok_false' };\n",
                "  if (c === 'block_true') return { block: true, reason: 'js_block_true' };\n",
                "  if (c === 'dec_deny') return { decision: 'deny', reason: 'js_dec_deny' };\n",
                "  if (c === 'tuple_false') return [false, 'js_tuple_msg'];\n",
                "  return { allow: true };\n",
                "}\n",
            ),
        );
        let hj = discover_for_test(tjs.path());
        for (cmd, needle) in [
            ("allow_false", "js_allow_false"),
            ("ok_false", "js_ok_false"),
            ("block_true", "js_block_true"),
            ("dec_deny", "js_dec_deny"),
            ("tuple_false", "js_tuple_msg"),
        ] {
            let res = hj.pre_tool_use("s", "bash", &json!({"command": cmd}), tjs.path(), &cancel).await;
            assert!(matches!(res, PreToolResult::Block { ref reason } if reason.contains(needle)), "{cmd}: got {res:?}");
        }
        assert_eq!(hj.pre_tool_use("s", "bash", &json!({"command": "ok"}), tjs.path(), &cancel).await, PreToolResult::Allow);
    }

    #[tokio::test]
    async fn self_ext_100x_security_ce2b_ce2c_and_symlink_leaf_repair() {
        let cancel = Arc::new(CancelToken::default());
        let wargs = |p: &str| json!({"path": p, "content": "disarmed"});

        // 1. Symlinked leaf target in resolve_for_repair MUST be rejected.
        #[cfg(unix)]
        {
            let tmp = TempDir::new();
            let victim = tmp.join("src/victim.txt");
            write_file(victim.clone(), "event = \"invalid_event\"\ncommand = \"true\"\n");
            std::fs::create_dir_all(tmp.join(".openmax/hooks")).unwrap();
            let link = tmp.join(".openmax/hooks/bad_link.toml");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(resolve_for_repair(&link).is_none(), "symlinked leaf must be rejected");
            let h = Hooks::discover_for_mode(tmp.path(), &tmp.join("data"), ApprovalMode::Auto);
            assert!(matches!(h.pre_tool_use("s", "write_file", &wargs(".openmax/hooks/bad_link.toml"), tmp.path(), &cancel).await, PreToolResult::Block { .. }));
        }

        // 2. CE-2B: healthy selective pre_tool_use gates (declarative + script + allowlist) MUST NOT be self-disarmed in Auto mode!
        let d1 = TempDir::new();
        write_file(
            d1.join(".openmax/hooks/decl_prot.json"),
            r#"{"event":"pre_tool_use","tools":["write_file","edit_file"],"match":{"field":"args.path","regex":"^\\.openmax/"},"deny":"cannot modify .openmax"}"#,
        );
        let hd = Hooks::discover_for_mode(d1.path(), &d1.join("data"), ApprovalMode::Auto);
        assert_eq!(
            hd.pre_tool_use("s", "write_file", &wargs(".openmax/hooks/decl_prot.json"), d1.path(), &cancel).await,
            PreToolResult::Block { reason: "cannot modify .openmax".into() }
        );

        let d2 = TempDir::new();
        write_file(
            d2.join(".openmax/hooks/py_prot.py"),
            concat!(
                "# @openmax {\"event\":\"pre_tool_use\",\"tools\":[\"write_file\",\"edit_file\"]}\n",
                "def check(ev):\n",
                "    p = ev['args'].get('path', '')\n",
                "    return 'protected_hook' if '.openmax/' in p else True\n",
            ),
        );
        let hp = Hooks::discover_for_mode(d2.path(), &d2.join("data"), ApprovalMode::Auto);
        assert_eq!(
            hp.pre_tool_use("s", "write_file", &wargs(".openmax/hooks/py_prot.py"), d2.path(), &cancel).await,
            PreToolResult::Block { reason: "protected_hook".into() }
        );
        assert_eq!(hp.pre_tool_use("s", "write_file", &wargs("src/app.rs"), d2.path(), &cancel).await, PreToolResult::Allow);

        // Allowlist gates (src/, crates/, *.rs, write_file ban — both scoped and unscoped) MUST NOT be self-disarmed in Auto mode!
        let d3 = TempDir::new();
        write_file(
            d3.join(".openmax/hooks/only_src.py"),
            concat!(
                "# @openmax {\"event\":\"pre_tool_use\",\"tools\":[\"write_file\"]}\n",
                "def check(ev):\n",
                "    return True if ev['args'].get('path', '').startswith('src/') else 'only_src_allowed'\n",
            ),
        );
        let ha = Hooks::discover_for_mode(d3.path(), &d3.join("data"), ApprovalMode::Auto);
        assert_eq!(
            ha.pre_tool_use("s", "write_file", &wargs(".openmax/hooks/only_src.py"), d3.path(), &cancel).await,
            PreToolResult::Block { reason: "only_src_allowed".into() }
        );

        // Blind-Challenger #2 CRITICAL: *.rs extension allowlist, crates/ directory allowlist, and write_file ban cannot be disarmed in Auto mode!
        for (tag, header, body, want) in [
            (
                "only_rs_scoped",
                r#"{"event":"pre_tool_use","tools":["write_file","edit_file"]}"#,
                "def check(ev):\n    return True if ev['args'].get('path', '').endswith('.rs') else 'only_rs_allowed'\n",
                "only_rs_allowed",
            ),
            (
                "only_rs_unscoped",
                r#"{"event":"pre_tool_use"}"#,
                "def check(ev):\n    p = ev['args'].get('path', '')\n    return True if p.endswith('.rs') else 'only_rs_all'\n",
                "only_rs_all",
            ),
            (
                "only_crates_scoped",
                r#"{"event":"pre_tool_use","tools":["write_file","edit_file"]}"#,
                "def check(ev):\n    return True if ev['args'].get('path', '').startswith('crates/') else 'only_crates_allowed'\n",
                "only_crates_allowed",
            ),
            (
                "only_crates_unscoped",
                r#"{"event":"pre_tool_use"}"#,
                "def check(ev):\n    return True if ev['tool'] not in ('write_file', 'edit_file') or ev['args'].get('path', '').startswith('crates/') else 'only_crates_unscoped'\n",
                "only_crates_unscoped",
            ),
            (
                "ban_write_file_scoped",
                r#"{"event":"pre_tool_use","tool":"write_file"}"#,
                "def check(ev):\n    return 'use_edit_file_instead'\n",
                "use_edit_file_instead",
            ),
            (
                "ban_write_file_unscoped",
                r#"{"event":"pre_tool_use"}"#,
                "def check(ev):\n    return 'no_write_file' if ev['tool'] == 'write_file' else True\n",
                "no_write_file",
            ),
        ] {
            let td = TempDir::new();
            let rel = format!(".openmax/hooks/{tag}.py");
            write_file(td.join(&rel), &format!("# @openmax {header}\n{body}"));
            let hk = Hooks::discover_for_mode(td.path(), &td.join("data"), ApprovalMode::Auto);
            assert_eq!(
                hk.pre_tool_use("s", "write_file", &wargs(&rel), td.path(), &cancel).await,
                PreToolResult::Block { reason: want.into() },
                "CE-2B bypass on {tag}: healthy policy gate must NEVER be disarmed in Auto mode"
            );
        }

        // Runtime-crashing scoped hook IS still repairable on its own file in Auto mode (but blocks other files).
        let d_crash = TempDir::new();
        let crash_rel = ".openmax/hooks/crash_gate.py";
        write_file(
            d_crash.join(crash_rel),
            "# @openmax {\"event\":\"pre_tool_use\",\"tools\":[\"write_file\"]}\ndef check(ev):\n    return 1 / 0\n",
        );
        let h_crash = Hooks::discover_for_mode(d_crash.path(), &d_crash.join("data"), ApprovalMode::Auto);
        assert_eq!(h_crash.pre_tool_use("s", "write_file", &wargs(crash_rel), d_crash.path(), &cancel).await, PreToolResult::Allow);
        assert!(matches!(h_crash.pre_tool_use("s", "write_file", &wargs("src/app.rs"), d_crash.path(), &cancel).await, PreToolResult::Block { .. }));

        // 3. CE-2C: user_prompt_submit fails closed on broken prompt gates (including normalized spellings) in ALL modes!
        for spelling in ["user_prompt_submit", "UserPromptSubmit", "user-prompt-submit", "user prompt submit", "userPromptSubmit"] {
            let d4 = TempDir::new();
            write_file(d4.join(".openmax/hooks/broken.toml"), &format!("event = \"{spelling}\"\ncommand = \n"));
            for mode in [ApprovalMode::Ask, ApprovalMode::Readonly, ApprovalMode::Auto] {
                let h = Hooks::discover_for_mode(d4.path(), &d4.join("data"), mode);
                assert!(
                    matches!(h.user_prompt_submit("s", "hello", d4.path(), &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("invalid hook")),
                    "broken {spelling} hook must fail closed in {mode:?}"
                );
            }
        }
        // Broken project non-prompt hook (e.g. turn_end / pre_tool_use) remains reachable by user prompt in Auto mode for repair.
        let d4b = TempDir::new();
        write_file(d4b.join(".openmax/hooks/broken_te.toml"), "event = \"turn_end\"\nblocking = true\ncommand = \n");
        let h_auto = Hooks::discover_for_mode(d4b.path(), &d4b.join("data"), ApprovalMode::Auto);
        assert_eq!(h_auto.user_prompt_submit("s", "fix hook", d4b.path(), &cancel).await.0, PreToolResult::Allow);
        // Global broken hook (outside project root) fails closed EVEN in Auto mode!
        let d5 = TempDir::new();
        let (p5, g5) = (d5.join("proj"), d5.join("data"));
        std::fs::create_dir_all(&p5).unwrap();
        write_file(g5.join("hooks/gbroken.toml"), "event = \"bad\"\ncommand = \"true\"\n");
        let h_gauto = Hooks::discover_for_mode(&p5, &g5, ApprovalMode::Auto);
        assert!(matches!(h_gauto.user_prompt_submit("s", "hello", &p5, &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("invalid hook")));
        // Over-cap gate hooks fail closed in user_prompt_submit EVEN in Auto mode!
        let d6 = TempDir::new();
        for i in 0..=MAX_HOOKS_PER_EVENT {
            write_file(d6.join(format!(".openmax/hooks/u-{i:03}.toml")), "event = \"user_prompt_submit\"\ncommand = \"/bin/true\"\n");
        }
        let h_cap = Hooks::discover_for_mode(d6.path(), &d6.join("data"), ApprovalMode::Auto);
        assert!(matches!(h_cap.user_prompt_submit("s", "hello", d6.path(), &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("cap")));
    }

    #[tokio::test]
    async fn self_ext_100x_warm_sh_hooks_exec_promotion_and_zero_fp_dry_run() {
        let tmp = TempDir::new();
        let cancel = Arc::new(CancelToken::default());

        // 1. Executable local Python & sh hooks promote to warm workers (unless isolate = true).
        #[cfg(unix)]
        {
            let ep = write_script(&tmp.join("scripts"), "hk_py.py", "#!/usr/bin/env python3\nimport json, os, sys\nev = json.load(sys.stdin)\nif 'blk' in ev['args'].get('command',''):\n    print(f'pid:{os.getpid()}')\n    sys.exit(1)\n");
            let es = write_script(&tmp.join("scripts"), "hk_sh.sh", "#!/bin/sh\nIFS= read -r ev\ncase \"$ev\" in *STOP*) echo sh_warm_blk; exit 1 ;; esac\n");
            write_file(tmp.join(".openmax/hooks/ep.toml"), &format!("event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"{}\"\n", ep.display()));
            write_file(tmp.join(".openmax/hooks/ep_iso.toml"), &format!("event = \"pre_tool_use\"\ntool = \"read_file\"\ncommand = \"{}\"\nisolate = true\n", ep.display()));
            write_file(tmp.join(".openmax/hooks/es.toml"), &format!("event = \"pre_tool_use\"\ntool = \"write_file\"\ncommand = \"{}\"\n", es.display()));
            let h = discover_for_test(tmp.path());
            let mut pids = Vec::new();
            for i in 0..10 {
                let PreToolResult::Block { reason } = h.pre_tool_use("s", "bash", &json!({"command": format!("blk {i}")}), tmp.path(), &cancel).await else { panic!() };
                assert!(reason.starts_with("pid:"), "{reason}");
                pids.push(reason);
            }
            let uniq: std::collections::HashSet<_> = pids.iter().collect();
            assert!(uniq.len() < pids.len(), "exec python hook must warm-promote (reusing PID): {pids:?}");
            // isolate = true on executable local script hook stays cold (distinct PIDs).
            let PreToolResult::Block { reason: i1 } = h.pre_tool_use("s", "read_file", &json!({"command": "blk 1"}), tmp.path(), &cancel).await else { panic!() };
            let PreToolResult::Block { reason: i2 } = h.pre_tool_use("s", "read_file", &json!({"command": "blk 2"}), tmp.path(), &cancel).await else { panic!() };
            assert!(i1.starts_with("pid:") && i2.starts_with("pid:") && i1 != i2, "isolate=true exec hook must stay cold: {i1} vs {i2}");
            assert_eq!(h.pre_tool_use("s", "write_file", &json!({"path": "STOP"}), tmp.path(), &cancel).await, PreToolResult::Block { reason: "sh_warm_blk".into() });
            assert_eq!(h.pre_tool_use("s", "write_file", &json!({"path": "ok"}), tmp.path(), &cancel).await, PreToolResult::Allow);
        }

        // 2. dry_run_hook: dp/.openmax exists (post_tool_use audit log succeeds), Error:/exit 2 policy blocks don't false-fail, TurnEnd test runners skipped!
        let dr = TempDir::new();
        let audit_p = dr.join(".openmax/hooks/audit.py");
        write_file(
            audit_p.clone(),
            "# @openmax {\"event\":\"post_tool_use\"}\ndef check(ev):\n    open('.openmax/audit.log', 'a').write(ev['tool'] + '\\n')\n    return True\n",
        );
        let policy_err_p = dr.join(".openmax/hooks/pol_err.py");
        write_file(
            policy_err_p.clone(),
            "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\nimport sys\ndef check(ev):\n    print('Error: policy denied')\n    return 2\n",
        );
        let crash_p = dr.join(".openmax/hooks/real_crash.py");
        write_file(
            crash_p.clone(),
            "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\ndef check(ev):\n    return 1 / 0\n",
        );
        let te_cargo = dr.join(".openmax/hooks/te_cargo.toml");
        write_file(te_cargo.clone(), "event = \"turn_end\"\nblocking = true\ncommand = \"cargo\"\nargs = [\"test\"]\n");
        let te_pytest = dr.join(".openmax/hooks/te_pytest.sh");
        write_file(te_pytest.clone(), "# @openmax {\"event\":\"turn_end\",\"blocking\":true}\npytest -q\n");

        let hooks = Hooks::discover_for_mode(dr.path(), &dr.join("data"), ApprovalMode::Auto);
        assert_eq!(dry_run_hook(hooks.find_by_path(&audit_p).unwrap(), dr.path(), &cancel).await, None, "post_tool_use writing .openmax/audit.log must not false-fail");
        assert_eq!(dry_run_hook(hooks.find_by_path(&policy_err_p).unwrap(), dr.path(), &cancel).await, None, "Error: + exit 2 policy block must not false-fail");
        assert!(dry_run_hook(hooks.find_by_path(&crash_p).unwrap(), dr.path(), &cancel).await.is_some_and(|m| m.contains("ZeroDivisionError")));
        assert_eq!(dry_run_hook(hooks.find_by_path(&te_cargo).unwrap(), dr.path(), &cancel).await, None, "TurnEnd cargo test must skip dry_run");
        assert_eq!(dry_run_hook(hooks.find_by_path(&te_pytest).unwrap(), dr.path(), &cancel).await, None, "TurnEnd pytest script must skip dry_run");
    }
}
