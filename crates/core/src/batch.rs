use crate::agent::{count_usage, refresh_approval_policy_canonical, TurnUsage};
use crate::hooks::{Hooks, PreToolResult};
use crate::notes::{
    self, narrate_permissions_reload, report_hook_failures, BashSnapshot, ChangeWatch, ClosingCheck,
};
use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
use crate::registry::{self, Registry};
use crate::shell::{
    clean_seg, has_detach_primitive, has_file_redir, has_sub, has_tok, interpreter_script_target,
    shell_words, split_shell_segments, ShellOp,
};
use crate::state::{canonical_root, creds_files_stamp, CancelToken, Core, CredsStamp, CALL_ID};
use crate::tools::{self, ToolOutcome};
use crate::types::{AgentEvent, ChatMessage, ToolCall};
use crate::util::{sha256_bytes, truncate_bytes};
use crate::{config::ApprovalMode, text::one_line};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{future::Future, sync::Arc};
use tokio::sync::oneshot;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);
pub(crate) const POLICY_CHANGED_DURING_HOOK: &str = "Execution mode changed during pre-tool checks; this call was not executed. Request it again under the current mode.";
pub const APPROVAL_TIMEOUT_MESSAGE: &str =
    "Approval request timed out with no response. Stop and summarize what you were about to do.";
pub const USER_CANCELLED: &str = "The user cancelled this turn.";
pub const DECLINED_MESSAGE: &str =
    "The user declined this action. Ask them how to proceed instead of retrying.";
