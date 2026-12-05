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
use crate::notes::{self, has_tok, narrate_permissions_reload, report_hook_failures, shell_words, BashSnapshot, ChangeWatch, ClosingCheck};
use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
use crate::registry::{self, Registry};
use crate::state::{CancelToken, Core};
use crate::text::one_line;
use crate::tools::{self, ToolOutcome};
use crate::types::{AgentEvent, ChatMessage, ToolCall};
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const POLICY_CHANGED_DURING_HOOK: &str = "Execution mode changed during pre-tool checks; this call was not executed. Request it again under the current mode.";
pub const APPROVAL_TIMEOUT_MESSAGE: &str = "Approval request timed out with no response. Stop and summarize what you were about to do.";
pub(crate) const USER_CANCELLED: &str = "The user cancelled this turn.";
const DECLINED_MESSAGE: &str = "The user declined this action. Ask them how to proceed instead of retrying.";
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResourceKey { Free, ReadBash, ReadCheckBash, TestBash, ReadPaths(Vec<PathBuf>), WritePaths(Vec<PathBuf>), Barrier }
pub(crate) fn parallel_tool_limit(configured: usize) -> usize { configured.clamp(1, 32) }
pub(crate) async fn collect_bounded<F: Future>(futures: Vec<F>, parallelism: usize) -> Vec<F::Output> {
    let it = futures.into_iter().enumerate().map(|(i, f)| async move { (i, f.await) });
    let mut done: Vec<_> = futures_util::stream::iter(it).buffer_unordered(parallel_tool_limit(parallelism)).collect().await;
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, o)| o).collect()
}
fn clean_segs(t: &str) -> Option<Vec<&str>> {
    let segs = notes::split_shell_segments(t);
    if segs.is_empty() || segs.iter().any(|(_, op)| *op == notes::ShellOp::Bg) { return None; }
    let out: Vec<_> = segs.into_iter().map(|(s, _)| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('#')).collect();
    (!out.is_empty()).then_some(out)
}
fn ro_seg_ok(seg: &str) -> bool {
    const RO: &str = "cd|ls|stat|cat|head|wc|pwd|echo|nl|file|which|type|dirname|basename|realpath|readlink|id|uname|printenv|true|false|test|[|[[|diff|cmp|comm|cut|tr|paste|grep|egrep|fgrep|du|df|md5sum|sha256sum|cksum|jq|od|strings|nm|objdump|readelf|ldd";
    const F_WR: &str = "-exec|-execdir|-ok|-okdir|-delete|-fprint|-fprint0|-fprintf|-fls";
    const G_RO: &str = "diff|log|show|grep|rev-parse|describe|ls-files|ls-tree|blame|shortlog|cat-file|diff-tree|merge-base|name-rev|show-ref|for-each-ref";
    const ENV: &str = "LC_ALL|LANG|TZ|NO_COLOR|TERM|COLUMNS|GIT_OPTIONAL_LOCKS";
    const G_BAD: &str = "--config-env|--exec-path|--paginate|--output|--ext-diff|--textconv|--open-files-in-pager";
    const REDIR: &str = "2>&1|1>&2|2>/dev/null|1>/dev/null|>/dev/null";
    let opt = |w: &str, f: &str| w.strip_prefix(f).is_some_and(|r| r.is_empty() || r.starts_with('='));
    let sflag = |w: &str, cs: &str| w.starts_with('-') && !w.starts_with("--") && w[1..].chars().any(|c| cs.contains(c));
    let mut ws = Vec::new();
    for raw in shell_words(seg) {
        let mut s = String::with_capacity(raw.len());
        let (mut q, mut qd, mut g) = (None, false, false);
        for c in raw.chars() {
            match q {
                Some(qc) if c == qc => q = None,
                Some(_) => s.push(c),
                None if matches!(c, '\'' | '"') => { q = Some(c); qd = true; }
                None => { g |= matches!(c, '*' | '?' | '['); s.push(c); }
            }
        }
        if q.is_some() { return false; }
        if qd || !has_tok(REDIR, &s) { ws.push((s, qd, g)); }
    }
    let mut no_locks = false;
    let mut pos = 0;
    while let Some((w, false, _)) = ws.get(pos) {
        let Some((k, v)) = w.split_once('=').filter(|(k, _)| has_tok(ENV, k)) else { break };
        no_locks |= k == "GIT_OPTIONAL_LOCKS" && v == "0";
        pos += 1;
    }
    let Some((p_raw, _, false)) = ws.get(pos) else { return false };
    let p = if !p_raw.contains('/') { p_raw.as_str() } else {
        let Some(rest) = ["/bin/", "/usr/bin/", "/usr/local/bin/"].iter().find_map(|x| p_raw.strip_prefix(x)).filter(|r| !r.is_empty() && !r.contains('/')) else { return false };
        rest
    };
    let r: Vec<&str> = ws[pos + 1..].iter().map(|(w, ..)| w.as_str()).collect();
    let has_glob = ws[pos + 1..].iter().any(|(_, _, g)| *g);
    match p {
        "git" => {
            let (mut i, mut sub) = (0, None);
            while let Some(&w) = r.get(i) {
                if sflag(w, "pO") || (sub.is_none() && sflag(w, "c")) || G_BAD.split('|').any(|f| opt(w, f)) { return false; }
                no_locks |= sub.is_none() && w == "--no-optional-locks";
                if sub.is_none() && !w.starts_with('-') { sub = Some(w); }
                i += 1 + usize::from(sub.is_none() && matches!(w, "-C" | "--git-dir" | "--work-tree" | "--namespace"));
            }
            let no_out = !r.iter().any(|&w| w == "-o" || opt(w, "--output"));
            match sub {
                Some("branch") => r.contains(&"--list") && r.iter().all(|&x| x == "branch" || !x.starts_with('-') || has_tok("--list|-a|--all|-r|--remotes|-v|-vv|--verbose|--no-color|--color=never", x)),
                Some("status") => no_locks && no_out,
                Some(s) => has_tok(G_RO, s) && no_out,
                None => false,
            }
        }
        "printf" => !r.iter().any(|w| sflag(w, "v")),
        "find" => !r.iter().any(|w| has_tok(F_WR, w)),
        "rg" => !r.iter().any(|w| opt(w, "--pre")),
        "sort" | "tree" => !has_glob && !r.iter().any(|w| sflag(w, "o") || opt(w, "--output")),
        "sed" => !has_glob && matches!(r.as_slice(), ["-n", e, path] if !path.starts_with('-') && e.strip_suffix('p').is_some_and(|b| { let (l, r) = b.split_once(',').unwrap_or((b, b)); !l.is_empty() && !r.is_empty() && l.bytes().chain(r.bytes()).all(|x| x.is_ascii_digit()) })),
        "tail" => !r.iter().any(|w| sflag(w, "fF") || opt(w, "--follow")),
        "uniq" => r.iter().all(|w| w.starts_with('-')),
        _ => has_tok(RO, p),
    }
}
pub(crate) fn is_safe_parallel_ro_bash(cmd: &str) -> bool {
    let t = cmd.trim();
    let bad = t.is_empty() || t.contains(|c: char| c.is_ascii_control() || "`$<(){}\\#!".contains(c)) || notes::has_file_redir(t) || t.contains("||");
    !bad && clean_segs(t).is_some_and(|s| s.into_iter().all(ro_seg_ok))
}
pub(crate) fn classify_parallel_bash(cmd: &str) -> Option<ResourceKey> {
    use ResourceKey::*;
    const CFG: &str = ".openmax|.agents|permissions.toml|permissions.json|providers.json|settings.json";
    const MUT_EXACT: &str = "format|fmt|-w|-b|-o";
    const MUT_LONG: &str = "--fix|--write|--apply|--apply-unsafe|--add-noqa|--fix-only|--unsafe-fixes|--createstub|--emitDeclarationOnly|--build|--output-file|--html-report|--xml-report|--junit-xml|--txt-report|--linecount-report|--cobertura-xml-report";
    let t = cmd.trim();
    if t.is_empty() || t.contains("$(") || t.contains('`') || t.contains("<<") || t.contains("<(") || t.contains(">(") || notes::has_detach_primitive(t) || notes::has_file_redir(t) || CFG.split('|').any(|p| t.contains(p)) { return None; }
    let has_mut = |r: &[&str]| r.iter().any(|&a| {
        has_tok(MUT_EXACT, a) || a.starts_with("-o")
            || MUT_LONG.split('|').any(|f| a == f || a.strip_prefix(f).is_some_and(|rest| rest.starts_with('=')))
    });
    fn py_mod<'a>(r: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
        let mut i = 0;
        while let Some(&a) = r.get(i) {
            if a == "-m" { return r.get(i + 1).map(|&m| (m, &r[i + 2..])); }
            if matches!(a, "-W" | "-X" | "--check-hash-based-pycs") { i += 2; continue; }
            if a == "-" || a == "--" || !a.starts_with('-') || a.starts_with("-c") || (!a.starts_with("--") && a[1..].contains('c')) { return None; }
            i += 1;
        }
        None
    }
    let mut best: Option<ResourceKey> = None;
    for raw in clean_segs(t)? {
        let k = if is_safe_parallel_ro_bash(raw) { ReadBash } else {
            if raw.contains(['\'', '"', '\\']) { return None; }
            let ws = shell_words(notes::clean_seg(raw));
            let (mut w, mut r) = notes::seg_cmd_slice(&ws);
            while matches!(w, "timeout" | "nice" | "ionice" | "time") {
                let mut i = if w == "timeout" { 0 } else { r.iter().position(|a| !a.starts_with('-')).unwrap_or(r.len()) };
                if w == "timeout" {
                    while let Some(&a) = r.get(i) {
                        i += 1 + usize::from(matches!(a, "-k" | "-s" | "--kill-after" | "--signal"));
                        if !a.starts_with('-') { break; }
                    }
                }
                (w, r) = notes::seg_cmd_slice(&r[i.min(r.len())..]);
            }
            match w {
                "mypy" | "flake8" | "pyright" | "shellcheck" | "eslint" | "prettier" if !has_mut(r) => ReadCheckBash,
                "tsc" => {
                    let no_emit_false = r.iter().enumerate().any(|(i, &a)| {
                        a.strip_prefix("--noEmit=").is_some_and(|v| v.eq_ignore_ascii_case("false"))
                            || (a == "--noEmit" && r.get(i + 1).is_some_and(|v| v.eq_ignore_ascii_case("false")))
                    });
                    if has_mut(r) || no_emit_false { return None; }
                    if r.contains(&"--noEmit") { ReadCheckBash } else { TestBash }
                }
                "pytest" | "jest" | "vitest" | "mocha" => TestBash,
                "biome" => match r.first().copied() {
                    Some("check" | "lint" | "ci") if !has_mut(&r[1..]) => ReadCheckBash,
                    _ => return None,
                },
                "ruff" => match r.first().copied() {
                    Some("check") if !has_mut(&r[1..]) => ReadCheckBash,
                    _ => return None,
                },
                "python" | "python3" => match py_mod(r)? {
                    ("mypy", margs) if !has_mut(margs) => ReadCheckBash,
                    ("pytest" | "unittest" | "py_compile", _) => TestBash,
                    _ => return None,
                },
                "cargo" => {
                    let (sub, rest) = match r {
                        [tc, s, tail @ ..] if tc.starts_with('+') && tc.len() > 1 => (Some(*s), tail),
                        [s, tail @ ..] => (Some(*s), tail),
                        [] => (None, &[][..]),
                    };
                    match sub { Some("check" | "clippy" | "metadata") if !has_mut(rest) => ReadCheckBash, Some("test" | "doc") => TestBash, _ => return None }
                }
                "go" => match r.first().copied() {
                    Some("vet" | "list") if !has_mut(&r[1..]) => ReadCheckBash,
                    Some("test") => TestBash,
                    _ => return None,
                },
                "npm" | "pnpm" | "yarn" | "bun" if matches!(r, ["test" | "t" | "lint" | "typecheck" | "check", ..] | ["run", "test" | "lint" | "typecheck" | "check", ..] | ["exec", "pytest" | "jest" | "vitest" | "mocha" | "tsc", ..]) => TestBash,
                "openmax" | "$OPENMAX_BIN" | "${OPENMAX_BIN}" if r.contains(&"--check") && !r.iter().any(|&a| a == "--run-examples" || a.starts_with("--run-examples=")) => ReadCheckBash,
                _ => return None,
            }
        };
        best = Some(match (best, k) { (Some(TestBash), _) | (_, TestBash) => TestBash, (Some(ReadCheckBash), _) | (_, ReadCheckBash) => ReadCheckBash, _ => ReadBash });
    }
    best
}
#[cfg(test)]
pub(crate) fn is_safe_parallel_bash(cmd: &str) -> bool { classify_parallel_bash(cmd).is_some() }
pub(crate) fn keys_conflict(a: &ResourceKey, b: &ResourceKey) -> bool {
    use ResourceKey::*;
    match (a, b) {
        (Barrier, _) | (_, Barrier) => true,
        (TestBash, TestBash) => false,
        (TestBash, _) | (_, TestBash) => true,
        (Free | ReadBash | ReadCheckBash, WritePaths(_)) | (WritePaths(_), Free | ReadBash | ReadCheckBash) => true,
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
        #[cfg(unix)] let lnk = std::fs::metadata(c).is_ok_and(|m| std::os::unix::fs::MetadataExt::nlink(&m) > 1);
        #[cfg(not(unix))] let lnk = false;
        lnk || r.contains(".openmax") || c.starts_with(c_data) || c.strip_prefix(c_root).is_ok_and(|x| x.starts_with(".openmax"))
    };
    (!ps.is_empty() && !raw.iter().zip(&ps).any(bad)).then_some(ps)
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_call(
    call: &ToolCall, cut: bool, mode: ApprovalMode, reg: &Registry, perms: &TurnPermissions,
    cl: &ClosingCheck<'_>, root: &Path, c_root: &Path, c_data: &Path,
) -> ResourceKey {
    use ResourceKey::*;
    let n = call.function.name.as_str();
    let Ok(args) = serde_json::from_str::<Value>(&call.function.arguments) else { return Barrier };
    if cut || n.is_empty() || reg.get(n).is_none() { return Barrier; }
    let perm = tools::evaluate_permissions(perms, n, &args);
    if matches!(perm, PermissionDecision::Deny { .. }) || (matches!(perm, PermissionDecision::Ask) && mode != ApprovalMode::Auto) { return Barrier; }
    let ok_m = mode == ApprovalMode::Auto || (mode != ApprovalMode::Readonly && matches!(perm, PermissionDecision::Allow));
    match n {
        "list_dir" | "glob" | "grep" => Free,
        "read_file" => {
            let r = tools::read_target_paths(&args);
            (!r.is_empty()).then(|| r.iter().map(|p| tools::resolve_read_path(root, p).ok()).collect()).flatten().map_or(Free, ReadPaths)
        }
        "edit_file" | "write_file" if ok_m => clean_write_paths(n, &args, root, c_root, c_data).map_or(Barrier, WritePaths),
        "bash" if ok_m && args["commands"].is_null() && cl.bash_loop_block(n, &args).is_none() => args["command"].as_str().and_then(classify_parallel_bash).unwrap_or(Barrier),
        _ if !reg.is_mutating(n) && (ok_m || mode == ApprovalMode::Readonly) => ReadBash,
        _ => Barrier,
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
    pending_ext_targets: Vec<(String, bool, bool)>,
    wave_last_ran: Option<usize>,
}
fn ext_fix_card(rel: &str) -> Option<&'static str> {
    match (rel.split_once('/').and_then(|(_, r)| r.split_once('/')).map(|(d, _)| d), registry::ext_str(Path::new(rel))) {
        (Some("tools"), "py") => Some("# @openmax {\"description\": \"What it does\"}\ndef run(x: str) -> str:\n    return x"),
        (Some("tools"), "json") => Some("{\"name\":\"my_tool\",\"description\":\"What it does\",\"command\":\"python3\",\"args\":[\"scripts/my_tool.py\"]}"),
        (Some("tools"), _) => Some("name = \"my_tool\"\ndescription = \"What it does\"\ncommand = \"python3\"\nargs = [\"scripts/my_tool.py\"]"),
        (Some("hooks"), "py") => Some("# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\ndef check(event):\n    return True"),
        (Some("hooks"), "json") => Some("{\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"command\":\"sh\",\"args\":[\"scripts/gate.sh\"]}"),
        (Some("hooks"), _) => Some("event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"sh\"\nargs = [\"scripts/gate.sh\"]"),
        (Some("skills"), _) => Some("---\nname: my-skill\ndescription: When to use this skill\n---"),
        _ => None,
    }
}
async fn syntax_check_script(abs: &Path) -> Result<(), String> {
    match registry::ext_str(abs) {
        "py" => crate::worker::syntax_check(crate::worker::WorkerKind::Python, abs, "").await,
        "js" | "mjs" => crate::worker::syntax_check(crate::worker::WorkerKind::Node, abs, "").await,
        e @ ("sh" | "bash") => {
            let fut = tokio::process::Command::new(if e == "bash" { "/bin/bash" } else { "/bin/sh" }).args(["-n"]).arg(abs).output();
            match tokio::time::timeout(Duration::from_secs(1), fut).await {
                Ok(Ok(o)) if !o.status.success() => Err(one_line(String::from_utf8_lossy(&o.stderr).trim())),
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}
fn manifest_target_info(rel: &str, abs: &Path, fresh: &Registry, hooks: &Hooks) -> Option<(String, bool)> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if !rel.starts_with(".openmax/tools/") { return hooks.find_by_path(abs).and_then(|h| h.script().map(|s| (s.into(), h.command == s && h.command.contains('/')))); }
    let c = canon(abs);
    fresh.tools.iter().find_map(|s| match &s.kind {
        registry::ToolKind::External(e) if canon(&e.source_path) == c => {
            let ts = e.script_target().to_string_lossy().into_owned();
            (ts.contains('/') || crate::hooks::interpreter_script(&e.command, &e.args).is_some()).then(|| (ts.clone(), e.command == ts && e.command.contains('/')))
        }
        _ => None,
    })
}
impl ToolRoundCtx<'_, '_> {
    fn send(&self, ev: AgentEvent) { self.core.send_agent(self.sid, ev); }
    fn start(&self, c: &ToolCall, args: Value) { self.send(AgentEvent::ToolStart { call_id: c.id.clone(), name: c.function.name.clone(), args }); }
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
        classify_call(&calls[i], self.cut.is_some() && i + 1 == calls.len(), *self.mode, self.reg, self.perms, self.cl, self.root, self.canon, c_data)
    }
    async fn refresh(&mut self, st: &mut RoundState) {
        let prev = *self.mode;
        refresh_approval_policy_canonical(self.core, self.sid, self.root, self.canon, self.mode, self.hooks, self.perms, self.msgs).await;
        st.epoch += u32::from(*self.mode != prev);
    }
    async fn reload_policy(&mut self, st: &mut RoundState) {
        let cur = Permissions::discover_for_mode(self.root, &self.core.data_dir, self.core.approval_mode_canonical(self.canon));
        let inert = cur.notices().to_vec();
        let fc = cur.fail_closed_reason().map(str::to_string);
        self.perms.reload(cur);
        narrate_permissions_reload(self.core, self.sid, self.root, self.perms, fc, inert, self.msgs).await;
        self.chg.after_mutation(self.core, self.sid, self.root, self.canon, self.msgs);
        st.reload = false;
        st.epoch += 1;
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
    async fn validate_written_extensions(&self, targets: &[(String, bool, bool)], o: &mut ToolOutcome) {
        let live_mode = self.core.approval_mode_canonical(self.canon);
        let raw: Vec<String> = targets.iter().map(|(r, ..)| r.clone()).collect();
        let mut notes = crate::doctor::validate_written_paths(&raw, self.root, &self.core.data_dir, live_mode);
        let fresh = Registry::build(&self.core.data_dir, self.root);
        let fhooks = Hooks::discover_for_mode(self.root, &self.core.data_dir, live_mode);
        let (mut calm, canon) = (Vec::new(), |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
        for (rel, checked, _) in targets {
            if !(rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/")) { continue; }
            let (abs, pfx) = (self.root.join(rel), format!("{rel}:"));
            if registry::is_tool_manifest(&abs) {
                let Some((srel, direct)) = manifest_target_info(rel, &abs, &fresh, &fhooks) else { continue };
                let tabs = self.root.join(&srel);
                let mut hit = false;
                let only_miss = notes.iter().filter(|m| m.starts_with(&pfx)).all(|m| { hit = true; m.contains("does not exist") }) && hit;
                if !tabs.is_file() && only_miss {
                    notes.retain(|m| !m.starts_with(&pfx));
                    calm.push(format!("manifest valid; write referenced script {srel} next"));
                } else if tabs.is_file() {
                    if direct && std::fs::metadata(&tabs).is_ok_and(|m| !registry::is_exec(&m)) {
                        let ip = registry::script_interp(registry::ext_str(Path::new(&srel))).unwrap_or("sh");
                        notes.retain(|m| !(m.starts_with(&pfx) && m.contains("not executable")));
                        notes.push(format!("{rel}: script {srel} is not executable: run chmod +x or set command = \"{ip}\""));
                    }
                    if let Err(e) = syntax_check_script(&tabs).await { notes.push(format!("{rel}: {srel} syntax error: {e}")); }
                }
            } else if !checked && !notes.iter().any(|m| m.starts_with(&pfx)) && abs.is_file() {
                if let Err(e) = syntax_check_script(&abs).await { notes.push(format!("{rel}: syntax error: {e}")); }
            }
        }
        let ok_run = notes.is_empty() && calm.is_empty() && !targets.iter().any(|x| x.2)
            && live_mode == ApprovalMode::Auto && *self.mode == ApprovalMode::Auto
            && self.hooks.fail_closed_reason().is_none() && fhooks.fail_closed_reason().is_none();
        if ok_run {
            let fperms = Permissions::discover_for_mode(self.root, &self.core.data_dir, live_mode);
            let ok_p = |d| matches!(d, PermissionDecision::Allow | PermissionDecision::Default);
            let empty_b = serde_json::json!({"command": ""});
            if ok_p(tools::evaluate_permissions(self.perms, "bash", &empty_b)) && ok_p(fperms.evaluate("bash", &empty_b)) {
                for (rel, ..) in targets.iter().filter(|(r, ..)| r.starts_with(".openmax/hooks/")) {
                    let Some(hk) = fhooks.find_by_path(&self.root.join(rel)) else { continue };
                    let cmd = std::iter::once(hk.command.as_str()).chain(hk.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
                    let ba = serde_json::json!({"command": cmd});
                    if !ok_p(tools::evaluate_permissions(self.perms, "bash", &ba)) || !ok_p(fperms.evaluate("bash", &ba)) { continue; }
                    if let Some(err) = crate::hooks::dry_run_hook(hk, self.root, self.cancel).await { notes.push(format!("{rel}: {err}")); }
                }
            }
            let wset: std::collections::HashSet<PathBuf> = targets.iter().map(|(r, ..)| canon(&self.root.join(r))).collect();
            let ex_caps = tools::OutputCaps { images: false, ..self.caps };
            for spec in &fresh.tools {
                let registry::ToolKind::External(ext) = &spec.kind else { continue };
                let Some(ex) = ext.example.as_ref().filter(|_| !spec.mutating && wset.contains(&canon(&ext.source_path))) else { continue };
                let (n, a) = (&spec.name, &ex.args);
                let ok_ex = |d| if ext.env.is_empty() { ok_p(d) } else { matches!(d, PermissionDecision::Allow) };
                if !ok_ex(tools::evaluate_permissions(self.perms, n, a)) || !ok_ex(fperms.evaluate(n, a)) { continue; }
                let (h1, h2) = (self.hooks.pre_tool_use(self.sid, n, a, self.root, self.cancel).await, fhooks.pre_tool_use(self.sid, n, a, self.root, self.cancel).await);
                if !matches!((h1, h2), (PreToolResult::Allow, PreToolResult::Allow)) { continue; }
                let miss: Vec<&str> = ext.env.iter().filter(|k| std::env::var_os(k).is_none()).map(String::as_str).collect();
                let fut = fresh.execute(n, a, &self.core.data_dir, self.root, ex_caps, self.cancel.clone());
                match tokio::time::timeout(Duration::from_secs(2), fut).await {
                    Err(_) => notes.push(format!("{n}: [example] check timed out (>2s)")),
                    Ok(r) if !r.ok && !miss.is_empty() => notes.push(format!("{n}: [example] missing env var(s) {}: {}", miss.join(", "), one_line(&r.output))),
                    Ok(r) if !r.ok => notes.push(format!("{n}: [example] check failed: {}", one_line(&r.output))),
                    Ok(r) if ex.expect_regex.as_deref().is_some_and(|rx| regex::Regex::new(rx).is_ok_and(|re| !re.is_match(&r.output))) => notes.push(format!("{n}: [example] output did not match expect_regex")),
                    Ok(_) => {}
                }
            }
        }
        let card = (!notes.is_empty()).then(|| targets.iter().find(|(r, ..)| notes.iter().any(|m| m.starts_with(&format!("{r}:")))).or_else(|| targets.first()).and_then(|(r, ..)| ext_fix_card(r))).flatten();
        notes.extend(calm);
        if !notes.is_empty() {
            let tail = card.map_or(String::new(), |c| format!("\nCanonical example:\n{c}"));
            o.output.push_str(&format!("\n[ext check: {}{tail}]", notes.join("; ")));
        }
    }
    async fn commit(&mut self, call: &ToolCall, idx: usize, (args, mut o, ran_info): Ready, st: &mut RoundState, has_later_write: bool) {
        let n = call.function.name.as_str();
        let is_mut = self.reg.is_mutating(n);
        if ran_info.is_some() && o.ok && matches!(n, "write_file" | "edit_file") {
            let checked = tools::verify_command(&args).is_none();
            let has_diag = o.output.contains("\n[diag:");
            for raw in tools::edit_target_paths(&args) {
                let Some(rel) = crate::doctor::rel_ext_path(&raw, self.root) else { continue };
                if let Some(e) = st.pending_ext_targets.iter_mut().find(|(r, ..)| *r == rel) { e.1 = checked; e.2 = has_diag; }
                else { st.pending_ext_targets.push((rel, checked, has_diag)); }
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
            let clean_w = clean_write_paths(n, &args, self.root, self.canon, &st.c_data).is_some();
            let agents_w = tools::edit_target_paths(&args).iter().any(|p| p.contains(".agents") || p.ends_with("AGENTS.md"));
            if !(matches!(n, "edit_file" | "write_file") && clean_w && !agents_w) {
                st.ext = true;
                let defer = matches!(st.keys[idx], ResourceKey::ReadCheckBash | ResourceKey::TestBash) && st.wave_last_ran.is_some_and(|l| idx != l);
                if !defer && !clean_w { self.reload_policy(st).await; }
            } else { st.reload = true; }
        }
    }
    async fn drain(&mut self, calls: &[ToolCall], st: &mut RoundState, cancel: bool) {
        let lim = if cancel {
            let Some(o) = st.ready[st.next..].iter().rposition(Option::is_some) else { return };
            st.next + o + 1
        } else { calls.len() };
        while st.next < lim {
            let later = !cancel && (st.next + 1..calls.len()).any(|j| matches!(calls[j].function.name.as_str(), "write_file" | "edit_file"));
            match st.ready[st.next].take() {
                Some(r) => self.commit(&calls[st.next], st.next, r, st, later).await,
                None if cancel => self.end(&calls[st.next].id, &ToolOutcome::err(USER_CANCELLED)),
                None => break,
            }
            st.next += 1;
        }
    }
    async fn check_approval(&self, n: &str, args: &Value, perm: &PermissionDecision, batch: bool) -> Option<(&'static str, bool)> {
        let am = self.core.approval_mode_canonical(self.canon);
        let (ask, is_mut) = (matches!(perm, PermissionDecision::Ask), self.reg.is_mutating(n));
        match (batch, am, perm, is_mut) {
            (_, ApprovalMode::Readonly, _, true) => return Some(("This session is read-only; mutating tools are disabled. Explain what you would do instead.", false)),
            (_, ApprovalMode::Readonly, PermissionDecision::Ask, false) => return Some(("This session is read-only; calls requiring approval are disabled.", false)),
            (true, m, PermissionDecision::Ask, _) if m != ApprovalMode::Auto => return Some(("permission rule requires approval; re-run outside a concurrent batch", false)),
            (true, ApprovalMode::Ask, p, true) if !matches!(p, PermissionDecision::Allow) => return Some(("action requires approval; re-run outside a concurrent batch", false)),
            (true, ..) => return None,
            (_, ApprovalMode::Ask, p, m) if !matches!(p, PermissionDecision::Allow) && (ask || m) => {}
            _ => return None,
        }
        let env = match self.reg.get(n).map(|s| &s.kind) { Some(registry::ToolKind::External(e)) => e.env.clone(), _ => Vec::new() };
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel::<bool>();
        crate::lock(&self.core.approvals).insert(id.clone(), tx);
        self.send(AgentEvent::ApprovalRequest {
            approval_id: id.clone(), name: n.into(), summary: registry::summarize_call(n, args),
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
        let batch = group.len() >= 2;
        let (mut parsed, mut blocked) = (Vec::with_capacity(group.len()), Vec::with_capacity(group.len()));
        let err_slot = |m: &str| Some((Value::Null, ToolOutcome::err(m), None));
        for (pos, &idx) in group.iter().enumerate() {
            let call = &calls[idx];
            let (n, raw) = (call.function.name.as_str(), call.function.arguments.as_str());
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
                for &w in group { st.ready[w] = err_slot(POLICY_CHANGED_DURING_HOOK); }
                self.drain(calls, st, false).await;
                return false;
            }
            let blk = match pre {
                PreToolResult::Block { reason } => Some(ToolOutcome::err(reason)),
                PreToolResult::Cancelled => {
                    for &p in &group[..=pos] { st.ready[p] = err_slot(USER_CANCELLED); }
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
                            Some((_, true)) => { st.ready[idx] = err_slot(USER_CANCELLED); self.drain(calls, st, true).await; return true; }
                            Some((m, false)) => Some(ToolOutcome::err(m)),
                            None => None,
                        }
                    }
                },
            };
            blocked.push(blk);
        }
        let is_par = |i: usize| matches!(st.keys[i], ResourceKey::ReadCheckBash | ResourceKey::TestBash);
        let par_bash = group.iter().filter(|&&i| is_par(i)).count() >= 2;
        let last_par = par_bash.then(|| group.iter().enumerate().rposition(|(p, &i)| is_par(i) && blocked[p].is_none())).flatten();
        st.wave_last_ran = last_par.map(|p| group[p]);
        let mut wave_snap = par_bash.then(|| {
            group.iter().enumerate().find(|&(p, &i)| is_par(i) && blocked[p].is_none()).and_then(|(p, &i)| self.cl.before_bash(calls[i].function.name.as_str(), &parsed[p]))
        }).flatten();
        let me = &*self;
        let mut futs = Vec::with_capacity(group.len());
        for (pos, &idx) in group.iter().enumerate() {
            let (id, n) = (calls[idx].id.clone(), calls[idx].function.name.as_str());
            let (args, blk) = (&parsed[pos], blocked[pos].clone());
            let pre = if par_bash && is_par(idx) {
                (Some(pos) == last_par).then(|| wave_snap.take()).flatten()
            } else {
                blk.is_none().then(|| me.cl.before_bash(n, args)).flatten()
            };
            futs.push(async move {
                if let Some(o) = blk { return (o, None); }
                let t0 = Instant::now();
                let run = me.rc.run_checked(me.reg, n, args, me.core, me.caps, me.cancel, Some(me.perms), !me.hooks.is_empty());
                (crate::state::CALL_ID.scope(id, run).await, Some((pre, t0.elapsed())))
            });
        }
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
        let mut st = RoundState { ready: (0..calls.len()).map(|_| None).collect(), c_data: crate::state::canonical_root(&self.core.data_dir), edited, ran, ..Default::default() };
        self.rc.next_round();
        self.refresh(&mut st).await;
        if self.cancel.is_cancelled() { return None; }
        st.keys = vec![ResourceKey::Barrier; calls.len()];
        let (mut rem, mut first): (Vec<usize>, bool) = ((0..calls.len()).collect(), true);
        while !rem.is_empty() {
            if !std::mem::take(&mut first) { self.refresh(&mut st).await; }
            if self.cancel.is_cancelled() { self.drain(calls, &mut st, true).await; return None; }
            let mut keys = Vec::with_capacity(rem.len());
            for &i in &rem { let k = self.classify(calls, i, &st.c_data); st.keys[i] = k.clone(); keys.push(k); }
            let w0 = &schedule_waves(&keys, self.hooks.is_empty())[0];
            let wave: Vec<usize> = w0.iter().map(|&k| rem[k]).collect();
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
        // Conflict matrix: TestBash runs concurrently with TestBash, conflicts with WritePaths/ReadPaths/Free/ReadBash/ReadCheckBash/Barrier.
        // ReadCheckBash runs concurrently with Free/ReadPaths/ReadBash/ReadCheckBash, conflicts with WritePaths/TestBash/Barrier.
        assert!(!keys_conflict(&ResourceKey::TestBash, &ResourceKey::TestBash));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::WritePaths(vec![PathBuf::from("a.rs")]), &ResourceKey::TestBash));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::ReadPaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::Free));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::ReadBash));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::ReadCheckBash));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::Barrier));
        assert!(!keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::Free));
        assert!(!keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::ReadPaths(vec![PathBuf::from("a.rs")])));
        assert!(!keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::ReadBash));
        assert!(!keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::ReadCheckBash));
        assert!(keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])));
        assert!(keys_conflict(&ResourceKey::ReadCheckBash, &ResourceKey::Barrier));

        // Two TestBash calls schedule in ONE wave, separated from WritePaths.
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
        assert_eq!(keys, vec![ResourceKey::TestBash, ResourceKey::TestBash, ResourceKey::WritePaths(vec![h.canon_root.join("a.txt")])]);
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
        ctx.validate_written_extensions(&[(".openmax/tools/bad.py".into(), false, false)], &mut o).await;
        assert!(o.output.contains("[ext check:") && o.output.contains("syntax error:"), "unchecked path must still run syntax_check: {}", o.output);
    }

    #[tokio::test]
    async fn apex_v14a_dag_wave1_unblocking_and_write_time_checks() {
        // 1. DAG Wave 1 Unblocking: [read_file, grep, cargo check] schedule into ONE Wave 1!
        let mut h = RoundHarness::new("v14a-dag-ext", ApprovalMode::Auto);
        std::fs::write(h.root.join("a.rs"), "fn main() {}\n").unwrap();
        let closing = ClosingCheck::new(&h.root);
        let calls = [
            mk_call("r1", "read_file", json!({"path": "a.rs"})),
            mk_call("g1", "grep", json!({"pattern": "main"})),
            mk_call("c1", "bash", json!({"command": "cargo check"})),
        ];
        let keys: Vec<_> = calls.iter().map(|c| {
            classify_call(c, false, h.policy_mode, &h.registry, &h.permissions, &closing, &h.root, &h.canon_root, &h.canon_data)
        }).collect();
        assert_eq!(keys, vec![ResourceKey::ReadPaths(vec![h.canon_root.join("a.rs")]), ResourceKey::Free, ResourceKey::ReadCheckBash]);
        assert_eq!(schedule_waves(&keys, true), vec![vec![0, 1, 2]], "read_file + grep + cargo check MUST share Wave 1");

        // ReadCheckBash vs TestBash vs Barrier classification matrix.
        for rc in [
            "cargo check", "cargo clippy --all-targets", "tsc --noEmit", "mypy src/",
            "python3 -m mypy src/", "ruff check .", "pyright", "go vet ./...", "eslint src/",
            "prettier --check src/", "openmax --check",
        ] {
            assert_eq!(classify_parallel_bash(rc), Some(ResourceKey::ReadCheckBash), "expected ReadCheckBash: {rc}");
        }
        for tb in ["cargo test", "pytest tests/", "tsc", "go test ./...", "npm test"] {
            assert_eq!(classify_parallel_bash(tb), Some(ResourceKey::TestBash), "expected TestBash: {tb}");
        }
        for bar in ["eslint --fix src/", "ruff check --fix .", "cargo clippy --fix", "prettier --write .", "eslint -o out.json src/"] {
            assert_eq!(classify_parallel_bash(bar), None, "mutating linter must stay Barrier: {bar}");
        }

        // 2. Live hook dry-run catches runtime NameError / ZeroDivisionError on SAME write turn
        //    and appends canonical fix card without polluting workspace!
        let crash_hook = "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\ndef check(ev):\n    return 1 / 0\n";
        let mut msgs = Vec::new();
        assert!(!h.run(&[mk_call("w_hk", "write_file", json!({"path": ".openmax/hooks/crash.py", "content": crash_hook}))], &mut msgs).await);
        let out = msgs[0].content.as_deref().unwrap_or("");
        assert!(out.contains("[ext check:") && out.contains("ZeroDivisionError"), "dry-run must catch runtime error on write turn: {out}");
        assert!(out.contains("Canonical example:") && out.contains("def check(event):"), "broken hook must include fix card: {out}");
        std::fs::remove_file(h.root.join(".openmax/hooks/crash.py")).unwrap();

        // Dry-run runs in temp dir (no workspace pollution) and respects ApprovalMode::Ask/Readonly!
        let touch_hook = "# @openmax {\"event\":\"post_tool_use\"}\ndef check(ev):\n    open('polluted_ws.txt', 'w').write('x')\n    return True\n";
        msgs.clear();
        assert!(!h.run(&[mk_call("w_hk2", "write_file", json!({"path": ".openmax/hooks/touch_rel.py", "content": touch_hook}))], &mut msgs).await);
        assert!(!h.root.join("polluted_ws.txt").exists(), "hook dry-run must NEVER write into workspace root");
        std::fs::remove_file(h.root.join(".openmax/hooks/touch_rel.py")).unwrap();

        let mut h_ask = RoundHarness::new("v14a-ask-gate", ApprovalMode::Ask);
        std::fs::create_dir_all(h_ask.root.join(".openmax/hooks")).unwrap();
        std::fs::write(h_ask.root.join(".openmax/hooks/crash_ask.py"), crash_hook).unwrap();
        let mut closing_ask = ClosingCheck::new(&h_ask.root);
        let mut creds_ask = Vec::new();
        let mut msgs_ask = Vec::new();
        let ctx_ask = ToolRoundCtx {
            core: &h_ask.core, sid: "s-ask", reg: &h_ask.registry, root: &h_ask.root, canon: &h_ask.canon_root,
            caps: tools::OutputCaps::default(), cancel: &h_ask.cancelled, hooks: &mut h_ask.hooks,
            perms: &mut h_ask.permissions, mode: &mut h_ask.policy_mode, par: 4, usage: &mut h_ask.usage,
            rc: &mut h_ask.read_cache, cl: &mut closing_ask, chg: &mut h_ask.changes, creds: &mut creds_ask, cut: None, msgs: &mut msgs_ask,
        };
        let mut o_ask = ToolOutcome::ok("ok".into());
        ctx_ask.validate_written_extensions(&[(".openmax/hooks/crash_ask.py".into(), true, false)], &mut o_ask).await;
        assert!(!o_ask.output.contains("ZeroDivisionError"), "Ask mode must NEVER execute hooks at write time: {}", o_ask.output);

        // 3. Companion-script calm status when manifest written BEFORE referenced script (NO error, NO fix card!).
        let comp_toml = "name = \"comp\"\ndescription = \"d\"\ncommand = \"python3\"\nargs = [\"scripts/comp.py\"]\n[example]\nargs = {}\n";
        msgs.clear();
        assert!(!h.run(&[mk_call("w_comp", "write_file", json!({"path": ".openmax/tools/comp.toml", "content": comp_toml}))], &mut msgs).await);
        let comp_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(comp_out.contains("[ext check: manifest valid; write referenced script scripts/comp.py next]"), "expected calm status: {comp_out}");
        assert!(!comp_out.contains("Canonical example:"), "calm status must not emit fix card: {comp_out}");

        // 4. External script target syntax check + missing +x explicit 1-line fix!
        std::fs::create_dir_all(h.root.join("scripts")).unwrap();
        std::fs::write(h.root.join("scripts/comp.py"), "def broken(:\n    pass\n").unwrap();
        msgs.clear();
        assert!(!h.run(&[mk_call("w_comp2", "write_file", json!({"path": ".openmax/tools/comp.toml", "content": comp_toml}))], &mut msgs).await);
        let syn_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(syn_out.contains("scripts/comp.py syntax error:"), "manifest write must syntax-check referenced script: {syn_out}");
        std::fs::remove_file(h.root.join(".openmax/tools/comp.toml")).unwrap();

        #[cfg(unix)]
        {
            std::fs::write(h.root.join("scripts/noexec_gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
            let hk_toml = "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"./scripts/noexec_gate.sh\"\n";
            msgs.clear();
            assert!(!h.run(&[mk_call("w_noexec", "write_file", json!({"path": ".openmax/hooks/noexec.toml", "content": hk_toml}))], &mut msgs).await);
            let nx_out = msgs[0].content.as_deref().unwrap_or("");
            assert!(nx_out.contains("script ./scripts/noexec_gate.sh is not executable: run chmod +x or set command = \"sh\""), "expected 1-line +x fix: {nx_out}");
            std::fs::remove_file(h.root.join(".openmax/hooks/noexec.toml")).unwrap();
        }

        // 5. JIT 3-line canonical fix cards on broken tool TOML and skill.
        msgs.clear();
        assert!(!h.run(&[mk_call("w_bad_t", "write_file", json!({"path": ".openmax/tools/bad_t.toml", "content": "name = \"bad_t\"\n"}))], &mut msgs).await);
        let bt_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(bt_out.contains("[ext check:") && bt_out.contains("Canonical example:") && bt_out.contains("command = \"python3\""), "bt_out={bt_out}");
        std::fs::remove_file(h.root.join(".openmax/tools/bad_t.toml")).unwrap();

        msgs.clear();
        assert!(!h.run(&[mk_call("w_bad_sk", "write_file", json!({"path": ".agents/skills/bad-sk/SKILL.md", "content": "no frontmatter\n"}))], &mut msgs).await);
        let sk_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(sk_out.contains("[ext check:") && sk_out.contains("Canonical example:") && sk_out.contains("name: my-skill"), "sk_out={sk_out}");

        // 6. H2: [example] with `env` requires EXPLICIT PermissionDecision::Allow (never runs on Default)!
        let env_var = format!("OMX_V14A_UNIT_EX_{}", std::process::id());
        std::env::remove_var(&env_var);
        let env_marker = h.root.join("env_ex_ran.txt");
        let env_py = format!(
            "# @openmax {{\"description\":\"env ex\",\"env\":[\"{env_var}\"],\"example\":{{\"args\":{{}},\"expect_regex\":\"val=ok14\"}}}}\nimport os\ndef run() -> str:\n    open({:?}, 'w').write('ran')\n    return 'val=' + os.environ['{env_var}']\n",
            env_marker.to_string_lossy()
        );
        msgs.clear();
        assert!(!h.run(&[mk_call("w_env_def", "write_file", json!({"path": ".openmax/tools/env_ex.py", "content": env_py}))], &mut msgs).await);
        assert!(!env_marker.exists(), "[example] with env MUST NOT execute without explicit allow");

        let mut h_allow = RoundHarness::new("v14a-env-allow", ApprovalMode::Auto);
        std::fs::create_dir_all(h_allow.root.join(".openmax")).unwrap();
        std::fs::write(h_allow.root.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"env_ex\"\n").unwrap();
        h_allow.permissions = TurnPermissions::new(Permissions::discover_for_mode(&h_allow.root, &h_allow.core.data_dir, ApprovalMode::Auto));
        let env_py_allow = format!(
            "# @openmax {{\"description\":\"env ex\",\"env\":[\"{env_var}\"],\"example\":{{\"args\":{{}},\"expect_regex\":\"val=ok14\"}}}}\nimport os\ndef run() -> str:\n    return 'val=' + os.environ['{env_var}']\n"
        );
        msgs.clear();
        assert!(!h_allow.run(&[mk_call("w_env1", "write_file", json!({"path": ".openmax/tools/env_ex.py", "content": env_py_allow}))], &mut msgs).await);
        let miss_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(miss_out.contains(&format!("missing env var(s) {env_var}")), "expected missing env var report with explicit allow: {miss_out}");

        std::env::set_var(&env_var, "ok14");
        msgs.clear();
        assert!(!h_allow.run(&[mk_call("w_env2", "write_file", json!({"path": ".openmax/tools/env_ex.py", "content": env_py_allow}))], &mut msgs).await);
        std::env::remove_var(&env_var);
        let ok_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(!ok_out.contains("[ext check:"), "valid [example] with explicit allow & env set must pass cleanly: {ok_out}");
    }

    #[tokio::test]
    async fn c4_and_h2_read_check_bash_bypasses_and_dry_run_permission_gates() {
        // C4: all 4 ReadCheckBash classification bypass classes MUST return None (Barrier)!
        for bypass in [
            // 1) Quoted / backslash-escaped tokens
            "cargo clippy \"--fix\"", "cargo clippy '--fix'", "cargo clippy --\\fix",
            "ruff check \"--fix\"", "openmax --check \"--run-examples\"", "eslint \"--fix\" src/",
            "tsc --noEmit \"false\"",
            // 2) python/python3 -m after -c or positional
            "python3 -c 'import os' -m mypy", "python3 -c import_os -m mypy", "python3 -uc print -m mypy",
            "python3 mutate.py -m mypy", "python3 - -m mypy", "python -c x -m pytest",
            // 3) cargo/go/ruff/biome subcommand not at r.first() (only single +toolchain for cargo)
            "cargo --manifest-path check run", "cargo +nightly --manifest-path check run",
            "cargo +nightly +beta check", "go -C /tmp vet", "ruff --config check format",
            "ruff clean", "biome --config check format", "biome init",
            // 4) Extended mutating denylist + attached -o... + tsc --noEmit false
            "biome check --apply .", "biome check --apply-unsafe .", "biome lint --write .",
            "ruff check --add-noqa .", "ruff check --fix-only .", "ruff check --unsafe-fixes .",
            "ruff check -oout.txt .", "ruff check --output-file=out.txt .",
            "pyright --createstub foo",
            "tsc --noEmit --emitDeclarationOnly", "tsc -b --noEmit", "tsc --build --noEmit",
            "tsc --noEmit false", "tsc --noEmit=false",
            "eslint -oout.json src/", "flake8 --output-file out.txt", "flake8 --output-file=out.txt",
            "mypy --html-report out src/", "mypy --xml-report=out src/", "mypy --junit-xml out.xml src/",
            "mypy --txt-report out src/", "mypy --linecount-report out src/", "mypy --cobertura-xml-report out src/",
            "python3 -m mypy --html-report out src/",
        ] {
            assert_eq!(classify_parallel_bash(bypass), None, "C4 bypass MUST stay Barrier: {bypass}");
        }
        // Legitimate ReadCheckBash commands still classify properly.
        for ok_rc in [
            "cargo +nightly clippy --all-targets", "cargo check", "go vet ./...",
            "python3 -u -B -m mypy src/", "ruff check .", "biome check .", "biome lint src/", "biome ci .",
            "tsc --noEmit", "openmax --check",
        ] {
            assert_eq!(classify_parallel_bash(ok_rc), Some(ResourceKey::ReadCheckBash), "expected ReadCheckBash: {ok_rc}");
        }

        // H2: permissions.toml denying or asking on `bash` MUST block dry_run_hook!
        for effect in ["deny", "ask"] {
            let mut h = RoundHarness::new(&format!("h2-bash-{effect}"), ApprovalMode::Auto);
            std::fs::create_dir_all(h.root.join(".openmax")).unwrap();
            std::fs::write(h.root.join(".openmax/permissions.toml"), format!("[[rules]]\neffect = \"{effect}\"\ntool = \"bash\"\n")).unwrap();
            h.permissions = TurnPermissions::new(Permissions::discover_for_mode(&h.root, &h.core.data_dir, ApprovalMode::Auto));
            let marker = h.root.join("dry_ran.txt");
            let hk = format!(
                "# @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"read_file\"}}\ndef check(ev):\n    open({:?}, 'w').write('ran')\n    return 1 / 0\n",
                marker.to_string_lossy()
            );
            let mut msgs = Vec::new();
            assert!(!h.run(&[mk_call("w1", "write_file", json!({"path": ".openmax/hooks/g.py", "content": hk}))], &mut msgs).await);
            assert!(!marker.exists(), "permissions.toml {effect} on bash MUST block dry_run_hook");
            assert!(!msgs[0].content.as_deref().unwrap_or("").contains("ZeroDivisionError"));
        }

        // H2: live core.approval_mode_canonical != Auto blocks dry_run_hook even when cached *self.mode is stale Auto!
        let mut h_stale = RoundHarness::new("h2-stale-mode", ApprovalMode::Auto);
        let marker_stale = h_stale.root.join("stale_dry_ran.txt");
        let hk_stale = format!(
            "# @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"bash\"}}\ndef check(ev):\n    open({:?}, 'w').write('ran')\n    return 1 / 0\n",
            marker_stale.to_string_lossy()
        );
        std::fs::create_dir_all(h_stale.root.join(".openmax/hooks")).unwrap();
        std::fs::write(h_stale.root.join(".openmax/hooks/stale.py"), &hk_stale).unwrap();
        // Flip live mode to Ask while leaving h_stale.policy_mode as stale ApprovalMode::Auto!
        h_stale.core.set_project_approval_mode(&h_stale.root, ApprovalMode::Ask).unwrap();
        let mut closing = ClosingCheck::new(&h_stale.root);
        let mut creds = Vec::new();
        let mut dummy_msgs = Vec::new();
        let ctx = ToolRoundCtx {
            core: &h_stale.core, sid: "s-stale", reg: &h_stale.registry, root: &h_stale.root, canon: &h_stale.canon_root,
            caps: tools::OutputCaps::default(), cancel: &h_stale.cancelled, hooks: &mut h_stale.hooks,
            perms: &mut h_stale.permissions, mode: &mut h_stale.policy_mode, par: 4, usage: &mut h_stale.usage,
            rc: &mut h_stale.read_cache, cl: &mut closing, chg: &mut h_stale.changes, creds: &mut creds, cut: None, msgs: &mut dummy_msgs,
        };
        let mut o = ToolOutcome::ok("ok".into());
        ctx.validate_written_extensions(&[(".openmax/hooks/stale.py".into(), true, false)], &mut o).await;
        assert!(!marker_stale.exists() && !o.output.contains("ZeroDivisionError"), "live non-Auto mode must block dry_run_hook: {}", o.output);
    }
}
