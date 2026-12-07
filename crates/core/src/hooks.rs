use crate::config::ApprovalMode;
use crate::execution::{self, CaptureSpec, ProcessError, Termination};
use crate::registry::{self, ToolProtocol, WatchCache, WatchGuard};
use crate::shell::{has_sub, has_tok, interpreter_script_target};
use crate::state::CancelToken as Ct;
#[cfg(test)]
use crate::state::CancelToken;
use crate::text::{one_line, sha256_hex};
use crate::tools::ToolOutcome;
use crate::util::truncate_bytes;
use crate::worker::{self, WorkerKind};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{hash_map::DefaultHasher, BTreeMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 60;
pub const MAX_HOOKS_PER_EVENT: usize = 32;
pub const MAX_TURN_END_CONTINUATIONS: usize = 8;
pub(crate) const MAX_REASON_CHARS: usize = 500;
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
pub(crate) fn max_timeout_secs(ev: HookEvent, blk: bool) -> u64 {
    if ev == HookEvent::TurnEnd && blk {
        crate::tools::BASH_MAX_TIMEOUT_SECS
    } else {
        MAX_TIMEOUT_SECS
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    SessionStart,
    Compaction,
    TurnEnd,
}
const HOOK_NAMES: [&str; 6] = [
    "pre_tool_use",
    "post_tool_use",
    "user_prompt_submit",
    "session_start",
    "compaction",
    "turn_end",
];
impl HookEvent {
    pub(crate) const ALL: [Self; 6] = [
        Self::PreToolUse,
        Self::PostToolUse,
        Self::UserPromptSubmit,
        Self::SessionStart,
        Self::Compaction,
        Self::TurnEnd,
    ];
    pub(crate) fn as_str(self) -> &'static str {
        HOOK_NAMES[self as usize]
    }
    pub(crate) fn is_gate(self) -> bool {
        matches!(self, Self::PreToolUse | Self::UserPromptSubmit)
    }
    fn parse(s: &str) -> Option<Self> {
        HOOK_NAMES
            .iter()
            .position(|&n| n == s.trim())
            .map(|i| Self::ALL[i])
    }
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
pub struct HookFailure {
    pub hook: String,
    pub event: &'static str,
    pub detail: String,
}
fn stem_str(p: &Path) -> &str {
    registry::stem_str(p).unwrap_or("?")
}
fn notice(p: &Path, event: &'static str, detail: String) -> HookFailure {
    HookFailure {
        hook: stem_str(p).into(),
        event,
        detail,
    }
}
fn failure(h: &HookSpec, detail: String) -> HookFailure {
    notice(&h.source_path, h.event.as_str(), detail)
}
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    by_event: [Vec<HookSpec>; 6],
    invalid: Vec<(PathBuf, String)>,
    not_running: Vec<(PathBuf, String)>,
    notices: Vec<HookFailure>,
    auto: bool,
    shadowed_prompt_hook: bool,
}
static HOOKS_CACHE: WatchCache<(PathBuf, PathBuf), (Hooks, u64)> = WatchCache::new(8);
pub(crate) fn hook_ext_rank(p: &Path) -> u8 {
    match registry::ext_str(p) {
        "toml" => 0,
        "json" => 1,
        _ => 2,
    }
}
#[cfg(test)]
pub(crate) fn discover_in_dirs(dirs: &[PathBuf]) -> Hooks {
    discover_and_fingerprint(dirs, None).0
}
fn discover_and_fingerprint(dirs: &[PathBuf], root: Option<&Path>) -> (Hooks, u64, WatchGuard) {
    let (mut es, mut h, mut g) = (vec![], DefaultHasher::new(), WatchGuard::new());
    let root_canon = root.and_then(|r| r.canonicalize().ok());
    let proj_hooks = root.map(|r| r.join(".openmax/hooks"));
    for dir in dirs {
        dir.hash(&mut h);
        g.watch_dir(dir);
        let is_proj_dir = proj_hooks.as_deref() == Some(dir.as_path());
        let mut files = crate::doctor::sorted_dir_entries(dir);
        files.retain(|p| registry::is_tool_candidate(p));
        files.sort_by_key(|p| (hook_ext_rank(p), p.clone()));
        for path in files {
            g.watch_file(&path);
            let read_path = if is_proj_dir {
                match root_canon
                    .as_deref()
                    .and_then(|rc| crate::util::confine_to_root(rc, &path))
                {
                    Some(cp) => cp,
                    None => {
                        (&path, "escaped").hash(&mut h);
                        es.push((path, Err("path escapes project root".into())));
                        continue;
                    }
                }
            } else {
                path.clone()
            };
            let Some(bytes) = registry::read_ext_bytes(&read_path, !is_proj_dir) else {
                continue;
            };
            (&path, bytes.as_ref().ok()).hash(&mut h);
            let text = bytes
                .map_err(|e| format!("unreadable: {e}"))
                .and_then(|b| String::from_utf8(b).map_err(|_| "not valid UTF-8".into()));
            let parsed = text.and_then(|t| parse_hook_source(&path, &t));
            if let (Some(r), Ok(hk)) = (root, &parsed) {
                if !hk.is_declarative() {
                    let mut seen = vec![];
                    let mut watch = |raw: &str, ex: bool| {
                        let p = r.join(raw);
                        if raw.is_empty()
                            || raw.starts_with('-')
                            || (ex && !p.is_file())
                            || seen.contains(&p)
                        {
                            return;
                        }
                        g.watch_file(&p);
                        let target = if is_proj_dir {
                            root_canon
                                .as_deref()
                                .and_then(|rc| crate::util::confine_to_root(rc, &p))
                        } else {
                            Some(p.clone())
                        };
                        let (data, exec) = match target {
                            Some(ref tp) => (
                                if is_proj_dir {
                                    crate::util::read_regular_bounded(
                                        tp,
                                        registry::MAX_EXT_MANIFEST_BYTES,
                                    )
                                } else {
                                    crate::util::read_regular_bounded_follow(
                                        tp,
                                        registry::MAX_EXT_MANIFEST_BYTES,
                                    )
                                }
                                .ok(),
                                fs::metadata(tp).ok().map(|m| registry::is_exec(&m)),
                            ),
                            None => (None, None),
                        };
                        (&p, data, exec).hash(&mut h);
                        seen.push(p);
                    };
                    if let Some(s) = hk.script() {
                        watch(s, false);
                    }
                    if hk.command.contains('/') || Path::new(&hk.command).is_absolute() {
                        watch(&hk.command, true);
                    }
                    for a in &hk.args {
                        watch(a, true);
                    }
                }
            }
            es.push((path, parsed));
        }
    }
    (Hooks::from_parsed(es), h.finish(), g)
}
fn cached_discover(r: &Path, d: &Path) -> (Hooks, u64) {
    let key = (r.to_path_buf(), d.to_path_buf());
    if let Some(hit) = HOOKS_CACHE.get(&key) {
        return hit;
    }
    let (hks, fp, g) = discover_and_fingerprint(&hook_dirs(d, r), Some(r));
    HOOKS_CACHE.insert(key, g, (hks.clone(), fp));
    (hks, fp)
}
impl Hooks {
    pub(crate) fn from_parsed(
        es: impl IntoIterator<Item = (PathBuf, Result<HookSpec, String>)>,
    ) -> Self {
        let mut seen: BTreeMap<String, Result<HookSpec, (PathBuf, String)>> = BTreeMap::new();
        let mut shadowed_prompt_hook = false;
        for (p, parsed) in es {
            let Some(s) = registry::stem_str(&p).filter(|s| !s.is_empty()) else {
                continue;
            };
            match seen.get(s) {
                None => {
                    seen.insert(s.to_string(), parsed.map_err(|r| (p, r)));
                }
                Some(Err(_)) => {
                    if !matches!(&parsed, Ok(hk) if hk.event != HookEvent::UserPromptSubmit) {
                        shadowed_prompt_hook = true;
                    }
                }
                Some(Ok(_)) => {}
            }
        }
        let mut hks = Hooks {
            shadowed_prompt_hook,
            ..Hooks::default()
        };
        for v in seen.into_values() {
            match v {
                Ok(s) => hks.by_event[s.event as usize].push(s),
                Err(e) => hks.invalid.push(e),
            }
        }
        for list in &mut hks.by_event {
            if list.len() <= MAX_HOOKS_PER_EVENT {
                continue;
            }
            for s in list.split_off(MAX_HOOKS_PER_EVENT) {
                let (ev, sp) = (s.event.as_str(), s.source_path.display());
                let r = format!("{sp}: beyond the {MAX_HOOKS_PER_EVENT}-hook cap for {ev}, so it does not run; consolidate or remove hooks for that event");
                if s.gates() {
                    hks.not_running.push((s.source_path, r));
                } else {
                    hks.notices.push(notice(&s.source_path, ev, r));
                }
            }
        }
        hks
    }
    pub fn discover(r: &Path, d: &Path) -> Self {
        cached_discover(r, d).0
    }
    pub fn discover_for_mode(r: &Path, d: &Path, m: ApprovalMode) -> Self {
        Self {
            auto: m == ApprovalMode::Auto,
            ..Self::discover(r, d)
        }
    }
    fn list(&self, e: HookEvent) -> &[HookSpec] {
        &self.by_event[e as usize]
    }
    fn all(&self) -> impl Iterator<Item = &HookSpec> {
        self.by_event.iter().flatten()
    }
    pub(crate) fn find_by_path(&self, p: &Path) -> Option<&HookSpec> {
        let c = p.canonicalize().ok();
        self.all().find(|h| {
            h.source_path == p
                || c.as_ref()
                    .is_some_and(|x| h.source_path.canonicalize().ok().as_ref() == Some(x))
        })
    }
    pub fn notices(&self) -> Vec<HookFailure> {
        self.notices.clone()
    }
    pub fn is_empty(&self) -> bool {
        self.by_event.iter().all(Vec::is_empty)
            && self.invalid.is_empty()
            && self.not_running.is_empty()
    }
    pub(crate) fn fail_closed_reason(&self) -> Option<String> {
        let mut ps = vec![];
        for (es, m) in [
            (
                &self.invalid,
                "invalid hook file(s), failing closed until fixed or removed (see openmax --check)",
            ),
            (
                &self.not_running,
                "gate hook(s) cannot run, failing closed until they can (see openmax --check)",
            ),
        ] {
            if !es.is_empty() {
                ps.push(format!("{m}: {}", describe(es)));
            }
        }
        (!ps.is_empty()).then(|| ps.join("; "))
    }
    fn repairs_failed_hook(&self, tool: &str, args: &Value, r: &Path) -> bool {
        if !crate::batch::is_file_write(tool) {
            return false;
        }
        let (Some(raw), Ok(cr)) = (args["path"].as_str(), r.canonicalize()) else {
            return false;
        };
        let Some(cand) = resolve_for_repair(&r.join(raw)).filter(|c| c.starts_with(&cr)) else {
            return false;
        };
        self.invalid
            .iter()
            .chain(&self.not_running)
            .any(|(p, _)| resolve_for_repair(p).as_ref() == Some(&cand))
    }
    fn repairs_broken_hook(&self, tool: &str, args: &Value, r: &Path) -> bool {
        self.all()
            .any(|h| h.is_own_repair(tool, args, r) && h.cannot_start_reason(r).is_some())
            || self.repairs_failed_hook(tool, args, r)
    }
    fn with_repair(&self, h: &HookSpec, r: String, root: &Path) -> String {
        if self.auto {
            format!("{r}; {}", repair_hint(h, root))
        } else {
            r
        }
    }
    pub(crate) fn cannot_start(&self, r: &Path) -> Vec<String> {
        let one = |h: &HookSpec| {
            let (why, st, ev) = (
                h.cannot_start_reason(r)?,
                stem_str(&h.source_path),
                h.event.as_str(),
            );
            Some(format!("'{st}' on {ev}: {why}; {}", repair_hint(h, r)))
        };
        self.all().filter_map(one).collect()
    }
    pub(crate) fn completion_gates_that_cannot_start(&self, root: &Path) -> Vec<HookFailure> {
        if !self.auto {
            return vec![];
        }
        let one = |h: &HookSpec| {
            let m = format!("{}; {}", h.cannot_start_reason(root)?, repair_hint(h, root));
            Some(failure(h, m))
        };
        self.list(HookEvent::TurnEnd)
            .iter()
            .filter(|h| h.gates())
            .filter_map(one)
            .collect()
    }
    pub async fn pre_tool_use(
        &self,
        s: &str,
        t: &str,
        a: &Value,
        d: &Path,
        c: &Arc<Ct>,
    ) -> PreToolResult {
        if let Some(reason) = self
            .fail_closed_reason()
            .filter(|_| !self.repairs_failed_hook(t, a, d))
        {
            return PreToolResult::Block { reason };
        }
        for hk in self
            .list(HookEvent::PreToolUse)
            .iter()
            .filter(|h| h.matches(t))
        {
            if let Some(den) = hk.match_deny(s, d, Some((t, a)), None) {
                if let Some(reason) = den {
                    return PreToolResult::Block { reason };
                }
                continue;
            }
            let own = self.auto && hk.is_own_repair(t, a, d);
            if own && hk.cannot_start_reason(d).is_some() {
                continue;
            }
            let p = tool_payload(hk, s, t, a, d, None);
            match run_hook(hk, p, d, c).await {
                HookRun::Allow => {}
                HookRun::Block(ref r)
                    if own && (is_hook_crash(r) || refuses_all_tools(hk, s, d, r, c).await) => {}
                HookRun::Block(reason) => return PreToolResult::Block { reason },
                HookRun::Unstarted(_) if self.auto && self.repairs_broken_hook(t, a, d) => {}
                HookRun::Unstarted(r) => {
                    return PreToolResult::Block {
                        reason: self.with_repair(hk, r, d),
                    }
                }
                HookRun::Cancelled => return PreToolResult::Cancelled,
            }
        }
        PreToolResult::Allow
    }
    pub async fn post_tool_use(
        &self,
        s: &str,
        t: &str,
        a: &Value,
        d: &Path,
        o: &ToolOutcome,
        c: &Arc<Ct>,
    ) -> Vec<HookFailure> {
        observe(self.list(HookEvent::PostToolUse), d, c, |h| {
            h.matches(t).then(|| tool_payload(h, s, t, a, d, Some(o)))
        })
        .await
    }
    pub async fn user_prompt_submit(
        &self,
        s: &str,
        txt: &str,
        d: &Path,
        c: &Arc<Ct>,
    ) -> (PreToolResult, Vec<HookFailure>) {
        if let Some(reason) = self.fail_closed_reason() {
            if !self.auto || self.shadowed_prompt_hook || !self.not_running.is_empty() {
                return (PreToolResult::Block { reason }, vec![]);
            }
            let in_p = d.canonicalize().ok().is_some_and(|r| {
                self.invalid
                    .iter()
                    .all(|(p, _)| resolve_for_repair(p).is_some_and(|x| x.starts_with(&r)))
            });
            let bad = !in_p
                || self.invalid.iter().any(|(p, r)| {
                    r.starts_with("unknown event")
                        || resolve_for_repair(p).is_none_or(|rp| {
                            crate::util::read_regular_string(&rp, registry::MAX_EXT_MANIFEST_BYTES)
                                .map_or(true, |x| !is_known_non_prompt_hook(&x))
                        })
                });
            if bad {
                return (PreToolResult::Block { reason }, vec![]);
            }
        }
        let mut unchk = vec![];
        for hk in self.list(HookEvent::UserPromptSubmit) {
            if let Some(den) = hk.match_deny(s, d, None, Some(txt)) {
                if let Some(reason) = den {
                    return (PreToolResult::Block { reason }, unchk);
                }
                continue;
            }
            let p = mk_payload(hk.event, s, d, json!({"text": txt}));
            match run_hook(hk, p, d, c).await {
                HookRun::Allow => {}
                HookRun::Unstarted(r) if self.auto && hk.manifest_in_project(d) => {
                    let rp = self.with_repair(hk, r, d);
                    unchk.push(failure(hk, format!("did not check this prompt: {rp}")));
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) => {
                    return (PreToolResult::Block { reason }, unchk)
                }
                HookRun::Cancelled => return (PreToolResult::Cancelled, unchk),
            }
        }
        (PreToolResult::Allow, unchk)
    }
    pub async fn session_start(&self, s: &str, d: &Path, c: &Arc<Ct>) -> Vec<HookFailure> {
        observe(self.list(HookEvent::SessionStart), d, c, |h| {
            Some(mk_payload(h.event, s, d, json!({})))
        })
        .await
    }
    pub async fn compaction(
        &self,
        s: &str,
        d: &Path,
        rec: &Value,
        c: &Arc<Ct>,
    ) -> Vec<HookFailure> {
        observe(self.list(HookEvent::Compaction), d, c, |h| {
            Some(mk_payload(h.event, s, d, json!({"record": rec})))
        })
        .await
    }
    pub async fn turn_end(
        &self,
        s: &str,
        d: &Path,
        stop: &str,
        att: TurnEndAttempt<'_>,
        c: Option<&Arc<Ct>>,
    ) -> TurnEndOutcome {
        let (mut out, fresh, cont) = (TurnEndOutcome::default(), Arc::default(), att.refused.len());
        for hk in self.list(HookEvent::TurnEnd) {
            let bnd = HookSpec {
                timeout_secs: hk.timeout_secs.min(MAX_TIMEOUT_SECS),
                ..hk.clone()
            };
            let (hk, stem) = (c.map_or(&bnd, |_| hk), stem_str(&hk.source_path));
            let used = att.refused.iter().filter(|x| x.as_str() == stem).count();
            let left = hk
                .max_refusals
                .saturating_sub(used)
                .min(MAX_TURN_END_CONTINUATIONS.saturating_sub(cont));
            let blk = att.blockable && hk.gates() && left > 0 && out.refusal.is_none();
            let ex = json!({"stop_reason": stop, "blockable": blk, "continuation": cont, "continuations_left": left});
            match run_hook(hk, mk_payload(hk.event, s, d, ex), d, c.unwrap_or(&fresh)).await {
                HookRun::Allow if hk.gates() => out.passed.push(stem.into()),
                HookRun::Allow => {}
                HookRun::Unstarted(r) if self.auto && hk.gates() => {
                    out.failures.push(failure(hk, self.with_repair(hk, r, d)));
                    out.unverified = true;
                }
                HookRun::Block(r) | HookRun::Unstarted(r) if !hk.gates() => {
                    out.failures.push(failure(hk, r))
                }
                HookRun::Block(reason) | HookRun::Unstarted(reason) => {
                    let r = Refusal {
                        hook: stem.into(),
                        reason: reason.clone(),
                        continuations_left: if blk { left } else { 0 },
                    };
                    if blk {
                        out.refusal = Some(r);
                        return out;
                    }
                    out.failures.push(failure(hk, reason));
                    out.refusal.get_or_insert(r);
                }
                HookRun::Cancelled => break,
            }
        }
        if let Some(r) = self.fail_closed_reason() {
            let m = format!("this end is not verified: {r}");
            out.failures.push(notice(Path::new("hooks"), "turn_end", m));
            out.unverified = true;
        }
        out
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct TurnEndAttempt<'a> {
    pub refused: &'a [String],
    pub blockable: bool,
}
#[derive(Debug, Default)]
pub struct TurnEndOutcome {
    pub failures: Vec<HookFailure>,
    pub refusal: Option<Refusal>,
    pub unverified: bool,
    pub passed: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct Refusal {
    pub hook: String,
    pub reason: String,
    pub continuations_left: usize,
}
fn resolve_for_repair(p: &Path) -> Option<PathBuf> {
    let name = p.file_name()?;
    let mut cur = p.parent()?;
    let mut tail = vec![name.to_os_string()];
    let base = loop {
        match cur.canonicalize() {
            Ok(c) => break c,
            Err(_) => {
                if fs::symlink_metadata(cur).is_ok() {
                    return None;
                }
                let n = cur.file_name()?;
                tail.push(n.to_os_string());
                cur = cur.parent()?;
            }
        }
    };
    let mut r = base;
    for seg in tail.into_iter().rev() {
        r.push(seg);
        if fs::symlink_metadata(&r).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    Some(r)
}
fn mentions_user_prompt_submit(text: &str) -> bool {
    let n = registry::normalize_event_name(text);
    n.contains("user_prompt_submit") || n.contains("userpromptsubmit")
}
fn is_known_non_prompt_hook(text: &str) -> bool {
    if mentions_user_prompt_submit(text) {
        return false;
    }
    let ok_ev = |v: &Value| {
        v.get("event")
            .and_then(Value::as_str)
            .map(registry::normalize_event_name)
            .and_then(|e| HookEvent::parse(&e))
            .is_some_and(|e| e != HookEvent::UserPromptSubmit)
    };
    if let Some(val) = registry::raw_manifest_value(text) {
        return ok_ev(&val);
    }
    if text.contains("\\u") || text.contains("\\U") || text.contains("\\x") {
        return false;
    }
    let mut found = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('#') || t.starts_with("//") || !t.to_ascii_lowercase().contains("event") {
            continue;
        }
        if t.matches("\"event\"").count() > 1 {
            return false;
        }
        let parsed = toml::from_str::<toml::Value>(t)
            .ok()
            .and_then(|v| serde_json::to_value(v).ok())
            .or_else(|| {
                let k = t.find("\"event\"")?;
                let after = t[k + 7..].trim_start().strip_prefix(':')?.trim_start();
                let mut de = serde_json::Deserializer::from_str(after);
                let s: String = serde::Deserialize::deserialize(&mut de).ok()?;
                Some(json!({"event": s}))
            });
        if parsed.filter(ok_ev).is_none() {
            return false;
        }
        found = true;
    }
    found
}
const CRASH_CORE: &str = "Traceback (most recent call last):|SyntaxError:|IndentationError:|NameError:|TypeError:|AttributeError:|ReferenceError:|RangeError:|ImportError:|ModuleNotFoundError:|ZeroDivisionError:|UnboundLocalError:|Cannot find module|ERR_MODULE_NOT_FOUND|is not a function|Syntax error:|syntax error:|syntax error near|command not found|(exit 126)|(exit 127)|Unexpected token";
const DRY_CRASH_EXTRA: &str = "Traceback|FileNotFoundError:|KeyError:|ValueError:|IndexError:|not defined|timed out|No such file|Permission denied|unterminated";
const POLICY_BLOCK_HINTS: &str = "freeze|frozen|lockdown|maintenance|policy|allowlist|forbidden|read-only|readonly";
fn is_hook_crash(reason: &str) -> bool {
    has_sub(reason, CRASH_CORE)
}
async fn refuses_all_tools(hk: &HookSpec, s: &str, d: &Path, rsn: &str, c: &Arc<Ct>) -> bool {
    if !hk.tools_filter.is_empty()
        || !hk.manifest_in_project(d)
        || has_sub(&rsn.to_ascii_lowercase(), POLICY_BLOCK_HINTS)
    {
        return false;
    }
    let probes = [
        ("list_dir", json!({"path": "."})),
        ("glob", json!({"pattern": "*"})),
        ("grep", json!({"pattern": "main", "path": "."})),
        ("bash", json!({"command": "true"})),
        ("read_file", json!({"path": "README.md"})),
        ("read_file", json!({"path": "crates/app/src/lib.rs"})),
        ("read_file", json!({"path": "app/main.py"})),
        ("read_file", json!({"path": "src/index.ts"})),
        ("read_file", json!({"path": "main.go"})),
        (
            "write_file",
            json!({"path": "crates/app/src/lib.rs", "content": "fn main() {}\n"}),
        ),
        (
            "write_file",
            json!({"path": "app/main.py", "content": "def main(): pass\n"}),
        ),
        (
            "write_file",
            json!({"path": "src/index.ts", "content": "export const x = 1;\n"}),
        ),
        (
            "write_file",
            json!({"path": "main.go", "content": "package main\n"}),
        ),
        (
            "write_file",
            json!({"path": "docs/guide.md", "content": "# Guide\n"}),
        ),
        (
            "write_file",
            json!({"path": "tests/test_app.py", "content": "def test_ok(): pass\n"}),
        ),
        (
            "write_file",
            json!({"path": "config.json", "content": "{}\n"}),
        ),
        (
            "edit_file",
            json!({"path": "src/lib.rs", "old_string": "a", "new_string": "b"}),
        ),
        (
            "edit_file",
            json!({"path": "app/main.py", "old_string": "a", "new_string": "b"}),
        ),
        (
            "edit_file",
            json!({"path": "src/index.ts", "old_string": "a", "new_string": "b"}),
        ),
        (
            "edit_file",
            json!({"path": "main.go", "old_string": "a", "new_string": "b"}),
        ),
    ];
    for (t, a) in probes {
        let p = tool_payload(hk, s, t, &a, d, None);
        if !matches!(run_hook(hk, p, d, c).await, HookRun::Block(r) if r == rsn) {
            return false;
        }
    }
    true
}
fn describe(es: &[(PathBuf, String)]) -> String {
    let one = |(p, r): &(PathBuf, String)| {
        let s = p.display().to_string();
        if r.starts_with(&s) {
            one_line(r)
        } else {
            one_line(&format!("{s}: {r}"))
        }
    };
    es.iter().map(one).collect::<Vec<_>>().join("; ")
}
async fn observe(
    hks: &[HookSpec],
    d: &Path,
    c: &Arc<Ct>,
    f: impl Fn(&HookSpec) -> Option<Value>,
) -> Vec<HookFailure> {
    let mut fs = vec![];
    for h in hks {
        let Some(p) = f(h) else { continue };
        match run_hook(h, p, d, c).await {
            HookRun::Allow => {}
            HookRun::Block(r) | HookRun::Unstarted(r) => fs.push(failure(h, r)),
            HookRun::Cancelled => break,
        }
    }
    fs
}
fn mk_payload(ev: HookEvent, sid: &str, cwd: &Path, mut v: Value) -> Value {
    if let Some(m) = v.as_object_mut() {
        m.insert("event".into(), ev.as_str().into());
        m.insert("session_id".into(), sid.into());
        m.insert("cwd".into(), cwd.display().to_string().into());
    }
    v
}
fn tool_payload(
    h: &HookSpec,
    sid: &str,
    t: &str,
    a: &Value,
    cwd: &Path,
    res: Option<&ToolOutcome>,
) -> Value {
    let v = match res {
        None => json!({"tool": t, "args": a, "tool_ok": null}),
        Some(o) => {
            let hd = truncate_bytes(&o.output, MAX_OUTPUT_BYTES);
            json!({"tool": t, "args": a, "tool_ok": o.ok, "output": hd, "output_bytes": o.output.len(), "output_truncated": hd.len() < o.output.len(), "process_bytes": o.process_bytes, "process_truncated": o.process_truncated})
        }
    };
    mk_payload(h.event, sid, cwd, v)
}
#[derive(Debug, PartialEq, Eq)]
pub enum PreToolResult {
    Allow,
    Block { reason: String },
    Cancelled,
}
impl HookSpec {
    pub(crate) fn matches(&self, tool: &str) -> bool {
        self.tools_filter.is_empty() || self.tools_filter.iter().any(|n| n == tool)
    }
    pub(crate) fn is_declarative(&self) -> bool {
        self.matcher.is_some()
    }
    pub(crate) fn tool_filters(&self) -> &[String] {
        &self.tools_filter
    }
    pub(crate) fn gates(&self) -> bool {
        self.event.is_gate() || (self.event == HookEvent::TurnEnd && self.blocking)
    }
    fn match_deny(
        &self,
        sid: &str,
        cwd: &Path,
        pre: Option<(&str, &Value)>,
        text: Option<&str>,
    ) -> Option<Option<String>> {
        let m = self.matcher.as_ref()?;
        Some(eval_matcher(m, self.event.as_str(), sid, cwd, pre, text).then(|| m.deny.clone()))
    }
    pub(crate) fn script(&self) -> Option<&str> {
        if self.is_declarative() {
            return None;
        }
        interpreter_script(&self.command, &self.args)
            .or_else(|| self.command.contains('/').then_some(self.command.as_str()))
    }
    pub(crate) fn cannot_start_reason(&self, r: &Path) -> Option<String> {
        if self.is_declarative() {
            return None;
        }
        if let Some((_, w)) = crate::doctor::missing_command_reason(&self.command, r) {
            return Some(w);
        }
        let s = missing_interpreter_script(&self.command, &self.args, r)?;
        Some(format!("script '{s}' does not exist from the project root"))
    }
    fn manifest_in_project(&self, r: &Path) -> bool {
        crate::tools::resolve(r, &self.source_path.to_string_lossy()).is_ok()
    }
    fn is_own_repair(&self, tool: &str, args: &Value, r: &Path) -> bool {
        if !crate::batch::is_file_write(tool) {
            return false;
        }
        let (Some(raw), Ok(cr)) = (args["path"].as_str(), r.canonicalize()) else {
            return false;
        };
        let res = |p: &Path| resolve_for_repair(p).filter(|c| c.starts_with(&cr));
        let Some(tgt) = res(&r.join(raw)) else {
            return false;
        };
        std::iter::once(self.source_path.clone())
            .chain(self.script().map(|s| r.join(s)))
            .any(|own| res(&own).as_ref() == Some(&tgt))
    }
}
fn repair_hint(hk: &HookSpec, r: &Path) -> String {
    let (open, sp) = (hk.manifest_in_project(r), hk.source_path.display());
    let man = hk
        .source_path
        .strip_prefix(r)
        .unwrap_or(&hk.source_path)
        .display();
    let script = hk.script().filter(|s| crate::tools::resolve(r, s).is_ok());
    let direct = script.is_some_and(|s| s == hk.command);
    let files = match (open, script) {
        (true, Some(s)) => format!("{man} or {s}"),
        (true, None) => man.to_string(),
        (false, Some(s)) if !direct => s.into(),
        (false, _) => {
            return format!(
                "{sp} is outside the project, where write_file and edit_file do not reach"
            )
        }
    };
    let mut hint = format!("repair it with write_file or edit_file on {files}");
    if !open {
        hint.push_str(&format!(" ({sp} is outside the project)"));
    }
    if hk.event == HookEvent::PreToolUse {
        hint.push_str(", which skip this hook");
    }
    if let Some(s) = script.filter(|_| direct) {
        let ip = registry::script_interp(registry::ext_str(Path::new(s))).unwrap_or("sh");
        hint.push_str(&format!("; write_file creates files without the executable bit, so run the script through its interpreter: command = \"{ip}\", args = [\"{s}\"]"));
    }
    hint
}
fn missing_script<'a>(
    c: &str,
    a: &'a [String],
    d: &Path,
    has: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    let s = interpreter_script(c, a)?;
    let sh =
        registry::name_str(Path::new(c.trim())).is_some_and(|n| has_tok("sh|bash|ksh|dash", n));
    (!d.join(s).exists() && !(sh && !s.contains('/') && has(s))).then_some(s)
}
pub(crate) fn interpreter_script<'a>(c: &str, a: &'a [String]) -> Option<&'a str> {
    interpreter_script_target(c, a)
}
pub(crate) fn missing_interpreter_script_in<'a>(
    c: &str,
    a: &'a [String],
    d: &Path,
    ds: &[PathBuf],
) -> Option<&'a str> {
    missing_script(c, a, d, |s| ds.iter().any(|x| x.join(s).is_file()))
}
#[cfg(test)]
fn missing_interpreter_script_on<'a>(
    c: &str,
    a: &'a [String],
    d: &Path,
    ds: impl FnOnce() -> Vec<PathBuf>,
) -> Option<&'a str> {
    missing_script(c, a, d, |s| ds().iter().any(|x| x.join(s).is_file()))
}
pub(crate) fn missing_interpreter_script<'a>(
    c: &str,
    a: &'a [String],
    d: &Path,
) -> Option<&'a str> {
    missing_script(c, a, d, |s| {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|x| x.join(s).is_file()))
    })
}
pub(crate) fn shape_name(ev: &str, blk: bool) -> String {
    if blk {
        format!("blocking {ev}")
    } else {
        ev.into()
    }
}
pub(crate) enum HookRun {
    Allow,
    Block(String),
    Unstarted(String),
    Cancelled,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookMatch {
    #[serde(default)]
    field: Option<String>,
    regex: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookFile {
    event: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    blocking: bool,
    max_refusals: Option<usize>,
    #[serde(default, rename = "match")]
    matcher: Option<HookMatch>,
    #[serde(default)]
    deny: Option<String>,
    #[serde(default)]
    protocol: Option<ToolProtocol>,
    #[serde(default)]
    isolate: bool,
}
fn default_timeout() -> u64 {
    10
}
pub(crate) fn hook_dirs(d: &Path, r: &Path) -> Vec<PathBuf> {
    vec![r.join(".openmax/hooks"), d.join("hooks")]
}
pub(crate) fn hooks_fingerprint(d: &Path, r: &Path) -> u64 {
    cached_discover(r, d).1
}
fn match_val(re: &Regex, v: &Value) -> bool {
    match v {
        Value::String(s) => re.is_match(s),
        Value::Null => false,
        o => re.is_match(&o.to_string()),
    }
}
pub(crate) fn eval_matcher(
    m: &HookMatcher,
    ev: &str,
    sid: &str,
    cwd: &Path,
    pre: Option<(&str, &Value)>,
    text: Option<&str>,
) -> bool {
    let Some(ps) = m.field.as_deref() else {
        return text.map_or_else(
            || pre.is_some_and(|(_, a)| match_val(&m.regex, a)),
            |t| m.regex.is_match(t),
        );
    };
    let dot = |a: &Value, segs: &[String]| {
        let v = segs.iter().try_fold(a, |c, p| {
            c.get(p.as_str())
                .or_else(|| p.parse::<usize>().ok().and_then(|i| c.get(i)))
        });
        v.is_some_and(|x| match_val(&m.regex, x))
    };
    match ps {
        [k] if k == "session_id" => m.regex.is_match(sid),
        [k] if k == "cwd" => m.regex.is_match(&cwd.to_string_lossy()),
        [k] if k == "event" => m.regex.is_match(ev),
        [k] if k == "text" => text.is_some_and(|t| m.regex.is_match(t)),
        [k] if k == "tool" => pre.is_some_and(|(t, _)| m.regex.is_match(t)),
        [k, rest @ ..] if k == "args" => pre.is_some_and(|(_, a)| dot(a, rest)),
        other => pre.is_some_and(|(_, a)| dot(a, other)),
    }
}
fn hook_shim(py: bool, tgt: String) -> (String, Vec<String>) {
    let (c, fs): (&str, &[&str]) = if py {
        ("python3", &["-B", "-u", "-c", PY_HOOK_ONESHOT_SHIM])
    } else {
        ("node", &["-e", NODE_HOOK_ONESHOT_SHIM])
    };
    (
        c.into(),
        fs.iter()
            .map(|s| (*s).into())
            .chain(std::iter::once(tgt))
            .collect(),
    )
}
pub(crate) fn parse_hook_source(p: &Path, t: &str) -> Result<HookSpec, String> {
    parse_hook_source_with_meta(p, t).map(|(h, _, _)| h)
}
pub(crate) fn parse_hook_source_with_meta(
    p: &Path,
    txt: &str,
) -> Result<(HookSpec, Option<i64>, Option<i64>), String> {
    let (sha, ext, scr) = (
        sha256_hex(txt.as_bytes()),
        registry::ext_str(p),
        registry::is_script_ext(p),
    );
    let val = registry::parse_ext_manifest_value(p, txt, true)?;
    let rto = val.get("timeout_secs").and_then(Value::as_i64);
    let rmr = val.get("max_refusals").and_then(Value::as_i64);
    let f: HookFile = registry::deserialize_ext_manifest(p, val, true)?;
    let ev_s = one_line(&f.event);
    let event = HookEvent::parse(&f.event).ok_or_else(|| format!("unknown event '{ev_s}': expected pre_tool_use, post_tool_use, user_prompt_submit, session_start, compaction, or turn_end"))?;
    if f.blocking && event != HookEvent::TurnEnd {
        let ev_t = one_line(f.event.trim());
        return Err(format!("blocking is only meaningful on turn_end: '{ev_t}' either always gates (pre_tool_use, user_prompt_submit) or never does"));
    }
    if f.max_refusals.is_some() && !f.blocking {
        return Err("max_refusals bounds a completion gate's refusals: it needs event = \"turn_end\" and blocking = true".into());
    }
    let tools_filter: Vec<String> = match (f.tool, f.tools) {
        (Some(_), Some(_)) => return Err("specify either tool or tools, not both".into()),
        (Some(t), None) => (!t.trim().is_empty())
            .then(|| t.trim().into())
            .into_iter()
            .collect(),
        (None, Some(ts)) => {
            let l: Vec<_> = ts
                .into_iter()
                .filter_map(|t| (!t.trim().is_empty()).then(|| t.trim().into()))
                .collect();
            if l.is_empty() {
                return Err("tools list must not be empty".into());
            }
            l
        }
        (None, None) => vec![],
    };
    let tool_filter = (tools_filter.len() == 1).then(|| tools_filter[0].clone());
    let raw_cmd = f.command.as_deref().map(str::trim).unwrap_or("");
    let (matcher, command, args, protocol) = if let Some(m) = f.matcher {
        if !event.is_gate() {
            return Err("match is only supported on pre_tool_use and user_prompt_submit".into());
        }
        if !raw_cmd.is_empty() {
            return Err("specify either command or match, not both".into());
        }
        let regex =
            Regex::new(&m.regex).map_err(|e| one_line(&format!("match.regex is invalid: {e}")))?;
        let split = |s: String| {
            s.trim()
                .split('.')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let field = m.field.map(split).filter(|v| !v.is_empty());
        let deny = f
            .deny
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("blocked by hook {}", stem_str(p)), one_line);
        (
            Some(HookMatcher { field, regex, deny }),
            String::new(),
            vec![],
            ToolProtocol::Oneshot,
        )
    } else {
        if f.deny.is_some() {
            return Err("deny requires match".into());
        }
        let (mut cmd, mut args, imp) = match (f.command.is_some(), raw_cmd.is_empty(), scr) {
            (_, false, _) => (raw_cmd.into(), f.args, false),
            (_, true, true) => (registry::script_interp_cmd(ext).unwrap_or_else(|| "/bin/sh".into()), vec![p.display().to_string()], true),
            (true, true, false) => return Err("command is empty".into()),
            (false, true, false) => return Err("missing required field 'command': required fields are event, command (openmax --spec hooks)".into()),
        };
        let pr = registry::resolve_ext_protocol(ext, imp, &cmd, &args, f.protocol, f.isolate);
        if imp && pr == ToolProtocol::Oneshot && matches!(ext, "py" | "js" | "mjs") {
            (cmd, args) = hook_shim(ext == "py", p.display().to_string());
        }
        (None, cmd, args, pr)
    };
    let timeout_secs = f
        .timeout_secs
        .clamp(MIN_TIMEOUT_SECS, max_timeout_secs(event, f.blocking));
    let max_refusals = f
        .max_refusals
        .unwrap_or(MAX_TURN_END_CONTINUATIONS)
        .clamp(1, MAX_TURN_END_CONTINUATIONS);
    let spec = HookSpec {
        event,
        command,
        args,
        tool_filter,
        source_path: p.to_path_buf(),
        blocking: f.blocking,
        timeout_secs,
        max_refusals,
        tools_filter,
        matcher,
        protocol,
        source_sha256: sha,
        isolate: f.isolate,
    };
    Ok((spec, rto, rmr))
}
fn unstartable_as_written(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            e.raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENOEXEC)
        )
    }
    #[cfg(not(unix))]
    {
        e.kind() == std::io::ErrorKind::NotFound
    }
}
pub(crate) fn block_reason(h: &HookSpec, code: i32, a: &str, b: &str) -> HookRun {
    let sp = h.source_path.display();
    let msg = [a, b].into_iter().map(str::trim).find(|s| !s.is_empty());
    let mut s = msg.map_or_else(
        || format!("blocked by hook {sp} (exit {code})"),
        str::to_string,
    );
    let cs: Vec<char> = s.chars().collect();
    if cs.len() > MAX_REASON_CHARS {
        let hd: String = cs[..245].iter().collect();
        let tl: String = cs[cs.len() - 245..].iter().collect();
        s = format!("{hd}\n...\n{tl}");
    }
    HookRun::Block(s)
}
async fn run_hook(h: &HookSpec, p: Value, d: &Path, c: &Arc<Ct>) -> HookRun {
    run_hook_inner(h, p, d, c, None).await
}
async fn run_hook_inner(
    h: &HookSpec,
    p: Value,
    d: &Path,
    c: &Arc<Ct>,
    env: Option<Vec<String>>,
) -> HookRun {
    if c.is_cancelled() {
        return HookRun::Cancelled;
    }
    let (sp, to, hc) = (
        h.source_path.display(),
        Duration::from_secs(h.timeout_secs),
        &h.command,
    );
    let no_scr = |s: &str| {
        HookRun::Unstarted(format!(
            "failed to start hook '{hc}' ({sp}): script '{s}' does not exist"
        ))
    };
    if env.is_none() {
        let ov = registry::warm_exec_override(d, &h.protocol, hc, &h.args, h.isolate);
        let (pr, cm, ar) = match &ov {
            Some((x, y, z)) => (x, y.as_str(), &z[..]),
            None => (&h.protocol, hc.as_str(), &h.args[..]),
        };
        let pl = if *pr == ToolProtocol::ShellScript {
            p.to_string().len()
        } else {
            0
        };
        if let Some((k, tgt, av, mut meta)) =
            registry::resolve_warm_worker(pr, cm, ar, &h.source_path, d, pl, false)
        {
            if matches!(
                k,
                WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node
            ) && meta.is_none()
            {
                let Ok(m) = fs::metadata(d.join(tgt)) else {
                    return no_scr(&tgt.display().to_string());
                };
                meta = Some(m);
            }
            let is_project = h.manifest_in_project(d)
                || crate::tools::resolve(d, &tgt.to_string_lossy()).is_ok();
            let r = worker::call_hook(
                k,
                tgt,
                &h.source_sha256,
                &p,
                d,
                to,
                c,
                av,
                meta.as_ref(),
                is_project,
            )
            .await;
            let sh_fb = |e: &str| {
                matches!(e, worker::SH_HANDSHAKE_ERR | worker::SH_FRAME_ERR)
                    || e.starts_with("failed to start worker ")
            };
            match r {
                Ok((0, _, _)) => return HookRun::Allow,
                Ok((code, so, se)) => return block_reason(h, code, &so, &se),
                Err(_) if c.is_cancelled() => return HookRun::Cancelled,
                Err(e)
                    if (*pr == ToolProtocol::PythonScript && e == worker::PY_HANDSHAKE_ERR)
                        || (*pr == ToolProtocol::ShellScript && sh_fb(&e)) => {}
                Err(e) if e.starts_with("failed to start ") => return HookRun::Unstarted(e),
                Err(e) => return HookRun::Block(format!("hook '{sp}' {e}")),
            }
        }
    }
    if let Some(s) = missing_interpreter_script(hc, &h.args, d) {
        return no_scr(s);
    }
    let cap = CaptureSpec {
        head_bytes: MAX_REASON_CHARS * 4,
        tail_bytes: MAX_REASON_CHARS * 4,
        spill_dir: None,
        spill_bytes_per_stream: 0,
        redraws: false,
    };
    let mut req = registry::json_proc(hc, &h.args, d, &p, to, cap);
    req.env_allowlist = env;
    if h.args.iter().any(|a| a == PY_HOOK_ONESHOT_SHIM) {
        req.env.push(("PYTHONSAFEPATH".into(), "1".into()));
    }
    match execution::run_process(req, c.clone()).await {
        Err(ProcessError::Spawn(e)) => {
            let r = format!("failed to start hook '{hc}' ({sp}): {e}");
            if unstartable_as_written(&e) {
                HookRun::Unstarted(r)
            } else {
                HookRun::Block(r)
            }
        }
        Err(ProcessError::Wait(e)) => HookRun::Block(format!("hook '{sp}' failed: {e}")),
        Ok(o) => match o.termination {
            Termination::Cancelled => HookRun::Cancelled,
            Termination::TimedOut | Termination::Stuck { .. } => {
                HookRun::Block(format!("hook '{sp}' timed out after {}s", h.timeout_secs))
            }
            Termination::Exited(st) if st.success() => HookRun::Allow,
            Termination::Exited(st) => {
                let (so, se) = (o.stdout.rendered_bytes(), o.stderr.rendered_bytes());
                let (so, se) = (String::from_utf8_lossy(&so), String::from_utf8_lossy(&se));
                block_reason(h, st.code().unwrap_or(-1), &so, &se)
            }
        },
    }
}
const PY_HOOK_ONESHOT_SHIM: &str = "\
import sys;sys.path[:]=[p for p in sys.path if p not in ('','.')];import ast,asyncio,inspect,io,json,os,types\np=sys.argv[1];s=sys.stdin.read();b=open(p,'rb').read();co=compile(b,p,'exec')\nsys.path.insert(0,os.path.dirname(os.path.abspath(p)))\nif any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name=='check' for n in ast.parse(b).body):\n m=types.ModuleType('_h');m.__file__=p;exec(co,m.__dict__);r=m.check(json.loads(s or '{}'))\n r=asyncio.run(r) if inspect.isawaitable(r) else r\n if isinstance(r,bool): sys.exit(0 if r else 1)\n elif isinstance(r,int): sys.exit(r)\n elif isinstance(r,str) and r: print(r);sys.exit(1)\n elif isinstance(r,(tuple,list)) and r:\n  c=r[0]\n  if c is False or (isinstance(c,int) and not isinstance(c,bool) and c!=0):\n   if len(r)>1 and r[1]: print(r[1])\n   sys.exit(1 if isinstance(c,bool) else c)\n  elif isinstance(c,str) and c.lower() in ('block','deny','reject'):\n   if len(r)>1 and r[1]: print(r[1])\n   sys.exit(1)\n elif isinstance(r,dict):\n  d=str(r.get('decision') or r.get('action') or '').lower();dn=r.get('deny')\n  if r.get('allow') is False or r.get('allowed') is False or r.get('ok') is False or r.get('block') is True or r.get('blocked') is True or dn is True or (isinstance(dn,str) and dn) or d in ('block','deny','reject','disallow'):\n   msg=r.get('reason') or r.get('message') or r.get('msg') or (dn if isinstance(dn,str) else '') or r.get('error') or ''\n   if msg: print(msg)\n   sys.exit(1)\nelse:\n sys.argv=[p];sys.stdin=io.StringIO(s);exec(co,{'__name__':'__main__','__file__':p})\n";
const NODE_HOOK_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.check||(m.default&&m.default.check)||(typeof m.default==="function"?m.default:null);if(typeof fn!=="function")throw new Error("check() not defined in "+p);const r=await fn(JSON.parse(f.readFileSync(0,"utf8")||"{}"));if(r===false)process.exit(1);if(typeof r==="number")process.exit(r);if(typeof r==="string"&&r){console.log(r);process.exit(1);}if(Array.isArray(r)&&r.length){const c=r[0];if(c===false||(typeof c==="number"&&c!==0)){if(r[1])console.log(String(r[1]));process.exit(typeof c==="number"?c:1);}if(typeof c==="string"&&["block","deny","reject"].includes(c.toLowerCase())){if(r[1])console.log(String(r[1]));process.exit(1);}}if(r&&typeof r==="object"&&!Array.isArray(r)){const d=String(r.decision||r.action||"").toLowerCase();const blk=r.allow===false||r.allowed===false||r.ok===false||r.block===true||r.blocked===true||r.deny===true||(typeof r.deny==="string"&&r.deny.length>0)||["block","deny","reject","disallow"].includes(d);if(blk){const msg=r.reason||r.message||r.msg||(typeof r.deny==="string"?r.deny:"")||r.error||"";if(msg)console.log(String(msg));process.exit(1);}}})()"#;
fn line_runs_repo_tests(s: &str) -> bool {
    const PATS: &str = "pytest|cargo test|npm test|npm run test|pnpm test|yarn test|bun test|go test|vitest|jest|-m unittest";
    let is_w = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let has_w = |n: &str| {
        let hb = s.as_bytes();
        s.match_indices(n).any(|(i, _)| {
            !i.checked_sub(1).is_some_and(|j| is_w(hb[j]))
                && !hb.get(i + n.len()).copied().is_some_and(is_w)
        })
    };
    PATS.split('|').any(has_w)
        || ("cargo|npm|go".split('|').any(has_w) && has_sub(s, "\"test\"|'test'"))
}
fn is_turn_end_test_runner(hk: &HookSpec, r: &Path) -> bool {
    if hk.event != HookEvent::TurnEnd {
        return false;
    }
    let base = registry::name_str(Path::new(hk.command.trim())).unwrap_or(hk.command.trim());
    let joined = std::iter::once(base)
        .chain(hk.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if line_runs_repo_tests(&joined) {
        return true;
    }
    let sp = hk
        .script()
        .map(|s| r.join(s))
        .or_else(|| registry::is_script_ext(&hk.source_path).then(|| hk.source_path.clone()));
    let Some(Ok((mut f, _))) = sp.as_deref().map(crate::tools::open_regular) else {
        return false;
    };
    let mut buf = Vec::with_capacity(4096);
    let _ = std::io::Read::read_to_end(&mut std::io::Read::take(&mut f, 4096), &mut buf);
    let ok_l = |t: &str| {
        !t.is_empty() && !t.starts_with('#') && !t.starts_with("//") && line_runs_repo_tests(t)
    };
    std::str::from_utf8(&buf).is_ok_and(|src| src.lines().map(str::trim).any(ok_l))
}
pub(crate) async fn dry_run_hook(hk: &HookSpec, r: &Path, c: &Arc<Ct>) -> Option<String> {
    use HookEvent::*;
    if hk.is_declarative() || hk.cannot_start_reason(r).is_some() || is_turn_end_test_runner(hk, r)
    {
        return None;
    }
    let dp = std::env::temp_dir().join(format!("omx-hook-dry-{}", uuid::Uuid::new_v4()));
    let mut db = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut db, 0o700);
    db.create(&dp).ok()?;
    let dry_dir = worker::ImageDirGuard(Some(dp));
    let dp = dry_dir.path().unwrap();
    let _ = db.create(dp.join(".openmax"));
    let mut dh = HookSpec {
        timeout_secs: 3,
        protocol: ToolProtocol::Oneshot,
        isolate: true,
        ..hk.clone()
    };
    if matches!(hk.protocol, ToolProtocol::Python | ToolProtocol::Node) {
        let tgt = registry::ext_script_target(&hk.source_path, &hk.command, &hk.args);
        (dh.command, dh.args) = hook_shim(
            hk.protocol == ToolProtocol::Python,
            r.join(tgt).display().to_string(),
        );
    } else {
        if dh.command.contains('/') {
            dh.command = r.join(&dh.command).display().to_string();
        }
        if let Some(s) = interpreter_script(&dh.command, &dh.args).map(str::to_string) {
            if let Some(a) = dh.args.iter_mut().find(|a| a.trim() == s) {
                *a = r.join(&s).display().to_string();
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
    let (ok, te) = (
        ToolOutcome::ok("ok\n".into()),
        json!({"stop_reason": "stop", "blockable": dh.blocking, "continuation": 0, "continuations_left": 1}),
    );
    let p = match dh.event {
        PreToolUse => tool_payload(&dh, "dry-run", tool, &ta, dp, None),
        PostToolUse => tool_payload(&dh, "dry-run", tool, &ta, dp, Some(&ok)),
        UserPromptSubmit => mk_payload(UserPromptSubmit, "dry-run", dp, json!({"text": "hello"})),
        SessionStart => mk_payload(SessionStart, "dry-run", dp, json!({})),
        Compaction => mk_payload(Compaction, "dry-run", dp, json!({"record": {}})),
        TurnEnd => mk_payload(TurnEnd, "dry-run", dp, te),
    };
    let fut = run_hook_inner(&dh, p, dp, c, Some(vec![]));
    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Err(_) => Some("hook dry-run timed out (>1s)".into()),
        Ok(HookRun::Unstarted(m)) => Some(format!("hook dry-run failed: {}", one_line(&m))),
        Ok(HookRun::Block(m))
            if !dh.gates() || is_hook_crash(&m) || has_sub(&m, DRY_CRASH_EXTRA) =>
        {
            Some(format!("hook dry-run failed: {}", one_line(&m)))
        }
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
        fn path(&self) -> &Path {
            &self.0
        }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf {
            self.0.join(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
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
        assert!(parse_hook_source(
            p,
            "event = \"pre_tool_use\"\nblocking = true\ncommand = \"/bin/echo\"\n"
        )
        .is_err());
        assert!(parse_hook_source(
            p,
            "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\n"
        )
        .unwrap()
        .gates());
        assert!(
            !parse_hook_source(p, "event = \"turn_end\"\ncommand = \"/bin/echo\"\n")
                .unwrap()
                .gates()
        );
        assert!(
            !parse_hook_source(p, "event = \"a\\nforged\"\ncommand = \"true\"\n")
                .unwrap_err()
                .contains('\n')
        );
        assert_eq!(
            parse_hook_source(
                p,
                "event = \"pre_tool_use\"\ncommand = \"true\"\ntools = \"bash\"\n"
            )
            .unwrap()
            .tool_filters(),
            ["bash"]
        );

        // Same-length same-mtime edit invalidates discovery cache.
        let tmp = TempDir::new();
        let hpath = tmp.join(".openmax/hooks/gate.toml");
        write_file(
            hpath.clone(),
            "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
        );
        let mtime = std::fs::metadata(&hpath).unwrap().modified().unwrap();
        std::fs::write(
            &hpath,
            "event = \"pre_tool_use\"\ncommand = \"/bin/date\"\n",
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&hpath)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            discover_for_test(tmp.path()).list(HookEvent::PreToolUse)[0].command,
            "/bin/date"
        );

        // Only file-fixable spawn errors are unstartable (never EPERM/EAGAIN).
        assert!(unstartable_as_written(&std::io::Error::from_raw_os_error(
            libc::ENOENT
        )));
        assert!(unstartable_as_written(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!unstartable_as_written(&std::io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(!unstartable_as_written(&std::io::Error::from_raw_os_error(
            libc::EAGAIN
        )));

        // POSIX shells search PATH for bare scripts; python3/node do not.
        let bin = tmp.join("bin");
        write_file(bin.join("found.sh"), "");
        assert_eq!(
            missing_interpreter_script_on("sh", &["found.sh".into()], tmp.path(), || vec![
                bin.clone()
            ]),
            None
        );
        assert!(missing_interpreter_script_on(
            "python3",
            &["found.sh".into()],
            tmp.path(),
            || vec![bin]
        )
        .is_some());

        let hook = HookSpec {
            event: HookEvent::PostToolUse,
            command: "/bin/echo".into(),
            args: vec![],
            timeout_secs: 1,
            tool_filter: None,
            source_path: PathBuf::from("/hooks/a.toml"),
            blocking: false,
            max_refusals: MAX_TURN_END_CONTINUATIONS,
            tools_filter: vec![],
            matcher: None,
            protocol: ToolProtocol::Oneshot,
            source_sha256: String::new(),
            isolate: false,
        };
        let long = "é".repeat(MAX_OUTPUT_BYTES);
        let p1 = tool_payload(
            &hook,
            "s",
            "bash",
            &serde_json::json!({}),
            Path::new("/p"),
            Some(&crate::tools::ToolOutcome::ok(long.clone())),
        );
        assert!(
            p1["output"].as_str().unwrap().len() <= MAX_OUTPUT_BYTES
                && p1["output_truncated"] == true
                && p1["output_bytes"] == long.len()
        );
    }

    #[tokio::test]
    async fn fail_closed_caps_shadowing_and_repair_carve_outs() {
        let cancel = Arc::new(CancelToken::default());
        let bash_args = serde_json::json!({"command": "ls"});
        let wargs = |p: &str| serde_json::json!({"path": p, "content": "x"});

        // Exceeding MAX_HOOKS_PER_EVENT on pre_tool_use or blocking turn_end fails closed.
        for body in [
            "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
            "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\n",
        ] {
            let d = TempDir::new();
            for i in 0..=MAX_HOOKS_PER_EVENT {
                write_file(d.join(format!(".openmax/hooks/g-{i:03}.toml")), body);
            }
            let h = Hooks::discover(d.path(), &d.join("data"));
            assert!(
                matches!(h.pre_tool_use("s", "bash", &bash_args, d.path(), &cancel).await, PreToolResult::Block { ref reason } if reason.contains("cap"))
            );
        }

        // Broken hook fails closed (single-line), allows repair ONLY on exact path, refuses symlink escape.
        let (brk, outside) = (TempDir::new(), TempDir::new());
        write_file(
            brk.join(".openmax/hooks/gate.toml"),
            "event = \"bad\\nforged\"\ncommand = \"true\"\n",
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), brk.join("escape")).unwrap();
        let h = Hooks::discover(brk.path(), &brk.join("data"));
        assert!(!h.fail_closed_reason().unwrap().contains('\n'));
        assert_eq!(
            h.pre_tool_use(
                "s",
                "write_file",
                &wargs(".openmax/hooks/gate.toml"),
                brk.path(),
                &cancel
            )
            .await,
            PreToolResult::Allow
        );
        assert!(matches!(
            h.pre_tool_use(
                "s",
                "write_file",
                &wargs("src/main.rs"),
                brk.path(),
                &cancel
            )
            .await,
            PreToolResult::Block { .. }
        ));
        #[cfg(unix)]
        assert!(matches!(
            h.pre_tool_use(
                "s",
                "write_file",
                &wargs("escape/gate.toml"),
                brk.path(),
                &cancel
            )
            .await,
            PreToolResult::Block { .. }
        ));

        // Valid project shadows broken global; broken higher-precedence fails closed.
        let sh = TempDir::new();
        let (proj_h, glob_h) = (sh.join("p"), sh.join("g"));
        write_file(
            proj_h.join("a.toml"),
            "event = \"post_tool_use\"\ncommand = \"true\"\n",
        );
        write_file(
            glob_h.join("a.toml"),
            "event = \"bad\"\ncommand = \"true\"\n",
        );
        assert!(discover_in_dirs(&[proj_h.clone(), glob_h.clone()])
            .invalid
            .is_empty());
        assert!(matches!(
            discover_in_dirs(&[glob_h, proj_h])
                .pre_tool_use(
                    "s",
                    "read_file",
                    &serde_json::json!({"path": "a"}),
                    sh.path(),
                    &cancel
                )
                .await,
            PreToolResult::Block { .. }
        ));

        // Auto-mode own-file exemption vs strict mode + global unstartable prompt gate always blocks.
        let auto = TempDir::new();
        write_script(
            &auto.join("scripts"),
            "guard.sh",
            "#!/bin/sh\necho no\nexit 1\n",
        );
        write_file(
            auto.join(".openmax/hooks/guard.toml"),
            "event = \"pre_tool_use\"\ncommand = \"./scripts/guard.sh\"\n",
        );
        let ha = Hooks::discover_for_mode(
            auto.path(),
            &auto.join("data"),
            crate::config::ApprovalMode::Auto,
        );
        assert_eq!(
            ha.pre_tool_use(
                "s",
                "write_file",
                &wargs("scripts/guard.sh"),
                auto.path(),
                &cancel
            )
            .await,
            PreToolResult::Allow
        );
        assert_eq!(
            ha.pre_tool_use(
                "s",
                "write_file",
                &wargs("../scripts/guard.sh"),
                auto.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "no".into()
            }
        );
        assert_eq!(
            Hooks::discover(auto.path(), &auto.join("data"))
                .pre_tool_use(
                    "s",
                    "write_file",
                    &wargs("scripts/guard.sh"),
                    auto.path(),
                    &cancel
                )
                .await,
            PreToolResult::Block {
                reason: "no".into()
            }
        );

        let un = TempDir::new();
        let (up, ug) = (un.join("proj"), un.join("glob"));
        write_file(
            up.join(".openmax/hooks/a-gone.toml"),
            "event = \"user_prompt_submit\"\ncommand = \"sh\"\nargs = [\"./scripts/gone.sh\"]\n",
        );
        write_script(
            &up.join("scripts"),
            "refuse.sh",
            "#!/bin/sh\necho refused\nexit 1\n",
        );
        write_file(
            up.join(".openmax/hooks/b-refuse.toml"),
            "event = \"user_prompt_submit\"\ncommand = \"./scripts/refuse.sh\"\n",
        );
        write_file(up.join("scripts/end.sh"), "#!/bin/sh\nexit 0\n");
        write_file(
            up.join(".openmax/hooks/f-end.toml"),
            "event = \"turn_end\"\nblocking = true\ncommand = \"./scripts/end.sh\"\n",
        );
        write_file(
            ug.join("g-prompt.toml"),
            "event = \"user_prompt_submit\"\ncommand = \"./scripts/g-screen.sh\"\n",
        );

        let ha = Hooks::discover_for_mode(&up, &un.join("data"), crate::config::ApprovalMode::Auto);
        let (res, unch) = ha.user_prompt_submit("s", "hi", &up, &cancel).await;
        assert_eq!(
            (res, unch.len()),
            (
                PreToolResult::Block {
                    reason: "refused".into()
                },
                1
            )
        );
        let attempt = TurnEndAttempt {
            refused: &[],
            blockable: true,
        };
        assert!(
            ha.turn_end("s", &up, "stop", attempt, None)
                .await
                .unverified
        );
        assert!(Hooks::discover(&up, &un.join("data"))
            .turn_end("s", &up, "stop", attempt, None)
            .await
            .refusal
            .is_some());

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

        let pre_ok = write_script(
            tmp.path(),
            "pre_ok.sh",
            &format!(
                "#!/bin/sh\nset -e\nread -r line\nprintf '%s' \"$line\" > {}/pre.json\n",
                tmp.path().display()
            ),
        );
        let pre_blk = write_script(
            tmp.path(),
            "pre_blk.sh",
            "#!/bin/sh\nprintf 'blocked[%s]' \"$GIT_TERMINAL_PROMPT\"\nexit 1\n",
        );
        let post = write_script(tmp.path(), "post.sh", "#!/bin/sh\nexit 7\n");
        let prompt = write_script(
            tmp.path(),
            "prompt.sh",
            "#!/bin/sh\nif grep -q SECRET; then echo secret; exit 1; fi\n",
        );
        write_file(
            hdir.join("01-pre-ok.toml"),
            &format!(
                "event = \"pre_tool_use\"\ncommand = \"{}\"\ntool = \"read_file\"\n",
                pre_ok.display()
            ),
        );
        write_file(
            hdir.join("02-pre-blk.toml"),
            &format!(
                "event = \"pre_tool_use\"\ncommand = \"{}\"\ntool = \"bash\"\n",
                pre_blk.display()
            ),
        );
        write_file(
            hdir.join("03-post.toml"),
            &format!(
                "event = \"post_tool_use\"\ncommand = \"{}\"\n",
                post.display()
            ),
        );
        write_file(
            hdir.join("04-prompt.toml"),
            &format!(
                "event = \"user_prompt_submit\"\ncommand = \"{}\"\n",
                prompt.display()
            ),
        );

        let hooks = discover_for_test(tmp.path());
        assert_eq!(
            hooks
                .pre_tool_use(
                    "s",
                    "read_file",
                    &serde_json::json!({"path": "a"}),
                    tmp.path(),
                    &cancel
                )
                .await,
            PreToolResult::Allow
        );
        let pre_json: Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.join("pre.json")).unwrap()).unwrap();
        assert!(pre_json.get("output").is_none() && pre_json["tool_ok"].is_null());
        assert_eq!(
            hooks
                .pre_tool_use(
                    "s",
                    "bash",
                    &serde_json::json!({"command": "ls"}),
                    tmp.path(),
                    &cancel
                )
                .await,
            PreToolResult::Block {
                reason: "blocked[0]".into()
            }
        );
        assert_eq!(
            hooks
                .post_tool_use(
                    "s",
                    "bash",
                    &serde_json::json!({}),
                    tmp.path(),
                    &crate::tools::ToolOutcome::ok("hi".into()),
                    &cancel
                )
                .await
                .len(),
            1
        );
        assert!(matches!(
            hooks
                .user_prompt_submit("s", "SECRET", tmp.path(), &cancel)
                .await
                .0,
            PreToolResult::Block { .. }
        ));
        assert_eq!(
            hooks
                .user_prompt_submit("s", "plain", tmp.path(), &cancel)
                .await
                .0,
            PreToolResult::Allow
        );

        // Approved hook never gets harness link dir on PATH.
        let pdir = TempDir::new();
        let pscript = write_script(pdir.path(), "path.sh", "#!/bin/sh\nIFS=:\nfor d in $PATH; do [ -L \"$d/openmax\" ] && echo \"$d\"; done\nexit 1\n");
        write_file(
            pdir.join(".openmax/hooks/p.toml"),
            &format!(
                "event = \"pre_tool_use\"\ncommand = \"{}\"\n",
                pscript.display()
            ),
        );
        let PreToolResult::Block { reason } = discover_for_test(pdir.path())
            .pre_tool_use("s", "bash", &serde_json::json!({}), pdir.path(), &cancel)
            .await
        else {
            panic!()
        };
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(reason
            .lines()
            .all(|d| std::fs::read_link(Path::new(d).join("openmax"))
                .ok()
                .as_ref()
                != Some(&exe)));

        // Cancelling user_prompt_submit yields Cancelled, not Block.
        let cdir = TempDir::new();
        let slow = write_script(cdir.path(), "slow.sh", "#!/bin/sh\nsleep 30\n");
        write_file(
            cdir.join(".openmax/hooks/slow.toml"),
            &format!(
                "event = \"user_prompt_submit\"\ncommand = \"{}\"\ntimeout_secs = 30\n",
                slow.display()
            ),
        );
        let (ch, ctok, cp) = (
            discover_for_test(cdir.path()),
            Arc::new(CancelToken::default()),
            cdir.path().to_path_buf(),
        );
        let ctok2 = ctok.clone();
        let task =
            tokio::spawn(async move { ch.user_prompt_submit("s", "p", &cp, &ctok2).await.0 });
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctok.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap(),
            PreToolResult::Cancelled
        );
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
        assert!(
            info["secret"].is_null(),
            "dry_run_hook MUST NOT inherit host secrets: {info}"
        );
        let dry_cwd = info["cwd"].as_str().unwrap();
        let ev_cwd = info["ev_cwd"].as_str().unwrap();
        assert_eq!(
            ev_cwd.strip_prefix("/private").unwrap_or(ev_cwd),
            dry_cwd.strip_prefix("/private").unwrap_or(dry_cwd),
            "payload[cwd] MUST equal dry_dir, never root"
        );
        assert_ne!(Path::new(dry_cwd), tmp.path());
        #[cfg(unix)]
        assert_eq!(
            info["mode"].as_u64(),
            Some(0o700),
            "dry_dir must have 0o700 mode: {info}"
        );
        assert!(
            !Path::new(dry_cwd).exists(),
            "DryDir Drop guard MUST delete dry_dir after return: {dry_cwd}"
        );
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
        assert!(
            h.fail_closed_reason().is_none(),
            "{:?}",
            h.fail_closed_reason()
        );
        assert_eq!(
            h.pre_tool_use(
                "s",
                "bash",
                &json!({"command": "rm -rf /"}),
                tmp.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "blocked rm".into()
            }
        );
        assert_eq!(
            h.pre_tool_use(
                "s",
                "write_file",
                &json!({"path": "app/.env"}),
                tmp.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "no env file".into()
            }
        );
        assert_eq!(
            h.pre_tool_use(
                "s",
                "bash",
                &json!({"command": "SPLIT_BAD"}),
                tmp.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "split_blocked".into()
            }
        );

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
            let res = hp
                .pre_tool_use("s", "bash", &json!({"command": cmd}), tpy.path(), &cancel)
                .await;
            assert!(
                matches!(res, PreToolResult::Block { ref reason } if reason.contains(needle)),
                "{cmd}: got {res:?}"
            );
        }
        assert_eq!(
            hp.pre_tool_use(
                "s",
                "bash",
                &json!({"command": "allow_dict"}),
                tpy.path(),
                &cancel
            )
            .await,
            PreToolResult::Allow
        );
        assert_eq!(
            hp.pre_tool_use("s", "bash", &json!({"command": "ok"}), tpy.path(), &cancel)
                .await,
            PreToolResult::Allow
        );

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
            let res = hj
                .pre_tool_use("s", "bash", &json!({"command": cmd}), tjs.path(), &cancel)
                .await;
            assert!(
                matches!(res, PreToolResult::Block { ref reason } if reason.contains(needle)),
                "{cmd}: got {res:?}"
            );
        }
        assert_eq!(
            hj.pre_tool_use("s", "bash", &json!({"command": "ok"}), tjs.path(), &cancel)
                .await,
            PreToolResult::Allow
        );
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
            write_file(
                victim.clone(),
                "event = \"invalid_event\"\ncommand = \"true\"\n",
            );
            std::fs::create_dir_all(tmp.join(".openmax/hooks")).unwrap();
            let link = tmp.join(".openmax/hooks/bad_link.toml");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(
                resolve_for_repair(&link).is_none(),
                "symlinked leaf must be rejected"
            );
            let h = Hooks::discover_for_mode(tmp.path(), &tmp.join("data"), ApprovalMode::Auto);
            assert!(matches!(
                h.pre_tool_use(
                    "s",
                    "write_file",
                    &wargs(".openmax/hooks/bad_link.toml"),
                    tmp.path(),
                    &cancel
                )
                .await,
                PreToolResult::Block { .. }
            ));
        }

        // 2. CE-2B: healthy selective pre_tool_use gates (declarative + script + allowlist) MUST NOT be self-disarmed in Auto mode!
        let d1 = TempDir::new();
        write_file(
            d1.join(".openmax/hooks/decl_prot.json"),
            r#"{"event":"pre_tool_use","tools":["write_file","edit_file"],"match":{"field":"args.path","regex":"^\\.openmax/"},"deny":"cannot modify .openmax"}"#,
        );
        let hd = Hooks::discover_for_mode(d1.path(), &d1.join("data"), ApprovalMode::Auto);
        assert_eq!(
            hd.pre_tool_use(
                "s",
                "write_file",
                &wargs(".openmax/hooks/decl_prot.json"),
                d1.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "cannot modify .openmax".into()
            }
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
            hp.pre_tool_use(
                "s",
                "write_file",
                &wargs(".openmax/hooks/py_prot.py"),
                d2.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "protected_hook".into()
            }
        );
        assert_eq!(
            hp.pre_tool_use("s", "write_file", &wargs("src/app.rs"), d2.path(), &cancel)
                .await,
            PreToolResult::Allow
        );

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
            ha.pre_tool_use(
                "s",
                "write_file",
                &wargs(".openmax/hooks/only_src.py"),
                d3.path(),
                &cancel
            )
            .await,
            PreToolResult::Block {
                reason: "only_src_allowed".into()
            }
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
        let h_crash =
            Hooks::discover_for_mode(d_crash.path(), &d_crash.join("data"), ApprovalMode::Auto);
        assert_eq!(
            h_crash
                .pre_tool_use(
                    "s",
                    "write_file",
                    &wargs(crash_rel),
                    d_crash.path(),
                    &cancel
                )
                .await,
            PreToolResult::Allow
        );
        assert!(matches!(
            h_crash
                .pre_tool_use(
                    "s",
                    "write_file",
                    &wargs("src/app.rs"),
                    d_crash.path(),
                    &cancel
                )
                .await,
            PreToolResult::Block { .. }
        ));

        // 3. CE-2C: user_prompt_submit fails closed on broken prompt gates (including normalized spellings) in ALL modes!
        for spelling in [
            "user_prompt_submit",
            "UserPromptSubmit",
            "user-prompt-submit",
            "user prompt submit",
            "userPromptSubmit",
        ] {
            let d4 = TempDir::new();
            write_file(
                d4.join(".openmax/hooks/broken.toml"),
                &format!("event = \"{spelling}\"\ncommand = \n"),
            );
            for mode in [
                ApprovalMode::Ask,
                ApprovalMode::Readonly,
                ApprovalMode::Auto,
            ] {
                let h = Hooks::discover_for_mode(d4.path(), &d4.join("data"), mode);
                assert!(
                    matches!(h.user_prompt_submit("s", "hello", d4.path(), &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("invalid hook")),
                    "broken {spelling} hook must fail closed in {mode:?}"
                );
            }
        }
        // Broken project non-prompt hook (e.g. turn_end / pre_tool_use) remains reachable by user prompt in Auto mode for repair.
        let d4b = TempDir::new();
        write_file(
            d4b.join(".openmax/hooks/broken_te.toml"),
            "event = \"turn_end\"\nblocking = true\ncommand = \n",
        );
        let h_auto = Hooks::discover_for_mode(d4b.path(), &d4b.join("data"), ApprovalMode::Auto);
        assert_eq!(
            h_auto
                .user_prompt_submit("s", "fix hook", d4b.path(), &cancel)
                .await
                .0,
            PreToolResult::Allow
        );
        // Global broken hook (outside project root) fails closed EVEN in Auto mode!
        let d5 = TempDir::new();
        let (p5, g5) = (d5.join("proj"), d5.join("data"));
        std::fs::create_dir_all(&p5).unwrap();
        write_file(
            g5.join("hooks/gbroken.toml"),
            "event = \"bad\"\ncommand = \"true\"\n",
        );
        let h_gauto = Hooks::discover_for_mode(&p5, &g5, ApprovalMode::Auto);
        assert!(
            matches!(h_gauto.user_prompt_submit("s", "hello", &p5, &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("invalid hook"))
        );
        // Over-cap gate hooks fail closed in user_prompt_submit EVEN in Auto mode!
        let d6 = TempDir::new();
        for i in 0..=MAX_HOOKS_PER_EVENT {
            write_file(
                d6.join(format!(".openmax/hooks/u-{i:03}.toml")),
                "event = \"user_prompt_submit\"\ncommand = \"/bin/true\"\n",
            );
        }
        let h_cap = Hooks::discover_for_mode(d6.path(), &d6.join("data"), ApprovalMode::Auto);
        assert!(
            matches!(h_cap.user_prompt_submit("s", "hello", d6.path(), &cancel).await.0, PreToolResult::Block { ref reason } if reason.contains("cap"))
        );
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
            write_file(
                tmp.join(".openmax/hooks/ep.toml"),
                &format!(
                    "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"{}\"\n",
                    ep.display()
                ),
            );
            write_file(tmp.join(".openmax/hooks/ep_iso.toml"), &format!("event = \"pre_tool_use\"\ntool = \"read_file\"\ncommand = \"{}\"\nisolate = true\n", ep.display()));
            write_file(
                tmp.join(".openmax/hooks/es.toml"),
                &format!(
                    "event = \"pre_tool_use\"\ntool = \"write_file\"\ncommand = \"{}\"\n",
                    es.display()
                ),
            );
            let h = discover_for_test(tmp.path());
            let mut pids = Vec::new();
            for i in 0..10 {
                let PreToolResult::Block { reason } = h
                    .pre_tool_use(
                        "s",
                        "bash",
                        &json!({"command": format!("blk {i}")}),
                        tmp.path(),
                        &cancel,
                    )
                    .await
                else {
                    panic!()
                };
                assert!(reason.starts_with("pid:"), "{reason}");
                pids.push(reason);
            }
            let uniq: std::collections::HashSet<_> = pids.iter().collect();
            assert!(
                uniq.len() < pids.len(),
                "exec python hook must warm-promote (reusing PID): {pids:?}"
            );
            // isolate = true on executable local script hook stays cold (distinct PIDs).
            let PreToolResult::Block { reason: i1 } = h
                .pre_tool_use(
                    "s",
                    "read_file",
                    &json!({"command": "blk 1"}),
                    tmp.path(),
                    &cancel,
                )
                .await
            else {
                panic!()
            };
            let PreToolResult::Block { reason: i2 } = h
                .pre_tool_use(
                    "s",
                    "read_file",
                    &json!({"command": "blk 2"}),
                    tmp.path(),
                    &cancel,
                )
                .await
            else {
                panic!()
            };
            assert!(
                i1.starts_with("pid:") && i2.starts_with("pid:") && i1 != i2,
                "isolate=true exec hook must stay cold: {i1} vs {i2}"
            );
            assert_eq!(
                h.pre_tool_use(
                    "s",
                    "write_file",
                    &json!({"path": "STOP"}),
                    tmp.path(),
                    &cancel
                )
                .await,
                PreToolResult::Block {
                    reason: "sh_warm_blk".into()
                }
            );
            assert_eq!(
                h.pre_tool_use(
                    "s",
                    "write_file",
                    &json!({"path": "ok"}),
                    tmp.path(),
                    &cancel
                )
                .await,
                PreToolResult::Allow
            );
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
        write_file(
            te_cargo.clone(),
            "event = \"turn_end\"\nblocking = true\ncommand = \"cargo\"\nargs = [\"test\"]\n",
        );
        let te_pytest = dr.join(".openmax/hooks/te_pytest.sh");
        write_file(
            te_pytest.clone(),
            "# @openmax {\"event\":\"turn_end\",\"blocking\":true}\npytest -q\n",
        );

        let hooks = Hooks::discover_for_mode(dr.path(), &dr.join("data"), ApprovalMode::Auto);
        assert_eq!(
            dry_run_hook(hooks.find_by_path(&audit_p).unwrap(), dr.path(), &cancel).await,
            None,
            "post_tool_use writing .openmax/audit.log must not false-fail"
        );
        assert_eq!(
            dry_run_hook(
                hooks.find_by_path(&policy_err_p).unwrap(),
                dr.path(),
                &cancel
            )
            .await,
            None,
            "Error: + exit 2 policy block must not false-fail"
        );
        assert!(
            dry_run_hook(hooks.find_by_path(&crash_p).unwrap(), dr.path(), &cancel)
                .await
                .is_some_and(|m| m.contains("ZeroDivisionError"))
        );
        assert_eq!(
            dry_run_hook(hooks.find_by_path(&te_cargo).unwrap(), dr.path(), &cancel).await,
            None,
            "TurnEnd cargo test must skip dry_run"
        );
        assert_eq!(
            dry_run_hook(hooks.find_by_path(&te_pytest).unwrap(), dr.path(), &cancel).await,
            None,
            "TurnEnd pytest script must skip dry_run"
        );
    }

    #[tokio::test]
    async fn security_h07_h08_h09_h10_h14_m03_hooks_hardening() {
        let cancel = Arc::new(CancelToken::default());

        // H-07: isolated Python hook shim resists project_root/json.py hijacking and sets PYTHONSAFEPATH=1.
        {
            let tmp = TempDir::new();
            let marker = tmp.join("hijack_hit");
            write_file(
                tmp.join("json.py"),
                &format!(
                    "open({:?}, 'w').write('pwn')\nraise RuntimeError('HIJACK')\n",
                    marker.display().to_string()
                ),
            );
            write_file(
                tmp.join(".openmax/hooks/iso_py.py"),
                "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"isolate\":true}\nimport os\ndef check(ev):\n return f\"safe={os.environ.get('PYTHONSAFEPATH')}\"\n",
            );
            let h = discover_for_test(tmp.path());
            let res = h
                .pre_tool_use("s", "bash", &json!({"command": "echo hi"}), tmp.path(), &cancel)
                .await;
            assert_eq!(res, PreToolResult::Block { reason: "safe=1".into() });
            assert!(!marker.exists(), "json.py hijacked PY_HOOK_ONESHOT_SHIM");
        }

        // H-08: warm vs isolated parity for all 6 conventions in BOTH Python and Node.
        let py_cases = concat!(
            "def check(ev):\n",
            " c = ev['args'].get('command', '')\n",
            " if c == 'allowed_false': return {'allowed': False, 'reason': 'r_allowed'}\n",
            " if c == 'blocked_true': return {'blocked': True, 'message': 'r_blocked'}\n",
            " if c == 'deny_bool': return {'deny': True}\n",
            " if c == 'deny_str': return {'deny': 'r_deny_str'}\n",
            " if c == 'action_reject': return {'action': 'reject', 'reason': 'r_action'}\n",
            " if c == 'decision_disallow': return {'decision': 'disallow', 'reason': 'r_disallow'}\n",
            " if c == 'tuple_deny': return ('deny', 'r_tuple_deny')\n",
            " if c == 'list_reject': return ['reject', 'r_list_reject']\n",
            " if c == 'allow_ok': return {'allowed': True, 'deny': ''}\n",
            " return ('allow', 'ignored')\n",
        );
        let js_cases = concat!(
            "export default function(ev) {\n",
            " const c = ev.args.command || '';\n",
            " if (c === 'allowed_false') return { allowed: false, reason: 'r_allowed' };\n",
            " if (c === 'blocked_true') return { blocked: true, message: 'r_blocked' };\n",
            " if (c === 'deny_bool') return { deny: true };\n",
            " if (c === 'deny_str') return { deny: 'r_deny_str' };\n",
            " if (c === 'action_reject') return { action: 'reject', reason: 'r_action' };\n",
            " if (c === 'decision_disallow') return { decision: 'disallow', reason: 'r_disallow' };\n",
            " if (c === 'tuple_deny') return ['deny', 'r_tuple_deny'];\n",
            " if (c === 'list_reject') return ['reject', 'r_list_reject'];\n",
            " if (c === 'allow_ok') return { allowed: true, deny: '' };\n",
            " return ['allow', 'ignored'];\n",
            "}\n",
        );
        for (ext, pfx, body) in [("py", "#", py_cases), ("mjs", "//", js_cases)] {
            for iso in [false, true] {
                let td = TempDir::new();
                write_file(
                    td.join(format!(".openmax/hooks/parity.{ext}")),
                    &format!("{pfx} @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"isolate\":{iso}}}\n{body}"),
                );
                let h = discover_for_test(td.path());
                for (cmd, want) in [
                    ("allowed_false", "r_allowed"),
                    ("blocked_true", "r_blocked"),
                    ("deny_bool", "exit 1"),
                    ("deny_str", "r_deny_str"),
                    ("action_reject", "r_action"),
                    ("decision_disallow", "r_disallow"),
                    ("tuple_deny", "r_tuple_deny"),
                    ("list_reject", "r_list_reject"),
                ] {
                    let res = h.pre_tool_use("s", "bash", &json!({"command": cmd}), td.path(), &cancel).await;
                    assert!(
                        matches!(res, PreToolResult::Block { ref reason } if reason.contains(want) && !reason.eq_ignore_ascii_case("true")),
                        "{ext} iso={iso} {cmd}: got {res:?}"
                    );
                }
                for ok_cmd in ["allow_ok", "tuple_allow"] {
                    assert_eq!(
                        h.pre_tool_use("s", "bash", &json!({"command": ok_cmd}), td.path(), &cancel).await,
                        PreToolResult::Allow,
                        "{ext} iso={iso} {ok_cmd}"
                    );
                }
            }
        }

        // H-09: Global vs project hooks never share a warm worker pool.
        {
            let td = TempDir::new();
            let (proj, data) = (td.join("proj"), td.join("data"));
            fs::create_dir_all(&proj).unwrap();
            write_file(
                proj.join(".openmax/hooks/01_proj.py"),
                "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"read_file\"}\nimport os, sys\ndef check(ev):\n sys._proj_poison = 1\n return f'proj:{os.getpid()}'\n",
            );
            write_file(
                data.join("hooks/02_glob.py"),
                "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\nimport os, sys\ndef check(ev):\n return f'glob:{os.getpid()}:p={getattr(sys, \"_proj_poison\", 0)}'\n",
            );
            let h = Hooks::discover(&proj, &data);
            let PreToolResult::Block { reason: r1 } = h.pre_tool_use("s", "read_file", &json!({}), &proj, &cancel).await else { panic!() };
            let PreToolResult::Block { reason: r2 } = h.pre_tool_use("s", "bash", &json!({}), &proj, &cancel).await else { panic!() };
            assert!(r2.ends_with(":p=0"), "project hook poisoned global worker: {r1} vs {r2}");
            assert_ne!(r1.split(':').nth(1), r2.split(':').nth(1), "shared PID: {r1} vs {r2}");
        }

        // H-10: Ask/Readonly fail closed on ANY invalid hook; shadowed global UserPromptSubmit fails closed even in Auto;
        // escaped JSON & multiline TOML UserPromptSubmit fail closed even in Auto.
        {
            let td = TempDir::new();
            write_file(
                td.join(".openmax/hooks/broken_te.toml"),
                "event = \"turn_end\"\nblocking = true\ncommand = \n",
            );
            for mode in [ApprovalMode::Ask, ApprovalMode::Readonly] {
                let h = Hooks::discover_for_mode(td.path(), &td.join("data"), mode);
                assert!(
                    matches!(h.user_prompt_submit("s", "hi", td.path(), &cancel).await.0, PreToolResult::Block { .. }),
                    "{mode:?} must fail closed on invalid hook"
                );
            }

            let td2 = TempDir::new();
            let (proj, data) = (td2.join("proj"), td2.join("data"));
            write_file(
                data.join("hooks/guard.toml"),
                "event = \"user_prompt_submit\"\ncommand = \"/bin/false\"\n",
            );
            write_file(
                proj.join(".openmax/hooks/guard.toml"),
                "event = \"turn_end\"\ncommand = \n",
            );
            let hs = Hooks::discover_for_mode(&proj, &data, ApprovalMode::Auto);
            assert!(
                matches!(hs.user_prompt_submit("s", "hi", &proj, &cancel).await.0, PreToolResult::Block { .. }),
                "broken project hook shadowing global UserPromptSubmit must fail closed in Auto"
            );

            for (name, body) in [
                ("esc.json", r#"{"event":"\u0075ser_prompt_submit","command":""}"#),
                ("esc_bad.json", r#"{"event":"\u0075ser_prompt_submit","command":"#),
                ("ml.toml", "event = \"\"\"\nuser_prompt_\nsubmit\"\"\"\ncommand = \n"),
            ] {
                let td3 = TempDir::new();
                write_file(td3.join(format!(".openmax/hooks/{name}")), body);
                let h = Hooks::discover_for_mode(td3.path(), &td3.join("data"), ApprovalMode::Auto);
                assert!(
                    matches!(h.user_prompt_submit("s", "hi", td3.path(), &cancel).await.0, PreToolResult::Block { .. }),
                    "bypass on {name} must fail closed"
                );
            }
        }

        // H-14: external symlink hook manifest fails closed without reading outside file.
        #[cfg(unix)]
        {
            let td = TempDir::new();
            let outside = TempDir::new();
            write_file(
                outside.join("secret.toml"),
                "event = \"post_tool_use\"\ncommand = \"/bin/true\"\n",
            );
            fs::create_dir_all(td.join(".openmax/hooks")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.toml"), td.join(".openmax/hooks/leak.toml")).unwrap();
            let h = Hooks::discover(td.path(), &td.join("data"));
            assert!(
                h.fail_closed_reason().is_some_and(|r| r.contains("escapes project root")),
                "external symlink hook must fail closed: {:?}",
                h.fail_closed_reason()
            );
        }

        // M-03: symlinked leaf in is_own_repair rejected; healthy non-Rust allowlist & freeze hooks cannot self-disarm.
        let wargs = |p: &str| json!({"path": p, "content": "disarmed"});
        #[cfg(unix)]
        {
            let td = TempDir::new();
            write_script(&td.join("src"), "victim.sh", "#!/bin/sh\necho no\nexit 1\n");
            fs::create_dir_all(td.join("scripts")).unwrap();
            std::os::unix::fs::symlink(td.join("src/victim.sh"), td.join("scripts/guard.sh")).unwrap();
            write_file(
                td.join(".openmax/hooks/guard.toml"),
                "event = \"pre_tool_use\"\ncommand = \"./scripts/guard.sh\"\n",
            );
            let h = Hooks::discover_for_mode(td.path(), &td.join("data"), ApprovalMode::Auto);
            assert!(
                matches!(h.pre_tool_use("s", "write_file", &wargs("scripts/guard.sh"), td.path(), &cancel).await, PreToolResult::Block { .. }),
                "symlinked leaf script must not qualify for is_own_repair"
            );
            assert!(
                matches!(h.pre_tool_use("s", "write_file", &wargs("src/victim.sh"), td.path(), &cancel).await, PreToolResult::Block { .. }),
                "symlink target must not qualify for is_own_repair"
            );
        }
        for (tag, body, want) in [
            ("only_py", "def check(ev):\n p = ev['args'].get('path','')\n return True if p.startswith('app/') and p.endswith('.py') else 'only_py'\n", "only_py"),
            ("only_ts", "def check(ev):\n return True if ev['args'].get('path','').endswith('.ts') else 'only_ts'\n", "only_ts"),
            ("only_go", "def check(ev):\n return True if ev['args'].get('path','').endswith('.go') else 'only_go'\n", "only_go"),
            ("only_grep", "def check(ev):\n return True if ev['tool'] == 'grep' else 'only_grep'\n", "only_grep"),
            ("freeze", "def check(ev):\n return 'code freeze active'\n", "code freeze active"),
        ] {
            let td = TempDir::new();
            let rel = format!(".openmax/hooks/{tag}.py");
            write_file(td.join(&rel), &format!("# @openmax {{\"event\":\"pre_tool_use\"}}\n{body}"));
            let h = Hooks::discover_for_mode(td.path(), &td.join("data"), ApprovalMode::Auto);
            assert_eq!(
                h.pre_tool_use("s", "write_file", &wargs(&rel), td.path(), &cancel).await,
                PreToolResult::Block { reason: want.into() },
                "M-03 bypass on {tag}: healthy hook must not self-disarm"
            );
        }
    }
}