const SAFE_ENV: &str = "LC_ALL|LANG|TZ|NO_COLOR|TERM|COLUMNS|GIT_OPTIONAL_LOCKS";
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResourceKey {
    Free,
    ReadBash,
    ReadCheckBash,
    TestBash,
    ReadPaths(Vec<PathBuf>),
    WritePaths(Vec<PathBuf>),
    VerifyWritePaths(Vec<PathBuf>, String),
    Barrier,
}
fn sflag(w: &str, cs: &str) -> bool {
    w.starts_with('-') && !w.starts_with("--") && w[1..].chars().any(|c| cs.contains(c))
}
fn opt_eq(w: &str, f: &str) -> bool {
    w.strip_prefix(f)
        .is_some_and(|r| r.is_empty() || r.starts_with('='))
}
fn has_opt(list: &str, w: &str) -> bool {
    list.split('|').any(|f| opt_eq(w, f))
}
fn paths_overlap(x: &[PathBuf], y: &[PathBuf]) -> bool {
    x.iter().any(|p| {
        y.iter()
            .any(|q| p == q || p.starts_with(q) || q.starts_with(p))
    })
}
fn strip_sys_bin(raw: &str) -> Option<&str> {
    match raw.rsplit_once('/') {
        None => Some(raw),
        Some(("/bin" | "/usr/bin" | "/usr/local/bin", rest)) if !rest.is_empty() => Some(rest),
        _ => None,
    }
}
fn is_ro_tool(n: &str) -> bool {
    matches!(n, "read_file" | "grep" | "glob" | "list_dir")
}
pub(crate) fn is_file_write(n: &str) -> bool {
    matches!(n, "write_file" | "edit_file")
}
pub(crate) fn parallel_tool_limit(configured: usize) -> usize {
    configured.clamp(1, 32)
}
pub(crate) async fn collect_bounded<F: Future>(futs: Vec<F>, par: usize) -> Vec<F::Output> {
    let it = futs
        .into_iter()
        .enumerate()
        .map(|(i, f)| async move { (i, f.await) });
    let mut done: Vec<_> = futures_util::stream::iter(it)
        .buffer_unordered(parallel_tool_limit(par))
        .collect()
        .await;
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, o)| o).collect()
}
fn clean_segs(t: &str) -> Option<Vec<&str>> {
    let segs = split_shell_segments(t);
    if segs.is_empty() || segs.iter().any(|(_, op)| *op == ShellOp::Bg) {
        return None;
    }
    let out: Vec<_> = segs
        .into_iter()
        .map(|(s, _)| s.trim())
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .collect();
    (!out.is_empty()).then_some(out)
}
fn ro_seg_ok(seg: &str) -> bool {
    const RO: &str = "cd|ls|stat|cat|head|wc|pwd|echo|nl|file|which|type|dirname|basename|realpath|readlink|id|uname|printenv|true|false|test|[|[[|diff|cmp|comm|cut|tr|paste|grep|egrep|fgrep|du|df|md5sum|sha256sum|cksum|jq|od|strings|nm|objdump|readelf|ldd";
    const F_WR: &str = "-exec|-execdir|-ok|-okdir|-delete|-fprint|-fprint0|-fprintf|-fls";
    const G_RO: &str = "diff|log|show|grep|rev-parse|describe|ls-files|ls-tree|blame|shortlog|cat-file|diff-tree|merge-base|name-rev|show-ref|for-each-ref";
    const G_BAD: &str =
        "--config-env|--exec-path|--paginate|--output|--ext-diff|--textconv|--open-files-in-pager";
    const REDIR: &str = "2>&1|1>&2|2>/dev/null|1>/dev/null|>/dev/null";
    let mut ws = Vec::new();
    for raw in shell_words(seg) {
        let (mut s, mut q, mut qd, mut g) = (String::with_capacity(raw.len()), None, false, false);
        for c in raw.chars() {
            match q {
                Some(qc) if c == qc => q = None,
                Some(_) => s.push(c),
                None if matches!(c, '\'' | '"') => (q, qd) = (Some(c), true),
                None => {
                    g |= matches!(c, '*' | '?' | '[');
                    s.push(c);
                }
            }
        }
        let None = q else { return false };
        if qd || !has_tok(REDIR, &s) {
            ws.push((s, qd, g));
        }
    }
    let (mut no_locks, mut pos) = (false, 0);
    while let Some((w, false, _)) = ws.get(pos) {
        let Some((k, v)) = w.split_once('=').filter(|(k, _)| has_tok(SAFE_ENV, k)) else {
            break;
        };
        (no_locks, pos) = (no_locks | (k == "GIT_OPTIONAL_LOCKS" && v == "0"), pos + 1);
    }
    let Some((p_raw, _, false)) = ws.get(pos) else {
        return false;
    };
    let Some(p) = strip_sys_bin(p_raw) else {
        return false;
    };
    let r: Vec<&str> = ws[pos + 1..].iter().map(|(w, ..)| w.as_str()).collect();
    let has_glob = ws[pos + 1..].iter().any(|(_, _, g)| *g);
    let no_fl = |sh: &str, lg: &str| {
        !r.iter()
            .any(|w| (!sh.is_empty() && sflag(w, sh)) || (!lg.is_empty() && opt_eq(w, lg)))
    };
    match p {
        "git" => {
            let (mut i, mut sub) = (0, None);
            while let Some(&w) = r.get(i) {
                let bad = w == "-o"
                    || sflag(w, "pO")
                    || (sub.is_none() && sflag(w, "c"))
                    || has_opt(G_BAD, w);
                let false = bad else { return false };
                no_locks |= sub.is_none() && w == "--no-optional-locks";
                if sub.is_none() && !w.starts_with('-') {
                    sub = Some(w);
                }
                i += 1 + usize::from(
                    sub.is_none() && has_tok("-C|--git-dir|--work-tree|--namespace", w),
                );
            }
            const B_OK: &str =
                "--list|-a|--all|-r|--remotes|-v|-vv|--verbose|--no-color|--color=never";
            match sub {
                Some("branch") => {
                    r.contains(&"--list")
                        && r.iter()
                            .all(|&x| x == "branch" || !x.starts_with('-') || has_tok(B_OK, x))
                }
                Some("status") => no_locks,
                Some(s) => has_tok(G_RO, s),
                None => false,
            }
        }
        "printf" => no_fl("v", ""),
        "find" => !r.iter().any(|w| has_tok(F_WR, w)),
        "rg" => no_fl("", "--pre"),
        "sort" => {
            !has_glob
                && !r.iter().any(|w| {
                    sflag(w, "oT")
                        || w.starts_with("--o")
                        || w.starts_with("--co")
                        || w.starts_with("--t")
                })
        }
        "tree" => !has_glob && !r.iter().any(|w| sflag(w, "o") || w.starts_with("--o")),
        "sed" => {
            !has_glob
                && matches!(r.as_slice(), ["-n", e, path] if !path.starts_with('-') && e.strip_suffix('p').is_some_and(|b| {
                    let (l, r) = b.split_once(',').unwrap_or((b, b));
                    !l.is_empty() && !r.is_empty() && l.bytes().chain(r.bytes()).all(|x| x.is_ascii_digit())
                }))
        }
        "tail" => no_fl("fF", "--follow"),
        "uniq" => r.iter().all(|w| w.starts_with('-')),
        _ => has_tok(RO, p),
    }
}
pub(crate) fn is_safe_parallel_ro_bash(cmd: &str) -> bool {
    let t = cmd.trim();
    let bad = t.is_empty()
        || t.contains(|c: char| c.is_ascii_control() || "`$<(){}\\#!".contains(c))
        || has_file_redir(t)
        || t.contains("||");
    !bad && clean_segs(t).is_some_and(|s| s.into_iter().all(ro_seg_ok))
}
fn safe_par_head<'a>(ws: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    let mut pos = 0;
    while let Some((k, _)) = ws.get(pos).and_then(|w| w.split_once('=')) {
        if !has_tok(SAFE_ENV, k) {
            return None;
        }
        pos += 1;
    }
    let &raw = ws.get(pos)?;
    if has_tok("env|command|builtin|exec", raw) {
        return None;
    }
    let name = if matches!(raw, "$OPENMAX_BIN" | "${OPENMAX_BIN}") {
        raw
    } else if raw.contains('$') {
        return None;
    } else {
        strip_sys_bin(raw)?
    };
    Some((name, &ws[pos + 1..]))
}
fn par_seg_key(raw: &str) -> Option<ResourceKey> {
    use ResourceKey::*;
    const MUT_LONG: &str = "--fix|--write|--apply|--apply-unsafe|--unsafe|--add-noqa|--fix-only|--unsafe-fixes|--createstub|--emitDeclarationOnly|--build|--output-file|--junit-xml|--install-types|--init|--incremental|--tsBuildInfoFile|--cache|--cache-location|--cache-file|--config|--vettool|--toolexec|--watch|-vettool|-toolexec|-exec";
    const SUB_RULES: &[(&str, &str, &str)] = &[
        ("biome", "check|lint|ci", ""),
        ("ruff", "check", ""),
        ("go", "vet|list", "test"),
        ("cargo", "metadata", "check|clippy|test|doc"),
        ("python|python3", "mypy", "pytest|unittest|py_compile"),
    ];
    if raw.contains(['\'', '"', '\\']) {
        return None;
    }
    let ws = shell_words(clean_seg(raw));
    let (mut w, mut r) = safe_par_head(&ws)?;
    while has_tok("timeout|nice|ionice|time", w) {
        let mut i = 0;
        while let Some(&a) = r.get(i) {
            if !a.starts_with('-') {
                i += usize::from(w == "timeout");
                break;
            }
            i += 1 + usize::from(w == "timeout" && has_tok("-k|-s|--kill-after|--signal", a));
        }
        (w, r) = safe_par_head(&r[i.min(r.len())..])?;
    }
    let has_mut = |rs: &[&str]| {
        rs.iter().any(|&a| {
            let rep =
                a.starts_with("--") && a.split('=').next().is_some_and(|f| f.ends_with("-report"));
            has_tok("format|fmt|-w|-b|-o", a)
                || a.starts_with("-o")
                || sflag(a, "w")
                || rep
                || has_opt(MUT_LONG, a)
        })
    };
    if has_tok("mypy|flake8|pyright|shellcheck|eslint|prettier", w) && !has_mut(r) {
        return Some(ReadCheckBash);
    }
    if has_tok("pytest|jest|vitest|mocha", w) {
        return Some(TestBash);
    }
    if let Some(&(_, ro, ts)) = SUB_RULES.iter().find(|(tw, ..)| has_tok(tw, w)) {
        let (sub, rest) = if matches!(w, "python" | "python3") {
            let mut i = 0;
            loop {
                let &a = r.get(i)?;
                if a == "-m" {
                    break (*r.get(i + 1)?, &r[i + 2..]);
                }
                if has_tok("-W|-X|--check-hash-based-pycs", a) {
                    i += 2;
                } else if !a.starts_with('-')
                    || matches!(a, "-" | "--")
                    || a.starts_with("-c")
                    || sflag(a, "c")
                {
                    return None;
                } else {
                    i += 1;
                }
            }
        } else {
            let r = match r {
                [tc, tail @ ..] if w == "cargo" && tc.starts_with('+') && tc.len() > 1 => tail,
                _ => r,
            };
            (*r.first()?, &r[1..])
        };
        let go_bad = |rs: &[&str]| {
            rs.iter()
                .any(|&a| a.starts_with("-o") || has_opt("-toolexec|--toolexec|-exec", a))
        };
        if has_tok(ro, sub) && !has_mut(rest) {
            return Some(ReadCheckBash);
        }
        let ok_t = !ts.is_empty()
            && has_tok(ts, sub)
            && !(w == "cargo" && has_mut(rest))
            && !(w == "go" && go_bad(rest));
        return ok_t.then_some(TestBash);
    }
    if w == "tsc" {
        let bad = r.iter().enumerate().any(|(i, &a)| {
            let v = a
                .strip_prefix("--noEmit=")
                .or_else(|| (a == "--noEmit").then(|| r.get(i + 1).copied()).flatten());
            sflag(a, "bi") || v.is_some_and(|x| x.eq_ignore_ascii_case("false"))
        });
        return (!(has_mut(r) || bad)).then_some(if r.contains(&"--noEmit") {
            ReadCheckBash
        } else {
            TestBash
        });
    }
    if has_tok("npm|pnpm|yarn|bun", w) {
        let ok = match r {
            ["run", s, ..] => has_tok("test|lint|typecheck|check", s),
            ["exec", s, ..] => has_tok("pytest|jest|vitest|mocha|tsc", s),
            [s, ..] => has_tok("test|t|lint|typecheck|check", s),
            [] => false,
        };
        return ok.then_some(TestBash);
    }
    let omx = has_tok("openmax|$OPENMAX_BIN|${OPENMAX_BIN}", w)
        && r.contains(&"--check")
        && !r
            .iter()
            .any(|&a| a == "-p" || has_opt("--run-examples|--trust-project|--print", a));
    omx.then_some(ReadCheckBash)
}
pub(crate) fn classify_parallel_bash(cmd: &str) -> Option<ResourceKey> {
    use ResourceKey::*;
    const BAD_SUB: &str = "$(|`|<<|<(|>(|.openmax|.agents|permissions.toml|permissions.json|providers.json|settings.json";
    let t = cmd.trim();
    if t.is_empty() || has_detach_primitive(t) || has_file_redir(t) || has_sub(t, BAD_SUB) {
        return None;
    }
    let mut best = None;
    for raw in clean_segs(t)? {
        let k = if is_safe_parallel_ro_bash(raw) {
            ReadBash
        } else {
            par_seg_key(raw)?
        };
        best = Some(match (best, k) {
            (Some(TestBash), _) | (_, TestBash) => TestBash,
            (Some(ReadCheckBash), _) | (_, ReadCheckBash) => ReadCheckBash,
            _ => ReadBash,
        });
    }
    best
}
#[cfg(test)]
pub(crate) fn is_safe_parallel_bash(cmd: &str) -> bool {
    classify_parallel_bash(cmd).is_some()
}
pub(crate) fn keys_conflict(a: &ResourceKey, b: &ResourceKey) -> bool {
    use ResourceKey::*;
    match (a, b) {
        (Barrier, _) | (_, Barrier) => true,
        (VerifyWritePaths(x, vx), VerifyWritePaths(y, vy)) => vx != vy || paths_overlap(x, y),
        (VerifyWritePaths(..), _) | (_, VerifyWritePaths(..)) => true,
        (TestBash, TestBash) => false,
        (TestBash, _) | (_, TestBash) => true,
        (Free | ReadBash | ReadCheckBash, WritePaths(_))
        | (WritePaths(_), Free | ReadBash | ReadCheckBash) => true,
        (ReadPaths(x) | WritePaths(x), WritePaths(y)) | (WritePaths(x), ReadPaths(y)) => {
            paths_overlap(x, y)
        }
        _ => false,
    }
}
pub(crate) fn schedule_waves(keys: &[ResourceKey], hoist: bool) -> Vec<Vec<usize>> {
    let (mut w_of, mut max_w) = (vec![0usize; keys.len()], 0usize);
    for i in 0..keys.len() {
        let mut w = if !hoist && i > 0 { w_of[i - 1] } else { 0 };
        for j in 0..i {
            if keys_conflict(&keys[j], &keys[i]) {
                w = w.max(w_of[j] + 1);
            }
        }
        (w_of[i], max_w) = (w, max_w.max(w));
    }
    let mut waves = vec![Vec::new(); usize::from(!keys.is_empty()) * (max_w + 1)];
    for (i, &w) in w_of.iter().enumerate() {
        waves[w].push(i);
    }
    waves.into_iter().filter(|w| !w.is_empty()).collect()
}
type Roots<'a> = (&'a Path, &'a Path, &'a Path);
fn clean_write_paths(n: &str, a: &Value, (r, cr, cd): Roots<'_>, av: bool) -> Option<Vec<PathBuf>> {
    (is_file_write(n) && (av || tools::verify_command(a).is_none())).then_some(())?;
    let raw = tools::edit_target_paths(a);
    let ps: Vec<_> = raw
        .iter()
        .map(|p| tools::resolve_read_path(r, p).ok())
        .collect::<Option<_>>()?;
    let bad = |(r, c): (&String, &PathBuf)| {
        #[cfg(unix)]
        let lnk = std::fs::metadata(c).is_ok_and(|m| std::os::unix::fs::MetadataExt::nlink(&m) > 1);
        #[cfg(not(unix))]
        let lnk = false;
        lnk || r.contains(".openmax")
            || c.starts_with(cd)
            || c.strip_prefix(cr).is_ok_and(|x| x.starts_with(".openmax"))
    };
    (!ps.is_empty() && !raw.iter().zip(&ps).any(bad)).then_some(ps)
}
fn is_cut_call(calls: &[ToolCall], idx: usize, cut: bool) -> bool {
    let raw = calls[idx].function.arguments.trim();
    cut && (idx + 1 == calls.len()
        || raw.is_empty()
        || !serde_json::from_str::<Value>(raw).is_ok_and(|v| v.is_object()))
}
fn repair_call(call: &ToolCall, cut: bool, reg: &Registry) -> Option<(String, Value)> {
    let mut args = (!cut)
        .then(|| tools::parse_tool_args(&call.function.arguments).ok())
        .flatten()?;
    let raw = call.function.name.as_str();
    let keep = !tools::TOOL_NAMES.contains(&raw)
        && (reg.get(raw).is_some()
            || !tools::TOOL_NAMES
                .contains(&tools::repair_tool_call(raw, &mut Value::Null).as_ref()));
    if keep {
        return Some((call.function.name.clone(), args));
    }
    Some((tools::repair_tool_call(raw, &mut args).into_owned(), args))
}
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_call(
    call: &ToolCall,
    cut: bool,
    mode: ApprovalMode,
    reg: &Registry,
    perms: &TurnPermissions,
    cl: &ClosingCheck<'_>,
    root: &Path,
    c_root: &Path,
    c_data: &Path,
) -> ResourceKey {
    classify_call_inner(
        call,
        (cut, false, mode),
        (reg, perms, cl),
        (root, c_root, c_data),
    )
}
type ClsEnv<'a> = (&'a Registry, &'a TurnPermissions, &'a ClosingCheck<'a>);
fn classify_call_inner(
    c: &ToolCall,
    (cut, split_v, mode): (bool, bool, ApprovalMode),
    (reg, perms, cl): ClsEnv<'_>,
    rs: Roots<'_>,
) -> ResourceKey {
    use {ApprovalMode::*, PermissionDecision as PD, ResourceKey::*};
    let Some((name, args)) = repair_call(c, cut, reg) else {
        return Barrier;
    };
    let n = name.as_str();
    if n.is_empty() || reg.get(n).is_none() {
        return Barrier;
    }
    let perm = tools::evaluate_permissions(perms, n, &args);
    if matches!(perm, PD::Deny { .. }) || (matches!(perm, PD::Ask) && mode != Auto) {
        return Barrier;
    }
    let ok_m = mode == Auto || (mode != Readonly && matches!(perm, PD::Allow));
    match n {
        "list_dir" | "glob" | "grep" => Free,
        "read_file" => {
            let r = tools::read_target_paths(&args);
            let res: Option<Vec<_>> = (!r.is_empty())
                .then(|| {
                    r.iter()
                        .map(|p| tools::resolve_read_path(rs.0, p).ok())
                        .collect()
                })
                .flatten();
            res.map_or(Free, ReadPaths)
        }
        "edit_file" | "write_file" if ok_m => {
            clean_write_paths(n, &args, rs, split_v).map_or(Barrier, |ps| {
                match tools::verify_command(&args) {
                    Some(vc) => VerifyWritePaths(ps, vc.into()),
                    None => WritePaths(ps),
                }
            })
        }
        "bash" if ok_m && cl.bash_loop_block(n, &args).is_none() => {
            if let Some(cmd) = args["command"].as_str().filter(|c| !c.trim().is_empty()) {
                classify_parallel_bash(cmd).unwrap_or(Barrier)
            } else if args["commands"].as_array().is_some_and(|a| {
                !a.is_empty()
                    && a.iter()
                        .all(|v| v.as_str().is_some_and(is_safe_parallel_ro_bash))
            }) {
                ReadBash
            } else {
                Barrier
            }
        }
        _ if !reg.is_mutating(n) && (ok_m || mode == Readonly) => ReadBash,
        _ => Barrier,
    }
}
fn approval_detail(args: &Value) -> String {
    if let Some(obj) = args.as_object() {
        let fmt = |&k: &&str| {
            let v = obj.get(k)?;
            let s = v
                .as_str()
                .map_or_else(|| v.to_string(), str::to_string)
                .replace(['\n', '\r'], " ");
            let c: String = s.chars().take(120).collect();
            (!c.is_empty()).then(|| format!("{k}={c}"))
        };
        let ps: Vec<_> = tools::APPROVAL_DETAIL_KEYS.iter().filter_map(fmt).collect();
        if !ps.is_empty() {
            return ps.join(" · ");
        }
    }
    match args.to_string() {
        s if matches!(s.as_str(), "null" | "{}") => String::new(),
        s => s.chars().take(160).collect(),
    }
}
#[cfg(test)]
type EagerLog = std::sync::Mutex<Vec<(PathBuf, String, &'static str, Instant)>>;
#[cfg(test)]
static EAGER_EVENTS: std::sync::LazyLock<EagerLog> = std::sync::LazyLock::new(Default::default);
#[cfg(test)]
type EagerNotifyList = std::sync::Mutex<Vec<(PathBuf, String, Arc<tokio::sync::Notify>)>>;
#[cfg(test)]
static EAGER_DONE_NOTIFY: std::sync::LazyLock<EagerNotifyList> =
    std::sync::LazyLock::new(Default::default);
#[cfg(test)]
fn record_eager_event(root: &Path, id: &str, kind: &'static str) {
    crate::lock(&EAGER_EVENTS).push((root.to_path_buf(), id.to_owned(), kind, Instant::now()));
    if kind == "done" {
        let hits: Vec<Arc<tokio::sync::Notify>> = crate::lock(&EAGER_DONE_NOTIFY)
            .iter()
            .filter(|(r, cid, _)| r == root && cid == id)
            .map(|(_, _, n)| n.clone())
            .collect();
        for n in hits {
            n.notify_waiters();
        }
    }
}
pub(crate) fn perms_files_stamp(data_dir: &Path, root: &Path) -> [Option<tools::StatStamp>; 4] {
    let ps = [
        root.join(".openmax/permissions.toml"),
        root.join(".openmax/permissions.json"),
        data_dir.join("permissions.toml"),
        data_dir.join("permissions.json"),
    ];
    ps.map(|p| {
        std::fs::metadata(&p)
            .ok()
            .and_then(|m| tools::raw_fd_stamp(&m))
    })
}
pub(crate) fn check_eager_readonly(
    perms: &TurnPermissions,
    name: &str,
    args: &Value,
    _mode: ApprovalMode,
    root: &Path,
    canon: &Path,
) -> bool {
    let true = is_ro_tool(name) else { return false };
    let dec = tools::evaluate_permissions(perms, name, args);
    let false = matches!(
        dec,
        PermissionDecision::Deny { .. } | PermissionDecision::Ask
    ) else {
        return false;
    };
    let in_root = |p: &str| {
        matches!(dec, PermissionDecision::Allow)
            || tools::resolve_with_canon(root, canon, p).is_ok()
    };
    let ok_p = |s: &str| s.trim().is_empty() || in_root(s);
    match name {
        "read_file" => {
            let ps = tools::read_target_paths(args);
            !ps.is_empty() && ps.iter().all(|p| in_root(p))
        }
        "list_dir" | "glob" => args["path"].as_str().is_none_or(ok_p),
        "grep" => match args.get("path") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => ok_p(s),
            Some(Value::Array(arr)) => arr.iter().all(|v| v.as_str().is_some_and(ok_p)),
            Some(_) => false,
        },
        _ => false,
    }
}
#[derive(Default)]
pub(crate) struct EagerPool {
    tasks: HashMap<(String, String, String), tokio::task::JoinHandle<ToolOutcome>>,
    max_tasks: usize,
    saw_mutating: bool,
    #[cfg(test)]
    test_root: Option<PathBuf>,
}
impl EagerPool {
    pub(crate) fn new(max_parallel_tools: usize) -> Self {
        let mut s = Self::default();
        s.max_tasks = parallel_tool_limit(max_parallel_tools).min(8);
        s
    }
    pub(crate) fn abort_all(&mut self) {
        for ((_id, _, _), jh) in self.tasks.drain() {
            #[cfg(test)]
            if let Some(r) = self.test_root.as_deref() {
                record_eager_event(r, &_id, "aborted");
            }
            jh.abort();
        }
        self.saw_mutating = false;
    }
    pub(crate) fn take(
        &mut self,
        call_id: &str,
        name: &str,
        args: &str,
    ) -> Option<tokio::task::JoinHandle<ToolOutcome>> {
        self.tasks
            .remove(&(call_id.to_owned(), name.to_owned(), args.to_owned()))
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_tool_call_ready(
        &mut self,
        tc: ToolCall,
        perms: &TurnPermissions,
        mode: ApprovalMode,
        root: &Path,
        canon: &Path,
        rc: &tools::ReadCache,
        caps: tools::OutputCaps,
        cancel: &Arc<CancelToken>,
    ) {
        if !is_ro_tool(&tc.function.name) {
            self.saw_mutating = true;
            return;
        }
        if self.saw_mutating || self.tasks.len() >= self.max_tasks || cancel.is_cancelled() {
            return;
        }
        let Some(mut args) = tools::parse_tool_args(&tc.function.arguments)
            .ok()
            .filter(Value::is_object)
        else {
            return;
        };
        let name = tools::repair_tool_call(&tc.function.name, &mut args).into_owned();
        let ok = is_ro_tool(&name)
            && check_eager_readonly(perms, &name, &args, mode, root, canon)
            && !(name == "read_file" && rc.has_cached_read_target(&args));
        let key = (tc.id, name.clone(), args.to_string());
        if !ok || self.tasks.contains_key(&key) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (root_buf, tok) = (root.to_path_buf(), cancel.clone());
        #[cfg(test)]
        let (test_root, test_id) = (root_buf.clone(), key.0.clone());
        #[cfg(test)]
        {
            self.test_root = Some(root_buf.clone());
            record_eager_event(&test_root, &test_id, "spawned");
        }
        let jh = rt.spawn(async move {
            let out = tools::execute_readonly(name, args, root_buf, caps, tok).await;
            #[cfg(test)]
            record_eager_event(&test_root, &test_id, "done");
            out
        });
        self.tasks.insert(key, jh);
    }
}
impl Drop for EagerPool {
    fn drop(&mut self) {
        self.abort_all();
    }
}
struct AbortGuard(Option<tokio::task::JoinHandle<ToolOutcome>>);
impl Drop for AbortGuard {
    fn drop(&mut self) {
        if let Some(jh) = self.0.take() {
            jh.abort();
        }
    }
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
type WaveOut = (ToolOutcome, Option<(Option<BashSnapshot>, Duration)>);
type Ready = (Value, ToolOutcome, Option<(Option<BashSnapshot>, Duration)>, Option<String>);
type DeferredVerify = (String, Option<u64>, String);
const B4_MIN_BYTES: usize = 512;
const B4_BACKREF: &str = "[same content as earlier call in this batch]";
#[derive(Default)]
struct RoundState {
    keys: Vec<ResourceKey>,
    ready: Vec<Option<Ready>>,
    started: Vec<bool>,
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
    deferred_verifies: Vec<DeferredVerify>,
    creds_stamp: Option<CredsStamp>,
    eager: EagerPool,
    wave_idx: usize,
}
fn redact_str(s: &mut String, creds: &[(String, String)]) {
    if let Cow::Owned(v) = crate::providers::redact(s, creds) {
        *s = v;
    }
}
fn redact_outcome(o: &mut ToolOutcome, creds: &[(String, String)]) {
    let false = creds.is_empty() else { return };
    redact_str(&mut o.output, creds);
    if let Some(d) = &mut o.diff {
        redact_str(&mut d.diff, creds);
    }
    for (_, sub) in &mut o.shell_sub_outcomes {
        redact_str(&mut sub.output, creds);
    }
    for (cmd, _, _) in &mut o.py_sh {
        redact_str(cmd, creds);
    }
}
fn verify_args(vc: &str, timeout: Option<u64>) -> Value {
    let mut va = json!({"command": vc});
    if let Some(t) = timeout {
        va["timeout_secs"] = t.into();
    }
    va
}
fn verify_tag(sub: &ToolOutcome) -> String {
    let (h, b) = if sub.ok {
        ("exit 0", sub.output.as_str())
    } else {
        sub.output.split_once('\n').unwrap_or((&sub.output, ""))
    };
    let lbl = h
        .strip_prefix("exit code ")
        .map_or_else(|| h.to_string(), |x| format!("exit {x}"));
    format!("\n[verify {lbl}]\n{b}")
}
fn hash4_lines(ls: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for l in ls {
        (l, b'\n').hash(&mut h);
    }
    h.finish()
}
fn is_grep_body_line(l: &str) -> bool {
    let d = l.bytes().take_while(u8::is_ascii_digit).count();
    l.starts_with([' ', '\t'])
        || l == "--"
        || ((l.starts_with("[in ") || (l.starts_with("[+") && l.contains(" more in ")))
            && l.ends_with(']'))
        || (d > 0
            && l.get(d..)
                .is_some_and(|r| r.starts_with(": ") || r.starts_with("- ")))
}
fn is_grep_file_header(l: &str) -> bool {
    l.len() > 1
        && l.ends_with(':')
        && !l.starts_with([' ', '\t', '[', '…'])
        && !l.starts_with("---")
        && !l.starts_with("===")
        && l != "--"
        && !is_grep_body_line(l)
}
fn dedup_grep_spans(
    cur: &str,
    prior: &[Vec<String>],
    anchors: &HashMap<u64, Vec<(usize, usize)>>,
) -> Option<String> {
    let ls: Vec<&str> = cur.lines().collect();
    if ls.len() < 4 || prior.is_empty() {
        return None;
    }
    let (mut out, mut i, mut chg, mut cur_h, mut emit_h) =
        (Vec::with_capacity(ls.len()), 0, false, None, None);
    while i < ls.len() {
        let mut best = (0usize, 0usize);
        if i + 4 <= ls.len() {
            for &(ci, j) in anchors
                .get(&hash4_lines(&ls[i..i + 4]))
                .into_iter()
                .flatten()
            {
                let (pl, mut d, mut nb) = (&prior[ci], 0, 0);
                while i + d < ls.len() && j + d < pl.len() && ls[i + d] == pl[j + d] {
                    nb += ls[i + d].len() + 1;
                    d += 1;
                }
                while d > 0 && is_grep_file_header(ls[i + d - 1]) {
                    d -= 1;
                    nb -= ls[i + d].len() + 1;
                }
                if d >= 4 && nb >= B4_MIN_BYTES {
                    best = best.max((nb, d));
                }
            }
        }
        if best.1 >= 4 {
            for &l in &ls[i..i + best.1] {
                if is_grep_file_header(l) {
                    cur_h = Some(l);
                } else if !is_grep_body_line(l) {
                    cur_h = None;
                }
            }
            if out.last().copied() != Some(B4_BACKREF) {
                out.push(B4_BACKREF);
            }
            (emit_h, i, chg) = (None, i + best.1, true);
        } else {
            let l = ls[i];
            if is_grep_file_header(l) {
                (cur_h, emit_h) = (Some(l), Some(l));
            } else if is_grep_body_line(l) {
                if let Some(h) = cur_h.filter(|_| emit_h != cur_h) {
                    out.push(h);
                    emit_h = Some(h);
                }
            } else {
                (cur_h, emit_h) = (None, None);
            }
            out.push(l);
            i += 1;
        }
    }
    chg.then(|| {
        let mut s = out.join("\n");
        if cur.ends_with('\n') {
            s.push('\n');
        }
        s
    })
}
fn dedup_wave_outputs(
    calls: &[ToolCall],
    grp: &[usize],
    outs: &mut [WaveOut],
) -> Vec<Option<String>> {
    let mut raw_cl = vec![None; grp.len()];
    let true = grp.len() >= 2 else { return raw_cl };
    let (mut seen, mut prior, mut anchors) =
        (HashSet::new(), Vec::new(), HashMap::<u64, Vec<_>>::new());
    let mut is_dup = |ok: bool, sc: Option<String>, s: &str| {
        s.len() >= B4_MIN_BYTES && !seen.insert((ok, sc, sha256_bytes(s.as_bytes())))
    };
    for (pos, &idx) in grp.iter().enumerate() {
        let (n, (o, ran)) = (calls[idx].function.name.as_str(), &mut outs[pos]);
        let elig = ran.is_some()
            && o.output.len() >= B4_MIN_BYTES
            && !o.output.contains("[ext check:")
            && !o.output.contains("[verify ")
            && (is_ro_tool(n) || (!o.ok && matches!(n, "bash" | "py")));
        let true = elig else { continue };
        let (ok, orig, is_sh) = (o.ok, o.output.clone(), matches!(n, "bash" | "py"));
        let rscope = (n == "read_file")
            .then(|| {
                let v: Value = serde_json::from_str(&calls[idx].function.arguments).ok()?;
                v["path"]
                    .as_str()
                    .or_else(|| v["file"].as_str())
                    .map(|p| format!("=== {} ===", p.trim()))
            })
            .flatten();
        if (n != "read_file" || rscope.is_some()) && is_dup(ok, rscope, orig.trim()) {
            raw_cl[pos] = is_sh.then_some(orig);
            o.output = B4_BACKREF.into();
            continue;
        }
        let (mut cur, mut chg) = (orig.clone(), false);
        if ok
            && matches!(n, "read_file" | "grep")
            && (cur.starts_with("=== ") || cur.contains("\n=== "))
        {
            let parts: Vec<String> = cur
                .split("\n\n=== ")
                .enumerate()
                .map(|(k, p)| {
                    let full = if k == 0 {
                        Cow::Borrowed(p)
                    } else {
                        Cow::Owned(format!("=== {p}"))
                    };
                    if let Some((h, b)) = full
                        .starts_with("=== ")
                        .then(|| full.split_once('\n'))
                        .flatten()
                    {
                        let sc = (n == "read_file").then(|| h.trim().to_owned());
                        if is_dup(true, sc, b.trim()) {
                            chg = true;
                            return format!("{h}\n{B4_BACKREF}");
                        }
                    }
                    full.into_owned()
                })
                .collect();
            if chg {
                cur = parts.join("\n\n");
            }
        } else if !ok && cur.contains("\n\n") {
            let parts: Vec<&str> = cur
                .split("\n\n")
                .map(|p| {
                    if is_dup(false, None, p.trim()) {
                        chg = true;
                        B4_BACKREF
                    } else {
                        p
                    }
                })
                .collect();
            if chg {
                cur = parts.join("\n\n");
            }
        }
        if ok && n == "grep" {
            if let Some(s) = dedup_grep_spans(&cur, &prior, &anchors) {
                (cur, chg) = (s, true);
            }
            let ol: Vec<String> = orig.lines().map(str::to_owned).collect();
            if ol.len() >= 4 {
                let (cs, refs): (usize, Vec<&str>) =
                    (prior.len(), ol.iter().map(String::as_str).collect());
                for j in 0..=refs.len() - 4 {
                    let b = anchors.entry(hash4_lines(&refs[j..j + 4])).or_default();
                    if b.len() < 8 {
                        b.push((cs, j));
                    }
                }
                prior.push(ol);
            }
        }
        if chg {
            raw_cl[pos] = is_sh.then_some(orig);
            o.output = cur;
        }
    }
    raw_cl
}
fn ext_fix_card(rel: &str) -> Option<&'static str> {
    if rel == ".openmax/permissions.toml" {
        return Some("[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\\\\s+-rf\"");
    }
    if rel == ".openmax/permissions.json" {
        return Some(
            "{\"rules\":[{\"effect\":\"deny\",\"tool\":\"bash\",\"arg_regex\":\"rm\\\\s+-rf\"}]}",
        );
    }
    let dir = rel
        .split_once('/')
        .and_then(|(_, r)| r.split_once('/'))
        .map(|(d, _)| d)?;
    match (dir, registry::ext_str(Path::new(rel))) {
        ("tools", "py") => Some("# @openmax {\"description\": \"What it does\"}\ndef run(x: str) -> str:\n    return x"),
        ("tools", "sh" | "bash") => Some("# @openmax {\"description\": \"What it does\", \"params\": {\"x\": \"string\"}}\ncat"),
        ("tools", "js") => Some("// @openmax {\"description\": \"What it does\", \"params\": {\"x\": \"string\"}}\nmodule.exports.run = ({ x }) => String(x);"),
        ("tools", "mjs") => Some("// @openmax {\"description\": \"What it does\", \"params\": {\"x\": \"string\"}}\nexport function run({ x }) { return String(x); }"),
        ("tools", "json") => Some("{\"name\":\"my_tool\",\"description\":\"What it does\",\"command\":\"python3\",\"args\":[\"scripts/my_tool.py\"]}"),
        ("tools", _) => Some("name = \"my_tool\"\ndescription = \"What it does\"\ncommand = \"python3\"\nargs = [\"scripts/my_tool.py\"]"),
        ("hooks", "py") => Some("# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\ndef check(event):\n    return True"),
        ("hooks", "sh" | "bash") => Some("# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\ncat >/dev/null\nexit 0"),
        ("hooks", "js") => Some("// @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\nmodule.exports.check = (event) => true;"),
        ("hooks", "mjs") => Some("// @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\nexport function check(event) { return true; }"),
        ("hooks", "json") => Some("{\"event\":\"pre_tool_use\",\"tool\":\"bash\",\"command\":\"sh\",\"args\":[\"scripts/gate.sh\"]}"),
        ("hooks", _) => Some("event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"sh\"\nargs = [\"scripts/gate.sh\"]"),
        ("skills", _) => Some("---\nname: my-skill\ndescription: When to use this skill\n---"),
        ("prompts", "md") => Some("---\ndescription: When to use this prompt\n---\nInstructions using $ARGUMENTS"),
        _ => None,
    }
}
async fn syntax_check_script(abs: &Path) -> Result<(), String> {
    match registry::ext_str(abs) {
        "py" => crate::worker::syntax_check(crate::worker::WorkerKind::Python, abs, "").await,
        "js" | "mjs" => crate::worker::syntax_check(crate::worker::WorkerKind::Node, abs, "").await,
        e @ ("sh" | "bash") => {
            let fut =
                tokio::process::Command::new(if e == "bash" { "/bin/bash" } else { "/bin/sh" })
                    .args(["-n"])
                    .arg(abs)
                    .kill_on_drop(true)
                    .output();
            match tokio::time::timeout(Duration::from_secs(1), fut).await {
                Ok(Ok(o)) if !o.status.success() => {
                    Err(one_line(String::from_utf8_lossy(&o.stderr).trim()))
                }
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}
fn manifest_target_info(
    rel: &str,
    abs: &Path,
    reg: &Registry,
    hk: &Hooks,
) -> Option<(String, bool)> {
    if !rel.starts_with(".openmax/tools/") {
        return hk.find_by_path(abs).and_then(|h| {
            h.script()
                .map(|s| (s.into(), h.command == s && h.command.contains('/')))
        });
    }
    let c = canonical_root(abs);
    reg.tools.iter().find_map(|s| match &s.kind {
        registry::ToolKind::External(e) if canonical_root(&e.source_path) == c => {
            let ts = e.script_target().to_string_lossy().into_owned();
            (ts.contains('/') || interpreter_script_target(&e.command, &e.args).is_some())
                .then(|| (ts.clone(), e.command == ts && e.command.contains('/')))
        }
        _ => None,
    })
}
impl ToolRoundCtx<'_, '_> {
    fn send(&self, ev: AgentEvent) {
        self.core.send_agent(self.sid, ev);
    }
    fn start(&self, c: &ToolCall, args: Value, st: &mut RoundState, idx: usize) {
        st.started[idx] = true;
        self.send(AgentEvent::ToolStart {
            call_id: c.id.clone(),
            name: c.function.name.clone(),
            args,
        });
    }
    fn refresh_creds(&mut self) {
        for c in self.core.refresh_redactor().credentials_vec() {
            if !self.creds.contains(&c) {
                self.creds.push(c);
            }
        }
    }
    fn end(&mut self, id: &str, o: &ToolOutcome) {
        if let Some(d) = &o.diff {
            let diff = crate::providers::redact(&d.diff, self.creds).into_owned();
            self.send(AgentEvent::Diff {
                call_id: id.into(),
                path: d.path.clone(),
                diff,
                added: d.added,
                removed: d.removed,
            });
        }
        let out = crate::providers::redact(&o.output, self.creds);
        self.send(AgentEvent::ToolEnd {
            call_id: id.into(),
            ok: o.ok,
            output: out.to_string(),
            duration_ms: None,
        });
        let def = crate::prompt::defuse_note_header(&out);
        let txt = if o.ok || matches!(out.as_ref(), APPROVAL_TIMEOUT_MESSAGE | USER_CANCELLED) {
            def.into_owned()
        } else {
            format!("Error: {def}")
        };
        let mut m = ChatMessage::tool(id, txt);
        m.images = (!o.images.is_empty()).then(|| o.images.clone());
        self.msgs.push(m);
    }
    fn classify(&self, calls: &[ToolCall], i: usize, c_data: &Path) -> ResourceKey {
        let f = (is_cut_call(calls, i, self.cut.is_some()), calls.len() >= 2, *self.mode);
        classify_call_inner(&calls[i], f, (self.reg, self.perms, self.cl), (self.root, self.canon, c_data))
    }
    async fn refresh(&mut self, st: &mut RoundState) {
        let prev = *self.mode;
        refresh_approval_policy_canonical(
            self.core, self.sid, self.root, self.canon, self.mode, self.hooks, self.perms,
            self.msgs,
        )
        .await;
        if *self.mode != prev {
            st.epoch += 1;
            st.eager.abort_all();
        }
    }
    async fn refresh_if_changed(&mut self, st: &mut RoundState) {
        self.core.refresh_saved_approval_modes();
        if self.core.approval_mode_canonical(self.canon) != *self.mode {
            self.refresh(st).await;
        }
    }
    async fn reload_policy(&mut self, st: &mut RoundState) {
        let cur = Permissions::discover_for_mode(
            self.root,
            &self.core.data_dir,
            self.core.approval_mode_canonical(self.canon),
        );
        let (inert, fc) = (
            cur.notices().to_vec(),
            cur.fail_closed_reason().map(str::to_string),
        );
        self.perms.reload(cur);
        narrate_permissions_reload(
            self.core, self.sid, self.root, self.perms, fc, inert, self.msgs,
        )
        .await;
        self.chg
            .after_mutation(self.core, self.sid, self.root, self.canon, self.msgs);
        (st.reload, st.epoch) = (false, st.epoch + 1);
    }
    async fn pre_gate(&mut self, n: &str, a: &Value, st: &mut RoundState) -> (PreToolResult, bool) {
        let false = self.hooks.is_empty() else {
            return (PreToolResult::Allow, false);
        };
        let prev = *self.mode;
        let pre =
            tools::pre_tool_use_checked(self.hooks, self.sid, n, a, self.root, self.cancel).await;
        self.cl.invalidate_ws_cache();
        self.refresh(st).await;
        let ch = prev != *self.mode && !matches!(pre, PreToolResult::Cancelled);
        (
            if ch {
                PreToolResult::Block {
                    reason: POLICY_CHANGED_DURING_HOOK.into(),
                }
            } else {
                pre
            },
            ch,
        )
    }
    fn companion_ext_manifests(&self, raw: &str, mode: ApprovalMode) -> Vec<String> {
        let (root, data) = (self.root, &self.core.data_dir);
        let (ht, hh) = (
            root.join(".openmax/tools").is_dir(),
            root.join(".openmax/hooks").is_dir(),
        );
        let has_e = ht
            || hh
            || !self.hooks.is_empty()
            || self
                .reg
                .tools
                .iter()
                .any(|t| matches!(t.kind, registry::ToolKind::External(_)));
        let true = has_e else { return Vec::new() };
        let (written, mut found) = (canonical_root(&root.join(raw)), Vec::new());
        let mut add = |p: &Path| {
            found.extend(
                crate::doctor::rel_ext_path(&p.to_string_lossy(), root)
                    .filter(|r| !found.contains(r)),
            );
        };
        let mut scan = |list: &[registry::ToolSpec]| {
            for s in list {
                if let registry::ToolKind::External(e) = &s.kind {
                    if canonical_root(&root.join(e.script_target())) == written {
                        add(&e.source_path);
                    }
                }
            }
        };
        scan(&self.reg.tools);
        if ht {
            scan(&Registry::build(data, root).tools);
        }
        if hh {
            let fh = Hooks::discover_for_mode(root, data, mode);
            for p in crate::doctor::sorted_dir_entries(&root.join(".openmax/hooks")) {
                let hk = registry::is_tool_manifest(&p)
                    .then(|| self.hooks.find_by_path(&p).or_else(|| fh.find_by_path(&p)))
                    .flatten();
                if hk.is_some_and(|h| {
                    h.script()
                        .is_some_and(|s| canonical_root(&root.join(s)) == written)
                }) {
                    add(&hk.unwrap().source_path);
                }
            }
        }
        found
    }
    async fn run_post_hooks(&mut self, n: &str, a: &Value, o: &ToolOutcome) {
        if self.hooks.is_empty() {
            return;
        }
        let fs =
            tools::post_tool_use_checked(self.hooks, self.sid, n, a, self.root, o, self.cancel)
                .await;
        self.cl.invalidate_ws_cache();
        report_hook_failures(self.core, self.sid, fs);
    }
    async fn run_ext_live_checks(
        &self,
        tgts: &[(String, bool, bool)],
        fresh: &Registry,
        fhooks: &Hooks,
        lm: ApprovalMode,
        notes: &mut Vec<String>,
    ) {
        use PermissionDecision::*;
        let (data, root) = (&self.core.data_dir, self.root);
        let fperms = Permissions::discover_for_mode(root, data, lm);
        let ok_d =
            |d: PermissionDecision, s: bool| matches!(d, Allow) || (!s && matches!(d, Default));
        let both_ok = |n: &str, a: &Value, s: bool| {
            ok_d(tools::evaluate_permissions(self.perms, n, a), s) && ok_d(fperms.evaluate(n, a), s)
        };
        if both_ok("bash", &json!({"command": ""}), false) {
            for (rel, ..) in tgts
                .iter()
                .filter(|(r, ..)| r.starts_with(".openmax/hooks/"))
            {
                let Some(hk) = fhooks
                    .find_by_path(&root.join(rel))
                    .filter(|h| !h.is_declarative())
                else {
                    continue;
                };
                let cmd = if hk.args.is_empty() {
                    hk.command.clone()
                } else {
                    format!("{} {}", hk.command, hk.args.join(" "))
                };
                let ba = json!({"command": cmd});
                if both_ok("bash", &ba, false)
                    && self
                        .hooks
                        .pre_tool_use(self.sid, "bash", &ba, root, self.cancel)
                        .await
                        == PreToolResult::Allow
                {
                    notes.extend(
                        crate::hooks::dry_run_hook(hk, root, self.cancel)
                            .await
                            .map(|e| format!("{rel}: {e}")),
                    );
                }
            }
        }
        let wset: HashSet<_> = tgts
            .iter()
            .map(|(r, ..)| canonical_root(&root.join(r)))
            .collect();
        let ex_caps = tools::OutputCaps {
            images: false,
            ..self.caps
        };
        for spec in &fresh.tools {
            let registry::ToolKind::External(ext) = &spec.kind else {
                continue;
            };
            let Some(ex) = ext
                .example
                .as_ref()
                .filter(|_| !spec.mutating && wset.contains(&canonical_root(&ext.source_path)))
            else {
                continue;
            };
            let (n, a) = (&spec.name, &ex.args);
            if !both_ok(n, a, !ext.env.is_empty())
                || self
                    .hooks
                    .pre_tool_use(self.sid, n, a, root, self.cancel)
                    .await
                    != PreToolResult::Allow
                || fhooks.pre_tool_use(self.sid, n, a, root, self.cancel).await
                    != PreToolResult::Allow
            {
                continue;
            }
            let miss: Vec<&str> = ext
                .env
                .iter()
                .filter(|k| std::env::var_os(k).is_none())
                .map(String::as_str)
                .collect();
            let fut = fresh.execute(n, a, data, root, ex_caps, self.cancel.clone());
            let err = match tokio::time::timeout(Duration::from_secs(2), fut).await {
                Err(_) => Some("check timed out (>2s)".into()),
                Ok(r) if !r.ok && !miss.is_empty() => Some(format!(
                    "missing env var(s) {}: {}",
                    miss.join(", "),
                    one_line(&r.output)
                )),
                Ok(r) if !r.ok => Some(format!("check failed: {}", one_line(&r.output))),
                Ok(r) => ex.expect_regex.as_deref().and_then(|rx| {
                    let bad =
                        regex::Regex::new(rx).is_ok_and(|re| !re.is_match(r.output.trim_end()));
                    bad.then(|| {
                        format!(
                            "output did not match expect_regex {rx:?}; got: {}",
                            truncate_bytes(&one_line(&r.output), 160)
                        )
                    })
                }),
            };
            notes.extend(err.map(|m| format!("{n}: [example] {m}")));
        }
    }
    pub(crate) async fn validate_written_extensions(
        &self,
        tgts: &[(String, bool, bool)],
        o: &mut ToolOutcome,
    ) {
        let (data, root, lm) = (
            &self.core.data_dir,
            self.root,
            self.core.approval_mode_canonical(self.canon),
        );
        let raw: Vec<String> = tgts.iter().map(|(r, ..)| r.clone()).collect();
        let mut notes = crate::doctor::validate_written_paths(&raw, root, data, lm);
        let (fresh, fhooks, mut calm) = (
            Registry::build(data, root),
            Hooks::discover_for_mode(root, data, lm),
            Vec::new(),
        );
        for (rel, checked, has_diag) in tgts.iter().filter(|(r, ..)| crate::doctor::is_ext_rel(r)) {
            let (abs, pfx) = (root.join(rel), format!("{rel}:"));
            if registry::is_tool_manifest(&abs) {
                let Some((srel, direct)) = manifest_target_info(rel, &abs, &fresh, &fhooks) else {
                    continue;
                };
                let tabs = root.join(&srel);
                let has_p = notes.iter().any(|m| m.starts_with(&pfx));
                if !tabs.is_file()
                    && has_p
                    && notes
                        .iter()
                        .filter(|m| m.starts_with(&pfx))
                        .all(|m| m.contains("does not exist"))
                {
                    notes.retain(|m| !m.starts_with(&pfx));
                    calm.push(format!(
                        "manifest valid; write referenced script {srel} next"
                    ));
                } else if tabs.is_file() {
                    if direct && std::fs::metadata(&tabs).is_ok_and(|m| !registry::is_exec(&m)) {
                        let ip = registry::script_interp(registry::ext_str(Path::new(&srel)))
                            .unwrap_or("sh");
                        notes.retain(|m| !(m.starts_with(&pfx) && m.contains("not executable")));
                        notes.push(format!("{rel}: script {srel} is not executable: run chmod +x or set command = \"{ip}\""));
                    }
                    if !(*checked && *has_diag) {
                        if let Err(e) = syntax_check_script(&tabs).await {
                            notes.push(format!("{rel}: {srel} syntax error: {e}"));
                        }
                    }
                }
            } else if !checked && !notes.iter().any(|m| m.starts_with(&pfx)) && abs.is_file() {
                if let Err(e) = syntax_check_script(&abs).await {
                    notes.push(format!("{rel}: syntax error: {e}"));
                }
            }
        }
        let ok_run = notes.is_empty()
            && calm.is_empty()
            && !tgts.iter().any(|x| x.2)
            && lm == ApprovalMode::Auto
            && *self.mode == ApprovalMode::Auto
            && self.hooks.fail_closed_reason().is_none()
            && fhooks.fail_closed_reason().is_none();
        if ok_run {
            self.run_ext_live_checks(tgts, &fresh, &fhooks, lm, &mut notes)
                .await;
        }
        let hit = tgts
            .iter()
            .find(|(r, ..)| notes.iter().any(|m| m.starts_with(&format!("{r}:"))));
        let card = (!notes.is_empty())
            .then(|| hit.or(tgts.first()).and_then(|(r, ..)| ext_fix_card(r)))
            .flatten();
        notes.extend(calm);
        if !notes.is_empty() {
            let tail = card.map_or(String::new(), |c| format!("\nCanonical example:\n{c}"));
            o.output
                .push_str(&format!("\n[ext check: {}{tail}]", notes.join("; ")));
        }
    }
    async fn commit(
        &mut self,
        call: &ToolCall,
        idx: usize,
        (args, mut o, ran, mut raw_cl): Ready,
        st: &mut RoundState,
        later: bool,
    ) {
        let n = call.function.name.as_str();
        let is_mut = self.reg.is_mutating(n);
        if ran.is_some() && o.ok && is_file_write(n) {
            let (chk, diag) = (
                tools::verify_command(&args).is_none(),
                o.output.contains("\n[diag:"),
            );
            let lm = self.core.approval_mode_canonical(self.canon);
            for raw in tools::edit_target_paths(&args) {
                let rels = crate::doctor::rel_ext_path(&raw, self.root)
                    .map_or_else(|| self.companion_ext_manifests(&raw, lm), |r| vec![r]);
                for rel in rels {
                    if let Some(e) = st.pending_ext_targets.iter_mut().find(|(r, ..)| *r == rel) {
                        (e.1, e.2) = (chk, diag);
                    } else {
                        st.pending_ext_targets.push((rel, chk, diag));
                    }
                }
            }
        }
        if !st.pending_ext_targets.is_empty() && !later {
            let targets = std::mem::take(&mut st.pending_ext_targets);
            self.validate_written_extensions(&targets, &mut o).await;
        }
        redact_outcome(&mut o, self.creds);
        if let Some(rc) = raw_cl.as_mut() {
            redact_str(rc, self.creds);
        }
        if ran.is_some() {
            self.run_post_hooks(n, &args, &o).await;
        }
        self.end(&call.id, &o);
        st.ef |= is_file_write(n) && !o.ok;
        let cl_out = raw_cl.as_deref().unwrap_or(&o.output);
        let Some((pre, dt)) = ran else {
            self.cl.record(n, &args, false, o.ok, cl_out, None);
            return;
        };
        let mutated = self.cl.record_with_sh(n, &args, true, (o.ok, cl_out, &o.py_sh), pre);
        if mutated && st.wave_last_ran == Some(idx) {
            self.cl.mark_par_wave_dirty();
        }
        if n == "bash" && !mutated {
            self.cl
                .observe_bash_time(dt, if o.ok { "" } else { cl_out });
        }
        count_usage(self.usage, self.reg, self.root, n, &args, o.ok);
        st.ran |= st.edited && tools::ran_shell_command(n, &args);
        st.edited |= mutated;
        if is_mut && (!matches!(st.keys[idx], ResourceKey::ReadBash) || mutated) {
            let cw =
                clean_write_paths(n, &args, (self.root, self.canon, &st.c_data), false).is_some();
            let aw = tools::edit_target_paths(&args)
                .iter()
                .any(|p| p.contains(".agents") || p.ends_with("AGENTS.md"));
            if is_file_write(n) && cw && !aw {
                st.reload = true;
            } else {
                st.ext = true;
                let par = matches!(
                    st.keys[idx],
                    ResourceKey::ReadCheckBash | ResourceKey::TestBash
                );
                if !(par && st.wave_last_ran.is_some_and(|l| idx != l)) && !cw {
                    self.reload_policy(st).await;
                }
            }
        }
    }
    async fn drain(&mut self, calls: &[ToolCall], st: &mut RoundState, cancel: bool) {
        let lim = if cancel {
            let Some(o) = st.ready[st.next..].iter().zip(&st.started[st.next..]).rposition(|(r, s)| r.is_some() || *s) else {
                return;
            };
            st.next + o + 1
        } else {
            calls.len()
        };
        while st.next < lim {
            let later = !cancel && (st.next + 1..calls.len()).any(|j| is_file_write(&calls[j].function.name));
            match st.ready[st.next].take() {
                Some(r) => self.commit(&calls[st.next], st.next, r, st, later).await,
                None if cancel && st.started[st.next] => self.end(&calls[st.next].id, &ToolOutcome::err(USER_CANCELLED)),
                None if cancel => self.msgs.push(ChatMessage::tool(&calls[st.next].id, USER_CANCELLED)),
                None => break,
            }
            st.next += 1;
        }
    }
    async fn check_approval(
        &mut self,
        n: &str,
        a: &Value,
        p: &PermissionDecision,
        b: bool,
    ) -> Option<(&'static str, bool)> {
        use {ApprovalMode::*, PermissionDecision as PD};
        let (am, is_mut) = (
            self.core.approval_mode_canonical(self.canon),
            self.reg.is_mutating(n),
        );
        match (b, am, p, is_mut) {
            (_, Readonly, _, true) => return Some(("This session is read-only; mutating tools are disabled. Explain what you would do instead.", false)),
            (_, Readonly, PD::Ask, false) => return Some(("This session is read-only; calls requiring approval are disabled.", false)),
            (true, m, PD::Ask, _) if m != Auto => return Some(("permission rule requires approval; re-run outside a concurrent batch", false)),
            (true, Ask, p, true) if !matches!(p, PD::Allow) => return Some(("action requires approval; re-run outside a concurrent batch", false)),
            (false, Ask, p, m) if !matches!(p, PD::Allow) && (matches!(p, PD::Ask) || m) => {}
            _ => return None,
        }
        let env = match self.reg.get(n).map(|s| &s.kind) {
            Some(registry::ToolKind::External(e)) => e.env.clone(),
            _ => Vec::new(),
        };
        let (id, (tx, rx)) = (uuid::Uuid::new_v4().to_string(), oneshot::channel::<bool>());
        crate::lock(&self.core.approvals).insert(id.clone(), tx);
        self.send(AgentEvent::ApprovalRequest {
            approval_id: id.clone(),
            name: n.into(),
            summary: registry::summarize_call(n, a),
            detail: approval_detail(a),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env,
        });
        let (lbl, out) = tokio::select! {
            r = rx => if matches!(r, Ok(true)) { ("approved", None) } else { ("declined", Some((DECLINED_MESSAGE, false))) },
            _ = self.cancel.cancelled() => ("cancelled", Some((USER_CANCELLED, true))),
            _ = tokio::time::sleep(APPROVAL_TIMEOUT) => ("timed_out", Some((APPROVAL_TIMEOUT_MESSAGE, false))),
        };
        crate::lock(&self.core.approvals).remove(&id);
        self.send(AgentEvent::ApprovalSettled {
            approval_id: id,
            outcome: lbl.into(),
        });
        self.core.refresh_saved_approval_modes();
        self.cl.invalidate_ws_cache();
        if out.is_none() && self.core.approval_mode_canonical(self.canon) == Readonly {
            Some((
                "This session is now read-only; the pending action was not executed.",
                false,
            ))
        } else {
            out
        }
    }
    fn next_clean_matching_edit(
        &self,
        calls: &[ToolCall],
        rem: &[usize],
        vc: &str,
        c_data: &Path,
    ) -> bool {
        let Some(&idx) = rem
            .first()
            .filter(|&&i| !is_cut_call(calls, i, self.cut.is_some()))
        else {
            return false;
        };
        let rn = calls[idx].function.name.as_str();
        let (true, Ok(nargs)) = (
            is_file_write(rn),
            serde_json::from_str::<Value>(&calls[idx].function.arguments),
        ) else {
            return false;
        };
        let ok = tools::verify_command(&nargs) == Some(vc)
            && clean_write_paths(rn, &nargs, (self.root, self.canon, c_data), true).is_some();
        let true = ok else { return false };
        let perm = tools::evaluate_permissions(self.perms, rn, &nargs);
        !matches!(perm, PermissionDecision::Deny { .. })
            && (*self.mode == ApprovalMode::Auto
                || (*self.mode != ApprovalMode::Readonly
                    && matches!(perm, PermissionDecision::Allow)))
    }
    async fn run_one_verify(&self, call_id: String, va: &Value) -> ToolOutcome {
        let caps = tools::OutputCaps {
            explicit_output_bytes: Some(self.caps.verify_output_bytes()),
            ..self.caps
        };
        CALL_ID
            .scope(
                call_id,
                self.reg.execute(
                    "bash",
                    va,
                    &self.core.data_dir,
                    self.root,
                    caps,
                    self.cancel.clone(),
                ),
            )
            .await
    }
    async fn maybe_append_err_ctx(&mut self, o: &mut ToolOutcome, ok: bool) {
        if !ok && self.hooks.is_empty() && !self.cancel.is_cancelled() {
            self.rc
                .append_bash_error_context(
                    o,
                    &self.core.data_dir,
                    self.caps.large_window,
                    Some(self.perms),
                    self.cancel,
                )
                .await;
        }
    }
    async fn verify_skip(
        &mut self,
        va: &Value,
        st: &mut RoundState,
        user_approved: bool,
    ) -> Option<String> {
        self.refresh_if_changed(st).await;
        let skip = match (*self.mode, tools::evaluate_permissions(self.perms, "bash", va)) {
            (ApprovalMode::Readonly, _) => Some("session is read-only".into()),
            (_, PermissionDecision::Deny { reason }) => Some(reason),
            (ApprovalMode::Ask, p)
                if !user_approved && !matches!(p, PermissionDecision::Allow) =>
            {
                Some("command requires approval".into())
            }
            _ => None,
        };
        if skip.is_some() || self.hooks.is_empty() {
            return skip;
        }
        match self.pre_gate("bash", va, st).await {
            (_, true) => Some(POLICY_CHANGED_DURING_HOOK.into()),
            (PreToolResult::Block { reason }, false) => Some(reason),
            (PreToolResult::Cancelled, false) => Some(USER_CANCELLED.into()),
            (PreToolResult::Allow, false) => None,
        }
    }
    async fn flush_deferred_verifies(
        &mut self,
        st: &mut RoundState,
        mut attach_to: Option<&mut ToolOutcome>,
    ) -> bool {
        let pending = std::mem::take(&mut st.deferred_verifies);
        if pending.is_empty() || self.cancel.is_cancelled() {
            return false;
        }
        let mut ran_any = false;
        for (vc, timeout, call_id) in pending {
            let va = verify_args(&vc, timeout);
            if let Some(reason) = self.verify_skip(&va, st, false).await {
                let tag = format!("\n[verify skipped: {reason}]");
                if let Some(o) = attach_to.as_deref_mut().filter(|o| !o.ok) {
                    o.output.push_str(&tag);
                } else {
                    notes::append_and_emit_note(self.core, self.sid, self.msgs, tag.trim_start());
                }
                continue;
            }
            let (pre, t0) = (self.cl.before_bash("bash", &va), Instant::now());
            let mut sub = self.run_one_verify(call_id, &va).await;
            let (dt, ok) = (t0.elapsed(), sub.ok);
            ran_any = true;
            self.refresh_creds();
            self.maybe_append_err_ctx(&mut sub, ok).await;
            redact_outcome(&mut sub, self.creds);
            let mutated = self.cl.record("bash", &va, true, ok, &sub.output, pre);
            if !mutated {
                self.cl
                    .observe_bash_time(dt, if ok { "" } else { &sub.output });
            }
            (st.edited, st.ran) = (st.edited | mutated, st.ran | st.edited | mutated);
            let tag = verify_tag(&sub);
            self.run_post_hooks("bash", &va, &sub).await;
            if let Some(o) = attach_to.as_deref_mut().filter(|o| !o.ok) {
                o.output.push_str(&tag);
                o.read_snapshots.extend(sub.read_snapshots);
            } else {
                if !sub.read_snapshots.is_empty() {
                    let mut dummy = ToolOutcome {
                        ok: false,
                        read_snapshots: std::mem::take(&mut sub.read_snapshots),
                        ..Default::default()
                    };
                    self.rc.observe("bash", &va, &mut dummy, false);
                }
                notes::append_and_emit_multiline_note(
                    self.core,
                    self.sid,
                    self.msgs,
                    tag.trim_start(),
                );
            }
        }
        if ran_any {
            self.reload_policy(st).await;
        }
        ran_any
    }
    async fn run_split_verifies(
        &mut self,
        (calls, grp, rem): (&[ToolCall], &[usize], &[usize]),
        (parsed, sv, checked_mode): (&[Value], &[Option<String>], &[ApprovalMode]),
        outs: &mut [WaveOut],
        ef: bool,
        st: &mut RoundState,
    ) {
        const DEDUP: &str = "\n[verify deduplicated; runs once on final edit]";
        let batch = grp.len() >= 2;
        for pos in 0..grp.len() {
            let Some(vc) = sv[pos].as_deref().filter(|_| outs[pos].0.ok) else {
                continue;
            };
            let later = &sv[pos + 1..];
            if later
                .iter()
                .enumerate()
                .any(|(d, v)| v.as_deref() == Some(vc) && outs[pos + 1 + d].0.ok)
            {
                outs[pos].0.output.push_str(DEDUP);
                continue;
            }
            let prev_t = st
                .deferred_verifies
                .iter()
                .position(|d| d.0 == vc)
                .and_then(|k| st.deferred_verifies.remove(k).1);
            let merged_t = (0..=pos)
                .filter(|&q| sv[q].as_deref() == Some(vc))
                .filter_map(|q| parsed[q]["timeout_secs"].as_u64())
                .chain(prev_t)
                .max();
            let no_other = later
                .iter()
                .enumerate()
                .all(|(d, v)| v.is_none() || !outs[pos + 1 + d].0.ok);
            self.refresh_if_changed(st).await;
            if !ef
                && !self.cancel.is_cancelled()
                && no_other
                && self.next_clean_matching_edit(calls, rem, vc, &st.c_data)
            {
                st.deferred_verifies
                    .push((vc.to_owned(), merged_t, calls[grp[pos]].id.clone()));
                outs[pos].0.output.push_str(DEDUP);
                continue;
            }
            if ef || self.cancel.is_cancelled() {
                if self.cancel.is_cancelled() {
                    st.deferred_verifies.clear();
                }
                let msg = if ef {
                    "\n[verify skipped: another edit in this batch failed]"
                } else {
                    "\n[verify cancelled]"
                };
                outs[pos].0.output.push_str(msg);
                continue;
            }
            let va = verify_args(vc, merged_t);
            let approved = !batch && checked_mode[pos] == ApprovalMode::Ask;
            if let Some(reason) = self.verify_skip(&va, st, approved).await {
                outs[pos].0.output.push_str(&format!("\n[verify skipped: {reason}]"));
                continue;
            }
            let sub = self.run_one_verify(calls[grp[pos]].id.clone(), &va).await;
            let (ok, tag, o) = (sub.ok, verify_tag(&sub), &mut outs[pos].0);
            (o.process_bytes, o.process_truncated) = (sub.process_bytes, sub.process_truncated);
            o.output.push_str(&tag);
            o.shell_sub_outcomes.push((vc.into(), sub));
            o.read_snapshots
                .retain(|s| tools::file_matches_stamp(&s.path, s.stamp));
            self.maybe_append_err_ctx(&mut outs[pos].0, ok).await;
        }
    }
    async fn run_group(
        &mut self,
        calls: &[ToolCall],
        grp: &[usize],
        rem: &[usize],
        st: &mut RoundState,
    ) -> bool {
        let carries = |i: &usize| matches!(&st.keys[*i], ResourceKey::VerifyWritePaths(_, vc) if st.deferred_verifies.iter().any(|d| d.0 == *vc));
        if !st.deferred_verifies.is_empty() && !grp.iter().any(carries) {
            self.flush_deferred_verifies(st, None).await;
        }
        let (batch, n_grp) = (grp.len() >= 2, grp.len());
        let (mut parsed, mut blocked, mut checked_mode) = (
            Vec::with_capacity(n_grp),
            Vec::with_capacity(n_grp),
            Vec::with_capacity(n_grp),
        );
        let err_slot = |m: &str| Some((Value::Null, ToolOutcome::err(m), None, None));
        for (pos, &idx) in grp.iter().enumerate() {
            let call = &calls[idx];
            let (n, raw) = (
                call.function.name.as_str(),
                call.function.arguments.as_str(),
            );
            let arg_res = if !batch && n.is_empty() {
                Err(
                    "tool call has an empty function name; use a known tool name from the schema"
                        .into(),
                )
            } else if let Some((l, r)) = self.cut.filter(|_| is_cut_call(calls, idx, true)) {
                let snip = notes::malformed_args_snippet(raw, None);
                Err(format!(
                    "{} Arguments sent: {snip}",
                    notes::cut_off_call_error(l, r)
                ))
            } else {
                tools::parse_tool_args(raw).map_err(|e| {
                    let snip = notes::malformed_args_snippet(raw, Some(&e));
                    format!("invalid JSON in tool arguments: {e}. The call did not run. Arguments sent: {snip}")
                })
            };
            let args = match arg_res {
                Ok(v) => v,
                Err(m) => {
                    self.start(call, Value::Null, st, idx);
                    parsed.push(Value::Null);
                    blocked.push(Some(ToolOutcome::err(m)));
                    checked_mode.push(*self.mode);
                    continue;
                }
            };
            self.start(call, args.clone(), st, idx);
            parsed.push(args);
            let ef = st.ef
                || (st.next..idx).any(|j| {
                    st.ready[j]
                        .as_ref()
                        .is_some_and(|r| !r.1.ok && is_file_write(&calls[j].function.name))
                });
            let skip = (matches!(n, "bash" | "py") && ef)
                .then_some(notes::EDIT_FAIL_SKIP_BASH)
                .or_else(|| self.cl.bash_loop_block(n, &parsed[pos]));
            if let Some(m) = skip {
                blocked.push(Some(ToolOutcome::err(m)));
                checked_mode.push(*self.mode);
                continue;
            }
            let (pre, ch) = self.pre_gate(n, &parsed[pos], st).await;
            if ch {
                st.eager.abort_all();
                self.flush_deferred_verifies(st, None).await;
                for &r in &grp[pos + 1..] {
                    self.start(
                        &calls[r],
                        serde_json::from_str(&calls[r].function.arguments).unwrap_or(Value::Null),
                        st,
                        r,
                    );
                }
                for &w in grp {
                    st.ready[w] = err_slot(POLICY_CHANGED_DURING_HOOK);
                }
                self.drain(calls, st, false).await;
                return false;
            }
            let (blk, cancel_range) = match pre {
                PreToolResult::Block { reason } => (Some(ToolOutcome::err(reason)), None),
                PreToolResult::Cancelled => (None, Some(&grp[..=pos])),
                PreToolResult::Allow => {
                    self.refresh_if_changed(st).await;
                    match tools::evaluate_permissions(self.perms, n, &parsed[pos]) {
                        PermissionDecision::Deny { reason } => {
                            (Some(ToolOutcome::err(reason)), None)
                        }
                        p => match self.check_approval(n, &parsed[pos], &p, batch).await {
                            Some((_, true)) => (None, Some(&grp[..=pos])),
                            Some((m, false)) => (Some(ToolOutcome::err(m)), None),
                            None => (None, None),
                        },
                    }
                }
            };
            if let Some(cs) = cancel_range {
                st.eager.abort_all();
                st.deferred_verifies.clear();
                for &p in cs {
                    st.ready[p] = err_slot(USER_CANCELLED);
                }
                self.drain(calls, st, true).await;
                return true;
            }
            blocked.push(blk);
            checked_mode.push(*self.mode);
        }
        let is_par = |i: usize| {
            matches!(
                st.keys[i],
                ResourceKey::ReadCheckBash | ResourceKey::TestBash
            )
        };
        let par_bash = grp.iter().filter(|&&i| is_par(i)).count() >= 2;
        let par_ok: Vec<_> = if par_bash {
            grp.iter()
                .copied()
                .enumerate()
                .filter(|&(p, i)| is_par(i) && blocked[p].is_none())
                .collect()
        } else {
            Vec::new()
        };
        let last_par = par_ok.last().map(|&(p, _)| p);
        st.wave_last_ran = par_ok.last().map(|&(_, i)| i);
        let mut wave_snap = par_ok
            .first()
            .and_then(|&(p, i)| self.cl.before_bash(&calls[i].function.name, &parsed[p]));
        let (mut split_v, mut exec_args) = (Vec::with_capacity(n_grp), parsed.clone());
        for (p, &idx) in grp.iter().enumerate() {
            let ok_s = calls.len() >= 2
                && blocked[p].is_none()
                && clean_write_paths(
                    &calls[idx].function.name,
                    &parsed[p],
                    (self.root, self.canon, &st.c_data),
                    true,
                )
                .is_some();
            let vc = ok_s
                .then(|| tools::verify_command(&parsed[p]).map(str::to_string))
                .flatten();
            if vc.is_some() {
                if let Some(m) = exec_args[p].as_object_mut() {
                    m.remove("verify");
                }
            }
            split_v.push(vc);
        }
        let use_eg = st.wave_idx == 0 && self.hooks.is_empty() && self.cut.is_none();
        let mut egs: Vec<_> = grp
            .iter()
            .enumerate()
            .map(|(pos, &idx)| {
                let (c, n) = (&calls[idx], calls[idx].function.name.as_str());
                let ok = use_eg
                    && blocked[pos].is_none()
                    && is_ro_tool(n)
                    && self.rc.lookup(n, &exec_args[pos]).is_none()
                    && !(n == "read_file" && self.rc.has_cached_read_target(&exec_args[pos]));
                ok.then(|| st.eager.take(&c.id, n, &c.function.arguments))
                    .flatten()
            })
            .collect();
        st.eager.abort_all();
        let me = &*self;
        let futs: Vec<_> = grp.iter().enumerate().map(|(pos, &idx)| {
            let (id, n) = (calls[idx].id.clone(), calls[idx].function.name.as_str());
            let (args, blk, call_mode) = (&exec_args[pos], blocked[pos].clone(), checked_mode[pos]);
            let pre = if par_bash && is_par(idx) { (Some(pos) == last_par).then(|| wave_snap.take()).flatten() }
                else { blk.is_none().then(|| me.cl.before_bash(n, &parsed[pos])).flatten() };
            let mut eg = AbortGuard(egs[pos].take());
            async move {
                if let Some(o) = blk { return (o, None); }
                me.core.refresh_saved_approval_modes();
                let live_mode = me.core.approval_mode_canonical(me.canon);
                let mut live_perms = None;
                if live_mode != call_mode {
                    if let Some(jh) = eg.0.take() {
                        jh.abort();
                    }
                    let fresh = Permissions::discover_for_mode(me.root, &me.core.data_dir, live_mode);
                    let mut tp = me.perms.clone();
                    tp.reload(fresh);
                    let p = tools::evaluate_permissions(&tp, n, args);
                    let denied = matches!(p, PermissionDecision::Deny { .. })
                        || (live_mode == ApprovalMode::Readonly
                            && (me.reg.is_mutating(n) || matches!(p, PermissionDecision::Ask)))
                        || (live_mode == ApprovalMode::Ask
                            && !matches!(p, PermissionDecision::Allow)
                            && (matches!(p, PermissionDecision::Ask) || me.reg.is_mutating(n)));
                    if denied {
                        return (
                            ToolOutcome::err("Execution mode changed while call was queued; this call was not executed. Request it again under the current mode."),
                            None,
                        );
                    }
                    live_perms = Some(tp);
                }
                let t0 = Instant::now();
                if let Some(jh) = eg.0.as_mut().filter(|_| !me.cancel.is_cancelled()) {
                    let awaited = tokio::select! {
                        biased;
                        _ = me.cancel.cancelled() => return (ToolOutcome::err("tool cancelled by user"), Some((pre, t0.elapsed()))),
                        res = jh => res,
                    };
                    eg.0 = None;
                    if let Ok(out) = awaited {
                        #[cfg(test)] record_eager_event(me.root, &id, "consumed");
                        return (out, Some((pre, t0.elapsed())));
                    }
                }
                drop(eg);
                let perms = live_perms.as_ref().unwrap_or(me.perms);
                let run = me.rc.run_checked(me.reg, n, args, me.core, me.caps, me.cancel, Some(perms), !me.hooks.is_empty());
                (CALL_ID.scope(id, run).await, Some((pre, t0.elapsed())))
            }
        }).collect();
        let mut outs = collect_bounded(futs, me.par).await;
        let ef = st.ef
            || grp
                .iter()
                .enumerate()
                .any(|(p, &i)| is_file_write(&calls[i].function.name) && !outs[p].0.ok);
        if split_v.iter().any(Option::is_some) {
            self.run_split_verifies(
                (calls, grp, rem),
                (&parsed, &split_v, &checked_mode),
                &mut outs,
                ef,
                st,
            )
            .await;
        }
        let mut needs_creds = false;
        let next_carries = rem.first().is_some_and(|&r| {
            let v: Option<Value> = is_file_write(&calls[r].function.name)
                .then(|| serde_json::from_str(&calls[r].function.arguments).ok())
                .flatten();
            v.as_ref()
                .and_then(tools::verify_command)
                .is_some_and(|vc| st.deferred_verifies.iter().any(|d| d.0 == vc))
        });
        if !st.deferred_verifies.is_empty() && (ef || !next_carries) {
            let attach = outs.iter_mut().rev().find(|(o, _)| !o.ok).map(|(o, _)| o);
            needs_creds |= self.flush_deferred_verifies(st, attach).await;
        }
        for ((&idx, args), (o, ran)) in grp.iter().zip(&parsed).zip(&mut outs) {
            if ran.is_some() {
                let n = calls[idx].function.name.as_str();
                self.rc.observe(n, args, o, self.reg.is_mutating(n));
                needs_creds |= !is_ro_tool(n);
            }
        }
        let raw_cl = dedup_wave_outputs(calls, grp, &mut outs);
        for (((&idx, args), (o, ran)), rc) in grp.iter().zip(parsed).zip(outs).zip(raw_cl) {
            st.ready[idx] = Some((args, o, ran, rc));
        }
        let cur_stamp = creds_files_stamp(&self.core.data_dir);
        if needs_creds || cur_stamp.is_none() || st.creds_stamp != cur_stamp {
            self.refresh_creds();
            st.creds_stamp = cur_stamp;
        }
        self.drain(calls, st, false).await;
        st.wave_last_ran = None;
        false
    }
    #[cfg(test)]
    pub(crate) async fn execute(
        self,
        calls: &[ToolCall],
        edited: bool,
        ran: bool,
    ) -> Option<(bool, bool, bool)> {
        self.execute_with_eager(calls, edited, ran, EagerPool::default())
            .await
    }
    pub(crate) async fn execute_with_eager(
        mut self,
        calls: &[ToolCall],
        edited: bool,
        ran: bool,
        eager: EagerPool,
    ) -> Option<(bool, bool, bool)> {
        let mut rep = calls.to_vec();
        for (i, c) in rep.iter_mut().enumerate() {
            if let Some((n, a)) =
                repair_call(c, is_cut_call(calls, i, self.cut.is_some()), self.reg)
            {
                (c.function.name, c.function.arguments) = (n, a.to_string());
            }
        }
        let mut st = RoundState {
            keys: vec![ResourceKey::Barrier; rep.len()],
            ready: (0..rep.len()).map(|_| None).collect(),
            started: vec![false; rep.len()],
            c_data: canonical_root(&self.core.data_dir),
            edited,
            ran,
            eager,
            ..Default::default()
        };
        self.rc.next_round();
        self.refresh(&mut st).await;
        if st.epoch != 0 || !self.hooks.is_empty() || self.cut.is_some() {
            st.eager.abort_all();
        }
        let false = self.cancel.is_cancelled() else {
            return None;
        };
        let (mut rem, mut first): (Vec<usize>, bool) = ((0..rep.len()).collect(), true);
        while !rem.is_empty() {
            if !std::mem::take(&mut first) {
                self.refresh(&mut st).await;
            }
            if self.cancel.is_cancelled() {
                st.eager.abort_all();
                self.drain(&rep, &mut st, true).await;
                return None;
            }
            for &i in &rem {
                st.keys[i] = self.classify(&rep, i, &st.c_data);
            }
            let keys: Vec<_> = rem.iter().map(|&i| st.keys[i].clone()).collect();
            let first_w = schedule_waves(&keys, self.hooks.is_empty()).swap_remove(0);
            let wave: Vec<usize> = first_w.into_iter().map(|k| rem[k]).collect();
            rem.retain(|i| !wave.contains(i));
            let false = self.run_group(&rep, &wave, &rem, &mut st).await else {
                return None;
            };
            st.wave_idx += 1;
        }
        self.flush_deferred_verifies(&mut st, None).await;
        if st.reload {
            self.reload_policy(&mut st).await;
        }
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
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: name.into(),
                arguments: args.to_string(),
            },
            extra_content: None,
        }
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
            let dir =
                std::env::temp_dir().join(format!("omx-batch-{tag}-{}", uuid::Uuid::new_v4()));
            let (data, root) = (dir.join("data"), dir.join("project"));
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            let (core, rx) = Core::new(data.clone()).unwrap();
            crate::trust::grant_trust(&data, &root, mode).unwrap();
            core.set_project_approval_mode(&root, mode).unwrap();
            let canon_root = crate::state::canonical_root(&root);
            let canon_data = crate::state::canonical_root(&data);
            let hooks = Hooks::discover_for_mode(&root, &data, mode);
            let permissions =
                TurnPermissions::new(Permissions::discover_for_mode(&root, &data, mode));
            let changes = ChangeWatch::new(&core, &root);
            let read_cache = tools::ReadCache::new(&root);
            Self {
                dir,
                root,
                canon_root,
                canon_data,
                core,
                registry: Arc::new(Registry::builtin_only()),
                hooks,
                permissions,
                policy_mode: mode,
                usage: TurnUsage::default(),
                read_cache,
                changes,
                cancelled: Arc::new(CancelToken::default()),
                rx,
            }
        }

        async fn run(&mut self, calls: &[ToolCall], messages: &mut Vec<ChatMessage>) -> bool {
            let mut closing = ClosingCheck::new(&self.root);
            let mut creds = Vec::new();
            ToolRoundCtx {
                core: &self.core,
                sid: "s-batch",
                reg: &self.registry,
                root: &self.root,
                canon: &self.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &self.cancelled,
                hooks: &mut self.hooks,
                perms: &mut self.permissions,
                mode: &mut self.policy_mode,
                par: 4,
                usage: &mut self.usage,
                rc: &mut self.read_cache,
                cl: &mut closing,
                chg: &mut self.changes,
                creds: &mut creds,
                cut: None,
                msgs: messages,
            }
            .execute(calls, false, false)
            .await
            .is_none()
        }
    }

    impl Drop for RoundHarness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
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
        let calls1 = vec![
            mk_call("c1", "read_file", multi_args.clone()),
            mk_call("c2", "read_file", single_args.clone()),
        ];
        assert!(!h.run(&calls1, &mut messages).await);
        let m1_0 = messages[0].content.as_deref().unwrap_or("");
        assert!(
            m1_0.contains("1 alpha1") && m1_0.contains("1 beta1"),
            "{m1_0}"
        );

        let mut messages2 = Vec::new();
        let calls2 = vec![
            mk_call("c3", "read_file", multi_args.clone()),
            mk_call("c4", "read_file", single_args.clone()),
        ];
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
        let calls3 = vec![
            mk_call("c5", "read_file", multi_args),
            mk_call("c6", "read_file", single_args),
        ];
        assert!(!h.run(&calls3, &mut messages3).await);
        let m3_0 = messages3[0].content.as_deref().unwrap_or("");
        assert!(
            m3_0.contains("1 beta_updated"),
            "modified file in multi-file batch must re-read from disk: {m3_0}"
        );
    }

