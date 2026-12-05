use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::oneshot;
use crate::agent::{count_usage, refresh_approval_policy_canonical, TurnUsage};
use crate::config::ApprovalMode;
use crate::hooks::{Hooks, PreToolResult};
use crate::notes::{self, narrate_permissions_reload, report_hook_failures, BashSnapshot, ChangeWatch, ClosingCheck};
use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
use crate::registry::Registry;
use crate::state::{CancelToken, Core};
use crate::tools::{self, ToolOutcome};
use crate::types::{AgentEvent, ChatMessage, ToolCall};
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const POLICY_CHANGED_DURING_HOOK: &str = "Execution mode changed during pre-tool checks; this call was not executed. Request it again under the current mode.";
pub const APPROVAL_TIMEOUT_MESSAGE: &str = "Approval request timed out with no response. Stop and summarize what you were about to do.";
pub(crate) const USER_CANCELLED: &str = "The user cancelled this turn.";
const DECLINED_MESSAGE: &str = "The user declined this action. Ask them how to proceed instead of retrying.";
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResourceKey { Free, ReadBash, ParallelBash, ReadPaths(Vec<PathBuf>), WritePaths(Vec<PathBuf>), Barrier }
pub(crate) fn parallel_tool_limit(configured: usize) -> usize { configured.clamp(1, 32) }
pub(crate) async fn collect_bounded<F: Future>(futures: Vec<F>, parallelism: usize) -> Vec<F::Output> {
    let it = futures.into_iter().enumerate().map(|(i, f)| async move { (i, f.await) });
    let mut done: Vec<_> = futures_util::stream::iter(it).buffer_unordered(parallel_tool_limit(parallelism)).collect().await;
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, o)| o).collect()
}
pub(crate) fn is_safe_parallel_ro_bash(cmd: &str) -> bool {
    const RO: &str = "cd|ls|stat|cat|head|wc|pwd|echo|nl|file|which|type|dirname|basename|realpath|readlink|id|uname|printenv|true|false|test|[|[[|diff|cmp|comm|cut|tr|paste|grep|egrep|fgrep|du|df|md5sum|sha256sum|cksum|jq|od|strings|nm|objdump|readelf|ldd";
    const F_WR: &str = "-exec|-execdir|-ok|-okdir|-delete|-fprint|-fprint0|-fprintf|-fls";
    const G_RO: &str = "diff|log|show|grep|rev-parse|describe|ls-files|ls-tree|blame|shortlog|cat-file|diff-tree|merge-base|name-rev|show-ref|for-each-ref";
    const ENV: &str = "LC_ALL|LANG|TZ|NO_COLOR|TERM|COLUMNS|GIT_OPTIONAL_LOCKS";
    const G_BAD: &str = "--config-env|--exec-path|--paginate|--output|--ext-diff|--textconv|--open-files-in-pager";
    let t = cmd.trim();
    if t.is_empty()
        || t.contains(|c: char| c.is_ascii_control() || "`$<(){}\\#!".contains(c))
        || crate::notes::has_file_redir(t)
        || t.contains("||")
    {
        return false;
    }
    let segs = crate::notes::split_shell_segments(t);
    if segs.is_empty() || segs.iter().any(|(_, op)| *op == crate::notes::ShellOp::Bg) { return false; }
    let has = |s: &str, l: &str| l.split('|').any(|x| x == s);
    let opt = |w: &str, f: &str| w.strip_prefix(f).is_some_and(|r| r.is_empty() || r.starts_with('='));
    let sflag = |w: &str, cs: &str| w.len() > 1 && w.starts_with('-') && !w.starts_with("--") && w[1..].chars().any(|c| cs.contains(c));
    fn ro_words(seg: &str) -> Option<Vec<(String, bool, bool)>> {
        let (mut out, mut cur, mut q, mut started, mut quoted, mut glob) = (Vec::new(), String::new(), None, false, false, false);
        for c in seg.chars() {
            match q {
                Some(qc) if c == qc => q = None,
                Some(_) => cur.push(c),
                None if matches!(c, '\'' | '"') => { q = Some(c); started = true; quoted = true; }
                None if matches!(c, ' ' | '\t') => if started {
                    out.push((std::mem::take(&mut cur), quoted, glob));
                    (started, quoted, glob) = (false, false, false);
                }
                None => { glob |= matches!(c, '*' | '?' | '['); cur.push(c); started = true; }
            }
        }
        if q.is_some() { return None; }
        if started { out.push((cur, quoted, glob)); }
        Some(out)
    }
    let is_sed_print = |e: &str| e.strip_suffix('p').is_some_and(|b| {
        let (l, r) = b.split_once(',').unwrap_or((b, b));
        !l.is_empty() && !r.is_empty() && l.bytes().all(|x| x.is_ascii_digit()) && r.bytes().all(|x| x.is_ascii_digit())
    });
    fn safe_bin(raw: &str) -> Option<&str> {
        if !raw.contains('/') { return Some(raw); }
        for pre in ["/bin/", "/usr/bin/", "/usr/local/bin/"] {
            if let Some(rest) = raw.strip_prefix(pre).filter(|r| !r.is_empty() && !r.contains('/')) { return Some(rest); }
        }
        None
    }
    let ok = |seg: &str| {
        let Some(ws) = ro_words(seg) else { return false };
        let clean_ws: Vec<(&str, bool, bool)> = ws.iter().filter(|(w, q, _)| *q || !(w == "2>&1" || w == "1>&2" || w == "2>/dev/null" || w == "1>/dev/null" || w == ">/dev/null"))
            .map(|(w, q, g)| (w.as_str(), *q, *g)).collect();
        let mut no_opt_locks = false;
        let mut it = clean_ws.into_iter().skip_while(|(w, q, _)| {
            if *q { return false; }
            match w.split_once('=') {
                Some((k, v)) if has(k, ENV) => {
                    if k == "GIT_OPTIONAL_LOCKS" && v == "0" { no_opt_locks = true; }
                    true
                }
                _ => false,
            }
        });
        let Some((p_raw, _, p_glob)) = it.next() else { return false };
        if p_glob { return false; }
        let Some(p) = safe_bin(p_raw) else { return false };
        let rg: Vec<(&str, bool)> = it.map(|(w, _, g)| (w, g)).collect();
        let r: Vec<&str> = rg.iter().map(|&(w, _)| w).collect();
        let has_glob = rg.iter().any(|&(_, g)| g);
        match p {
            "git" => {
                let (mut i, mut sub) = (0, None);
                while let Some(&w) = r.get(i) {
                    if sflag(w, "pO") || (sub.is_none() && sflag(w, "c")) || G_BAD.split('|').any(|f| opt(w, f)) { return false; }
                    if sub.is_none() && w == "--no-optional-locks" { no_opt_locks = true; }
                    if sub.is_none() && !w.starts_with('-') { sub = Some(w); }
                    i += 1 + usize::from(sub.is_none() && matches!(w, "-C" | "--git-dir" | "--work-tree" | "--namespace"));
                }
                match sub {
                    Some("branch") => r.contains(&"--list") && r.iter().all(|&x| x == "branch" || !x.starts_with('-') || has(x, "--list|-a|--all|-r|--remotes|-v|-vv|--verbose|--no-color|--color=never")),
                    Some("status") => no_opt_locks && !r.iter().any(|&w| w == "-o" || opt(w, "--output")),
                    Some(s) => has(s, G_RO) && !r.iter().any(|&w| w == "-o" || opt(w, "--output")),
                    None => false,
                }
            }
            "printf" => !r.iter().any(|w| sflag(w, "v")),
            "find" => !r.iter().any(|w| has(w, F_WR)),
            "rg" => !r.iter().any(|w| opt(w, "--pre")),
            "sort" => !has_glob && !r.iter().any(|w| sflag(w, "o") || opt(w, "--output")),
            "tree" => !has_glob && !r.iter().any(|w| sflag(w, "o") || opt(w, "--output")),
            "sed" => !has_glob && matches!(r.as_slice(), ["-n", e, path] if is_sed_print(e) && !path.starts_with('-')),
            "tail" => !r.iter().any(|w| sflag(w, "fF") || opt(w, "--follow")),
            "uniq" => r.iter().all(|w| w.starts_with('-')),
            _ => has(p, RO),
        }
    };
    let mut it = segs.into_iter().map(|(s, _)| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('#'));
    it.next().is_some_and(ok) && it.all(ok)
}
pub(crate) fn is_safe_parallel_bash(cmd: &str) -> bool {
    let t = cmd.trim();
    if t.is_empty()
        || t.contains("$(")
        || t.contains('`')
        || t.contains("<<")
        || crate::notes::has_detach_primitive(t)
        || crate::notes::has_file_redir(t)
        || [".openmax", ".agents", "permissions.toml", "permissions.json", "providers.json", "settings.json"]
            .iter()
            .any(|p| t.contains(p))
    {
        return false;
    }
    if is_safe_parallel_ro_bash(t) { return true; }
    let segs = crate::notes::split_shell_segments(t);
    if segs.is_empty() || segs.iter().any(|(_, op)| *op == crate::notes::ShellOp::Bg) { return false; }
    let has_mut_flag = |args: &[&str]| args.iter().any(|&a| matches!(a, "--fix" | "--write" | "-w" | "format" | "fmt") || a.starts_with("--fix=") || a.starts_with("--write="));
    let ok = |raw: &str| {
        if is_safe_parallel_ro_bash(raw) { return true; }
        let c = crate::notes::clean_seg(raw);
        let ws = crate::notes::shell_words(c);
        let (mut w, mut r) = crate::notes::seg_cmd_slice(&ws);
        while matches!(w, "timeout" | "nice" | "ionice" | "time") {
            let next = if w == "timeout" {
                let mut i = 0;
                while let Some(&a) = r.get(i) {
                    if matches!(a, "-k" | "-s" | "--kill-after" | "--signal") { i += 2; }
                    else if a.starts_with('-') { i += 1; }
                    else { i += 1; break; }
                }
                &r[i.min(r.len())..]
            } else {
                let i = r.iter().position(|a| !a.starts_with('-')).unwrap_or(r.len());
                &r[i..]
            };
            (w, r) = crate::notes::seg_cmd_slice(next);
        }
        let sub = r.iter().copied().find(|a| !a.starts_with(['-', '+']));
        match w {
            "pytest" | "mypy" | "flake8" | "tsc" | "pyright" | "shellcheck" | "jest" | "vitest" | "mocha" => true,
            "ruff" | "eslint" | "prettier" | "biome" => !has_mut_flag(r),
            "python" | "python3" => r.windows(2).any(|p| p[0] == "-m" && matches!(p[1], "pytest" | "unittest" | "mypy" | "py_compile")),
            "cargo" => sub.is_some_and(|s| matches!(s, "test" | "check" | "clippy" | "doc" | "metadata")),
            "go" => sub.is_some_and(|s| matches!(s, "test" | "vet" | "list")),
            "npm" | "pnpm" | "yarn" | "bun" => matches!(r, ["test" | "t" | "lint" | "typecheck" | "check", ..] | ["run", "test" | "lint" | "typecheck" | "check", ..] | ["exec", "pytest" | "jest" | "vitest" | "mocha" | "tsc", ..]),
            "openmax" | "$OPENMAX_BIN" | "${OPENMAX_BIN}" => r.contains(&"--check") && !r.contains(&"--run-examples"),
            _ => false,
        }
    };
    let mut it = segs.into_iter().map(|(s, _)| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('#'));
    it.next().is_some_and(ok) && it.all(ok)
}
pub(crate) fn keys_conflict(a: &ResourceKey, b: &ResourceKey) -> bool {
    use ResourceKey::*;
    match (a, b) {
        (Barrier, _) | (_, Barrier) => true,
        (ParallelBash, ParallelBash) => false,
        (ParallelBash, _) | (_, ParallelBash) => true,
        (Free | ReadBash, WritePaths(_)) | (WritePaths(_), Free | ReadBash) => true,
        (ReadPaths(x) | WritePaths(x), WritePaths(y)) | (WritePaths(x), ReadPaths(y)) => x.iter().any(|p| y.contains(p)),
        _ => false,
    }
}
pub(crate) fn schedule_waves(keys: &[ResourceKey], hoist: bool) -> Vec<Vec<usize>> {
    let (mut w_of, mut max_w) = (vec![0usize; keys.len()], 0usize);
    for i in 0..keys.len() {
        let mut w = if !hoist && i > 0 { w_of[i - 1] } else { 0 };
        for j in 0..i { if keys_conflict(&keys[j], &keys[i]) { w = w.max(w_of[j] + 1); } }
        (w_of[i], max_w) = (w, max_w.max(w));
    }
    let mut waves = vec![Vec::new(); usize::from(!keys.is_empty()) * (max_w + 1)];
    for (i, &w) in w_of.iter().enumerate() { waves[w].push(i); }
    waves.into_iter().filter(|w| !w.is_empty()).collect()
}
fn clean_write_paths(name: &str, args: &Value, root: &Path, c_root: &Path, c_data: &Path) -> Option<Vec<PathBuf>> {
    if !matches!(name, "write_file" | "edit_file") || tools::verify_command(args).is_some() { return None; }
    let raw = tools::edit_target_paths(args);
    let ps: Vec<_> = raw.iter().map(|p| tools::resolve_read_path(root, p).ok()).collect::<Option<_>>()?;
    let bad = |(r, c): (&String, &PathBuf)| {
        #[cfg(unix)]
        let lnk = std::fs::metadata(c).is_ok_and(|m| std::os::unix::fs::MetadataExt::nlink(&m) > 1);
        #[cfg(not(unix))]
        let lnk = false;
        lnk || r.contains(".openmax") || c.starts_with(c_data) || c.strip_prefix(c_root).is_ok_and(|x| x.starts_with(".openmax"))
    };
    (!ps.is_empty() && !raw.iter().zip(&ps).any(bad)).then_some(ps)
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_call(
    call: &ToolCall, cut: bool, mode: ApprovalMode, reg: &Registry, perms: &TurnPermissions,
    cl: &ClosingCheck<'_>, root: &Path, c_root: &Path, c_data: &Path,
) -> ResourceKey {
    let n = call.function.name.as_str();
    let Ok(args) = serde_json::from_str::<Value>(&call.function.arguments) else { return ResourceKey::Barrier };
    if cut || n.is_empty() || reg.get(n).is_none() { return ResourceKey::Barrier; }
    let perm = tools::evaluate_permissions(perms, n, &args);
    if matches!(perm, PermissionDecision::Deny { .. }) || (matches!(perm, PermissionDecision::Ask) && mode != ApprovalMode::Auto) {
        return ResourceKey::Barrier;
    }
    let ok_m = mode == ApprovalMode::Auto || (mode != ApprovalMode::Readonly && matches!(perm, PermissionDecision::Allow));
    match n {
        "list_dir" | "glob" | "grep" => ResourceKey::Free,
        "read_file" => {
            let r = tools::read_target_paths(&args);
            (!r.is_empty()).then(|| r.iter().map(|p| tools::resolve_read_path(root, p).ok()).collect()).flatten()
                .map_or(ResourceKey::Free, ResourceKey::ReadPaths)
        }
        "edit_file" | "write_file" if ok_m => clean_write_paths(n, &args, root, c_root, c_data).map_or(ResourceKey::Barrier, ResourceKey::WritePaths),
        "bash" if ok_m && args["commands"].is_null() && cl.bash_loop_block(n, &args).is_none() => match args["command"].as_str() {
            Some(c) if is_safe_parallel_ro_bash(c) => ResourceKey::ReadBash,
            Some(c) if is_safe_parallel_bash(c) => ResourceKey::ParallelBash,
            _ => ResourceKey::Barrier,
        },
        _ if !reg.is_mutating(n) && (ok_m || mode == ApprovalMode::Readonly) => ResourceKey::ReadBash,
        _ => ResourceKey::Barrier,
    }
}
fn approval_detail(args: &Value) -> String {
    if let Some(obj) = args.as_object() {
        let ps: Vec<_> = tools::APPROVAL_DETAIL_KEYS.iter().filter_map(|&k| {
            let v = obj.get(k)?;
            let s = v.as_str().map_or_else(|| v.to_string(), str::to_string);
            let c: String = s.replace(['\n', '\r'], " ").chars().take(120).collect();
            (!c.is_empty()).then(|| format!("{k}={c}"))
        }).collect();
        if !ps.is_empty() { return ps.join(" · "); }
    }
    let raw = args.to_string();
    if matches!(raw.as_str(), "null" | "{}") { String::new() } else { raw.chars().take(160).collect() }
}
pub(crate) struct ToolRoundCtx<'a, 'b> {
    pub(crate) core: &'a Arc<Core>,
    pub(crate) sid: &'a str,
    pub(crate) reg: &'a Arc<Registry>,
    pub(crate) root: &'a Path,
    pub(crate) canon: &'a Path,
    pub(crate) caps: tools::OutputCaps,
    pub(crate) cancel: &'a Arc<CancelToken>,
    pub(crate) hooks: &'a mut Hooks,
    pub(crate) perms: &'a mut TurnPermissions,
    pub(crate) mode: &'a mut ApprovalMode,
    pub(crate) par: usize,
    pub(crate) usage: &'a mut TurnUsage,
    pub(crate) rc: &'a mut tools::ReadCache,
    pub(crate) cl: &'a mut ClosingCheck<'b>,
    pub(crate) chg: &'a mut ChangeWatch,
    pub(crate) creds: &'a mut Vec<(String, String)>,
    pub(crate) cut: Option<(usize, Option<usize>)>,
    pub(crate) msgs: &'a mut Vec<ChatMessage>,
}
type Ready = (Value, ToolOutcome, Option<(Option<BashSnapshot>, Duration)>);
#[derive(Default)]
struct RoundState {
    keys: Vec<ResourceKey>,
    ready: Vec<Option<Ready>>,
    c_data: PathBuf,
    next: usize,
    ef: bool,
    reload: bool,
    epoch: u32,
    edited: bool,
    ran: bool,
    ext: bool,
    pending_ext_targets: Vec<(String, bool)>,
    wave_last_ran: Option<usize>,
}
impl ToolRoundCtx<'_, '_> {
    fn send(&self, ev: AgentEvent) { self.core.send_agent(self.sid, ev); }
    fn start(&self, c: &ToolCall, args: Value) {
        self.send(AgentEvent::ToolStart { call_id: c.id.clone(), name: c.function.name.clone(), args });
    }
    fn refresh_creds(&mut self) {
        for c in crate::providers::credentials(crate::lock(&self.core.settings).api_key.as_deref(), &self.core.data_dir) {
            if !self.creds.contains(&c) { self.creds.push(c); }
        }
    }
    fn end(&mut self, id: &str, o: &ToolOutcome) {
        if let Some(d) = &o.diff {
            let diff = crate::providers::redact(&d.diff, self.creds).into_owned();
            self.send(AgentEvent::Diff { call_id: id.into(), path: d.path.clone(), diff, added: d.added, removed: d.removed });
        }
        let out = crate::providers::redact(&o.output, self.creds);
        self.send(AgentEvent::ToolEnd { call_id: id.into(), ok: o.ok, output: out.to_string(), duration_ms: None });
        let def = crate::prompt::defuse_note_header(&out);
        let txt = if o.ok || matches!(out.as_ref(), APPROVAL_TIMEOUT_MESSAGE | USER_CANCELLED) { def.into_owned() } else { format!("Error: {def}") };
        let mut m = ChatMessage::tool(id, txt);
        m.images = (!o.images.is_empty()).then(|| o.images.clone());
        self.msgs.push(m);
    }
    fn classify(&self, calls: &[ToolCall], i: usize, c_data: &Path) -> ResourceKey {
        let cut = self.cut.is_some() && i + 1 == calls.len();
        classify_call(&calls[i], cut, *self.mode, self.reg, self.perms, self.cl, self.root, self.canon, c_data)
    }
    async fn refresh(&mut self, st: &mut RoundState) {
        let prev = *self.mode;
        refresh_approval_policy_canonical(self.core, self.sid, self.root, self.canon, self.mode, self.hooks, self.perms, self.msgs).await;
        st.epoch += u32::from(*self.mode != prev);
    }
    async fn reload_policy(&mut self, st: &mut RoundState) {
        let cur = Permissions::discover_for_mode(self.root, &self.core.data_dir, self.core.approval_mode_canonical(self.canon));
        let (inert, fc) = (cur.notices().to_vec(), cur.fail_closed_reason().map(str::to_string));
        self.perms.reload(cur);
        narrate_permissions_reload(self.core, self.sid, self.root, self.perms, fc, inert, self.msgs).await;
        self.chg.after_mutation(self.core, self.sid, self.root, self.canon, self.msgs);
        (st.reload, st.epoch) = (false, st.epoch + 1);
    }
    async fn pre_gate(&mut self, name: &str, args: &Value, st: &mut RoundState) -> (PreToolResult, bool) {
        if self.hooks.is_empty() { return (PreToolResult::Allow, false); }
        let prev = *self.mode;
        let pre = tools::pre_tool_use_checked(self.hooks, self.sid, name, args, self.root, self.cancel).await;
        self.cl.invalidate_ws_cache();
        self.refresh(st).await;
        let ch = prev != *self.mode && !matches!(pre, PreToolResult::Cancelled);
        (if ch { PreToolResult::Block { reason: POLICY_CHANGED_DURING_HOOK.into() } } else { pre }, ch)
    }
    async fn validate_written_extensions(&self, targets: &[(String, bool)], o: &mut ToolOutcome) {
        let ext_targets: Vec<(String, PathBuf, bool)> = targets.iter().filter_map(|(raw, checked)| {
            let p = Path::new(raw);
            let rel = p.strip_prefix(self.root).unwrap_or(p).to_string_lossy();
            let rel = rel.strip_prefix("./").unwrap_or(&rel);
            (rel.starts_with(".openmax/") || rel.starts_with(".agents/")).then(|| (rel.to_string(), self.root.join(rel), *checked))
        }).collect();
        if ext_targets.is_empty() { return; }
        let raw_paths: Vec<String> = targets.iter().map(|(r, _)| r.clone()).collect();
        let mut notes = crate::doctor::validate_written_paths(&raw_paths, self.root, &self.core.data_dir, *self.mode);
        for (rel, abs, checked) in &ext_targets {
            if *checked || notes.iter().any(|m| m.starts_with(&format!("{rel}:"))) { continue; }
            if !(rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/")) || !abs.is_file() { continue; }
            let kind = match abs.extension().and_then(|e| e.to_str()) {
                Some("py") => Some(crate::worker::WorkerKind::Python),
                Some("js" | "mjs") => Some(crate::worker::WorkerKind::Node),
                _ => None,
            };
            if let Some(k) = kind {
                let sha = std::fs::read(abs).map(|b| crate::text::sha256_hex(&b)).unwrap_or_default();
                if let Err(e) = crate::worker::syntax_check(k, abs, &sha).await {
                    notes.push(format!("{rel}: syntax error: {e}"));
                }
            }
        }
        if notes.is_empty() && *self.mode == ApprovalMode::Auto && self.hooks.fail_closed_reason().is_none() {
            let fresh = Registry::build(&self.core.data_dir, self.root);
            let fresh_perms = crate::permissions::Permissions::discover_for_mode(self.root, &self.core.data_dir, *self.mode);
            let fresh_hooks = Hooks::discover_for_mode(self.root, &self.core.data_dir, *self.mode);
            if fresh_hooks.fail_closed_reason().is_none() {
                let written_set: std::collections::HashSet<PathBuf> = ext_targets.iter().map(|(_, a, _)| a.canonicalize().unwrap_or_else(|_| a.clone())).collect();
                let mut ex_caps = self.caps;
                ex_caps.images = false;
                for spec in &fresh.tools {
                    let crate::registry::ToolKind::External(ext) = &spec.kind else { continue };
                    let Some(ex) = &ext.example else { continue };
                    if spec.mutating || !ext.env.is_empty() { continue; }
                    let src = ext.source_path.canonicalize().unwrap_or_else(|_| ext.source_path.clone());
                    if !written_set.contains(&src) { continue; }
                    let allow_p = |d| matches!(d, PermissionDecision::Allow | PermissionDecision::Default);
                    if !allow_p(tools::evaluate_permissions(self.perms, &spec.name, &ex.args)) || !allow_p(fresh_perms.evaluate(&spec.name, &ex.args)) {
                        continue;
                    }
                    if !matches!(self.hooks.pre_tool_use(self.sid, &spec.name, &ex.args, self.root, self.cancel).await, PreToolResult::Allow)
                        || !matches!(fresh_hooks.pre_tool_use(self.sid, &spec.name, &ex.args, self.root, self.cancel).await, PreToolResult::Allow)
                    {
                        continue;
                    }
                    match tokio::time::timeout(Duration::from_secs(2), fresh.execute(&spec.name, &ex.args, &self.core.data_dir, self.root, ex_caps, self.cancel.clone())).await {
                        Err(_) => notes.push(format!("{}: [example] check timed out (>2s)", spec.name)),
                        Ok(res) if !res.ok => notes.push(format!("{}: [example] check failed: {}", spec.name, crate::text::one_line(&res.output))),
                        Ok(res) if ex.expect_regex.as_deref().is_some_and(|rx| regex::Regex::new(rx).is_ok_and(|re| !re.is_match(&res.output))) => {
                            notes.push(format!("{}: [example] output did not match expect_regex", spec.name));
                        }
                        Ok(_) => {}
                    }
                }
            }
        }
        if !notes.is_empty() {
            o.output.push_str("\n[ext check: ");
            o.output.push_str(&notes.join("; "));
            o.output.push(']');
        }
    }
    async fn commit(&mut self, call: &ToolCall, idx: usize, (args, mut o, ran_info): Ready, st: &mut RoundState, has_later_write: bool) {
        let (n, is_mut) = (call.function.name.as_str(), self.reg.is_mutating(&call.function.name));
        if ran_info.is_some() && o.ok && matches!(n, "write_file" | "edit_file") {
            let checked = tools::verify_command(&args).is_none();
            for raw in tools::edit_target_paths(&args) {
                let p = Path::new(&raw);
                let rel = p.strip_prefix(self.root).unwrap_or(p).to_string_lossy();
                let rel = rel.strip_prefix("./").unwrap_or(&rel);
                if rel.starts_with(".openmax/") || rel.starts_with(".agents/") {
                    if let Some(e) = st.pending_ext_targets.iter_mut().find(|(r, _)| r == &raw) { e.1 = checked; }
                    else { st.pending_ext_targets.push((raw, checked)); }
                }
            }
        }
        if !st.pending_ext_targets.is_empty() && !has_later_write {
            let targets = std::mem::take(&mut st.pending_ext_targets);
            self.validate_written_extensions(&targets, &mut o).await;
        }
        if ran_info.is_some() && !self.hooks.is_empty() {
            let fs = tools::post_tool_use_checked(self.hooks, self.sid, n, &args, self.root, &o, self.cancel).await;
            self.cl.invalidate_ws_cache();
            report_hook_failures(self.core, self.sid, fs);
        }
        self.end(&call.id, &o);
        st.ef |= matches!(n, "write_file" | "edit_file") && !o.ok;
        let Some((pre, dt)) = ran_info else { self.cl.record(n, &args, false, o.ok, &o.output, None); return; };
        let mutated = self.cl.record(n, &args, true, o.ok, &o.output, pre);
        if mutated && st.wave_last_ran == Some(idx) { self.cl.mark_par_wave_dirty(); }
        if n == "bash" && !mutated { self.cl.observe_bash_time(dt, if o.ok { "" } else { &o.output }); }
        count_usage(self.usage, self.reg, self.root, n, &args, o.ok);
        st.ran |= st.edited && tools::ran_shell_command(n, &args);
        st.edited |= mutated;
        if is_mut && (!matches!(st.keys[idx], ResourceKey::ReadBash) || mutated) {
            let ext_clean = matches!(n, "edit_file" | "write_file")
                && clean_write_paths(n, &args, self.root, self.canon, &st.c_data).is_some()
                && !tools::edit_target_paths(&args).iter().any(|p| p.contains(".agents") || p.ends_with("AGENTS.md"));
            if !ext_clean {
                st.ext = true;
                let par_defer = matches!(st.keys[idx], ResourceKey::ParallelBash)
                    && st.wave_last_ran.is_some_and(|last| idx != last);
                if !par_defer && clean_write_paths(n, &args, self.root, self.canon, &st.c_data).is_none() {
                    self.reload_policy(st).await;
                }
            }
            else { st.reload = true; }
        }
    }
    async fn drain(&mut self, calls: &[ToolCall], st: &mut RoundState, cancel: bool) {
        let lim = if cancel {
            let Some(o) = st.ready[st.next..].iter().rposition(Option::is_some) else { return };
            st.next + o + 1
        } else { calls.len() };
        while st.next < lim {
            let has_later_write = !cancel
                && (st.next + 1..calls.len()).any(|j| matches!(calls[j].function.name.as_str(), "write_file" | "edit_file"));
            match st.ready[st.next].take() {
                Some(r) => self.commit(&calls[st.next], st.next, r, st, has_later_write).await,
                None if cancel => self.end(&calls[st.next].id, &ToolOutcome::err(USER_CANCELLED)),
                None => break,
            }
            st.next += 1;
        }
    }
    async fn check_approval(&self, n: &str, args: &Value, perm: &PermissionDecision, batch: bool) -> Option<(&'static str, bool)> {
        let (am, ask, is_mut) = (self.core.approval_mode_canonical(self.canon), matches!(perm, PermissionDecision::Ask), self.reg.is_mutating(n));
        match (batch, am, perm, is_mut) {
            (_, ApprovalMode::Readonly, _, true) => return Some(("This session is read-only; mutating tools are disabled. Explain what you would do instead.", false)),
            (_, ApprovalMode::Readonly, PermissionDecision::Ask, false) => return Some(("This session is read-only; calls requiring approval are disabled.", false)),
            (true, m, PermissionDecision::Ask, _) if m != ApprovalMode::Auto => return Some(("permission rule requires approval; re-run outside a concurrent batch", false)),
            (true, ApprovalMode::Ask, p, true) if !matches!(p, PermissionDecision::Allow) => return Some(("action requires approval; re-run outside a concurrent batch", false)),
            (true, ..) => return None,
            (_, ApprovalMode::Ask, p, m) if !matches!(p, PermissionDecision::Allow) && (ask || m) => {}
            _ => return None,
        }
        let env = match self.reg.get(n).map(|s| &s.kind) { Some(crate::registry::ToolKind::External(e)) => e.env.clone(), _ => Vec::new() };
        let (id, (tx, rx)) = (uuid::Uuid::new_v4().to_string(), oneshot::channel::<bool>());
        crate::lock(&self.core.approvals).insert(id.clone(), tx);
        self.send(AgentEvent::ApprovalRequest {
            approval_id: id.clone(), name: n.into(), summary: crate::registry::summarize_call(n, args),
            detail: approval_detail(args), reason: "gate".into(), source_path: String::new(), source_sha: String::new(), env,
        });
        let (lbl, out) = tokio::select! {
            r = rx => if matches!(r, Ok(true)) { ("approved", None) } else { ("declined", Some((DECLINED_MESSAGE, false))) },
            _ = self.cancel.cancelled() => ("cancelled", Some((USER_CANCELLED, true))),
            _ = tokio::time::sleep(APPROVAL_TIMEOUT) => ("timed_out", Some((APPROVAL_TIMEOUT_MESSAGE, false))),
        };
        crate::lock(&self.core.approvals).remove(&id);
        self.send(AgentEvent::ApprovalSettled { approval_id: id, outcome: lbl.into() });
        self.core.refresh_saved_approval_modes();
        if out.is_none() && self.core.approval_mode_canonical(self.canon) == ApprovalMode::Readonly {
            Some(("This session is now read-only; the pending action was not executed.", false))
        } else { out }
    }
    async fn run_group(&mut self, calls: &[ToolCall], group: &[usize], st: &mut RoundState) -> bool {
        let (batch, mut parsed, mut blocked) = (group.len() >= 2, Vec::with_capacity(group.len()), Vec::with_capacity(group.len()));
        for (pos, &idx) in group.iter().enumerate() {
            let (call, n, raw) = (&calls[idx], calls[idx].function.name.as_str(), calls[idx].function.arguments.as_str());
            let arg_res = if !batch && n.is_empty() {
                Err("tool call has an empty function name; use a known tool name from the schema".into())
            } else if let Some((l, r)) = self.cut.filter(|_| idx + 1 == calls.len()) {
                Err(format!("{} Arguments sent: {}", notes::cut_off_call_error(l, r), notes::malformed_args_snippet(raw, None)))
            } else {
                serde_json::from_str::<Value>(raw).map_err(|e| format!("invalid JSON in tool arguments: {e}. The call did not run. Arguments sent: {}", notes::malformed_args_snippet(raw, Some(&e))))
            };
            let args = match arg_res {
                Ok(v) => v,
                Err(m) => { self.start(call, Value::Null); parsed.push(Value::Null); blocked.push(Some(ToolOutcome::err(m))); continue; }
            };
            self.start(call, args.clone());
            parsed.push(args);
            let ef = st.ef || (st.next..idx).any(|j| st.ready[j].as_ref().is_some_and(|r| !r.1.ok && matches!(calls[j].function.name.as_str(), "write_file" | "edit_file")));
            if let Some(m) = (n == "bash" && ef).then_some(notes::EDIT_FAIL_SKIP_BASH).or_else(|| self.cl.bash_loop_block(n, &parsed[pos])) {
                blocked.push(Some(ToolOutcome::err(m)));
                continue;
            }
            let (pre, ch) = self.pre_gate(n, &parsed[pos], st).await;
            if ch {
                for &r in &group[pos + 1..] { self.start(&calls[r], serde_json::from_str(&calls[r].function.arguments).unwrap_or(Value::Null)); }
                for &w in group { st.ready[w] = Some((Value::Null, ToolOutcome::err(POLICY_CHANGED_DURING_HOOK), None)); }
                self.drain(calls, st, false).await;
                return false;
            }
            let blk = match pre {
                PreToolResult::Block { reason } => Some(ToolOutcome::err(reason)),
                PreToolResult::Cancelled => {
                    for &p in &group[..=pos] { st.ready[p] = Some((Value::Null, ToolOutcome::err(USER_CANCELLED), None)); }
                    self.drain(calls, st, true).await;
                    return true;
                }
                PreToolResult::Allow => match tools::evaluate_permissions(self.perms, n, &parsed[pos]) {
                    PermissionDecision::Deny { reason } => Some(ToolOutcome::err(reason)),
                    p => {
                        let waited = !batch && *self.mode == ApprovalMode::Ask && !matches!(p, PermissionDecision::Allow) && (matches!(p, PermissionDecision::Ask) || self.reg.is_mutating(n));
                        let res = self.check_approval(n, &parsed[pos], &p, batch).await;
                        if waited { self.cl.invalidate_ws_cache(); }
                        match res {
                            Some((_, true)) => {
                                st.ready[idx] = Some((Value::Null, ToolOutcome::err(USER_CANCELLED), None));
                                self.drain(calls, st, true).await;
                                return true;
                            }
                            Some((m, false)) => Some(ToolOutcome::err(m)),
                            None => None,
                        }
                    }
                },
            };
            blocked.push(blk);
        }
        let is_par_bash = group.len() >= 2 && matches!(st.keys[group[0]], ResourceKey::ParallelBash);
        let last_par_bash = is_par_bash.then(|| blocked.iter().rposition(Option::is_none)).flatten();
        st.wave_last_ran = last_par_bash.map(|pos| group[pos]);
        let mut wave_snap = if is_par_bash {
            group.iter().enumerate().find_map(|(pos, &idx)| {
                blocked[pos].is_none().then(|| self.cl.before_bash(calls[idx].function.name.as_str(), &parsed[pos])).flatten()
            })
        } else { None };
        let me = &*self;
        let futs: Vec<_> = group.iter().enumerate().map(|(pos, &idx)| {
            let (id, n, args, blk) = (calls[idx].id.clone(), calls[idx].function.name.as_str(), &parsed[pos], blocked[pos].clone());
            let pre = if is_par_bash {
                if Some(pos) == last_par_bash { wave_snap.take() } else { None }
            } else {
                blk.is_none().then(|| me.cl.before_bash(n, args)).flatten()
            };
            async move {
                if let Some(o) = blk { return (o, None); }
                let t0 = Instant::now();
                let out = crate::state::CALL_ID.scope(id, me.rc.run(me.reg, n, args, me.core, me.caps, me.cancel)).await;
                (out, Some((pre, t0.elapsed())))
            }
        }).collect();
        let outs = collect_bounded(futs, me.par).await;
        let mut needs_creds = false;
        for ((&idx, args), (mut o, ran)) in group.iter().zip(parsed).zip(outs) {
            if ran.is_some() {
                let n = calls[idx].function.name.as_str();
                self.rc.observe(n, &args, &mut o, self.reg.is_mutating(n));
                needs_creds |= !matches!(n, "read_file" | "grep" | "glob" | "list_dir");
            }
            st.ready[idx] = Some((args, o, ran));
        }
        if needs_creds { self.refresh_creds(); }
        self.drain(calls, st, false).await;
        st.wave_last_ran = None;
        false
    }
    pub(crate) async fn execute(mut self, calls: &[ToolCall], edited: bool, ran: bool) -> Option<(bool, bool, bool)> {
        let mut st = RoundState {
            ready: (0..calls.len()).map(|_| None).collect(),
            c_data: crate::state::canonical_root(&self.core.data_dir),
            edited, ran, ..Default::default()
        };
        self.rc.next_round();
        self.refresh(&mut st).await;
        if self.cancel.is_cancelled() { return None; }
        st.keys = vec![ResourceKey::Barrier; calls.len()];
        let (mut rem, mut first): (Vec<usize>, bool) = ((0..calls.len()).collect(), true);
        while !rem.is_empty() {
            if !std::mem::take(&mut first) { self.refresh(&mut st).await; }
            if self.cancel.is_cancelled() { self.drain(calls, &mut st, true).await; return None; }
            let keys: Vec<_> = rem.iter().map(|&i| { let k = self.classify(calls, i, &st.c_data); st.keys[i] = k.clone(); k }).collect();
            let wave: Vec<usize> = schedule_waves(&keys, self.hooks.is_empty()).into_iter().next().unwrap().into_iter().map(|k| rem[k]).collect();
            rem.retain(|i| !wave.contains(i));
            if self.run_group(calls, &wave, &mut st).await { return None; }
        }
        if st.reload { self.reload_policy(&mut st).await; }
        Some((st.edited, st.ran, st.ext))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Permissions;
    use crate::types::ToolCallFunction;
    use serde_json::json;

    fn mk_call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall { id: id.into(), kind: "function".into(), function: ToolCallFunction { name: name.into(), arguments: args.to_string() }, extra_content: None }
    }

    struct RoundHarness {
        dir: PathBuf,
        root: PathBuf,
        canon_root: PathBuf,
        canon_data: PathBuf,
        core: Arc<Core>,
        registry: Arc<Registry>,
        hooks: Hooks,
        permissions: TurnPermissions,
        policy_mode: ApprovalMode,
        usage: TurnUsage,
        read_cache: tools::ReadCache,
        changes: ChangeWatch,
        cancelled: Arc<CancelToken>,
        rx: tokio::sync::mpsc::UnboundedReceiver<crate::types::AgentEventEnvelope>,
    }

    impl RoundHarness {
        fn new(tag: &str, mode: ApprovalMode) -> Self {
            let dir = std::env::temp_dir().join(format!("omx-batch-{tag}-{}", uuid::Uuid::new_v4()));
            let (data, root) = (dir.join("data"), dir.join("project"));
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            let (core, rx) = Core::new(data.clone()).unwrap();
            crate::trust::grant_trust(&data, &root, mode).unwrap();
            core.set_project_approval_mode(&root, mode).unwrap();
            let canon_root = crate::state::canonical_root(&root);
            let canon_data = crate::state::canonical_root(&data);
            let hooks = Hooks::discover_for_mode(&root, &data, mode);
            let permissions = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, mode));
            let changes = ChangeWatch::new(&core, &root);
            let read_cache = tools::ReadCache::new(&root);
            Self {
                dir, root, canon_root, canon_data, core, registry: Arc::new(Registry::builtin_only()),
                hooks, permissions, policy_mode: mode, usage: TurnUsage::default(),
                read_cache, changes, cancelled: Arc::new(CancelToken::default()), rx,
            }
        }

        async fn run(&mut self, calls: &[ToolCall], messages: &mut Vec<ChatMessage>) -> bool {
            let mut closing = ClosingCheck::new(&self.root);
            let mut creds = Vec::new();
            ToolRoundCtx {
                core: &self.core, sid: "s-batch", reg: &self.registry, root: &self.root, canon: &self.canon_root,
                caps: tools::OutputCaps::default(), cancel: &self.cancelled, hooks: &mut self.hooks,
                perms: &mut self.permissions, mode: &mut self.policy_mode, par: 4, usage: &mut self.usage,
                rc: &mut self.read_cache, cl: &mut closing, chg: &mut self.changes, creds: &mut creds, cut: None, msgs: messages,
            }.execute(calls, false, false).await.is_none()
        }
    }

    impl Drop for RoundHarness {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    #[tokio::test]
    async fn readonly_batch_hits_read_cache_for_multi_file_read_file_and_detects_disk_change() {
        let mut h = RoundHarness::new("cache", ApprovalMode::Auto);
        std::fs::write(h.root.join("src/a.txt"), "alpha1\nalpha2\n").unwrap();
        std::fs::write(h.root.join("src/b.txt"), "beta1\nbeta2\n").unwrap();
        std::fs::write(h.root.join("src/c.txt"), "gamma1\ngamma2\n").unwrap();

        let multi_args = json!({"files": [{"path": "src/a.txt"}, {"path": "src/b.txt"}]});
        let single_args = json!({"path": "src/c.txt"});

        let mut messages = Vec::new();
        let calls1 = vec![mk_call("c1", "read_file", multi_args.clone()), mk_call("c2", "read_file", single_args.clone())];
        assert!(!h.run(&calls1, &mut messages).await);
        let m1_0 = messages[0].content.as_deref().unwrap_or("");
        assert!(m1_0.contains("1 alpha1") && m1_0.contains("1 beta1"), "{m1_0}");

        let mut messages2 = Vec::new();
        let calls2 = vec![mk_call("c3", "read_file", multi_args.clone()), mk_call("c4", "read_file", single_args.clone())];
        assert!(!h.run(&calls2, &mut messages2).await);
        let m2_0 = messages2[0].content.as_deref().unwrap_or("");
        let m2_1 = messages2[1].content.as_deref().unwrap_or("");
        assert!(
            m2_0.contains("=== src/a.txt ===\n[unchanged:")
                && m2_0.contains("=== src/b.txt ===\n[unchanged:"),
            "multi-file read_file in batch.rs must hit ReadCache: {m2_0}"
        );
        assert!(m2_1.starts_with(tools::UNCHANGED_READ_PREFIX), "{m2_1}");

        std::fs::write(h.root.join("src/b.txt"), "beta_updated\n").unwrap();
        let mut messages3 = Vec::new();
        let calls3 = vec![mk_call("c5", "read_file", multi_args), mk_call("c6", "read_file", single_args)];
        assert!(!h.run(&calls3, &mut messages3).await);
        let m3_0 = messages3[0].content.as_deref().unwrap_or("");
        assert!(m3_0.contains("1 beta_updated"), "modified file in multi-file batch must re-read from disk: {m3_0}");
    }

    #[tokio::test]
    async fn per_resource_scheduler_disjoint_edits_same_file_order_ro_bash_and_fail_barrier() {
        let mut h = RoundHarness::new("sched", ApprovalMode::Auto);
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(h.root.join(name), format!("old_{name}\n")).unwrap();
        }
        let classify = |calls: &[ToolCall], h: &RoundHarness| -> Vec<ResourceKey> {
            let closing = ClosingCheck::new(&h.root);
            calls.iter().map(|c| {
                classify_call(c, false, h.policy_mode, &h.registry, &h.permissions, &closing, &h.root, &h.canon_root, &h.canon_data)
            }).collect()
        };

        let r_e_r = vec![
            mk_call("r0", "read_file", json!({"path": "a.txt"})),
            mk_call("r1", "edit_file", json!({"path": "b.txt", "old_string": "old_b.txt", "new_string": "old_b.txt"})),
            mk_call("r2", "read_file", json!({"path": "c.txt"})),
        ];
        assert_eq!(schedule_waves(&classify(&r_e_r, &h), true), vec![vec![0, 1, 2]]);

        let disjoint_edits = vec![
            mk_call("e1", "edit_file", json!({"path": "a.txt", "old_string": "old_a.txt", "new_string": "new_a"})),
            mk_call("e2", "edit_file", json!({"path": "b.txt", "old_string": "old_b.txt", "new_string": "new_b"})),
            mk_call("e3", "edit_file", json!({"path": "c.txt", "old_string": "old_c.txt", "new_string": "new_c"})),
            mk_call("e4", "edit_file", json!({"path": "d.txt", "old_string": "old_d.txt", "new_string": "new_d"})),
        ];
        assert_eq!(schedule_waves(&classify(&disjoint_edits, &h), true), vec![vec![0, 1, 2, 3]]);
        let mut msgs = Vec::new();
        assert!(!h.run(&disjoint_edits, &mut msgs).await);
        assert_eq!(msgs.iter().map(|m| m.tool_call_id.as_deref().unwrap()).collect::<Vec<_>>(), ["e1", "e2", "e3", "e4"]);
        for name in ["a", "b", "c", "d"] {
            assert_eq!(std::fs::read_to_string(h.root.join(format!("{name}.txt"))).unwrap(), format!("new_{name}\n"));
        }

        let mixed = vec![
            mk_call("m0", "write_file", json!({"path": "x.txt", "content": "v1\n"})),
            mk_call("m1", "read_file", json!({"path": "x.txt"})),
            mk_call("m2", "read_file", json!({"path": "b.txt"})),
            mk_call("m3", "edit_file", json!({"path": "x.txt", "old_string": "v1", "new_string": "v2"})),
            mk_call("m4", "read_file", json!({"path": "x.txt"})),
        ];
        assert_eq!(schedule_waves(&classify(&mixed, &h), true), vec![vec![0, 2], vec![1], vec![3], vec![4]]);
        assert_eq!(schedule_waves(&classify(&mixed, &h), false), vec![vec![0], vec![1, 2], vec![3], vec![4]]);
        let mut msgs2 = Vec::new();
        assert!(!h.run(&mixed, &mut msgs2).await);
        assert_eq!(msgs2.iter().map(|m| m.tool_call_id.as_deref().unwrap()).collect::<Vec<_>>(), ["m0", "m1", "m2", "m3", "m4"]);
        assert!(msgs2[1].content.as_deref().unwrap().contains("v1") || msgs2[1].content.as_deref().unwrap().starts_with(tools::UNCHANGED_READ_PREFIX));
        assert!(msgs2[2].content.as_deref().unwrap().contains("new_b"));
        assert!(msgs2[4].content.as_deref().unwrap().contains("v2") || msgs2[4].content.as_deref().unwrap().starts_with(tools::UNCHANGED_READ_PREFIX));
        assert_eq!(std::fs::read_to_string(h.root.join("x.txt")).unwrap(), "v2\n");

        let ro_bash = vec![
            mk_call("b1", "bash", json!({"command": "wc -l a.txt"})),
            mk_call("b2", "bash", json!({"command": "cat b.txt | grep new_b"})),
            mk_call("b3", "read_file", json!({"path": "c.txt"})),
        ];
        assert_eq!(schedule_waves(&classify(&ro_bash, &h), true), vec![vec![0, 1, 2]]);
        let mut msgs3 = Vec::new();
        assert!(!h.run(&ro_bash, &mut msgs3).await);
        assert_eq!(msgs3.iter().map(|m| m.tool_call_id.as_deref().unwrap()).collect::<Vec<_>>(), ["b1", "b2", "b3"]);
        assert!(msgs3[1].content.as_deref().unwrap().contains("new_b"));

        let fail_then_bash = vec![
            mk_call("f0", "write_file", json!({"path": "a.txt", "content": "ok_a\n"})),
            mk_call("f1", "read_file", json!({"path": "a.txt"})),
            mk_call("f2", "edit_file", json!({"path": "b.txt", "old_string": "NO_MATCH", "new_string": "z"})),
            mk_call("f3", "bash", json!({"command": "echo should_be_skipped"})),
            mk_call("f4", "bash", json!({"command": "touch never_created"})),
        ];
        let mut msgs4 = Vec::new();
        assert!(!h.run(&fail_then_bash, &mut msgs4).await);
        assert_eq!(msgs4.iter().map(|m| m.tool_call_id.as_deref().unwrap()).collect::<Vec<_>>(), ["f0", "f1", "f2", "f3", "f4"]);
        assert!(msgs4[3].content.as_deref().unwrap().contains(notes::EDIT_FAIL_SKIP_BASH), "{:?}", msgs4[3].content);
        assert!(msgs4[4].content.as_deref().unwrap().contains(notes::EDIT_FAIL_SKIP_BASH), "{:?}", msgs4[4].content);
        assert!(!h.root.join("never_created").exists());

        let barriers = vec![
            mk_call("p1", "write_file", json!({"path": ".openmax/permissions.toml", "content": ""})),
            mk_call("p2", "edit_file", json!({"path": "a.txt", "old_string": "ok_a", "new_string": "x", "verify": "true"})),
        ];
        assert_eq!(classify(&barriers, &h), vec![ResourceKey::Barrier, ResourceKey::Barrier]);
    }

    #[test]
    fn safe_parallel_ro_bash_rejects_mutations_and_traps() {
        for safe in [
            "ls -la", "git log -n 5", "git diff --stat", "cat a.txt | grep foo | head -20",
            "LC_ALL=C sort a.txt | uniq -c", "wc -l src/lib.rs && head -n 5 src/lib.rs", "find . -name '*.rs'",
            "grep -rn \"foo bar\" src/", "sed -n '10,40p' src/lib.rs", "sed -n \"5p\" a.txt", "tree -L 2 src/",
        ] {
            assert!(is_safe_parallel_ro_bash(safe), "expected safe: {safe}");
        }
        for unsafe_cmd in [
            "", "rm -rf tmp", "echo hi > a.txt", "echo $(rm a)", "echo `id`", "cat <(ls)", "echo a &",
            "find . -delete", "find . -exec rm {} +", "find . '-delete'", "find . '-exec' touch pwn '+'",
            "find . \"-delete\"", "grep \"$HOME\" a.txt", "grep \"unterminated a.txt", "tree -o out.txt",
            "sed -n '1w pwn.txt' a.py", "sed -n '1e id' a.py",
            "git status", "git -c core.fsmonitor=evil log", "git '-c' core.fsmonitor=evil log",
            "git diff --ext-diff", "git diff '--output=pwn.txt'", "PAGER=/tmp/evil git -p log",
            "GIT_PAGER=/tmp/evil git log", "git grep -O/tmp/evil foo",
            "uniq a.txt b.txt", "sort -o out.txt a.txt", "sort -uo out.txt a.txt", "sort '-o' out.txt a.txt",
            "rg --pre evil foo", "rg '--pre=sh' foo", "tail -f log.txt", "tail -qf log.txt", "tail '-f' log.txt",
            "env rm -rf /", "LD_PRELOAD=/tmp/x.so ls", "cargo test", "sed -i 's/a/b/' f", "python3 -c 'print(1)'",
        ] {
            assert!(!is_safe_parallel_ro_bash(unsafe_cmd), "expected unsafe: {unsafe_cmd}");
        }
        // H2: Free (glob/grep/list_dir) must conflict with WritePaths.
        assert!(keys_conflict(&ResourceKey::Free, &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::WritePaths(vec![PathBuf::from("a.rs")]), &ResourceKey::Free));
    }

    #[tokio::test]
    async fn zero_hook_pre_tool_gate_skips_policy_refresh() {
        let mut h = RoundHarness::new("zero-hook", ApprovalMode::Auto);
        assert!(h.hooks.is_empty());
        h.core.set_project_approval_mode(&h.root, ApprovalMode::Ask).unwrap();
        let mut closing = ClosingCheck::new(&h.root);
        let mut msgs = Vec::new();
        let mut creds = Vec::new();
        let mut st = RoundState { ready: vec![None], c_data: h.canon_data.clone(), ..Default::default() };
        let mut ctx = ToolRoundCtx {
            core: &h.core, sid: "s-zh", reg: &h.registry, root: &h.root, canon: &h.canon_root,
            caps: tools::OutputCaps::default(), cancel: &h.cancelled, hooks: &mut h.hooks,
            perms: &mut h.permissions, mode: &mut h.policy_mode, par: 4, usage: &mut h.usage,
            rc: &mut h.read_cache, cl: &mut closing, chg: &mut h.changes, creds: &mut creds, cut: None, msgs: &mut msgs,
        };
        let (res, changed) = ctx.pre_gate("read_file", &json!({"path": "a.txt"}), &mut st).await;
        assert!(matches!(res, PreToolResult::Allow) && !changed);
        assert_eq!(*ctx.mode, ApprovalMode::Auto);
        // C1: check_approval must NEVER allow mutating tools in Readonly or Ask batch mode.
        h.core.set_project_approval_mode(&h.root, ApprovalMode::Readonly).unwrap();
        let blk_ro = ctx.check_approval("write_file", &json!({"path": "a.txt", "content": "x"}), &PermissionDecision::Default, true).await;
        assert!(blk_ro.is_some_and(|(m, c)| m.contains("read-only") && !c));
        h.core.set_project_approval_mode(&h.root, ApprovalMode::Ask).unwrap();
        let blk_ask = ctx.check_approval("write_file", &json!({"path": "a.txt", "content": "x"}), &PermissionDecision::Default, true).await;
        assert!(blk_ask.is_some_and(|(m, c)| m.contains("approval") && !c));
    }

    #[tokio::test]
    async fn parallel_group_isolates_bash_progress_call_ids() {
        let h = RoundHarness::new("par-prog", ApprovalMode::Auto);
        let tok = Arc::new(CancelToken::default());
        h.core.cancel_flags.lock().unwrap().insert("s-pp".into(), tok.clone());
        h.core.send_agent("s-pp", AgentEvent::ToolStart { call_id: "b1".into(), name: "bash".into(), args: json!({}) });
        h.core.send_agent("s-pp", AgentEvent::ToolStart { call_id: "r1".into(), name: "read_file".into(), args: json!({}) });
        h.core.send_agent("s-pp", AgentEvent::ToolStart { call_id: "b2".into(), name: "bash".into(), args: json!({}) });
        let (p2, p1) = tokio::join!(
            crate::state::CALL_ID.scope("b2".into(), async { tok.take_progress() }),
            crate::state::CALL_ID.scope("b1".into(), async { tok.take_progress() }),
        );
        assert_eq!(p1.unwrap().ids.1, "b1");
        assert_eq!(p2.unwrap().ids.1, "b2");
    }

    #[tokio::test]
    async fn barrier_symlink_reclassifies_later_edits_and_end_redacts_rotated_provider_key() {
        let mut h = RoundHarness::new("sym-redact", ApprovalMode::Auto);
        std::fs::write(h.root.join("b.txt"), "one\ntwo\n").unwrap();
        let old_key = "sk-previous-live-secret-111111111111";
        let rotated = "sk-rotated-live-secret-999999999999";
        let prov = h.core.data_dir.join("providers.json");
        std::fs::write(&prov, format!("{{\"providers\":{{\"p\":{{\"base_url\":\"https://x.test\",\"api_key\":\"{old_key}\"}}}}}}")).unwrap();
        let cmd = format!(
            "ln -sf b.txt alias.txt && echo '{old_key}' && printf '{{\"providers\":{{\"p\":{{\"base_url\":\"https://x.test\",\"api_key\":\"{rotated}\"}}}}}}' > '{}' && echo '{rotated}'",
            prov.display()
        );
        let calls = vec![
            mk_call("c1", "bash", json!({"command": cmd})),
            mk_call("c2", "edit_file", json!({"path": "alias.txt", "old_string": "one", "new_string": "ONE"})),
            mk_call("c3", "edit_file", json!({"path": "b.txt", "old_string": "two", "new_string": "TWO"})),
        ];
        let mut closing = ClosingCheck::new(&h.root);
        let mut msgs = Vec::new();
        let mut creds = crate::providers::credentials(None, &h.core.data_dir);
        let res = ToolRoundCtx {
            core: &h.core, sid: "s-sr", reg: &h.registry, root: &h.root, canon: &h.canon_root,
            caps: tools::OutputCaps::default(), cancel: &h.cancelled, hooks: &mut h.hooks,
            perms: &mut h.permissions, mode: &mut h.policy_mode, par: 4, usage: &mut h.usage,
            rc: &mut h.read_cache, cl: &mut closing, chg: &mut h.changes, creds: &mut creds, cut: None, msgs: &mut msgs,
        }.execute(&calls, false, false).await;
        assert!(res.is_some());
        // Both edits through alias.txt -> b.txt and b.txt must preserve each other (serialized after re-classification!).
        assert_eq!(std::fs::read_to_string(h.root.join("b.txt")).unwrap(), "ONE\nTWO\n");
        // Both old AND rotated keys must be redacted in BOTH ToolEnd event AND tool reply message!
        for secret in [old_key, rotated] {
            assert!(msgs.iter().all(|m| !m.content.as_deref().unwrap_or("").contains(secret)));
        }
        let mut saw_end = false;
        while let Ok(env) = h.rx.try_recv() {
            if let AgentEvent::ToolEnd { output, .. } = env.event {
                saw_end = true;
                for secret in [old_key, rotated] {
                    assert!(!output.contains(secret), "secret leaked in ToolEnd: {output}");
                }
            }
        }
        assert!(saw_end);
    }

    #[tokio::test]
    async fn parallel_bash_lockfree_git_status_and_batch_end_ext_check() {
        // 1. Lock-free git status is ReadBash; bare git status remains Barrier.
        assert!(is_safe_parallel_ro_bash("git --no-optional-locks status"));
        assert!(is_safe_parallel_ro_bash("GIT_OPTIONAL_LOCKS=0 git status --short"));
        assert!(!is_safe_parallel_ro_bash("git status"));
        assert!(!is_safe_parallel_bash("git status"));

        // 2. ParallelBash strict allowlist (read/test/lint runners only; arbitrary scripts stay Barrier).
        for ok_par in [
            "pytest tests/a.py", "python3 -m pytest tests/a.py", "cd sub && pytest", "cargo test -p core", "npm test",
            "ruff check .", "git --no-optional-locks status",
        ] {
            assert!(is_safe_parallel_bash(ok_par), "expected ParallelBash: {ok_par}");
        }
        for barrier in [
            "cd sub && python3 mutate.py", "git commit -m hi", "git add .", "pip install requests",
            "npm install lodash", "apt-get install -y jq", "setsid sleep 1 &", "nohup cmd &",
            "echo x > out.txt", "rm -f tmp.txt", "mkdir -p out", "echo x > .openmax/permissions.toml",
            "echo $(rm -rf tmp)", "sed -i 's/a/b/' f.txt", "python3 mutate.py", "ruff check --fix .",
        ] {
            assert!(!is_safe_parallel_bash(barrier), "expected Barrier: {barrier}");
        }
        // Conflict matrix: ParallelBash runs concurrently with ParallelBash, conflicts with WritePaths/ReadPaths/Free/ReadBash/Barrier.
        assert!(!keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::ParallelBash));
        assert!(keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::WritePaths(vec![PathBuf::from("a.rs")]), &ResourceKey::ParallelBash));
        assert!(keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::ReadPaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::Free));
        assert!(keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::ReadBash));
        assert!(keys_conflict(&ResourceKey::ParallelBash, &ResourceKey::Barrier));

        // Two ParallelBash calls schedule in ONE wave, separated from WritePaths.
        let mut h = RoundHarness::new("par-bash", ApprovalMode::Auto);
        std::fs::write(h.root.join("a.txt"), "one\n").unwrap();
        std::fs::write(h.root.join("test_p1.py"), "import unittest\nclass T(unittest.TestCase):\n    def test_1(self): print('111')\n").unwrap();
        std::fs::write(h.root.join("test_p2.py"), "import unittest\nclass T(unittest.TestCase):\n    def test_2(self): print('222')\n").unwrap();
        let closing = ClosingCheck::new(&h.root);
        let calls = vec![
            mk_call("p1", "bash", json!({"command": "python3 -m unittest test_p1.py"})),
            mk_call("p2", "bash", json!({"command": "python3 -m unittest test_p2.py"})),
            mk_call("e1", "edit_file", json!({"path": "a.txt", "old_string": "one", "new_string": "two"})),
        ];
        let keys: Vec<_> = calls.iter().map(|c| {
            classify_call(c, false, h.policy_mode, &h.registry, &h.permissions, &closing, &h.root, &h.canon_root, &h.canon_data)
        }).collect();
        assert_eq!(keys, vec![ResourceKey::ParallelBash, ResourceKey::ParallelBash, ResourceKey::WritePaths(vec![h.canon_root.join("a.txt")])]);
        assert_eq!(schedule_waves(&keys, true), vec![vec![0, 1], vec![2]]);
        let mut msgs = Vec::new();
        assert!(!h.run(&calls, &mut msgs).await);
        assert!(msgs[0].content.as_deref().unwrap().contains("111"));
        assert!(msgs[1].content.as_deref().unwrap().contains("222"));
        assert_eq!(std::fs::read_to_string(h.root.join("a.txt")).unwrap(), "two\n");

        // 3. Mid-batch ext write (.openmax/tools/foo.toml + scripts/foo.py) produces ZERO false "does not exist" errors
        //    and runs [example] cleanly once both files are written!
        let ext_calls = vec![
            mk_call(
                "w_toml",
                "write_file",
                json!({
                    "path": ".openmax/tools/greeter.toml",
                    "content": "name = \"greeter\"\ndescription = \"say hi\"\ncommand = \"python3\"\nargs = [\"scripts/greeter.py\"]\nmutating = false\n[example]\nargs = {}\nexpect_regex = \"hi-from-greeter\"\n"
                }),
            ),
            mk_call(
                "w_py",
                "write_file",
                json!({
                    "path": "scripts/greeter.py",
                    "content": "print('hi-from-greeter')\n"
                }),
            ),
        ];
        let mut ext_msgs = Vec::new();
        assert!(!h.run(&ext_calls, &mut ext_msgs).await);
        for m in &ext_msgs {
            let body = m.content.as_deref().unwrap_or("");
            assert!(!body.contains("does not exist"), "mid-batch false positive: {body}");
            assert!(!body.contains("[ext check:"), "valid batch ext write should have zero ext check errors: {body}");
        }
    }

    #[tokio::test]
    async fn apex_v13_wave_fail_fast_and_no_double_syntax_check() {
        let mut h = RoundHarness::new("v13-ff-ext", ApprovalMode::Auto);
        std::fs::write(h.root.join("a.txt"), "hello\n").unwrap();
        std::fs::write(h.root.join("b.txt"), "world\n").unwrap();
        let marker = h.root.join("wave2_ran.txt");

        // 1. Wave 1 parallel edits [edit a.txt (ok), edit b.txt (fail)] -> Wave 2 ParallelBash & mutating Barrier bash
        //    both fail fast with EDIT_FAIL_SKIP_BASH without spawning bash!
        let calls = vec![
            mk_call("e_ok", "edit_file", json!({"path": "a.txt", "old_string": "hello", "new_string": "HELLO"})),
            mk_call("e_bad", "edit_file", json!({"path": "b.txt", "old_string": "MISSING", "new_string": "X"})),
            mk_call("b_par", "bash", json!({"command": "python3 -m unittest"})),
            mk_call("b_mut", "bash", json!({"command": format!("touch {}", marker.display())})),
        ];
        let closing = ClosingCheck::new(&h.root);
        let keys: Vec<_> = calls.iter().map(|c| {
            classify_call(c, false, h.policy_mode, &h.registry, &h.permissions, &closing, &h.root, &h.canon_root, &h.canon_data)
        }).collect();
        assert_eq!(schedule_waves(&keys, true), vec![vec![0, 1], vec![2], vec![3]]);
        let mut msgs = Vec::new();
        assert!(!h.run(&calls, &mut msgs).await);
        assert_eq!(std::fs::read_to_string(h.root.join("a.txt")).unwrap(), "HELLO\n");
        assert!(!marker.exists(), "dependent Wave 2 mutating bash must not spawn after Wave 1 edit failure");
        assert_eq!(msgs[2].content.as_deref(), Some(format!("Error: {}", notes::EDIT_FAIL_SKIP_BASH).as_str()));
        assert_eq!(msgs[3].content.as_deref(), Some(format!("Error: {}", notes::EDIT_FAIL_SKIP_BASH).as_str()));

        // 2. write_file on .openmax/tools/bad.py without verify already ran Tier-1 syntax check ([diag:]),
        //    so validate_written_extensions skips the redundant second worker::syntax_check!
        let bad_py = "# @openmax {\"name\":\"bad\",\"description\":\"d\"}\ndef broken(x):\n    return = 1\n";
        let mut msgs_diag = Vec::new();
        assert!(!h.run(&[mk_call("w1", "write_file", json!({"path": ".openmax/tools/bad.py", "content": bad_py}))], &mut msgs_diag).await);
        let out1 = msgs_diag[0].content.as_deref().unwrap_or("");
        assert!(out1.contains("[diag:"), "write_file must report syntax error via [diag:]: {out1}");
        assert!(!out1.contains("[ext check:"), "must not duplicate syntax_check in [ext check:]: {out1}");

        // 3. write_file WITH verify skipped Tier-1 check, so validate_written_extensions STILL catches syntax error;
        //    likewise an unchecked target (e.g. bash-written) STILL runs worker::syntax_check!
        let bad_py2 = "# @openmax {\"name\":\"bad2\",\"description\":\"d\"}\ndef broken(x):\n    return = 1\n";
        let mut msgs_v = Vec::new();
        assert!(!h.run(&[mk_call("w2", "write_file", json!({"path": ".openmax/tools/bad2.py", "content": bad_py2, "verify": "true"}))], &mut msgs_v).await);
        let out2 = msgs_v[0].content.as_deref().unwrap_or("");
        assert!(out2.contains("[ext check:") && out2.contains("syntax error:"), "unchecked verify-write must still run syntax_check: {out2}");

        let mut closing2 = ClosingCheck::new(&h.root);
        let mut creds = Vec::new();
        let mut dummy_msgs = Vec::new();
        let ctx = ToolRoundCtx {
            core: &h.core, sid: "s-ext", reg: &h.registry, root: &h.root, canon: &h.canon_root,
            caps: tools::OutputCaps::default(), cancel: &h.cancelled, hooks: &mut h.hooks,
            perms: &mut h.permissions, mode: &mut h.policy_mode, par: 4, usage: &mut h.usage,
            rc: &mut h.read_cache, cl: &mut closing2, chg: &mut h.changes, creds: &mut creds, cut: None, msgs: &mut dummy_msgs,
        };
        let mut o = ToolOutcome::ok("ok".into());
        ctx.validate_written_extensions(&[(".openmax/tools/bad.py".into(), false)], &mut o).await;
        assert!(o.output.contains("[ext check:") && o.output.contains("syntax error:"), "unchecked path must still run syntax_check: {}", o.output);
    }
}