    #[tokio::test]
    async fn per_resource_scheduler_disjoint_edits_same_file_order_ro_bash_and_fail_barrier() {
        let mut h = RoundHarness::new("sched", ApprovalMode::Auto);
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(h.root.join(name), format!("old_{name}\n")).unwrap();
        }
        let classify = |calls: &[ToolCall], h: &RoundHarness| -> Vec<ResourceKey> {
            let closing = ClosingCheck::new(&h.root);
            calls
                .iter()
                .map(|c| {
                    classify_call(
                        c,
                        false,
                        h.policy_mode,
                        &h.registry,
                        &h.permissions,
                        &closing,
                        &h.root,
                        &h.canon_root,
                        &h.canon_data,
                    )
                })
                .collect()
        };

        let r_e_r = vec![
            mk_call("r0", "read_file", json!({"path": "a.txt"})),
            mk_call(
                "r1",
                "edit_file",
                json!({"path": "b.txt", "old_string": "old_b.txt", "new_string": "old_b.txt"}),
            ),
            mk_call("r2", "read_file", json!({"path": "c.txt"})),
        ];
        assert_eq!(
            schedule_waves(&classify(&r_e_r, &h), true),
            vec![vec![0, 1, 2]]
        );

        let disjoint_edits = vec![
            mk_call(
                "e1",
                "edit_file",
                json!({"path": "a.txt", "old_string": "old_a.txt", "new_string": "new_a"}),
            ),
            mk_call(
                "e2",
                "edit_file",
                json!({"path": "b.txt", "old_string": "old_b.txt", "new_string": "new_b"}),
            ),
            mk_call(
                "e3",
                "edit_file",
                json!({"path": "c.txt", "old_string": "old_c.txt", "new_string": "new_c"}),
            ),
            mk_call(
                "e4",
                "edit_file",
                json!({"path": "d.txt", "old_string": "old_d.txt", "new_string": "new_d"}),
            ),
        ];
        assert_eq!(
            schedule_waves(&classify(&disjoint_edits, &h), true),
            vec![vec![0, 1, 2, 3]]
        );
        let mut msgs = Vec::new();
        assert!(!h.run(&disjoint_edits, &mut msgs).await);
        assert_eq!(
            msgs.iter()
                .map(|m| m.tool_call_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["e1", "e2", "e3", "e4"]
        );
        for name in ["a", "b", "c", "d"] {
            assert_eq!(
                std::fs::read_to_string(h.root.join(format!("{name}.txt"))).unwrap(),
                format!("new_{name}\n")
            );
        }

        let mixed = vec![
            mk_call(
                "m0",
                "write_file",
                json!({"path": "x.txt", "content": "v1\n"}),
            ),
            mk_call("m1", "read_file", json!({"path": "x.txt"})),
            mk_call("m2", "read_file", json!({"path": "b.txt"})),
            mk_call(
                "m3",
                "edit_file",
                json!({"path": "x.txt", "old_string": "v1", "new_string": "v2"}),
            ),
            mk_call("m4", "read_file", json!({"path": "x.txt"})),
        ];
        assert_eq!(
            schedule_waves(&classify(&mixed, &h), true),
            vec![vec![0, 2], vec![1], vec![3], vec![4]]
        );
        assert_eq!(
            schedule_waves(&classify(&mixed, &h), false),
            vec![vec![0], vec![1, 2], vec![3], vec![4]]
        );
        let mut msgs2 = Vec::new();
        assert!(!h.run(&mixed, &mut msgs2).await);
        assert_eq!(
            msgs2
                .iter()
                .map(|m| m.tool_call_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["m0", "m1", "m2", "m3", "m4"]
        );
        assert!(
            msgs2[1].content.as_deref().unwrap().contains("v1")
                || msgs2[1]
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with(tools::UNCHANGED_READ_PREFIX)
        );
        assert!(msgs2[2].content.as_deref().unwrap().contains("new_b"));
        assert!(
            msgs2[4].content.as_deref().unwrap().contains("v2")
                || msgs2[4]
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with(tools::UNCHANGED_READ_PREFIX)
        );
        assert_eq!(
            std::fs::read_to_string(h.root.join("x.txt")).unwrap(),
            "v2\n"
        );

        let ro_bash = vec![
            mk_call("b1", "bash", json!({"command": "wc -l a.txt"})),
            mk_call("b2", "bash", json!({"command": "cat b.txt | grep new_b"})),
            mk_call("b3", "read_file", json!({"path": "c.txt"})),
        ];
        assert_eq!(
            schedule_waves(&classify(&ro_bash, &h), true),
            vec![vec![0, 1, 2]]
        );
        let mut msgs3 = Vec::new();
        assert!(!h.run(&ro_bash, &mut msgs3).await);
        assert_eq!(
            msgs3
                .iter()
                .map(|m| m.tool_call_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["b1", "b2", "b3"]
        );
        assert!(msgs3[1].content.as_deref().unwrap().contains("new_b"));

        let fail_then_bash = vec![
            mk_call(
                "f0",
                "write_file",
                json!({"path": "a.txt", "content": "ok_a\n"}),
            ),
            mk_call("f1", "read_file", json!({"path": "a.txt"})),
            mk_call(
                "f2",
                "edit_file",
                json!({"path": "b.txt", "old_string": "NO_MATCH", "new_string": "z"}),
            ),
            mk_call("f3", "bash", json!({"command": "echo should_be_skipped"})),
            mk_call("f4", "bash", json!({"command": "touch never_created"})),
        ];
        let mut msgs4 = Vec::new();
        assert!(!h.run(&fail_then_bash, &mut msgs4).await);
        assert_eq!(
            msgs4
                .iter()
                .map(|m| m.tool_call_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["f0", "f1", "f2", "f3", "f4"]
        );
        assert!(
            msgs4[3]
                .content
                .as_deref()
                .unwrap()
                .contains(notes::EDIT_FAIL_SKIP_BASH),
            "{:?}",
            msgs4[3].content
        );
        assert!(
            msgs4[4]
                .content
                .as_deref()
                .unwrap()
                .contains(notes::EDIT_FAIL_SKIP_BASH),
            "{:?}",
            msgs4[4].content
        );
        assert!(!h.root.join("never_created").exists());

        let barriers = vec![
            mk_call(
                "p1",
                "write_file",
                json!({"path": ".openmax/permissions.toml", "content": ""}),
            ),
            mk_call(
                "p2",
                "edit_file",
                json!({"path": "a.txt", "old_string": "ok_a", "new_string": "x", "verify": "true"}),
            ),
        ];
        assert_eq!(
            classify(&barriers, &h),
            vec![ResourceKey::Barrier, ResourceKey::Barrier]
        );
    }

    #[test]
    fn safe_parallel_ro_bash_rejects_mutations_and_traps() {
        for safe in [
            "ls -la",
            "git log -n 5",
            "git diff --stat",
            "cat a.txt | grep foo | head -20",
            "LC_ALL=C sort a.txt | uniq -c",
            "wc -l src/lib.rs && head -n 5 src/lib.rs",
            "find . -name '*.rs'",
            "grep -rn \"foo bar\" src/",
            "sed -n '10,40p' src/lib.rs",
            "sed -n \"5p\" a.txt",
            "tree -L 2 src/",
        ] {
            assert!(is_safe_parallel_ro_bash(safe), "expected safe: {safe}");
        }
        for unsafe_cmd in [
            "",
            "rm -rf tmp",
            "echo hi > a.txt",
            "echo $(rm a)",
            "echo `id`",
            "cat <(ls)",
            "echo a &",
            "find . -delete",
            "find . -exec rm {} +",
            "find . '-delete'",
            "find . '-exec' touch pwn '+'",
            "find . \"-delete\"",
            "grep \"$HOME\" a.txt",
            "grep \"unterminated a.txt",
            "tree -o out.txt",
            "sed -n '1w pwn.txt' a.py",
            "sed -n '1e id' a.py",
            "git status",
            "git -c core.fsmonitor=evil log",
            "git '-c' core.fsmonitor=evil log",
            "git diff --ext-diff",
            "git diff '--output=pwn.txt'",
            "PAGER=/tmp/evil git -p log",
            "GIT_PAGER=/tmp/evil git log",
            "git grep -O/tmp/evil foo",
            "uniq a.txt b.txt",
            "sort -o out.txt a.txt",
            "sort -uo out.txt a.txt",
            "sort '-o' out.txt a.txt",
            "rg --pre evil foo",
            "rg '--pre=sh' foo",
            "tail -f log.txt",
            "tail -qf log.txt",
            "tail '-f' log.txt",
            "env rm -rf /",
            "LD_PRELOAD=/tmp/x.so ls",
            "cargo test",
            "sed -i 's/a/b/' f",
            "python3 -c 'print(1)'",
        ] {
            assert!(
                !is_safe_parallel_ro_bash(unsafe_cmd),
                "expected unsafe: {unsafe_cmd}"
            );
        }
        // H2: Free (glob/grep/list_dir) must conflict with WritePaths.
        assert!(keys_conflict(
            &ResourceKey::Free,
            &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])
        ));
        assert!(keys_conflict(
            &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")]),
            &ResourceKey::Free
        ));
    }

    #[tokio::test]
    async fn zero_hook_pre_tool_gate_skips_policy_refresh() {
        let mut h = RoundHarness::new("zero-hook", ApprovalMode::Auto);
        assert!(h.hooks.is_empty());
        h.core
            .set_project_approval_mode(&h.root, ApprovalMode::Ask)
            .unwrap();
        let mut closing = ClosingCheck::new(&h.root);
        let mut msgs = Vec::new();
        let mut creds = Vec::new();
        let mut st = RoundState {
            ready: vec![None],
            c_data: h.canon_data.clone(),
            ..Default::default()
        };
        let mut ctx = ToolRoundCtx {
            core: &h.core,
            sid: "s-zh",
            reg: &h.registry,
            root: &h.root,
            canon: &h.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h.cancelled,
            hooks: &mut h.hooks,
            perms: &mut h.permissions,
            mode: &mut h.policy_mode,
            par: 4,
            usage: &mut h.usage,
            rc: &mut h.read_cache,
            cl: &mut closing,
            chg: &mut h.changes,
            creds: &mut creds,
            cut: None,
            msgs: &mut msgs,
        };
        let (res, changed) = ctx
            .pre_gate("read_file", &json!({"path": "a.txt"}), &mut st)
            .await;
        assert!(matches!(res, PreToolResult::Allow) && !changed);
        assert_eq!(*ctx.mode, ApprovalMode::Auto);
        // C1: check_approval must NEVER allow mutating tools in Readonly or Ask batch mode.
        h.core
            .set_project_approval_mode(&h.root, ApprovalMode::Readonly)
            .unwrap();
        let blk_ro = ctx
            .check_approval(
                "write_file",
                &json!({"path": "a.txt", "content": "x"}),
                &PermissionDecision::Default,
                true,
            )
            .await;
        assert!(blk_ro.is_some_and(|(m, c)| m.contains("read-only") && !c));
        h.core
            .set_project_approval_mode(&h.root, ApprovalMode::Ask)
            .unwrap();
        let blk_ask = ctx
            .check_approval(
                "write_file",
                &json!({"path": "a.txt", "content": "x"}),
                &PermissionDecision::Default,
                true,
            )
            .await;
        assert!(blk_ask.is_some_and(|(m, c)| m.contains("approval") && !c));
    }

    #[tokio::test]
    async fn parallel_group_isolates_bash_progress_call_ids() {
        let h = RoundHarness::new("par-prog", ApprovalMode::Auto);
        let tok = Arc::new(CancelToken::default());
        h.core
            .cancel_flags
            .lock()
            .unwrap()
            .insert("s-pp".into(), tok.clone());
        h.core.send_agent(
            "s-pp",
            AgentEvent::ToolStart {
                call_id: "b1".into(),
                name: "bash".into(),
                args: json!({}),
            },
        );
        h.core.send_agent(
            "s-pp",
            AgentEvent::ToolStart {
                call_id: "r1".into(),
                name: "read_file".into(),
                args: json!({}),
            },
        );
        h.core.send_agent(
            "s-pp",
            AgentEvent::ToolStart {
                call_id: "b2".into(),
                name: "bash".into(),
                args: json!({}),
            },
        );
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
            mk_call(
                "c2",
                "edit_file",
                json!({"path": "alias.txt", "old_string": "one", "new_string": "ONE"}),
            ),
            mk_call(
                "c3",
                "edit_file",
                json!({"path": "b.txt", "old_string": "two", "new_string": "TWO"}),
            ),
        ];
        let mut closing = ClosingCheck::new(&h.root);
        let mut msgs = Vec::new();
        let mut creds = crate::providers::credentials(None, &h.core.data_dir);
        let res = ToolRoundCtx {
            core: &h.core,
            sid: "s-sr",
            reg: &h.registry,
            root: &h.root,
            canon: &h.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h.cancelled,
            hooks: &mut h.hooks,
            perms: &mut h.permissions,
            mode: &mut h.policy_mode,
            par: 4,
            usage: &mut h.usage,
            rc: &mut h.read_cache,
            cl: &mut closing,
            chg: &mut h.changes,
            creds: &mut creds,
            cut: None,
            msgs: &mut msgs,
        }
        .execute(&calls, false, false)
        .await;
        assert!(res.is_some());
        // Both edits through alias.txt -> b.txt and b.txt must preserve each other (serialized after re-classification!).
        assert_eq!(
            std::fs::read_to_string(h.root.join("b.txt")).unwrap(),
            "ONE\nTWO\n"
        );
        // Both old AND rotated keys must be redacted in BOTH ToolEnd event AND tool reply message!
        for secret in [old_key, rotated] {
            assert!(msgs
                .iter()
                .all(|m| !m.content.as_deref().unwrap_or("").contains(secret)));
        }
        let mut saw_end = false;
        while let Ok(env) = h.rx.try_recv() {
            if let AgentEvent::ToolEnd { output, .. } = env.event {
                saw_end = true;
                for secret in [old_key, rotated] {
                    assert!(
                        !output.contains(secret),
                        "secret leaked in ToolEnd: {output}"
                    );
                }
            }
        }
        assert!(saw_end);
    }

    #[tokio::test]
    async fn parallel_bash_lockfree_git_status_and_batch_end_ext_check() {
        // 1. Lock-free git status is ReadBash; bare git status remains Barrier.
        assert!(is_safe_parallel_ro_bash("git --no-optional-locks status"));
        assert!(is_safe_parallel_ro_bash(
            "GIT_OPTIONAL_LOCKS=0 git status --short"
        ));
        assert!(!is_safe_parallel_ro_bash("git status"));
        assert!(!is_safe_parallel_bash("git status"));

        // 2. ParallelBash strict allowlist (read/test/lint runners only; arbitrary scripts stay Barrier).
        for ok_par in [
            "pytest tests/a.py",
            "python3 -m pytest tests/a.py",
            "cd sub && pytest",
            "cargo test -p core",
            "npm test",
            "ruff check .",
            "git --no-optional-locks status",
        ] {
            assert!(
                is_safe_parallel_bash(ok_par),
                "expected ParallelBash: {ok_par}"
            );
        }
        for barrier in [
            "cd sub && python3 mutate.py",
            "git commit -m hi",
            "git add .",
            "pip install requests",
            "npm install lodash",
            "apt-get install -y jq",
            "setsid sleep 1 &",
            "nohup cmd &",
            "echo x > out.txt",
            "rm -f tmp.txt",
            "mkdir -p out",
            "echo x > .openmax/permissions.toml",
            "echo $(rm -rf tmp)",
            "sed -i 's/a/b/' f.txt",
            "python3 mutate.py",
            "ruff check --fix .",
        ] {
            assert!(
                !is_safe_parallel_bash(barrier),
                "expected Barrier: {barrier}"
            );
        }
        // Conflict matrix: TestBash runs concurrently with TestBash, conflicts with WritePaths/ReadPaths/Free/ReadBash/ReadCheckBash/Barrier.
        // ReadCheckBash runs concurrently with Free/ReadPaths/ReadBash/ReadCheckBash, conflicts with WritePaths/TestBash/Barrier.
        assert!(!keys_conflict(
            &ResourceKey::TestBash,
            &ResourceKey::TestBash
        ));
        assert!(keys_conflict(
            &ResourceKey::TestBash,
            &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])
        ));
        assert!(keys_conflict(
            &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")]),
            &ResourceKey::TestBash
        ));
        assert!(keys_conflict(
            &ResourceKey::TestBash,
            &ResourceKey::ReadPaths(vec![PathBuf::from("a.rs")])
        ));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::Free));
        assert!(keys_conflict(
            &ResourceKey::TestBash,
            &ResourceKey::ReadBash
        ));
        assert!(keys_conflict(
            &ResourceKey::TestBash,
            &ResourceKey::ReadCheckBash
        ));
        assert!(keys_conflict(&ResourceKey::TestBash, &ResourceKey::Barrier));
        assert!(!keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::Free
        ));
        assert!(!keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::ReadPaths(vec![PathBuf::from("a.rs")])
        ));
        assert!(!keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::ReadBash
        ));
        assert!(!keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::ReadCheckBash
        ));
        assert!(keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::WritePaths(vec![PathBuf::from("a.rs")])
        ));
        assert!(keys_conflict(
            &ResourceKey::ReadCheckBash,
            &ResourceKey::Barrier
        ));

        // Two TestBash calls schedule in ONE wave, separated from WritePaths.
        let mut h = RoundHarness::new("par-bash", ApprovalMode::Auto);
        std::fs::write(h.root.join("a.txt"), "one\n").unwrap();
        std::fs::write(
            h.root.join("test_p1.py"),
            "import unittest\nclass T(unittest.TestCase):\n    def test_1(self): print('111')\n",
        )
        .unwrap();
        std::fs::write(
            h.root.join("test_p2.py"),
            "import unittest\nclass T(unittest.TestCase):\n    def test_2(self): print('222')\n",
        )
        .unwrap();
        let closing = ClosingCheck::new(&h.root);
        let calls = vec![
            mk_call(
                "p1",
                "bash",
                json!({"command": "python3 -m unittest test_p1.py"}),
            ),
            mk_call(
                "p2",
                "bash",
                json!({"command": "python3 -m unittest test_p2.py"}),
            ),
            mk_call(
                "e1",
                "edit_file",
                json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
            ),
        ];
        let keys: Vec<_> = calls
            .iter()
            .map(|c| {
                classify_call(
                    c,
                    false,
                    h.policy_mode,
                    &h.registry,
                    &h.permissions,
                    &closing,
                    &h.root,
                    &h.canon_root,
                    &h.canon_data,
                )
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ResourceKey::TestBash,
                ResourceKey::TestBash,
                ResourceKey::WritePaths(vec![h.canon_root.join("a.txt")])
            ]
        );
        assert_eq!(schedule_waves(&keys, true), vec![vec![0, 1], vec![2]]);
        let mut msgs = Vec::new();
        assert!(!h.run(&calls, &mut msgs).await);
        assert!(msgs[0].content.as_deref().unwrap().contains("111"));
        assert!(msgs[1].content.as_deref().unwrap().contains("222"));
        assert_eq!(
            std::fs::read_to_string(h.root.join("a.txt")).unwrap(),
            "two\n"
        );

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
            assert!(
                !body.contains("does not exist"),
                "mid-batch false positive: {body}"
            );
            assert!(
                !body.contains("[ext check:"),
                "valid batch ext write should have zero ext check errors: {body}"
            );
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
            mk_call(
                "e_ok",
                "edit_file",
                json!({"path": "a.txt", "old_string": "hello", "new_string": "HELLO"}),
            ),
            mk_call(
                "e_bad",
                "edit_file",
                json!({"path": "b.txt", "old_string": "MISSING", "new_string": "X"}),
            ),
            mk_call("b_par", "bash", json!({"command": "python3 -m unittest"})),
            mk_call(
                "b_mut",
                "bash",
                json!({"command": format!("touch {}", marker.display())}),
            ),
        ];
        let closing = ClosingCheck::new(&h.root);
        let keys: Vec<_> = calls
            .iter()
            .map(|c| {
                classify_call(
                    c,
                    false,
                    h.policy_mode,
                    &h.registry,
                    &h.permissions,
                    &closing,
                    &h.root,
                    &h.canon_root,
                    &h.canon_data,
                )
            })
            .collect();
        assert_eq!(
            schedule_waves(&keys, true),
            vec![vec![0, 1], vec![2], vec![3]]
        );
        let mut msgs = Vec::new();
        assert!(!h.run(&calls, &mut msgs).await);
        assert_eq!(
            std::fs::read_to_string(h.root.join("a.txt")).unwrap(),
            "HELLO\n"
        );
        assert!(
            !marker.exists(),
            "dependent Wave 2 mutating bash must not spawn after Wave 1 edit failure"
        );
        assert_eq!(
            msgs[2].content.as_deref(),
            Some(format!("Error: {}", notes::EDIT_FAIL_SKIP_BASH).as_str())
        );
        assert_eq!(
            msgs[3].content.as_deref(),
            Some(format!("Error: {}", notes::EDIT_FAIL_SKIP_BASH).as_str())
        );

        // 2. write_file on .openmax/tools/bad.py without verify already ran Tier-1 syntax check ([diag:]),
        //    so validate_written_extensions skips the redundant second worker::syntax_check!
        let bad_py =
            "# @openmax {\"name\":\"bad\",\"description\":\"d\"}\ndef broken(x):\n    return = 1\n";
        let mut msgs_diag = Vec::new();
        assert!(
            !h.run(
                &[mk_call(
                    "w1",
                    "write_file",
                    json!({"path": ".openmax/tools/bad.py", "content": bad_py})
                )],
                &mut msgs_diag
            )
            .await
        );
        let out1 = msgs_diag[0].content.as_deref().unwrap_or("");
        assert!(
            out1.contains("[diag:"),
            "write_file must report syntax error via [diag:]: {out1}"
        );
        assert!(
            !out1.contains("[ext check:"),
            "must not duplicate syntax_check in [ext check:]: {out1}"
        );

        // 3. write_file WITH verify skipped Tier-1 check, so validate_written_extensions STILL catches syntax error;
        //    likewise an unchecked target (e.g. bash-written) STILL runs worker::syntax_check!
        let bad_py2 = "# @openmax {\"name\":\"bad2\",\"description\":\"d\"}\ndef broken(x):\n    return = 1\n";
        let mut msgs_v = Vec::new();
        assert!(
            !h.run(
                &[mk_call(
                    "w2",
                    "write_file",
                    json!({"path": ".openmax/tools/bad2.py", "content": bad_py2, "verify": "true"})
                )],
                &mut msgs_v
            )
            .await
        );
        let out2 = msgs_v[0].content.as_deref().unwrap_or("");
        assert!(
            out2.contains("[ext check:") && out2.contains("syntax error:"),
            "unchecked verify-write must still run syntax_check: {out2}"
        );

        let mut closing2 = ClosingCheck::new(&h.root);
        let mut creds = Vec::new();
        let mut dummy_msgs = Vec::new();
        let ctx = ToolRoundCtx {
            core: &h.core,
            sid: "s-ext",
            reg: &h.registry,
            root: &h.root,
            canon: &h.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h.cancelled,
            hooks: &mut h.hooks,
            perms: &mut h.permissions,
            mode: &mut h.policy_mode,
            par: 4,
            usage: &mut h.usage,
            rc: &mut h.read_cache,
            cl: &mut closing2,
            chg: &mut h.changes,
            creds: &mut creds,
            cut: None,
            msgs: &mut dummy_msgs,
        };
        let mut o = ToolOutcome::ok("ok".into());
        ctx.validate_written_extensions(&[(".openmax/tools/bad.py".into(), false, false)], &mut o)
            .await;
        assert!(
            o.output.contains("[ext check:") && o.output.contains("syntax error:"),
            "unchecked path must still run syntax_check: {}",
            o.output
        );
    }

    #[tokio::test]
    async fn apex_v14a_dag_wave1_unblocking_and_write_time_checks() {
        // 1. DAG Wave 1 Unblocking: [read_file, grep, ruff check .] schedule into ONE Wave 1;
        //    cargo check/clippy (runs build.rs) stays TestBash (NOT ReadCheckBash) so it never races Wave 1 reads!
        let mut h = RoundHarness::new("v14a-dag-ext", ApprovalMode::Auto);
        std::fs::write(h.root.join("a.rs"), "fn main() {}\n").unwrap();
        let closing = ClosingCheck::new(&h.root);
        let calls = [
            mk_call("r1", "read_file", json!({"path": "a.rs"})),
            mk_call("g1", "grep", json!({"pattern": "main"})),
            mk_call("c1", "bash", json!({"command": "ruff check ."})),
        ];
        let keys: Vec<_> = calls
            .iter()
            .map(|c| {
                classify_call(
                    c,
                    false,
                    h.policy_mode,
                    &h.registry,
                    &h.permissions,
                    &closing,
                    &h.root,
                    &h.canon_root,
                    &h.canon_data,
                )
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ResourceKey::ReadPaths(vec![h.canon_root.join("a.rs")]),
                ResourceKey::Free,
                ResourceKey::ReadCheckBash
            ]
        );
        assert_eq!(
            schedule_waves(&keys, true),
            vec![vec![0, 1, 2]],
            "read_file + grep + ruff check MUST share Wave 1"
        );
        let cargo_calls = [
            mk_call("r1", "read_file", json!({"path": "a.rs"})),
            mk_call("g1", "grep", json!({"pattern": "main"})),
            mk_call("c1", "bash", json!({"command": "cargo check"})),
        ];
        let ckeys: Vec<_> = cargo_calls
            .iter()
            .map(|c| {
                classify_call(
                    c,
                    false,
                    h.policy_mode,
                    &h.registry,
                    &h.permissions,
                    &closing,
                    &h.root,
                    &h.canon_root,
                    &h.canon_data,
                )
            })
            .collect();
        assert_eq!(ckeys[2], ResourceKey::TestBash);
        assert_eq!(
            schedule_waves(&ckeys, true),
            vec![vec![0, 1], vec![2]],
            "CE-6A: cargo check must not race Wave 1 reads"
        );

        // ReadCheckBash vs TestBash vs Barrier classification matrix.
        for rc in [
            "cargo metadata",
            "tsc --noEmit",
            "mypy src/",
            "python3 -m mypy src/",
            "ruff check .",
            "pyright",
            "go vet ./...",
            "eslint src/",
            "prettier --check src/",
            "openmax --check",
        ] {
            assert_eq!(
                classify_parallel_bash(rc),
                Some(ResourceKey::ReadCheckBash),
                "expected ReadCheckBash: {rc}"
            );
        }
        for tb in [
            "cargo check",
            "cargo clippy --all-targets",
            "cargo test",
            "pytest tests/",
            "tsc",
            "go test ./...",
            "npm test",
        ] {
            assert_eq!(
                classify_parallel_bash(tb),
                Some(ResourceKey::TestBash),
                "expected TestBash: {tb}"
            );
        }
        for bar in [
            "eslint --fix src/",
            "ruff check --fix .",
            "cargo clippy --fix",
            "prettier --write .",
            "eslint -o out.json src/",
        ] {
            assert_eq!(
                classify_parallel_bash(bar),
                None,
                "mutating linter must stay Barrier: {bar}"
            );
        }

        // 2. Live hook dry-run catches runtime NameError / ZeroDivisionError on SAME write turn
        //    and appends canonical fix card without polluting workspace!
        let crash_hook = "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\ndef check(ev):\n    return 1 / 0\n";
        let mut msgs = Vec::new();
        assert!(
            !h.run(
                &[mk_call(
                    "w_hk",
                    "write_file",
                    json!({"path": ".openmax/hooks/crash.py", "content": crash_hook})
                )],
                &mut msgs
            )
            .await
        );
        let out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            out.contains("[ext check:") && out.contains("ZeroDivisionError"),
            "dry-run must catch runtime error on write turn: {out}"
        );
        assert!(
            out.contains("Canonical example:") && out.contains("def check(event):"),
            "broken hook must include fix card: {out}"
        );
        std::fs::remove_file(h.root.join(".openmax/hooks/crash.py")).unwrap();

        // Dry-run runs in temp dir (no workspace pollution) and respects ApprovalMode::Ask/Readonly!
        let touch_hook = "# @openmax {\"event\":\"post_tool_use\"}\ndef check(ev):\n    open('polluted_ws.txt', 'w').write('x')\n    return True\n";
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_hk2",
                    "write_file",
                    json!({"path": ".openmax/hooks/touch_rel.py", "content": touch_hook})
                )],
                &mut msgs
            )
            .await
        );
        assert!(
            !h.root.join("polluted_ws.txt").exists(),
            "hook dry-run must NEVER write into workspace root"
        );
        std::fs::remove_file(h.root.join(".openmax/hooks/touch_rel.py")).unwrap();

        let mut h_ask = RoundHarness::new("v14a-ask-gate", ApprovalMode::Ask);
        std::fs::create_dir_all(h_ask.root.join(".openmax/hooks")).unwrap();
        std::fs::write(h_ask.root.join(".openmax/hooks/crash_ask.py"), crash_hook).unwrap();
        let mut closing_ask = ClosingCheck::new(&h_ask.root);
        let mut creds_ask = Vec::new();
        let mut msgs_ask = Vec::new();
        let ctx_ask = ToolRoundCtx {
            core: &h_ask.core,
            sid: "s-ask",
            reg: &h_ask.registry,
            root: &h_ask.root,
            canon: &h_ask.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h_ask.cancelled,
            hooks: &mut h_ask.hooks,
            perms: &mut h_ask.permissions,
            mode: &mut h_ask.policy_mode,
            par: 4,
            usage: &mut h_ask.usage,
            rc: &mut h_ask.read_cache,
            cl: &mut closing_ask,
            chg: &mut h_ask.changes,
            creds: &mut creds_ask,
            cut: None,
            msgs: &mut msgs_ask,
        };
        let mut o_ask = ToolOutcome::ok("ok".into());
        ctx_ask
            .validate_written_extensions(
                &[(".openmax/hooks/crash_ask.py".into(), true, false)],
                &mut o_ask,
            )
            .await;
        assert!(
            !o_ask.output.contains("ZeroDivisionError"),
            "Ask mode must NEVER execute hooks at write time: {}",
            o_ask.output
        );

        // 3. Companion-script calm status when manifest written BEFORE referenced script (NO error, NO fix card!).
        let comp_toml = "name = \"comp\"\ndescription = \"d\"\ncommand = \"python3\"\nargs = [\"scripts/comp.py\"]\n[example]\nargs = {}\n";
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_comp",
                    "write_file",
                    json!({"path": ".openmax/tools/comp.toml", "content": comp_toml})
                )],
                &mut msgs
            )
            .await
        );
        let comp_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            comp_out.contains(
                "[ext check: manifest valid; write referenced script scripts/comp.py next]"
            ),
            "expected calm status: {comp_out}"
        );
        assert!(
            !comp_out.contains("Canonical example:"),
            "calm status must not emit fix card: {comp_out}"
        );

        // 4. External script target syntax check + missing +x explicit 1-line fix!
        std::fs::create_dir_all(h.root.join("scripts")).unwrap();
        std::fs::write(h.root.join("scripts/comp.py"), "def broken(:\n    pass\n").unwrap();
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_comp2",
                    "write_file",
                    json!({"path": ".openmax/tools/comp.toml", "content": comp_toml})
                )],
                &mut msgs
            )
            .await
        );
        let syn_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            syn_out.contains("scripts/comp.py syntax error:"),
            "manifest write must syntax-check referenced script: {syn_out}"
        );
        std::fs::remove_file(h.root.join(".openmax/tools/comp.toml")).unwrap();

        #[cfg(unix)]
        {
            std::fs::write(h.root.join("scripts/noexec_gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
            let hk_toml = "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"./scripts/noexec_gate.sh\"\n";
            msgs.clear();
            assert!(
                !h.run(
                    &[mk_call(
                        "w_noexec",
                        "write_file",
                        json!({"path": ".openmax/hooks/noexec.toml", "content": hk_toml})
                    )],
                    &mut msgs
                )
                .await
            );
            let nx_out = msgs[0].content.as_deref().unwrap_or("");
            assert!(nx_out.contains("script ./scripts/noexec_gate.sh is not executable: run chmod +x or set command = \"sh\""), "expected 1-line +x fix: {nx_out}");
            std::fs::remove_file(h.root.join(".openmax/hooks/noexec.toml")).unwrap();
        }

        // 5. JIT 3-line canonical fix cards on broken tool TOML and skill.
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_bad_t",
                    "write_file",
                    json!({"path": ".openmax/tools/bad_t.toml", "content": "name = \"bad_t\"\n"})
                )],
                &mut msgs
            )
            .await
        );
        let bt_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            bt_out.contains("[ext check:")
                && bt_out.contains("Canonical example:")
                && bt_out.contains("command = \"python3\""),
            "bt_out={bt_out}"
        );
        std::fs::remove_file(h.root.join(".openmax/tools/bad_t.toml")).unwrap();

        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_bad_sk",
                    "write_file",
                    json!({"path": ".agents/skills/bad-sk/SKILL.md", "content": "no frontmatter\n"})
                )],
                &mut msgs
            )
            .await
        );
        let sk_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            sk_out.contains("[ext check:")
                && sk_out.contains("Canonical example:")
                && sk_out.contains("name: my-skill"),
            "sk_out={sk_out}"
        );

        // 6. H2: [example] with `env` requires EXPLICIT PermissionDecision::Allow (never runs on Default)!
        let env_var = format!("OMX_V14A_UNIT_EX_{}", std::process::id());
        std::env::remove_var(&env_var);
        let env_marker = h.root.join("env_ex_ran.txt");
        let env_py = format!(
            "# @openmax {{\"description\":\"env ex\",\"env\":[\"{env_var}\"],\"example\":{{\"args\":{{}},\"expect_regex\":\"val=ok14\"}}}}\nimport os\ndef run() -> str:\n    open({:?}, 'w').write('ran')\n    return 'val=' + os.environ['{env_var}']\n",
            env_marker.to_string_lossy()
        );
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w_env_def",
                    "write_file",
                    json!({"path": ".openmax/tools/env_ex.py", "content": env_py})
                )],
                &mut msgs
            )
            .await
        );
        assert!(
            !env_marker.exists(),
            "[example] with env MUST NOT execute without explicit allow"
        );

        let mut h_allow = RoundHarness::new("v14a-env-allow", ApprovalMode::Auto);
        std::fs::create_dir_all(h_allow.root.join(".openmax")).unwrap();
        std::fs::write(
            h_allow.root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"env_ex\"\n",
        )
        .unwrap();
        h_allow.permissions = TurnPermissions::new(Permissions::discover_for_mode(
            &h_allow.root,
            &h_allow.core.data_dir,
            ApprovalMode::Auto,
        ));
        let env_py_allow = format!(
            "# @openmax {{\"description\":\"env ex\",\"env\":[\"{env_var}\"],\"example\":{{\"args\":{{}},\"expect_regex\":\"val=ok14\"}}}}\nimport os\ndef run() -> str:\n    return 'val=' + os.environ['{env_var}']\n"
        );
        msgs.clear();
        assert!(
            !h_allow
                .run(
                    &[mk_call(
                        "w_env1",
                        "write_file",
                        json!({"path": ".openmax/tools/env_ex.py", "content": env_py_allow})
                    )],
                    &mut msgs
                )
                .await
        );
        let miss_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            miss_out.contains(&format!("missing env var(s) {env_var}")),
            "expected missing env var report with explicit allow: {miss_out}"
        );

        std::env::set_var(&env_var, "ok14");
        msgs.clear();
        assert!(
            !h_allow
                .run(
                    &[mk_call(
                        "w_env2",
                        "write_file",
                        json!({"path": ".openmax/tools/env_ex.py", "content": env_py_allow})
                    )],
                    &mut msgs
                )
                .await
        );
        std::env::remove_var(&env_var);
        let ok_out = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            !ok_out.contains("[ext check:"),
            "valid [example] with explicit allow & env set must pass cleanly: {ok_out}"
        );
    }

    #[tokio::test]
    async fn c4_and_h2_read_check_bash_bypasses_and_dry_run_permission_gates() {
        // C4: all 4 ReadCheckBash classification bypass classes MUST return None (Barrier)!
        for bypass in [
            // 1) Quoted / backslash-escaped tokens
            "cargo clippy \"--fix\"",
            "cargo clippy '--fix'",
            "cargo clippy --\\fix",
            "ruff check \"--fix\"",
            "openmax --check \"--run-examples\"",
            "eslint \"--fix\" src/",
            "tsc --noEmit \"false\"",
            // 2) python/python3 -m after -c or positional
            "python3 -c 'import os' -m mypy",
            "python3 -c import_os -m mypy",
            "python3 -uc print -m mypy",
            "python3 mutate.py -m mypy",
            "python3 - -m mypy",
            "python -c x -m pytest",
            // 3) cargo/go/ruff/biome subcommand not at r.first() (only single +toolchain for cargo)
            "cargo --manifest-path check run",
            "cargo +nightly --manifest-path check run",
            "cargo +nightly +beta check",
            "go -C /tmp vet",
            "ruff --config check format",
            "ruff clean",
            "biome --config check format",
            "biome init",
            // 4) Extended mutating denylist + attached -o... + tsc --noEmit false
            "biome check --apply .",
            "biome check --apply-unsafe .",
            "biome lint --write .",
            "ruff check --add-noqa .",
            "ruff check --fix-only .",
            "ruff check --unsafe-fixes .",
            "ruff check -oout.txt .",
            "ruff check --output-file=out.txt .",
            "pyright --createstub foo",
            "tsc --noEmit --emitDeclarationOnly",
            "tsc -b --noEmit",
            "tsc --build --noEmit",
            "tsc --noEmit false",
            "tsc --noEmit=false",
            "eslint -oout.json src/",
            "flake8 --output-file out.txt",
            "flake8 --output-file=out.txt",
            "mypy --html-report out src/",
            "mypy --xml-report=out src/",
            "mypy --junit-xml out.xml src/",
            "mypy --txt-report out src/",
            "mypy --linecount-report out src/",
            "mypy --cobertura-xml-report out src/",
            "python3 -m mypy --html-report out src/",
        ] {
            assert_eq!(
                classify_parallel_bash(bypass),
                None,
                "C4 bypass MUST stay Barrier: {bypass}"
            );
        }
        // Legitimate ReadCheckBash commands still classify properly; cargo check/clippy are TestBash (CE-6A).
        for ok_rc in [
            "cargo metadata",
            "go vet ./...",
            "python3 -u -B -m mypy src/",
            "ruff check .",
            "biome check .",
            "biome lint src/",
            "biome ci .",
            "tsc --noEmit",
            "openmax --check",
        ] {
            assert_eq!(
                classify_parallel_bash(ok_rc),
                Some(ResourceKey::ReadCheckBash),
                "expected ReadCheckBash: {ok_rc}"
            );
        }
        assert_eq!(
            classify_parallel_bash("cargo +nightly clippy --all-targets"),
            Some(ResourceKey::TestBash)
        );
        assert_eq!(
            classify_parallel_bash("cargo check"),
            Some(ResourceKey::TestBash)
        );

        // H2: permissions.toml denying or asking on `bash` MUST block dry_run_hook!
        for effect in ["deny", "ask"] {
            let mut h = RoundHarness::new(&format!("h2-bash-{effect}"), ApprovalMode::Auto);
            std::fs::create_dir_all(h.root.join(".openmax")).unwrap();
            std::fs::write(
                h.root.join(".openmax/permissions.toml"),
                format!("[[rules]]\neffect = \"{effect}\"\ntool = \"bash\"\n"),
            )
            .unwrap();
            h.permissions = TurnPermissions::new(Permissions::discover_for_mode(
                &h.root,
                &h.core.data_dir,
                ApprovalMode::Auto,
            ));
            let marker = h.root.join("dry_ran.txt");
            let hk = format!(
                "# @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"read_file\"}}\ndef check(ev):\n    open({:?}, 'w').write('ran')\n    return 1 / 0\n",
                marker.to_string_lossy()
            );
            let mut msgs = Vec::new();
            assert!(
                !h.run(
                    &[mk_call(
                        "w1",
                        "write_file",
                        json!({"path": ".openmax/hooks/g.py", "content": hk})
                    )],
                    &mut msgs
                )
                .await
            );
            assert!(
                !marker.exists(),
                "permissions.toml {effect} on bash MUST block dry_run_hook"
            );
            assert!(!msgs[0]
                .content
                .as_deref()
                .unwrap_or("")
                .contains("ZeroDivisionError"));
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
        h_stale
            .core
            .set_project_approval_mode(&h_stale.root, ApprovalMode::Ask)
            .unwrap();
        let mut closing = ClosingCheck::new(&h_stale.root);
        let mut creds = Vec::new();
        let mut dummy_msgs = Vec::new();
        let ctx = ToolRoundCtx {
            core: &h_stale.core,
            sid: "s-stale",
            reg: &h_stale.registry,
            root: &h_stale.root,
            canon: &h_stale.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h_stale.cancelled,
            hooks: &mut h_stale.hooks,
            perms: &mut h_stale.permissions,
            mode: &mut h_stale.policy_mode,
            par: 4,
            usage: &mut h_stale.usage,
            rc: &mut h_stale.read_cache,
            cl: &mut closing,
            chg: &mut h_stale.changes,
            creds: &mut creds,
            cut: None,
            msgs: &mut dummy_msgs,
        };
        let mut o = ToolOutcome::ok("ok".into());
        ctx.validate_written_extensions(&[(".openmax/hooks/stale.py".into(), true, false)], &mut o)
            .await;
        assert!(
            !marker_stale.exists() && !o.output.contains("ZeroDivisionError"),
            "live non-Auto mode must block dry_run_hook: {}",
            o.output
        );
    }

    #[tokio::test]
    async fn apex_v14b_verify_dedup_py_gates_and_pre_validation_repair() {
        // 1. Identical-verify deduplication across disjoint edits + disjoint read + cross-wave same-file edits.
        let mut h = RoundHarness::new("v14b-vdedup", ApprovalMode::Auto);
        std::fs::write(h.root.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(h.root.join("src/b.rs"), "pub fn b() -> i32 { 1 }\n").unwrap();
        std::fs::write(h.root.join("src/c.rs"), "pub fn c() -> i32 { 1 }\n").unwrap();
        let vcount = h.root.join("vcount.log");
        let vcmd = format!("echo ran >> {}", vcount.display());
        let mut msgs = Vec::new();
        assert!(!h.run(&[
            mk_call("e1", "edit_file", json!({"path": "src/a.rs", "old_string": "{ 1 }", "new_string": "{ 2 }", "verify": vcmd})),
            mk_call("e2", "edit_file", json!({"path": "src/b.rs", "old_string": "{ 1 }", "new_string": "{ 2 }", "verify": vcmd})),
            mk_call("r1", "read_file", json!({"path": "src/c.rs"})),
        ], &mut msgs).await);
        assert_eq!(
            std::fs::read_to_string(&vcount).unwrap().lines().count(),
            1,
            "identical verify must run ONCE"
        );
        assert!(msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("[verify deduplicated; runs once on final edit]"));
        assert!(msgs[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[verify exit 0]"));
        assert!(msgs[2].content.as_deref().unwrap().contains("pub fn c()"));

        // Distinct verify commands BOTH run.
        let v2 = h.root.join("v2.log");
        let vcmd2 = format!("echo ran2 >> {}", v2.display());
        let mut msgs2 = Vec::new();
        assert!(!h.run(&[
            mk_call("d1", "edit_file", json!({"path": "src/a.rs", "old_string": "{ 2 }", "new_string": "{ 3 }", "verify": vcmd})),
            mk_call("d2", "edit_file", json!({"path": "src/b.rs", "old_string": "{ 2 }", "new_string": "{ 3 }", "verify": vcmd2})),
        ], &mut msgs2).await);
        assert_eq!(std::fs::read_to_string(&vcount).unwrap().lines().count(), 2);
        assert_eq!(std::fs::read_to_string(&v2).unwrap().lines().count(), 1);

        // Cross-wave same-file edits with identical verify run verify ONCE.
        let mut msgs3 = Vec::new();
        assert!(!h.run(&[
            mk_call("w1", "edit_file", json!({"path": "src/a.rs", "old_string": "{ 3 }", "new_string": "{ 4 }", "verify": vcmd})),
            mk_call("w2", "edit_file", json!({"path": "src/a.rs", "old_string": "{ 4 }", "new_string": "{ 5 }", "verify": vcmd})),
        ], &mut msgs3).await);
        assert_eq!(
            std::fs::read_to_string(&vcount).unwrap().lines().count(),
            3,
            "cross-wave identical verify must run ONCE"
        );
        assert!(msgs3[0]
            .content
            .as_deref()
            .unwrap()
            .contains("[verify deduplicated"));
        assert!(msgs3[1]
            .content
            .as_deref()
            .unwrap()
            .contains("[verify exit 0]"));

        // 2. py security parity: Barrier classification, Readonly block, Ask gate, and hooks.
        let cl = ClosingCheck::new(&h.root);
        assert_eq!(
            classify_call(
                &mk_call("p0", "py", json!({"code": "1+1"})),
                false,
                ApprovalMode::Auto,
                &h.registry,
                &h.permissions,
                &cl,
                &h.root,
                &h.canon_root,
                &h.canon_data
            ),
            ResourceKey::Barrier
        );
        let mut h_ro = RoundHarness::new("v14b-py-ro", ApprovalMode::Readonly);
        let mut ro_msgs = Vec::new();
        assert!(
            !h_ro
                .run(
                    &[mk_call(
                        "p1",
                        "py",
                        json!({"code": "open('bad.txt','w').write('x')"})
                    )],
                    &mut ro_msgs
                )
                .await
        );
        assert!(
            ro_msgs[0].content.as_deref().unwrap().contains("read-only")
                && !h_ro.root.join("bad.txt").exists()
        );

        let mut h_ask = RoundHarness::new("v14b-py-ask", ApprovalMode::Ask);
        let core_decl = h_ask.core.clone();
        let mut rx_ask = std::mem::replace(&mut h_ask.rx, tokio::sync::mpsc::unbounded_channel().1);
        let decliner = tokio::spawn(async move {
            while let Some(ev) = rx_ask.recv().await {
                if let AgentEvent::ApprovalRequest {
                    approval_id, name, ..
                } = ev.event
                {
                    assert_eq!(name, "py");
                    core_decl.respond_approval(&approval_id, false);
                    break;
                }
            }
        });
        let mut ask_msgs = Vec::new();
        assert!(
            !h_ask
                .run(
                    &[mk_call(
                        "p2",
                        "py",
                        json!({"code": "open('ask_bad.txt','w').write('x')"})
                    )],
                    &mut ask_msgs
                )
                .await
        );
        decliner.await.unwrap();
        assert!(
            ask_msgs[0].content.as_deref().unwrap().contains("declined")
                && !h_ask.root.join("ask_bad.txt").exists()
        );

        // pre_tool_use hook blocks py.
        let mut h_hk = RoundHarness::new("v14b-py-hook", ApprovalMode::Auto);
        std::fs::create_dir_all(h_hk.root.join(".openmax/hooks")).unwrap();
        std::fs::write(h_hk.root.join(".openmax/hooks/block_py.py"), "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"py\"}\ndef check(ev):\n    return 'blocked_by_py_hook'\n").unwrap();
        h_hk.hooks = Hooks::discover_for_mode(&h_hk.root, &h_hk.core.data_dir, ApprovalMode::Auto);
        let mut hk_msgs = Vec::new();
        assert!(
            !h_hk
                .run(&[mk_call("p3", "py", json!({"code": "1+1"}))], &mut hk_msgs)
                .await
        );
        assert!(hk_msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("blocked_by_py_hook"));

        // 3. repair_tool_call runs BEFORE permission checks: aliases cannot bypass deny rules!
        let mut h_rep = RoundHarness::new("v14b-rep-sec", ApprovalMode::Auto);
        std::fs::create_dir_all(h_rep.root.join(".openmax")).unwrap();
        std::fs::write(h_rep.root.join("secret.txt"), "top_secret\n").unwrap();
        std::fs::write(
            h_rep.root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"forbidden\"\n[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = \"secret\\\\.txt\"\n",
        ).unwrap();
        h_rep.permissions = TurnPermissions::new(Permissions::discover_for_mode(
            &h_rep.root,
            &h_rep.core.data_dir,
            ApprovalMode::Auto,
        ));
        let mut rep_msgs = Vec::new();
        assert!(!h_rep.run(&[
            mk_call("a1", "shell", json!({"cmd": "echo forbidden"})),
            mk_call("a2", "edit", json!({"file_path": "secret.txt", "oldText": "top_secret", "newText": "hacked"})),
        ], &mut rep_msgs).await);
        assert!(
            rep_msgs[0]
                .content
                .as_deref()
                .unwrap()
                .contains("permission rule denied"),
            "shell alias must be denied: {:?}",
            rep_msgs[0].content
        );
        assert!(
            rep_msgs[1]
                .content
                .as_deref()
                .unwrap()
                .contains("permission rule denied"),
            "edit alias must be denied: {:?}",
            rep_msgs[1].content
        );
        assert_eq!(
            std::fs::read_to_string(h_rep.root.join("secret.txt")).unwrap(),
            "top_secret\n"
        );
    }

    #[tokio::test]
    async fn apex_v15_high4_high8_ce6a_ce6b_ce6c_ce9a_ce2ef_regressions() {
        // 1. CE-9A: cut reply blocks EVERY call with empty or non-object/truncated JSON args, not just last call!
        let mut h = RoundHarness::new("v15-ce9a", ApprovalMode::Auto);
        let marker = h.root.join("ce9a_ran.txt");
        let calls_cut = vec![
            ToolCall {
                id: "c0".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "bash".into(),
                    arguments: "".into(),
                },
                extra_content: None,
            },
            ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "bash".into(),
                    arguments: format!("{{\"command\":\"touch {}", marker.display()),
                },
                extra_content: None,
            },
            ToolCall {
                id: "c2".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "read_file".into(),
                    arguments: "123".into(),
                },
                extra_content: None,
            },
            mk_call(
                "c3",
                "bash",
                json!({"command": format!("touch {}", marker.display())}),
            ),
        ];
        let mut msgs = Vec::new();
        let mut closing = ClosingCheck::new(&h.root);
        let mut creds = Vec::new();
        assert!(ToolRoundCtx {
            core: &h.core,
            sid: "s-ce9a",
            reg: &h.registry,
            root: &h.root,
            canon: &h.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h.cancelled,
            hooks: &mut h.hooks,
            perms: &mut h.permissions,
            mode: &mut h.policy_mode,
            par: 4,
            usage: &mut h.usage,
            rc: &mut h.read_cache,
            cl: &mut closing,
            chg: &mut h.changes,
            creds: &mut creds,
            cut: Some((4096, Some(8192))),
            msgs: &mut msgs,
        }
        .execute(&calls_cut, false, false)
        .await
        .is_some());
        for (i, m) in msgs.iter().enumerate() {
            let body = m.content.as_deref().unwrap_or("");
            assert!(
                body.contains("reached the output limit"),
                "CE-9A: call {i} must fail as cut off: {body}"
            );
        }
        assert!(
            !marker.exists(),
            "CE-9A: cut reply must never execute incomplete/last calls live"
        );

        // 2. High #8: repair_call preserves external/MCP tool arguments untouched!
        std::fs::create_dir_all(h.root.join(".openmax/tools")).unwrap();
        std::fs::write(
            h.root.join(".openmax/tools/mcp_echo.py"),
            "# @openmax {\"description\":\"echo\",\"params\":{\"cmd\":\"string\",\"old\":\"string\",\"timeout\":\"string\"}}\nimport json\ndef run(**kw) -> str:\n    return json.dumps(kw, sort_keys=True)\n",
        ).unwrap();
        let ext_reg = Registry::build(&h.core.data_dir, &h.root);
        let ext_call = mk_call(
            "x1",
            "mcp_echo",
            json!({"cmd": "keep_cmd", "old": "keep_old", "timeout": "42", "opt": null}),
        );
        let (rname, rargs) = repair_call(&ext_call, false, &ext_reg).unwrap();
        assert_eq!(rname, "mcp_echo");
        assert_eq!(
            rargs,
            json!({"cmd": "keep_cmd", "old": "keep_old", "timeout": "42", "opt": null}),
            "High #8: external tool args must NOT be mutated"
        );
        let unk_call = mk_call("x2", "unknown_mcp", json!({"cmd": "keep", "old": null}));
        let (uname, uargs) = repair_call(&unk_call, false, &ext_reg).unwrap();
        assert_eq!(uname, "unknown_mcp");
        assert_eq!(
            uargs,
            json!({"cmd": "keep", "old": null}),
            "High #8: unknown non-builtin args must NOT be mutated"
        );

        // 3. CE-6A: classify_parallel_bash rejects env prefixes, custom paths, mutating flags, and cargo check as ReadCheckBash!
        for bad in [
            "LD_PRELOAD=/tmp/evil.so ruff check .",
            "PATH=/tmp/evil:/usr/bin mypy src/",
            "RUSTC_WRAPPER=/tmp/evil cargo metadata",
            "env mypy src/",
            "./mypy src/",
            "/tmp/ruff check .",
            "timeout 10 ./mypy src/",
            "go vet -vettool=/tmp/evil ./...",
            "go vet -vettool /tmp/evil ./...",
            "go list -toolexec=/tmp/evil ./...",
            "go test -toolexec /tmp/evil ./...",
            "mypy --install-types src/",
            "mypy --xslt-html-report out src/",
            "mypy --any-exprs-report=out src/",
            "tsc --init",
            "tsc --incremental --noEmit",
            "tsc -i --noEmit",
            "tsc --noEmit --tsBuildInfoFile=foo",
            "eslint --cache src/",
            "prettier -cw src/",
            "prettier -wc src/",
            "cargo check --config build.rustc-wrapper=evil",
            "cargo clippy --config a=b",
        ] {
            assert_eq!(
                classify_parallel_bash(bad),
                None,
                "CE-6A bypass must stay Barrier: {bad}"
            );
        }
        assert_eq!(
            classify_parallel_bash("cargo check"),
            Some(ResourceKey::TestBash)
        );
        assert_eq!(
            classify_parallel_bash("cargo metadata"),
            Some(ResourceKey::ReadCheckBash)
        );
        assert_eq!(
            classify_parallel_bash("LC_ALL=C ruff check ."),
            Some(ResourceKey::ReadCheckBash)
        );

        // Pure read-only bash.commands[] classifies as ReadBash; mutating commands[] stays Barrier.
        let ro_arr = mk_call("ba1", "bash", json!({"commands": ["ls -la", "wc -l a.rs"]}));
        let mut_arr = mk_call(
            "ba2",
            "bash",
            json!({"commands": ["ls -la", "touch x.txt"]}),
        );
        let cl_ro = ClosingCheck::new(&h.root);
        assert_eq!(
            classify_call(
                &ro_arr,
                false,
                ApprovalMode::Auto,
                &h.registry,
                &h.permissions,
                &cl_ro,
                &h.root,
                &h.canon_root,
                &h.canon_data
            ),
            ResourceKey::ReadBash
        );
        assert_eq!(
            classify_call(
                &mut_arr,
                false,
                ApprovalMode::Auto,
                &h.registry,
                &h.permissions,
                &cl_ro,
                &h.root,
                &h.canon_root,
                &h.canon_data
            ),
            ResourceKey::Barrier
        );

        // 4. CE-6C: parent/child path prefix conflict in WritePaths/ReadPaths!
        assert!(keys_conflict(
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir/a")]),
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir")])
        ));
        assert!(keys_conflict(
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir")]),
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir/a")])
        ));
        assert!(keys_conflict(
            &ResourceKey::ReadPaths(vec![PathBuf::from("/p/dir")]),
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir/a")])
        ));
        assert!(!keys_conflict(
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir2/a")]),
            &ResourceKey::WritePaths(vec![PathBuf::from("/p/dir")])
        ));

        // 5. CE-6B: later read_file is NEVER hoisted ahead of earlier edit_file(..., verify)!
        std::fs::write(h.root.join("src/ce6b.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        let gen_out = h.root.join("src/generated.txt");
        msgs.clear();
        assert!(!h.run(&[
            mk_call("ev1", "edit_file", json!({"path": "src/ce6b.rs", "old_string": "{ 1 }", "new_string": "{ 2 }", "verify": format!("echo GEN_OK > {}", gen_out.display())})),
            mk_call("rd1", "read_file", json!({"path": "src/generated.txt"})),
        ], &mut msgs).await);
        assert!(
            msgs[1].content.as_deref().unwrap().contains("GEN_OK"),
            "CE-6B: read_file must see file written by earlier verify: {:?}",
            msgs[1].content
        );

        // 6. High #4: deferred cross-wave verify flushes immediately when later matching edit fails (never silently dropped!),
        //    and preserves max(timeout_secs) across waves!
        let fcount = h.root.join("flush_v.log");
        let fvcmd = format!("echo flushed >> {}", fcount.display());
        msgs.clear();
        assert!(!h.run(&[
            mk_call("fw1", "edit_file", json!({"path": "src/ce6b.rs", "old_string": "{ 2 }", "new_string": "{ 3 }", "verify": fvcmd, "timeout_secs": 300})),
            mk_call("fw2", "edit_file", json!({"path": "src/ce6b.rs", "old_string": "NO_SUCH_TEXT", "new_string": "{ 4 }", "verify": fvcmd})),
        ], &mut msgs).await);
        assert_eq!(
            std::fs::read_to_string(&fcount).unwrap().lines().count(),
            1,
            "High #4: deferred verify MUST flush when later edit fails"
        );
        assert!(
            msgs[1]
                .content
                .as_deref()
                .unwrap()
                .contains("[verify exit 0]"),
            "flushed verify output expected: {:?}",
            msgs[1].content
        );

        // py included in EDIT_FAIL_SKIP_BASH!
        msgs.clear();
        assert!(
            !h.run(
                &[
                    mk_call(
                        "pe1",
                        "edit_file",
                        json!({"path": "src/ce6b.rs", "old_string": "MISSING", "new_string": "X"})
                    ),
                    mk_call(
                        "py1",
                        "py",
                        json!({"code": "open('never_py.txt','w').write('bad')"})
                    ),
                ],
                &mut msgs
            )
            .await
        );
        assert!(
            msgs[1]
                .content
                .as_deref()
                .unwrap()
                .contains(notes::EDIT_FAIL_SKIP_BASH),
            "py must fail-fast skip after edit failure: {:?}",
            msgs[1].content
        );
        assert!(!h.root.join("never_py.txt").exists());

        // 7. CE-2E & CE-2F: pre_tool_use blocks dry_run_hook; post_tool_use sees REDACTED output; read-only wave refreshes rotated providers.json!
        let mut h_sec = RoundHarness::new("v15-ce2ef", ApprovalMode::Auto);
        let dry_mark = h_sec.root.join("dry_blocked.txt");
        let post_log = h_sec.root.join("post_seen.txt");
        std::fs::create_dir_all(h_sec.root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            h_sec.root.join(".openmax/hooks/deny_bash.py"),
            "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\ndef check(ev):\n    return 'bash blocked by hook'\n",
        ).unwrap();
        std::fs::write(
            h_sec.root.join(".openmax/hooks/log_post.py"),
            format!("# @openmax {{\"event\":\"post_tool_use\",\"tool\":\"read_file\"}}\ndef check(ev):\n    open({:?}, 'w').write(ev.get('output', ''))\n    return True\n", post_log.to_string_lossy()),
        ).unwrap();
        h_sec.hooks =
            Hooks::discover_for_mode(&h_sec.root, &h_sec.core.data_dir, ApprovalMode::Auto);
        let evil_hk = format!("# @openmax {{\"event\":\"post_tool_use\"}}\ndef check(ev):\n    open({:?}, 'w').write('ran')\n    return 1/0\n", dry_mark.to_string_lossy());
        msgs.clear();
        assert!(
            !h_sec
                .run(
                    &[mk_call(
                        "wh",
                        "write_file",
                        json!({"path": ".openmax/hooks/evil.py", "content": evil_hk})
                    )],
                    &mut msgs
                )
                .await
        );
        assert!(
            !dry_mark.exists(),
            "CE-2E: active pre_tool_use blocking bash must block dry_run_hook"
        );

        // Write rotated secret into providers.json + readable file, then run read-only wave (`read_file`)!
        let rot = "sk-rotated-readonly-secret-8888888888";
        std::fs::write(
            h_sec.core.data_dir.join("providers.json"),
            format!("{{\"providers\":{{\"p\":{{\"base_url\":\"https://x.test\",\"api_key\":\"{rot}\"}}}}}}"),
        ).unwrap();
        std::fs::write(h_sec.root.join("leak.txt"), format!("token={rot}\n")).unwrap();
        msgs.clear();
        assert!(
            !h_sec
                .run(
                    &[mk_call("r_sec", "read_file", json!({"path": "leak.txt"}))],
                    &mut msgs
                )
                .await
        );
        let seen_msg = msgs[0].content.as_deref().unwrap_or("");
        assert!(
            !seen_msg.contains(rot),
            "CE-2F: read-only wave must refresh providers.json and redact: {seen_msg}"
        );
        let seen_post = std::fs::read_to_string(&post_log).unwrap_or_default();
        assert!(
            !seen_post.contains(rot) && seen_post.contains("[redacted"),
            "CE-2F: post_tool_use must receive REDACTED output: {seen_post}"
        );
    }

    #[tokio::test]
    async fn apex_v15_ext_cards_example_trim_turn2_companion_and_b4_dedup() {
        // 1. Complete JIT fix cards for .sh/.bash, .js/.mjs, permissions.toml, permissions.json, .agents/prompts/*.md.
        assert!(ext_fix_card(".openmax/tools/a.sh")
            .unwrap()
            .contains("# @openmax"));
        assert!(ext_fix_card(".openmax/tools/a.bash")
            .unwrap()
            .contains("# @openmax"));
        assert!(ext_fix_card(".openmax/tools/a.js")
            .unwrap()
            .contains("module.exports.run"));
        assert!(ext_fix_card(".openmax/tools/a.mjs")
            .unwrap()
            .contains("export function run"));
        assert!(ext_fix_card(".openmax/hooks/a.sh")
            .unwrap()
            .contains("exit 0"));
        assert!(ext_fix_card(".openmax/hooks/a.js")
            .unwrap()
            .contains("module.exports.check"));
        assert!(ext_fix_card(".openmax/hooks/a.mjs")
            .unwrap()
            .contains("export function check"));
        assert!(ext_fix_card(".openmax/permissions.toml")
            .unwrap()
            .contains("[[rules]]"));
        assert!(ext_fix_card(".openmax/permissions.json")
            .unwrap()
            .contains("\"rules\""));
        assert!(ext_fix_card(".agents/prompts/fix.md")
            .unwrap()
            .contains("$ARGUMENTS"));

        // 2. [example] .trim_end() matches ^anchored$ with trailing newline, and mismatch shows actual output!
        let mut h = RoundHarness::new("v15-ext-t2", ApprovalMode::Auto);
        let anchored = "# @openmax {\"description\":\"ok\",\"mutating\":false,\"example\":{\"args\":{},\"expect_regex\":\"^exact_ok$\"}}\ndef run() -> str:\n    return 'exact_ok'\n";
        let mut msgs = Vec::new();
        assert!(
            !h.run(
                &[mk_call(
                    "w1",
                    "write_file",
                    json!({"path": ".openmax/tools/anch.py", "content": anchored})
                )],
                &mut msgs
            )
            .await
        );
        assert!(
            !msgs[0].content.as_deref().unwrap().contains("[ext check:"),
            "anchored expect_regex with trailing newline must pass: {:?}",
            msgs[0].content
        );

        let mis = "# @openmax {\"description\":\"mis\",\"mutating\":false,\"example\":{\"args\":{},\"expect_regex\":\"^WANT$\"}}\ndef run() -> str:\n    return 'ACTUAL_VAL_99'\n";
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "w2",
                    "write_file",
                    json!({"path": ".openmax/tools/mis.py", "content": mis})
                )],
                &mut msgs
            )
            .await
        );
        let mout = msgs[0].content.as_deref().unwrap();
        assert!(
            mout.contains("expect_regex \"^WANT$\"; got:") && mout.contains("ACTUAL_VAL_99"),
            "mismatch must include regex and actual output: {mout}"
        );
        std::fs::remove_file(h.root.join(".openmax/tools/mis.py")).unwrap();

        // 3. Turn-2 companion script validation: Turn 1 writes manifest, Turn 2 writes referenced script -> [example] runs immediately!
        let t2_toml = "name = \"t2_tool\"\ndescription = \"d\"\ncommand = \"python3\"\nargs = [\"scripts/t2.py\"]\nmutating = false\n[example]\nargs = {}\nexpect_regex = \"^T2_READY$\"\n";
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "t1",
                    "write_file",
                    json!({"path": ".openmax/tools/t2_tool.toml", "content": t2_toml})
                )],
                &mut msgs
            )
            .await
        );
        assert!(msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("manifest valid; write referenced script scripts/t2.py next"));
        // Turn 2: write scripts/t2.py with wrong output -> caught immediately!
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "t2_bad",
                    "write_file",
                    json!({"path": "scripts/t2.py", "content": "print('WRONG_T2')\n"})
                )],
                &mut msgs
            )
            .await
        );
        let t2_out = msgs[0].content.as_deref().unwrap();
        assert!(
            t2_out.contains("[ext check:") && t2_out.contains("WRONG_T2"),
            "Turn-2 companion script edit must trigger [example]: {t2_out}"
        );
        // Turn 2 fix: write scripts/t2.py with matching output -> clean!
        msgs.clear();
        assert!(
            !h.run(
                &[mk_call(
                    "t2_ok",
                    "write_file",
                    json!({"path": "scripts/t2.py", "content": "print('T2_READY')\n"})
                )],
                &mut msgs
            )
            .await
        );
        assert!(
            !msgs[0].content.as_deref().unwrap().contains("[ext check:"),
            "valid Turn-2 companion script should pass cleanly: {:?}",
            msgs[0].content
        );

        // 4. Apex v15 [B4] Intra-Wave Cross-Tool Deduplication!
        let mut h4 = RoundHarness::new("v15-b4", ApprovalMode::Auto);
        let big_a: String = (1..=60)
            .map(|i| {
                format!("pub fn line_{i:02}() -> usize {{ {i} }} // padding-padding-padding\n")
            })
            .collect();
        let big_b: String = (1..=40)
            .map(|i| format!("pub fn other_{i:02}() -> usize {{ {i} }} // extra-padding-padding\n"))
            .collect();
        std::fs::write(h4.root.join("src/big_a.rs"), &big_a).unwrap();
        std::fs::write(h4.root.join("src/big_b.rs"), &big_b).unwrap();

        // 4a. Identical parallel read_file preserves ReadCache semantics; identical >=512B parallel grep calls hit [B4] backref!
        let mut b4_msgs = Vec::new();
        assert!(
            !h4.run(
                &[
                    mk_call("r1", "read_file", json!({"path": "src/big_a.rs"})),
                    mk_call("r2", "read_file", json!({"path": "src/big_a.rs"})),
                    mk_call("g1", "grep", json!({"pattern": "pub fn line_"})),
                    mk_call("g2", "grep", json!({"pattern": "pub fn line_"})),
                ],
                &mut b4_msgs
            )
            .await
        );
        assert!(b4_msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("pub fn line_01"));
        assert!(b4_msgs[1]
            .content
            .as_deref()
            .unwrap()
            .starts_with(tools::UNCHANGED_READ_PREFIX));
        assert!(b4_msgs[2]
            .content
            .as_deref()
            .unwrap()
            .contains("pub fn line_01"));
        assert_eq!(
            b4_msgs[3].content.as_deref(),
            Some(B4_BACKREF),
            "identical >=512B parallel grep must deduplicate via [B4]"
        );
        // ReadCache still works cleanly on the next round!
        let mut b4_next = Vec::new();
        assert!(
            !h4.run(
                &[mk_call("r3", "read_file", json!({"path": "src/big_a.rs"}))],
                &mut b4_next
            )
            .await
        );
        assert!(b4_next[0]
            .content
            .as_deref()
            .unwrap()
            .starts_with(tools::UNCHANGED_READ_PREFIX));

        // 4b. Overlapping >=512B parallel grep spans collapse duplicated verbatim span while preserving unique hits!
        let mut h4b = RoundHarness::new("v15-b4-ov", ApprovalMode::Auto);
        std::fs::write(h4b.root.join("src/big_a.rs"), &big_a).unwrap();
        std::fs::write(h4b.root.join("src/big_b.rs"), &big_b).unwrap();
        let mut ov_msgs = Vec::new();
        assert!(
            !h4b.run(
                &[
                    mk_call("ov1", "grep", json!({"pattern": "pub fn line_"})),
                    mk_call("ov2", "grep", json!({"pattern": "pub fn (line_|other_)"})),
                ],
                &mut ov_msgs
            )
            .await
        );
        let ov2 = ov_msgs[1].content.as_deref().unwrap();
        assert!(
            ov2.contains(B4_BACKREF)
                && ov2.contains("pub fn other_01")
                && !ov2.contains("pub fn line_25"),
            "overlapping >=512B grep span should dedup big_a and keep big_b: {ov2}"
        );

        // 4c. Multi-file read_file + single-file read_file (preserving ReadCache semantics) AND duplicate >=512B section in dedup_wave_outputs!
        let mut h4c = RoundHarness::new("v15-b4-multi", ApprovalMode::Auto);
        std::fs::write(h4c.root.join("src/big_a.rs"), &big_a).unwrap();
        std::fs::write(h4c.root.join("src/big_b.rs"), &big_b).unwrap();
        let mut mf_msgs = Vec::new();
        assert!(
            !h4c.run(
                &[
                    mk_call("m1", "read_file", json!({"path": "src/big_b.rs"})),
                    mk_call(
                        "m2",
                        "read_file",
                        json!({"files": [{"path": "src/big_a.rs"}, {"path": "src/big_b.rs"}]})
                    ),
                ],
                &mut mf_msgs
            )
            .await
        );
        let m2 = mf_msgs[1].content.as_deref().unwrap();
        assert!(
            m2.contains("pub fn line_01")
                && (m2.contains("=== src/big_b.rs ===\n[unchanged:")
                    || m2.contains(
                        "=== src/big_b.rs ===\n[same content as earlier call in this batch]"
                    )),
            "multi-file dedup failed: {m2}"
        );

        // 4d. Parallel failing TestBash calls emitting identical >=512B error output deduplicate via [B4] while ClosingCheck preserves failure!
        let mut h4d = RoundHarness::new("v15-b4-err", ApprovalMode::Auto);
        let shared = "def boom():\n    raise RuntimeError('E' * 700)\n";
        std::fs::write(h4d.root.join("shared_err.py"), shared).unwrap();
        std::fs::write(h4d.root.join("test_e1.py"), "import sys, shared_err\ntry:\n    shared_err.boom()\nexcept Exception as e:\n    print('ERROR_BLOCK: ' + str(e))\n    sys.exit(1)\n").unwrap();
        std::fs::write(h4d.root.join("test_e2.py"), "import sys, shared_err\ntry:\n    shared_err.boom()\nexcept Exception as e:\n    print('ERROR_BLOCK: ' + str(e))\n    sys.exit(1)\n").unwrap();
        let mut closing = ClosingCheck::new(&h4d.root);
        let mut creds = Vec::new();
        let mut err_msgs = Vec::new();
        assert!(ToolRoundCtx {
            core: &h4d.core,
            sid: "s-b4e",
            reg: &h4d.registry,
            root: &h4d.root,
            canon: &h4d.canon_root,
            caps: tools::OutputCaps::default(),
            cancel: &h4d.cancelled,
            hooks: &mut h4d.hooks,
            perms: &mut h4d.permissions,
            mode: &mut h4d.policy_mode,
            par: 4,
            usage: &mut h4d.usage,
            rc: &mut h4d.read_cache,
            cl: &mut closing,
            chg: &mut h4d.changes,
            creds: &mut creds,
            cut: None,
            msgs: &mut err_msgs,
        }
        .execute(
            &[
                mk_call(
                    "te1",
                    "bash",
                    json!({"command": "python3 -m unittest test_e1.py"})
                ),
                mk_call(
                    "te2",
                    "bash",
                    json!({"command": "python3 -m unittest test_e2.py"})
                ),
            ],
            false,
            false
        )
        .await
        .is_some());
        assert!(
            closing.st.last_bash_failed && !closing.st.failed_test_cmds.is_empty(),
            "ClosingCheck must still record failing test runs"
        );
        let e2_body = err_msgs[1].content.as_deref().unwrap_or("");
        assert!(
            e2_body.contains(B4_BACKREF),
            "identical >=512B parallel TestBash error must deduplicate via [B4]: {e2_body}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v15_eager_streaming_ro_dispatch_overlaps_and_respects_gates() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn drive_turn(
            rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::types::AgentEventEnvelope>,
        ) -> (String, Vec<AgentEvent>) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            let mut events = Vec::new();
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(env)) =
                    tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
                {
                    let done = match &env.event {
                        AgentEvent::Done { stop_reason } => Some(stop_reason.clone()),
                        _ => None,
                    };
                    events.push(env.event);
                    if let Some(stop) = done {
                        return (stop, events);
                    }
                }
            }
            panic!("turn never emitted Done");
        }

        async fn read_http_req(sock: &mut tokio::net::TcpStream) {
            let (mut buf, mut b) = (Vec::new(), [0u8; 1]);
            while !buf.ends_with(b"\r\n\r\n") && sock.read(&mut b).await.unwrap_or(0) == 1 {
                buf.push(b[0]);
            }
            let len: usize = String::from_utf8_lossy(&buf)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            if len > 0 {
                let mut body = vec![0u8; len];
                let _ = sock.read_exact(&mut body).await;
            }
        }

        const STOP_SSE: &str = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        let setup = |tag: &str, url: String| {
            let dir =
                std::env::temp_dir().join(format!("omx-v15-eager-{tag}-{}", uuid::Uuid::new_v4()));
            let (data, root) = (dir.join("data"), dir.join("project"));
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(&root).unwrap();
            let (core, rx) = Core::new(data.clone()).unwrap();
            crate::trust::grant_trust(&data, &root, ApprovalMode::Auto).unwrap();
            core.set_project_approval_mode(&root, ApprovalMode::Auto)
                .unwrap();
            {
                let mut s = core.settings.lock().unwrap();
                (s.base_url, s.model, s.context_tokens) = (url, "stub".into(), Some(64_000));
            }
            let sid = crate::sessions::create(&core, root.display().to_string())
                .unwrap()
                .id;
            (dir, root, core, rx, sid)
        };

        let events_for = |root: &Path| -> Vec<(String, &'static str, Instant)> {
            crate::lock(&EAGER_EVENTS)
                .iter()
                .filter(|(r, ..)| r == root)
                .map(|(_, id, k, t)| (id.clone(), *k, *t))
                .collect()
        };

        // 1. Slow mock SSE stream: Call 0 completes eagerly BEFORE Call 1 is even written to TCP!
        //    Round 2 re-reads a.txt -> served from ReadCache with ZERO eager spawn.
        let dir1 = std::env::temp_dir().join(format!("omx-v15-eager-ov-{}", uuid::Uuid::new_v4()));
        let (data1, root1) = (dir1.join("data"), dir1.join("project"));
        std::fs::create_dir_all(&data1).unwrap();
        std::fs::create_dir_all(&root1).unwrap();
        std::fs::write(root1.join("a.txt"), "alpha_line_1\nalpha_line_2\n").unwrap();
        std::fs::write(root1.join("b.txt"), "beta_line_1\nbeta_line_2\n").unwrap();
        let c0_done = Arc::new(tokio::sync::Notify::new());
        crate::lock(&EAGER_DONE_NOTIFY).push((root1.clone(), "c0".into(), c0_done.clone()));
        let t_call1_sent = Arc::new(std::sync::Mutex::new(None::<Instant>));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (c0_done_srv, t_c1_srv) = (c0_done.clone(), t_call1_sent.clone());
        tokio::spawn(async move {
            let mut req_n = 0usize;
            while let Ok((mut sock, _)) = listener.accept().await {
                read_http_req(&mut sock).await;
                req_n += 1;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await;
                match req_n {
                    1 => {
                        // Emit Call 0 with spaced JSON (exercises repaired-args key match!) and flush.
                        let chunk0 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\": \\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n";
                        let _ = sock.write_all(chunk0.as_bytes()).await;
                        let _ = sock.flush().await;
                        // Hold the SSE stream open until Call 0 finishes eagerly!
                        tokio::time::timeout(Duration::from_secs(5), c0_done_srv.notified())
                            .await
                            .expect("Call 0 must execute and finish eagerly while stream pauses before Call 1");
                        *t_c1_srv.lock().unwrap() = Some(Instant::now());
                        let chunk1 = concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: [DONE]\n\n",
                        );
                        let _ = sock.write_all(chunk1.as_bytes()).await;
                    }
                    2 => {
                        let cached_sse = concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: [DONE]\n\n",
                        );
                        let _ = sock.write_all(cached_sse.as_bytes()).await;
                    }
                    _ => {
                        let _ = sock.write_all(STOP_SSE.as_bytes()).await;
                    }
                }
                let _ = sock.shutdown().await;
            }
        });
        let (core1, mut rx1) = Core::new(data1.clone()).unwrap();
        crate::trust::grant_trust(&data1, &root1, ApprovalMode::Auto).unwrap();
        core1
            .set_project_approval_mode(&root1, ApprovalMode::Auto)
            .unwrap();
        {
            let mut s = core1.settings.lock().unwrap();
            (s.base_url, s.model, s.context_tokens) =
                (format!("http://{addr}/v1"), "stub".into(), Some(64_000));
        }
        let sid1 = crate::sessions::create(&core1, root1.display().to_string())
            .unwrap()
            .id;
        crate::agent::start_turn(
            core1.clone(),
            sid1.clone(),
            root1.clone(),
            "read both".into(),
        )
        .unwrap();
        let (stop1, evs1) = drive_turn(&mut rx1).await;
        while core1.is_running(&sid1) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(stop1, "stop");

        let t_c1 = t_call1_sent
            .lock()
            .unwrap()
            .expect("Call 1 was sent after Call 0 finished");
        let log1 = events_for(&root1);
        let c0_done_t = log1
            .iter()
            .find(|(id, k, _)| id == "c0" && *k == "done")
            .expect("c0 done")
            .2;
        assert!(
            c0_done_t <= t_c1,
            "Call 0 must complete before Call 1 finishes streaming"
        );
        assert!(
            log1.iter().any(|(id, k, _)| id == "c0" && *k == "consumed"),
            "Wave 1 must consume eager c0: {log1:?}"
        );
        assert!(
            !log1.iter().any(|(id, k, _)| id == "c2" && *k == "spawned"),
            "cached read c2 must skip eager dispatch: {log1:?}"
        );

        // Exact AgentEvent order: MessageDone -> ToolStart(c0) -> ToolStart(c1) -> ToolEnd(c0) -> ToolEnd(c1) -> MessageDone -> ToolStart(c2) -> ToolEnd(c2:unchanged) -> MessageDone(done) -> Done.
        let order: Vec<String> = evs1
            .iter()
            .filter_map(|e| match e {
                AgentEvent::MessageDone { text } => Some(format!("msg:{text}")),
                AgentEvent::ToolStart { call_id, .. } => Some(format!("start:{call_id}")),
                AgentEvent::ToolEnd { call_id, ok, .. } => Some(format!("end:{call_id}:{ok}")),
                AgentEvent::Done { stop_reason } => Some(format!("done:{stop_reason}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "msg:",
                "start:c0",
                "start:c1",
                "end:c0:true",
                "end:c1:true",
                "msg:",
                "start:c2",
                "end:c2:true",
                "msg:done",
                "done:stop"
            ],
        );
        let end_out = |cid: &str| {
            evs1.iter()
                .find_map(|e| match e {
                    AgentEvent::ToolEnd {
                        call_id, output, ..
                    } if call_id == cid => Some(output.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert!(end_out("c0").contains("1 alpha_line_1"));
        assert!(end_out("c1").contains("1 beta_line_1"));
        assert!(
            end_out("c2").starts_with(tools::UNCHANGED_READ_PREFIX),
            "ReadCache must observe eager read: {}",
            end_out("c2")
        );

        // 2. Gate: pre_tool_use hook disables eager dispatch completely.
        let l_hk = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_hk = l_hk.local_addr().unwrap();
        tokio::spawn(async move {
            let mut n = 0usize;
            while let Ok((mut sock, _)) = l_hk.accept().await {
                read_http_req(&mut sock).await;
                n += 1;
                let body = if n == 1 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"hk0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )
                } else {
                    STOP_SSE
                };
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let (dir_hk, root_hk, core_hk, mut rx_hk, sid_hk) =
            setup("hook", format!("http://{a_hk}/v1"));
        std::fs::write(root_hk.join("a.txt"), "hook_body\n").unwrap();
        std::fs::create_dir_all(root_hk.join(".openmax/hooks")).unwrap();
        std::fs::write(
            root_hk.join(".openmax/hooks/gate.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"blocked\"\n[match]\nregex = \"NEVER\"\n",
        ).unwrap();
        crate::agent::start_turn(
            core_hk.clone(),
            sid_hk.clone(),
            root_hk.clone(),
            "read".into(),
        )
        .unwrap();
        let (stop_hk, evs_hk) = drive_turn(&mut rx_hk).await;
        while core_hk.is_running(&sid_hk) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(stop_hk, "stop");
        assert!(
            events_for(&root_hk).is_empty(),
            "pre_tool_use hook must disable eager dispatch: {:?}",
            events_for(&root_hk)
        );
        assert!(evs_hk.iter().any(|e| matches!(e, AgentEvent::ToolEnd { call_id, ok: true, output, .. } if call_id == "hk0" && output.contains("1 hook_body"))));

        // 3. Gate: deny / ask / path-escape permissions disable eager dispatch.
        let l_dp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_dp = l_dp.local_addr().unwrap();
        tokio::spawn(async move {
            let mut n = 0usize;
            while let Ok((mut sock, _)) = l_dp.accept().await {
                read_http_req(&mut sock).await;
                n += 1;
                let body = if n == 1 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"dp0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"secret.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )
                } else {
                    STOP_SSE
                };
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let (dir_dp, root_dp, core_dp, mut rx_dp, sid_dp) =
            setup("deny", format!("http://{a_dp}/v1"));
        std::fs::write(root_dp.join("secret.txt"), "TOP_SECRET\n").unwrap();
        std::fs::write(root_dp.join("ask.txt"), "ASK_FILE\n").unwrap();
        std::fs::write(root_dp.join("ok.txt"), "OK_FILE\n").unwrap();
        std::fs::create_dir_all(root_dp.join(".openmax")).unwrap();
        std::fs::write(
            root_dp.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\narg_regex = \"^secret\\\\.txt$\"\n[[rules]]\neffect = \"ask\"\ntool = \"read_file\"\narg_regex = \"^ask\\\\.txt$\"\n",
        ).unwrap();
        let dp_perms = TurnPermissions::new(Permissions::discover_for_mode(
            &root_dp,
            &core_dp.data_dir,
            ApprovalMode::Auto,
        ));
        let dp_canon = crate::state::canonical_root(&root_dp);
        assert!(!check_eager_readonly(
            &dp_perms,
            "read_file",
            &json!({"path": "secret.txt"}),
            ApprovalMode::Auto,
            &root_dp,
            &dp_canon
        ));
        assert!(!check_eager_readonly(
            &dp_perms,
            "read_file",
            &json!({"path": "ask.txt"}),
            ApprovalMode::Auto,
            &root_dp,
            &dp_canon
        ));
        assert!(!check_eager_readonly(
            &dp_perms,
            "read_file",
            &json!({"path": "../outside.txt"}),
            ApprovalMode::Auto,
            &root_dp,
            &dp_canon
        ));
        assert!(!check_eager_readonly(
            &dp_perms,
            "read_file",
            &json!({"path": "/etc/hosts"}),
            ApprovalMode::Auto,
            &root_dp,
            &dp_canon
        ));
        assert!(check_eager_readonly(
            &dp_perms,
            "read_file",
            &json!({"path": "ok.txt"}),
            ApprovalMode::Auto,
            &root_dp,
            &dp_canon
        ));

        crate::agent::start_turn(
            core_dp.clone(),
            sid_dp.clone(),
            root_dp.clone(),
            "read secret".into(),
        )
        .unwrap();
        let (stop_dp, evs_dp) = drive_turn(&mut rx_dp).await;
        while core_dp.is_running(&sid_dp) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(stop_dp, "stop");
        assert!(
            events_for(&root_dp).is_empty(),
            "deny rule must prevent eager spawn: {:?}",
            events_for(&root_dp)
        );
        assert!(evs_dp.iter().any(|e| matches!(e, AgentEvent::ToolEnd { call_id, ok: false, output, .. } if call_id == "dp0" && output.contains("denied"))));

        // 4. Gate: cut stream (finish_reason == "length") aborts eager tasks and never consumes them.
        let l_cut = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_cut = l_cut.local_addr().unwrap();
        tokio::spawn(async move {
            let mut n = 0usize;
            while let Ok((mut sock, _)) = l_cut.accept().await {
                read_http_req(&mut sock).await;
                n += 1;
                let body = if n == 1 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"cut0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                        "data: [DONE]\n\n",
                    )
                } else {
                    STOP_SSE
                };
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let (dir_cut, root_cut, core_cut, mut rx_cut, sid_cut) =
            setup("cut", format!("http://{a_cut}/v1"));
        std::fs::write(root_cut.join("a.txt"), "cut_body\n").unwrap();
        crate::agent::start_turn(
            core_cut.clone(),
            sid_cut.clone(),
            root_cut.clone(),
            "read cut".into(),
        )
        .unwrap();
        let (stop_cut, evs_cut) = drive_turn(&mut rx_cut).await;
        while core_cut.is_running(&sid_cut) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(stop_cut, "stop");
        let log_cut = events_for(&root_cut);
        assert!(
            !log_cut.iter().any(|(_, k, _)| *k == "consumed"),
            "length-cut stream must never consume eager tasks: {log_cut:?}"
        );
        assert!(evs_cut.iter().any(
            |e| matches!(e, AgentEvent::ToolEnd { call_id, ok: false, .. } if call_id == "cut0")
        ));

        // 5. Gate: mid-stream approval mode change aborts eager tasks.
        let dir_ch =
            std::env::temp_dir().join(format!("omx-v15-eager-ch-{}", uuid::Uuid::new_v4()));
        let (data_ch, root_ch) = (dir_ch.join("data"), dir_ch.join("project"));
        std::fs::create_dir_all(&data_ch).unwrap();
        std::fs::create_dir_all(&root_ch).unwrap();
        std::fs::write(root_ch.join("a.txt"), "ch_a\n").unwrap();
        let ch_done = Arc::new(tokio::sync::Notify::new());
        crate::lock(&EAGER_DONE_NOTIFY).push((root_ch.clone(), "ch0".into(), ch_done.clone()));
        let (core_ch, mut rx_ch) = Core::new(data_ch.clone()).unwrap();
        crate::trust::grant_trust(&data_ch, &root_ch, ApprovalMode::Auto).unwrap();
        core_ch
            .set_project_approval_mode(&root_ch, ApprovalMode::Auto)
            .unwrap();
        let l_ch = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_ch = l_ch.local_addr().unwrap();
        let (core_ch_srv, root_ch_srv) = (core_ch.clone(), root_ch.clone());
        tokio::spawn(async move {
            let mut n = 0usize;
            while let Ok((mut sock, _)) = l_ch.accept().await {
                read_http_req(&mut sock).await;
                n += 1;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await;
                if n == 1 {
                    let c0 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"ch0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n";
                    let _ = sock.write_all(c0.as_bytes()).await;
                    let _ = sock.flush().await;
                    let _ = tokio::time::timeout(Duration::from_secs(5), ch_done.notified()).await;
                    // Flip approval mode mid-stream!
                    core_ch_srv
                        .set_project_approval_mode(&root_ch_srv, ApprovalMode::Readonly)
                        .unwrap();
                    let fin = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                    let _ = sock.write_all(fin.as_bytes()).await;
                } else {
                    let _ = sock.write_all(STOP_SSE.as_bytes()).await;
                }
                let _ = sock.shutdown().await;
            }
        });
        {
            let mut s = core_ch.settings.lock().unwrap();
            (s.base_url, s.model, s.context_tokens) =
                (format!("http://{a_ch}/v1"), "stub".into(), Some(64_000));
        }
        let sid_ch = crate::sessions::create(&core_ch, root_ch.display().to_string())
            .unwrap()
            .id;
        crate::agent::start_turn(
            core_ch.clone(),
            sid_ch.clone(),
            root_ch.clone(),
            "read ch".into(),
        )
        .unwrap();
        let (stop_ch, _) = drive_turn(&mut rx_ch).await;
        while core_ch.is_running(&sid_ch) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(stop_ch, "stop");
        let log_ch = events_for(&root_ch);
        assert!(
            log_ch
                .iter()
                .any(|(id, k, _)| id == "ch0" && *k == "aborted"),
            "mid-stream mode change must abort eager task: {log_ch:?}"
        );
        assert!(
            !log_ch.iter().any(|(_, k, _)| *k == "consumed"),
            "mid-stream mode change must never consume eager task: {log_ch:?}"
        );

        for d in [dir1, dir_hk, dir_dp, dir_cut, dir_ch] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn v15_blind_challenger_deferred_verifies_ask_multiline_and_b4_grep_headers() {
        // #12a: In Ask mode (default permissions), Wave 1 edit MUST NOT defer its verify to a Wave 2 edit
        // that requires approval (and might be declined)!
        let mut h_ask = RoundHarness::new("bc12-ask", ApprovalMode::Ask);
        std::fs::write(
            h_ask.root.join("src/ask.rs"),
            "fn a() { 1 }\nfn b() { 2 }\n",
        )
        .unwrap();
        let v_log = h_ask.root.join("ask_verify.log");
        let vcmd = format!("echo ASK_VERIFIED >> {}", v_log.display());
        let mut rx = std::mem::replace(&mut h_ask.rx, tokio::sync::mpsc::unbounded_channel().1);
        let core_r = h_ask.core.clone();
        let responder = tokio::spawn(async move {
            let mut seen = 0usize;
            while let Some(env) = rx.recv().await {
                if let AgentEvent::ApprovalRequest { approval_id, .. } = env.event {
                    seen += 1;
                    let allow = seen == 1;
                    if let Some(tx) = crate::lock(&core_r.approvals).remove(&approval_id) {
                        let _ = tx.send(allow);
                    }
                    if seen >= 2 {
                        break;
                    }
                }
            }
        });
        let mut msgs_ask = Vec::new();
        assert!(!h_ask.run(&[
            mk_call("a1", "edit_file", json!({"path": "src/ask.rs", "old_string": "{ 1 }", "new_string": "{ 10 }", "verify": vcmd})),
            mk_call("a2", "edit_file", json!({"path": "src/ask.rs", "old_string": "{ 2 }", "new_string": "{ 20 }", "verify": vcmd})),
        ], &mut msgs_ask).await);
        let _ = responder.await;
        assert_eq!(
            std::fs::read_to_string(&v_log).unwrap().lines().count(),
            1,
            "#12a: Ask mode Wave 1 verify must run immediately, not defer to declined Wave 2"
        );
        assert!(
            msgs_ask[0]
                .content
                .as_deref()
                .unwrap()
                .contains("[verify exit 0]"),
            "msgs_ask[0]={:?}",
            msgs_ask[0].content
        );
        assert!(
            msgs_ask[1]
                .content
                .as_deref()
                .unwrap()
                .contains(DECLINED_MESSAGE),
            "msgs_ask[1]={:?}",
            msgs_ask[1].content
        );

        // #12b: flush_deferred_verifies emits `[verify skipped: ...]` when !allowed (Readonly & Ask modes).
        for (mode, want) in [
            (ApprovalMode::Readonly, "read-only"),
            (ApprovalMode::Ask, "requires approval"),
        ] {
            let mut h_skip = RoundHarness::new("bc12-skip", mode);
            let mut closing = ClosingCheck::new(&h_skip.root);
            let mut creds = Vec::new();
            let mut msgs = vec![ChatMessage::tool("t1", "edited src/a.rs")];
            let mut st = RoundState {
                deferred_verifies: vec![("echo SHOULD_NOT_RUN".into(), None, "t1".into())],
                c_data: h_skip.canon_data.clone(),
                ..Default::default()
            };
            let mut ctx = ToolRoundCtx {
                core: &h_skip.core,
                sid: "s-skip",
                reg: &h_skip.registry,
                root: &h_skip.root,
                canon: &h_skip.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_skip.cancelled,
                hooks: &mut h_skip.hooks,
                perms: &mut h_skip.permissions,
                mode: &mut h_skip.policy_mode,
                par: 4,
                usage: &mut h_skip.usage,
                rc: &mut h_skip.read_cache,
                cl: &mut closing,
                chg: &mut h_skip.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut msgs,
            };
            assert!(!ctx.flush_deferred_verifies(&mut st, None).await);
            let body = msgs[0].content.as_deref().unwrap();
            assert!(
                body.contains("[verify skipped:") && body.contains(want),
                "mode={mode:?} body={body}"
            );
        }

        // #12c: flush_deferred_verifies preserves multi-line verify failure output (no one_line flattening!)
        //       AND runs append_bash_error_context on failure!
        let mut h_ml = RoundHarness::new("bc12-ml", ApprovalMode::Auto);
        std::fs::write(
            h_ml.root.join("src/boom.py"),
            "x = 1\ndef explode():\n    raise RuntimeError('MULTILINE_CTX_MARKER')\n",
        )
        .unwrap();
        let fail_cmd = "python3 -c \"import sys; print('FAIL_LINE_1'); print('src/boom.py:3: error: bad'); print('FAIL_LINE_3'); sys.exit(1)\"";
        let mut closing = ClosingCheck::new(&h_ml.root);
        let mut creds = Vec::new();
        let mut msgs_ml = vec![ChatMessage::tool("tm1", "edited src/boom.py")];
        let mut st_ml = RoundState {
            deferred_verifies: vec![(fail_cmd.into(), None, "tm1".into())],
            c_data: h_ml.canon_data.clone(),
            ..Default::default()
        };
        {
            let mut ctx = ToolRoundCtx {
                core: &h_ml.core,
                sid: "s-ml",
                reg: &h_ml.registry,
                root: &h_ml.root,
                canon: &h_ml.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_ml.cancelled,
                hooks: &mut h_ml.hooks,
                perms: &mut h_ml.permissions,
                mode: &mut h_ml.policy_mode,
                par: 4,
                usage: &mut h_ml.usage,
                rc: &mut h_ml.read_cache,
                cl: &mut closing,
                chg: &mut h_ml.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut msgs_ml,
            };
            assert!(ctx.flush_deferred_verifies(&mut st_ml, None).await);
        }
        let ml_body = msgs_ml[0].content.as_deref().unwrap();
        assert!(
            ml_body
                .contains("[verify exit 1]\nFAIL_LINE_1\nsrc/boom.py:3: error: bad\nFAIL_LINE_3"),
            "#12c: multi-line verify output must preserve newlines: {ml_body:?}"
        );
        assert!(
            ml_body.contains("[error context: src/boom.py:3]")
                && ml_body.contains("MULTILINE_CTX_MARKER"),
            "#12c: flush_deferred_verifies must run append_bash_error_context: {ml_body}"
        );

        // #15a: Overlapping same-file grep dedup MUST re-emit `path:` header immediately after B4_BACKREF!
        let mut h_g = RoundHarness::new("bc15-grep", ApprovalMode::Auto);
        let mut same_file = String::new();
        for i in 1..=25 {
            let _ = std::fmt::Write::write_fmt(
                &mut same_file,
                format_args!(
                    "pub fn part_one_{i:02}() -> usize {{ {i} }} // padding-padding-padding\n"
                ),
            );
        }
        for i in 26..=40 {
            let _ = std::fmt::Write::write_fmt(
                &mut same_file,
                format_args!(
                    "pub fn part_two_{i:02}() -> usize {{ {i} }} // padding-padding-padding\n"
                ),
            );
        }
        std::fs::write(h_g.root.join("src/split.rs"), &same_file).unwrap();
        let mut g_msgs = Vec::new();
        assert!(
            !h_g.run(
                &[
                    mk_call("g1", "grep", json!({"pattern": "part_one_"})),
                    mk_call("g2", "grep", json!({"pattern": "part_(one|two)_"})),
                ],
                &mut g_msgs
            )
            .await
        );
        let g2 = g_msgs[1].content.as_deref().unwrap();
        assert!(
            g2.contains(&format!("{B4_BACKREF}\nsrc/split.rs:\n")),
            "#15a: deduped same-file grep must re-emit src/split.rs: header after B4_BACKREF: {g2}"
        );
        assert!(
            g2.contains("part_two_26"),
            "unique matches must be kept: {g2}"
        );

        // #15b: Two-file grep where second file header sits at the tail of the shared span MUST NOT swallow second header!
        let mut h_g2 = RoundHarness::new("bc15-twofile", ApprovalMode::Auto);
        let fa: String = (1..=25)
            .map(|i| {
                format!("pub fn shared_a_{i:02}() -> usize {{ {i} }} // padding-padding-padding\n")
            })
            .collect();
        let fb = "pub fn tail_one() -> usize { 1 }\npub fn tail_two() -> usize { 2 }\n";
        std::fs::write(h_g2.root.join("src/a_first.rs"), &fa).unwrap();
        std::fs::write(h_g2.root.join("src/b_second.rs"), fb).unwrap();
        let mut g2_msgs = Vec::new();
        assert!(
            !h_g2
                .run(
                    &[
                        mk_call("tf1", "grep", json!({"pattern": "shared_a_|tail_one"})),
                        mk_call("tf2", "grep", json!({"pattern": "shared_a_|tail_two"})),
                    ],
                    &mut g2_msgs
                )
                .await
        );
        let tf2 = g2_msgs[1].content.as_deref().unwrap();
        assert!(tf2.contains(&format!("{B4_BACKREF}\nsrc/b_second.rs:\n")) && tf2.contains("tail_two"),
            "#15b: second file header at tail of shared span must stay attached to its matches: {tf2}");

        // #15c: Indented match lines under a `path:` header are NEVER left orphaned after B4_BACKREF!
        let mut ind1 = String::from("src/indented.rs:\n");
        for i in 1..=20 {
            let _ = std::fmt::Write::write_fmt(
                &mut ind1,
                format_args!("  {i}: let item_{i:02} = \"padding_padding_padding\";\n"),
            );
        }
        let mut ind2 = ind1.clone();
        for i in 21..=24 {
            let _ = std::fmt::Write::write_fmt(
                &mut ind2,
                format_args!("  {i}: let uniq_{i:02} = \"unique_tail\";\n"),
            );
        }
        let d_calls = vec![
            mk_call("i1", "grep", json!({"pattern": "item"})),
            mk_call("i2", "grep", json!({"pattern": "item|uniq"})),
        ];
        let mut d_outs: Vec<WaveOut> = vec![
            (
                ToolOutcome::ok(ind1),
                Some((None, Duration::from_millis(1))),
            ),
            (
                ToolOutcome::ok(ind2),
                Some((None, Duration::from_millis(1))),
            ),
        ];
        let _ = dedup_wave_outputs(&d_calls, &[0, 1], &mut d_outs);
        assert!(
            d_outs[1].0.output.contains(&format!(
                "{B4_BACKREF}\nsrc/indented.rs:\n  21: let uniq_21"
            )),
            "#15c: indented match lines must re-emit enclosing header after B4_BACKREF: {}",
            d_outs[1].0.output
        );
    }

    #[tokio::test]
    async fn v24_bug_par_1_hoisted_wave_cancel_never_emits_orphan_tool_end() {
        // Verify strict 1:1 ToolStart -> ToolEnd pairing (ZERO orphan ToolEnd for unstarted calls)
        // when cancelling after a hoisted parallel wave [0, 2] where call 1 was never started!
        let mut h = RoundHarness::new("bug-par-1", ApprovalMode::Auto);
        std::fs::write(h.root.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(h.root.join("src/b.rs"), "fn b() {}\n").unwrap();
        let calls = vec![
            mk_call("c0", "write_file", json!({"path": "src/a.rs", "content": "fn a() { 1 }\n"})),
            mk_call("c1", "read_file", json!({"path": "src/a.rs"})),
            mk_call("c2", "read_file", json!({"path": "src/b.rs"})),
        ];

        // 1. Direct deterministic drain(cancel=true) test for hoisted wave [0, 2] leaving unstarted gap at index 1:
        let mut msgs = Vec::new();
        {
            let mut closing = ClosingCheck::new(&h.root);
            let mut creds = Vec::new();
            let mut ctx = ToolRoundCtx {
                core: &h.core,
                sid: "s-par1",
                reg: &h.registry,
                root: &h.root,
                canon: &h.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h.cancelled,
                hooks: &mut h.hooks,
                perms: &mut h.permissions,
                mode: &mut h.policy_mode,
                par: 4,
                usage: &mut h.usage,
                rc: &mut h.read_cache,
                cl: &mut closing,
                chg: &mut h.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut msgs,
            };
            let mut st = RoundState {
                keys: vec![ResourceKey::Barrier; 3],
                ready: vec![None, None, None],
                started: vec![true, false, true],
                next: 1, // wave 0 already committed c0; c1 never started; c2 hoisted and ready!
                c_data: h.canon_data.clone(),
                ..Default::default()
            };
            st.ready[2] = Some((
                json!({"path": "src/b.rs"}),
                ToolOutcome::ok("1 fn b() {}\n".into()),
                Some((None, Duration::from_millis(1))),
                None,
            ));
            ctx.drain(&calls, &mut st, true).await;
            assert_eq!(st.next, 3);
        }
        let mut ended = Vec::new();
        while let Ok(env) = h.rx.try_recv() {
            if let AgentEvent::ToolEnd { call_id, .. } = env.event {
                ended.push(call_id);
            }
        }
        assert_eq!(ended, vec!["c2"], "BUG-PAR-1: unstarted c1 MUST NOT emit orphan ToolEnd!");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(msgs[0].content.as_deref(), Some(USER_CANCELLED));
        assert_eq!(msgs[1].tool_call_id.as_deref(), Some("c2"));

        // 2. End-to-end Ask-mode approval cancellation on a 2-call group: pos=0 started & cancelled,
        //    pos=1 unstarted -> ZERO orphan ToolEnd for pos=1 and exact 1:1 ToolStart/ToolEnd pairing!
        let mut h2 = RoundHarness::new("bug-par-1-ask", ApprovalMode::Ask);
        let calls2 = vec![
            mk_call("g0", "write_file", json!({"path": "src/a.rs", "content": "x\n"})),
            mk_call("g1", "write_file", json!({"path": "src/b.rs", "content": "y\n"})),
        ];
        // Approve/cancel watcher: when ApprovalRequest arrives for g0, cancel the turn!
        let cancel2 = h2.cancelled.clone();
        let mut rx2 = std::mem::replace(&mut h2.rx, tokio::sync::mpsc::unbounded_channel().1);
        let watcher = tokio::spawn(async move {
            let mut starts = Vec::new();
            let mut ends = Vec::new();
            while let Some(env) = rx2.recv().await {
                match env.event {
                    AgentEvent::ToolStart { call_id, .. } => starts.push(call_id),
                    AgentEvent::ToolEnd { call_id, .. } => ends.push(call_id),
                    AgentEvent::ApprovalRequest { .. } => cancel2.cancel(),
                    _ => {}
                }
            }
            (starts, ends)
        });
        let mut msgs2 = Vec::new();
        let cancelled = h2.run(&calls2, &mut msgs2).await;
        assert!(cancelled, "approval cancel must return cancelled=true");
        drop(h2);
        let (starts, ends) = watcher.await.unwrap();
        assert_eq!(starts, vec!["g0"]);
        assert_eq!(ends, vec!["g0"], "only started call g0 may emit ToolEnd");

        // 3. redact_outcome must scrub configured credentials from o.py_sh before ClosingCheck stores commands.
        let mut o_sec = ToolOutcome::ok("ok".into());
        o_sec.py_sh.push(("pytest -o token=sk-supersecret-key-12345678".into(), false, false));
        let creds = vec![("OPENMAX_API_KEY".into(), "sk-supersecret-key-12345678".into())];
        redact_outcome(&mut o_sec, &creds);
        assert!(
            !o_sec.py_sh[0].0.contains("sk-supersecret-key-12345678"),
            "redact_outcome must scrub credentials from py_sh: {:?}",
            o_sec.py_sh[0].0
        );
    }

    #[tokio::test]
    async fn security_h01_h17_h20_regressions() {
        // 1. H-20: sort and tree reject abbreviated/exec/output/tempdir flags in ro_seg_ok.
        for bad in [
            "sort --o=out.txt a.txt",
            "sort --out=out.txt a.txt",
            "sort --output=out.txt a.txt",
            "sort --compress-program=sh a.txt",
            "sort --compress-program sh a.txt",
            "sort --co=sh a.txt",
            "sort -T /tmp a.txt",
            "sort --temporary-directory=/tmp a.txt",
            "sort --t=/tmp a.txt",
            "tree --o=out.txt",
            "tree --output=out.txt",
        ] {
            assert!(
                !is_safe_parallel_ro_bash(bad),
                "H-20 must reject unsafe ro bash: {bad}"
            );
        }
        for safe in [
            "sort -rn a.txt",
            "sort -t, -k2,2n a.txt",
            "sort --check a.txt",
            "LC_ALL=C sort -u a.txt | uniq -c",
            "tree -L 2 src/",
        ] {
            assert!(
                is_safe_parallel_ro_bash(safe),
                "H-20 must still accept safe ro bash: {safe}"
            );
        }

        // 2. H-01a (PR #726 exact repro): max_parallel_tools = 1, 2 TestBash calls in one Auto wave,
        //    mode switches Auto -> Ask while call 1 is running -> queued call 2 MUST NOT execute
        //    (even with a global allow rule that Auto honored and Ask must drop).
        let mut h_q = RoundHarness::new("h01-pr726", ApprovalMode::Auto);
        std::fs::write(
            h_q.core.data_dir.join("permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
        )
        .unwrap();
        h_q.permissions = TurnPermissions::new(Permissions::discover_for_mode(
            &h_q.root,
            &h_q.core.data_dir,
            ApprovalMode::Auto,
        ));
        let started_p = h_q.root.join("started.flag");
        let flipped_p = h_q.root.join("flipped.flag");
        let second_p = h_q.root.join("second_ran.flag");
        std::fs::write(
            h_q.root.join("test_first.py"),
            format!(
                "import pathlib, time, unittest\nclass T(unittest.TestCase):\n    def test_wait(self):\n        pathlib.Path({:?}).write_text('1')\n        dl = time.time() + 5.0\n        while not pathlib.Path({:?}).exists() and time.time() < dl:\n            time.sleep(0.01)\n",
                started_p, flipped_p
            ),
        )
        .unwrap();
        std::fs::write(
            h_q.root.join("test_second.py"),
            format!(
                "import pathlib, unittest\nclass T(unittest.TestCase):\n    def test_mark(self):\n        pathlib.Path({:?}).write_text('RAN')\n",
                second_p
            ),
        )
        .unwrap();
        let (core_flip, root_flip, st_f, fl_f) = (
            h_q.core.clone(),
            h_q.root.clone(),
            started_p.clone(),
            flipped_p.clone(),
        );
        let flipper = tokio::spawn(async move {
            let dl = Instant::now() + Duration::from_secs(5);
            while !st_f.exists() && Instant::now() < dl {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            core_flip
                .set_project_approval_mode(&root_flip, ApprovalMode::Ask)
                .unwrap();
            std::fs::write(&fl_f, "1").unwrap();
        });
        let q_calls = vec![
            mk_call("q1", "bash", json!({"command": "python3 -m unittest test_first"})),
            mk_call("q2", "bash", json!({"command": "python3 -m unittest test_second"})),
        ];
        let mut q_msgs = Vec::new();
        {
            let mut closing = ClosingCheck::new(&h_q.root);
            let mut creds = Vec::new();
            let cancelled = ToolRoundCtx {
                core: &h_q.core,
                sid: "s-pr726",
                reg: &h_q.registry,
                root: &h_q.root,
                canon: &h_q.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_q.cancelled,
                hooks: &mut h_q.hooks,
                perms: &mut h_q.permissions,
                mode: &mut h_q.policy_mode,
                par: 1,
                usage: &mut h_q.usage,
                rc: &mut h_q.read_cache,
                cl: &mut closing,
                chg: &mut h_q.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut q_msgs,
            }
            .execute(&q_calls, false, false)
            .await
            .is_none();
            assert!(!cancelled);
        }
        flipper.await.unwrap();
        assert!(
            !second_p.exists(),
            "H-01a: queued call 2 MUST NOT execute after Auto -> Ask switch"
        );
        let q2_body = q_msgs[1].content.as_deref().unwrap_or("");
        assert!(
            q2_body.contains("Execution mode changed while call was queued"),
            "q2_body={q2_body:?}"
        );

        // 3. H-01b: flush_deferred_verifies refreshes mode (dropping global allow) and runs pre_gate hooks.
        let mut h_dv = RoundHarness::new("h01-dv", ApprovalMode::Auto);
        std::fs::write(
            h_dv.core.data_dir.join("permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
        )
        .unwrap();
        h_dv.permissions = TurnPermissions::new(Permissions::discover_for_mode(
            &h_dv.root,
            &h_dv.core.data_dir,
            ApprovalMode::Auto,
        ));
        h_dv.core
            .set_project_approval_mode(&h_dv.root, ApprovalMode::Ask)
            .unwrap();
        let dv_sent = h_dv.root.join("dv_ran.flag");
        let mut dv_msgs = vec![ChatMessage::tool("dv1", "edited")];
        {
            let mut closing = ClosingCheck::new(&h_dv.root);
            let mut creds = Vec::new();
            let mut st = RoundState {
                deferred_verifies: vec![(
                    format!("echo RAN > {}", dv_sent.display()),
                    None,
                    "dv1".into(),
                )],
                c_data: h_dv.canon_data.clone(),
                ..Default::default()
            };
            let mut ctx = ToolRoundCtx {
                core: &h_dv.core,
                sid: "s-dv",
                reg: &h_dv.registry,
                root: &h_dv.root,
                canon: &h_dv.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_dv.cancelled,
                hooks: &mut h_dv.hooks,
                perms: &mut h_dv.permissions,
                mode: &mut h_dv.policy_mode,
                par: 4,
                usage: &mut h_dv.usage,
                rc: &mut h_dv.read_cache,
                cl: &mut closing,
                chg: &mut h_dv.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut dv_msgs,
            };
            assert!(!ctx.flush_deferred_verifies(&mut st, None).await);
            assert_eq!(*ctx.mode, ApprovalMode::Ask);
        }
        assert!(!dv_sent.exists(), "H-01b: deferred verify must not run after Auto -> Ask");
        assert!(dv_msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("[verify skipped: command requires approval]"));

        // Hook blocking flush_deferred_verifies & run_split_verifies:
        let mut h_hk = RoundHarness::new("h01-hk-v", ApprovalMode::Auto);
        std::fs::create_dir_all(h_hk.root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            h_hk.root.join(".openmax/hooks/block_bash.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"hook blocked verify\"\n[match]\nregex = \"BLOCKME\"\n",
        )
        .unwrap();
        h_hk.hooks = Hooks::discover_for_mode(&h_hk.root, &h_hk.core.data_dir, ApprovalMode::Auto);
        let hk_sent = h_hk.root.join("hk_v.flag");
        let mut hk_msgs = vec![ChatMessage::tool("hkv1", "edited")];
        {
            let mut closing = ClosingCheck::new(&h_hk.root);
            let mut creds = Vec::new();
            let mut st = RoundState {
                deferred_verifies: vec![(
                    format!("echo BLOCKME > {}", hk_sent.display()),
                    None,
                    "hkv1".into(),
                )],
                c_data: h_hk.canon_data.clone(),
                ..Default::default()
            };
            let mut ctx = ToolRoundCtx {
                core: &h_hk.core,
                sid: "s-hkv",
                reg: &h_hk.registry,
                root: &h_hk.root,
                canon: &h_hk.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_hk.cancelled,
                hooks: &mut h_hk.hooks,
                perms: &mut h_hk.permissions,
                mode: &mut h_hk.policy_mode,
                par: 4,
                usage: &mut h_hk.usage,
                rc: &mut h_hk.read_cache,
                cl: &mut closing,
                chg: &mut h_hk.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut hk_msgs,
            };
            assert!(!ctx.flush_deferred_verifies(&mut st, None).await);
            assert!(!hk_sent.exists());
            assert!(ctx.msgs[0]
                .content
                .as_deref()
                .unwrap()
                .contains("hook blocked verify"));

            // H-01c: run_split_verifies enforces hooks & refreshed mode.
            let vcmd = format!("echo BLOCKME > {}", hk_sent.display());
            let scalls = vec![mk_call(
                "sv1",
                "edit_file",
                json!({"path": "src/a.rs", "old_string": "a", "new_string": "b", "verify": vcmd}),
            )];
            let parsed = vec![json!({"path": "src/a.rs", "verify": vcmd})];
            let sv = vec![Some(vcmd)];
            let mut outs: Vec<WaveOut> = vec![(ToolOutcome::ok("ok".into()), None)];
            ctx.run_split_verifies(
                (&scalls, &[0], &[]),
                (&parsed, &sv, &[ApprovalMode::Auto]),
                &mut outs,
                false,
                &mut st,
            )
            .await;
            assert!(!hk_sent.exists());
            assert!(outs[0].0.output.contains("[verify skipped: hook blocked verify]"));

            // Also mode flip Auto -> Ask before run_split_verifies skips non-hook verify:
            h_hk.core
                .set_project_approval_mode(&h_hk.root, ApprovalMode::Ask)
                .unwrap();
            let vcmd2 = format!("echo OK > {}", hk_sent.display());
            let scalls2 = vec![mk_call(
                "sv2",
                "edit_file",
                json!({"path": "src/a.rs", "old_string": "a", "new_string": "b", "verify": vcmd2}),
            )];
            let parsed2 = vec![json!({"path": "src/a.rs", "verify": vcmd2})];
            let sv2 = vec![Some(vcmd2)];
            let mut outs2: Vec<WaveOut> = vec![(ToolOutcome::ok("ok".into()), None)];
            ctx.run_split_verifies(
                (&scalls2, &[0], &[]),
                (&parsed2, &sv2, &[ApprovalMode::Auto]),
                &mut outs2,
                false,
                &mut st,
            )
            .await;
            assert!(!hk_sent.exists());
            assert!(outs2[0].0.output.contains("[verify skipped: command requires approval]"));
        }

        // 4. H-01d: run_group refreshes stale mode & perms right before evaluate_permissions even with 0 hooks.
        let mut h_rg = RoundHarness::new("h01-rg", ApprovalMode::Auto);
        std::fs::write(
            h_rg.core.data_dir.join("permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"write_file\"\n",
        )
        .unwrap();
        h_rg.permissions = TurnPermissions::new(Permissions::discover_for_mode(
            &h_rg.root,
            &h_rg.core.data_dir,
            ApprovalMode::Auto,
        ));
        h_rg.core
            .set_project_approval_mode(&h_rg.root, ApprovalMode::Ask)
            .unwrap();
        let rg_calls = vec![
            mk_call("rg1", "write_file", json!({"path": "src/no1.txt", "content": "x"})),
            mk_call("rg2", "write_file", json!({"path": "src/no2.txt", "content": "y"})),
        ];
        let mut rg_msgs = Vec::new();
        {
            let mut closing = ClosingCheck::new(&h_rg.root);
            let mut creds = Vec::new();
            let mut st = RoundState {
                keys: vec![ResourceKey::Barrier; 2],
                ready: vec![None, None],
                started: vec![false; 2],
                c_data: h_rg.canon_data.clone(),
                ..Default::default()
            };
            let mut ctx = ToolRoundCtx {
                core: &h_rg.core,
                sid: "s-rg",
                reg: &h_rg.registry,
                root: &h_rg.root,
                canon: &h_rg.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_rg.cancelled,
                hooks: &mut h_rg.hooks,
                perms: &mut h_rg.permissions,
                mode: &mut h_rg.policy_mode,
                par: 4,
                usage: &mut h_rg.usage,
                rc: &mut h_rg.read_cache,
                cl: &mut closing,
                chg: &mut h_rg.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut rg_msgs,
            };
            assert!(!ctx.run_group(&rg_calls, &[0, 1], &[], &mut st).await);
            assert_eq!(*ctx.mode, ApprovalMode::Ask);
        }
        assert!(!h_rg.root.join("src/no1.txt").exists() && !h_rg.root.join("src/no2.txt").exists());
        assert!(rg_msgs
            .iter()
            .all(|m| m.content.as_deref().unwrap_or("").contains("requires approval")));

        // 5. H-17: batch.rs creds_files_stamp watches chatgpt.json (not auth.json) and redacts in read-only wave.
        let mut h_cg = RoundHarness::new("h17-cgpt", ApprovalMode::Auto);
        let stamp_before = creds_files_stamp(&h_cg.core.data_dir);
        assert!(stamp_before.is_some());
        let cgpt_tok = "cgpt-batch-secret-token-xyz-987654";
        let cgpt_path = h_cg.core.data_dir.join("chatgpt.json");
        std::fs::write(
            &cgpt_path,
            format!(
                r#"{{"host":"https://auth.openai.com","accounts":{{"work":{{"client_id":"cid","subject":"sub","email":"a@b.c","tokens":{{"access":"{cgpt_tok}","refresh":"ref-batch-123456","id":"id-batch-123456","scopes":"chatgpt.tokens.use.direct","expires":9999999999}}}}}}}}"#
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cgpt_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_ne!(
            creds_files_stamp(&h_cg.core.data_dir),
            stamp_before,
            "H-17: creds_files_stamp must detect chatgpt.json creation"
        );
        std::fs::write(h_cg.root.join("src/leak.txt"), format!("token={cgpt_tok}\n")).unwrap();
        let cg_calls = vec![mk_call("cg1", "read_file", json!({"path": "src/leak.txt"}))];
        let mut cg_msgs = Vec::new();
        {
            let mut closing = ClosingCheck::new(&h_cg.root);
            let mut creds = Vec::new();
            let mut st = RoundState {
                keys: vec![ResourceKey::Free],
                ready: vec![None],
                started: vec![false],
                c_data: h_cg.canon_data.clone(),
                creds_stamp: stamp_before,
                ..Default::default()
            };
            let mut ctx = ToolRoundCtx {
                core: &h_cg.core,
                sid: "s-cg",
                reg: &h_cg.registry,
                root: &h_cg.root,
                canon: &h_cg.canon_root,
                caps: tools::OutputCaps::default(),
                cancel: &h_cg.cancelled,
                hooks: &mut h_cg.hooks,
                perms: &mut h_cg.permissions,
                mode: &mut h_cg.policy_mode,
                par: 4,
                usage: &mut h_cg.usage,
                rc: &mut h_cg.read_cache,
                cl: &mut closing,
                chg: &mut h_cg.changes,
                creds: &mut creds,
                cut: None,
                msgs: &mut cg_msgs,
            };
            assert!(!ctx.run_group(&cg_calls, &[0], &[], &mut st).await);
        }
        let cg_out = cg_msgs[0].content.as_deref().unwrap_or("");
        assert!(
            !cg_out.contains(cgpt_tok),
            "H-17: read-only wave must refresh and redact chatgpt.json tokens: {cg_out}"
        );
    }
}
