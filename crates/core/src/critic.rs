//! Single-shot fresh-context ReproCritic with 3-layer deterministic OS repro verification.
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{collections::*, env, fs, io::ErrorKind::NotFound, path::*, sync::Arc, time::Duration};
use crate::client::{ChatClient, StreamDelta, TRUNCATED};
use crate::compaction::{git_cmd, is_compaction_digest, take_note_bytes, to_real, RequestSpend};
use crate::execution::{self, IdleWatch, ProcessOutput, ProcessRequest, StdinMode, Termination};
use crate::notes::{self, file_stamp, git_head, git_out, is_meta, ClosingCheck, Stamp};
use crate::permissions::{PermissionDecision as PD, TurnPermissions};
use crate::{config::ApprovalMode, hooks::*, state::*, text::*, types::*};
const BUNDLE_MAX: usize = 24_576;
const RUNNERS: &str = "python|python3|pytest|node|npm|npx|tsx|cargo|go|uv|poetry|rg|jq|timeout|bc";
const LOCKS: &str = "/package-lock.json|/pnpm-lock.yaml|/go.sum";
const TDIRS: &str = "/test/|/tests/|/__tests__/|/spec/|/test_";
const T: &str = "_test.py|_test.rs|_test.go|.test.js|.test.ts|.test.tsx|.spec.js|.spec.ts|_spec.rb";
const CRITIC_PROMPT: &str = "You are an independent single-shot verification critic reviewing a completed task.\nCheck ONLY for literal spec violations, wrong output formats/schemas/dimensions, missing edge cases, crash/OOM bugs, or discrepancies between Agent Final Claim and disk — using differential/invariant checks against workspace inputs/references. Never nitpick style or invent unseen file paths.\nReason briefly and output ONLY:\nVERDICT: PASS\nOR:\nVERDICT: FAIL\nDEFECT: <one-line concrete defect>\nREPRO_CMD:\n```bash\n<self-contained fast (<15s) command using paths/runners from Recent Bash that exits non-zero iff the defect is present and 0 once fixed; may write temporary test scripts inside $TMPDIR>\n```\nNever modify workspace files or run destructive/git-history commands.";
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CriticVerdict {
    Pass,
    Fail(String, String),
    Malformed,
}
type CC<'a> = ClosingCheck<'a>;
type ReproOk = (String, String, String);
fn has(pats: &str, f: impl Fn(&str) -> bool) -> bool {
    pats.split('|').any(f)
}
fn git_diff(root: &Path, flag: &str, head: Option<&str>, path: Option<&str>) -> String {
    const E: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let base = head.or_else(|| git_head(root).is_some().then_some(E));
    let mut a = vec!["diff", "--relative", flag];
    a.extend(base);
    a.extend(["--", path.unwrap_or(".")]);
    let s = git_out(root, &a);
    if base.is_some() {
        return s;
    }
    a.insert(1, "--cached");
    format!("{s}\n{}", git_out(root, &a))
}
fn classify_path(rel: &str, is_new: bool) -> Option<u8> {
    let low = format!("/{}", rel.to_ascii_lowercase());
    let ext = low.rsplit_once('.').map_or("", |(_, e)| e);
    let skip = is_meta(rel) || has(LOCKS, |l| low.ends_with(l));
    let t = has(TDIRS, |x| low.contains(x)) || has(T, |s| low.ends_with(s));
    let doc = !is_new && matches!(ext, "md" | "markdown" | "rst" | "txt");
    (!skip).then_some(if t || doc { 3 } else { 1 + u8::from(is_new) })
}
fn fence(t: &str) -> Option<(usize, &str)> {
    let n = t.bytes().take_while(|&b| b == b'`').count();
    (n >= 3 && !t[n..].contains('`')).then(|| (n, t[n..].trim()))
}
fn step_fence(f: &mut usize, t: &str) -> bool {
    if *f > 0 {
        *f *= usize::from(!(t.len() >= *f && t.bytes().all(|b| b == b'`')));
        return true;
    }
    *f = fence(t).map_or(0, |x| x.0);
    *f > 0
}
fn strip_thinks(s: &str) -> String {
    let (mut out, mut f, mut end, mut saw) = (String::new(), 0, "", false);
    for mut ln in s.split_inclusive('\n') {
        if !end.is_empty() {
            let Some(j) = ln.find(end) else { continue };
            (ln, end) = (&ln[j + end.len()..], "");
        } else if step_fence(&mut f, ln.trim()) {
            out.push_str(ln);
            continue;
        }
        while !ln.is_empty() {
            let f1 = |k: &str, c| ln.find(k).map(|i| (i, k.len(), c));
            let f2 = |k: &str| (!saw).then(|| f1(k, "")).flatten();
            let xs = [("<think>", "</think>"), ("<thinking>", "</thinking>")];
            let it = xs.into_iter().flat_map(|(a, b)| [f1(a, b), f2(b)]);
            let Some((i, n, t)) = it.flatten().min_by_key(|x| x.0) else {
                out.push_str(ln);
                break;
            };
            saw = true;
            if t.is_empty() {
                out.clear();
                ln = &ln[i + n..];
            } else {
                out.push_str(&ln[..i]);
                let r = &ln[i + n..];
                (ln, end) = r.find(t).map_or(("", t), |j| (&r[j + t.len()..], ""));
            }
        }
    }
    out
}
fn strip_kw<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    let s = line.trim_start_matches(|c: char| c.is_whitespace() || "*_`#>".contains(c));
    let h = s.get(..kw.len())?;
    let r = h.eq_ignore_ascii_case(kw).then(|| &s[kw.len()..])?;
    let r = r.trim_start_matches(['*', '_', '`', ' ', '\t']);
    Some(r.strip_prefix(':')?.trim_start_matches(['*', '_', ' ', '\t']))
}
fn push_cap(dst: &mut String, s: &str, max: usize) -> bool {
    let rem = max.saturating_sub(dst.len());
    if s.len() <= rem {
        dst.push_str(s);
    } else if rem > 24 {
        dst.push_str(take_note_bytes(s, rem - 18));
        dst.push_str("\n...[truncated]\n");
    }
    s.len() <= rem
}
pub(crate) fn pack_bundle(c: &ClosingCheck<'_>, messages: &[ChatMessage]) -> String {
    let sep = crate::prompt::NOTE_SEPARATOR;
    let mut ps = messages.iter().filter_map(|m| {
        let ok = m.role == "user" && !m.harness_note && !is_compaction_digest(m);
        let s = ok.then_some(m.content.as_deref()?)?;
        let t = s.split_once(sep).map_or(s, |x| x.0).trim();
        (!t.is_empty()).then_some(t)
    });
    let mut p = match (ps.next(), ps.next_back()) {
        (Some(a), Some(b)) if a != b => format!("{a}\n\n[Latest follow-up]\n{b}"),
        (Some(a), _) => a.into(),
        _ => String::new(),
    };
    let h = floor_char_boundary(&p, 2_200);
    let t = ceil_char_boundary(&p, p.len().saturating_sub(800));
    if p.len() > 3_072 && h < t {
        p = format!("{}\n...[truncated]...\n{}", &p[..h], &p[t..]);
    }
    let mut bash = String::new();
    for d in &c.st.recent_bash {
        let tx = d.tail.trim();
        let tl = &tx[ceil_char_boundary(tx, tx.len().saturating_sub(250))..];
        let (st, nl) = (["fail", "ok"][usize::from(d.ok)], ["\n", ""][usize::from(tl.is_empty())]);
        let ln = format!("$ {} [exit: {st}]{nl}{tl}\n", d.cmd);
        if !push_cap(&mut bash, &ln, 2_048) { break; }
    }
    let cl = messages.last().and_then(|m| {
        let ok = m.role == "assistant" && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty);
        let t = strip_thinks(ok.then_some(m.content.as_deref()?)?);
        let t = t.trim();
        (!t.is_empty()).then(|| format!("\n## Agent Final Claim\n{}\n", take_note_bytes(t, 700)))
    });
    let (b, cl) = (if bash.is_empty() { "(none)\n" } else { &bash }, cl.as_deref().unwrap_or(""));
    let mut out = format!("## User Prompt\n{p}\n\n## Recent Bash\n{b}{cl}\n## Workspace Changes\n");
    let ws_cap = (out.len() + 18_432).min(BUNDLE_MAX);
    let (root, head, git) = (&c.root_canon, c.initial_head.as_deref(), c.is_git);
    let fsz = |p: &Path| fs::metadata(p).map_or(0, |m| m.len());
    let ok_r = |p: &Path| fs::canonicalize(p).ok().filter(|c| c.starts_with(root));
    let conf = |p: &Path| match fs::symlink_metadata(p) {
        Ok(_) => ok_r(p).map(Some),
        Err(e) if e.kind() == NotFound => Some(None),
        Err(_) => None,
    };
    let (mut items, mut unmod, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    let mut add = |abs: PathBuf, is_new: bool, diff: bool| {
        let (Ok(rel), Some(cp)) = (abs.strip_prefix(root), conf(&abs)) else { return };
        let (r, p) = (rel.display().to_string(), cp.unwrap_or(abs));
        if let Some(ti) = classify_path(&r, is_new).filter(|_| seen.insert(r.clone())) {
            items.push((ti, fsz(&p), r, p, diff));
        }
    };
    if git {
        let st = git_diff(root, "--stat", head, None);
        let st = take_note_bytes(st.trim(), 1_200);
        if !st.is_empty() {
            let _ = push_cap(&mut out, &format!("### git diff --stat\n{st}\n"), ws_cap);
        }
        let trk = git_diff(root, "--name-only", head, None);
        let untrk = git_out(root, &["ls-files", "--others", "--exclude-standard"]);
        for (raw, diff, lim) in [(trk, true, 256), (untrk, false, 30)] {
            let ls = raw.lines().map(str::trim).filter(|s| !s.is_empty());
            ls.take(lim).for_each(|r| add(root.join(r), !diff, diff));
        }
    } else {
        let mut ls = Vec::new();
        let meta = |p: &Path| ok_r(p).and_then(|c| fs::metadata(c).ok());
        for e in fs::read_dir(root).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(m) = (!is_meta(&n)).then(|| meta(&e.path())).flatten() {
                let s = m.is_dir().then(|| format!("{n}/"));
                ls.push(s.unwrap_or_else(|| format!("{n} ({} B)", m.len())));
            }
        }
        ls.sort();
        ls.truncate(30);
        if !ls.is_empty() {
            let hdr = format!("### Root files\n{}\n", take_note_bytes(&ls.join(", "), 600));
            let _ = push_cap(&mut out, &hdr, ws_cap);
        }
        let (cur, cur_trunc) = notes::walk_nongit(root);
        for (abs, st) in &cur {
            if c.initial_files.get(abs) != Some(st) {
                add(abs.clone(), !c.initial_files.contains_key(abs), false);
            } else if let (Ok(rel), Some(cp)) = (abs.strip_prefix(root), ok_r(abs)) {
                let (d, sz) = (rel.display().to_string(), fsz(&cp));
                if sz <= 4_096 && !notes::is_bin_ext(&cp) && classify_path(&d, true).is_some() {
                    unmod.push((sz, d, cp));
                }
            }
        }
        if !c.initial_truncated && !cur_trunc {
            let del = |p: &&PathBuf| !cur.contains_key(*p) && !p.exists();
            c.initial_files.keys().filter(del).for_each(|p| add(p.clone(), false, false));
        }
    }
    c.st.mutated.keys().for_each(|p| add(p.clone(), git, false));
    items.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let (skip_at, cap, tag) = [(20_480u64, 16_384, ""), (8_192, 8_192, " (new)")][usize::from(git)];
    let is_bin = |b: &[u8]| b.iter().take(8_192).any(|&x| x == 0);
    for (_, _, disp, abs, diff) in items {
        let sz = fs::metadata(&abs).map_or(0, |m| if m.is_file() { m.len() } else { u64::MAX });
        if sz == u64::MAX { continue; }
        let kb = sz.div_ceil(1024);
        let ch = if diff {
            let d = git_diff(root, "--unified=2", head, Some(&disp));
            let d = d.trim();
            if d.is_empty() { continue; }
            let bd = d.lines().any(|l| l.starts_with("Binary files ") || l == "GIT binary patch");
            if bd {
                format!("[{disp}: binary, {kb} KB, skipped]\n")
            } else {
                format!("### {disp}\n{d}\n")
            }
        } else if !abs.exists() {
            format!("[{disp}: deleted]\n")
        } else if notes::is_bin_ext(&abs) {
            format!("[{disp}: binary, {kb} KB, skipped]\n")
        } else if sz > skip_at {
            format!("[{disp}: {kb} KB, skipped]\n")
        } else {
            let Ok(b) = fs::read(&abs) else { continue };
            if is_bin(&b) {
                format!("[{disp}: binary, {kb} KB, skipped]\n")
            } else {
                let s = String::from_utf8_lossy(&b);
                let cut = take_note_bytes(&s, cap);
                let tr = ["", "\n...[truncated]"][usize::from(cut.len() < s.len())];
                format!("### {disp}{tag}\n{cut}{tr}\n")
            }
        };
        if !push_cap(&mut out, &ch, ws_cap) || out.len() + 48 >= ws_cap { break; }
    }
    if !git && out.len() + 1_024 < ws_cap {
        unmod.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let (ctx_cap, mut hdr) = ((out.len() + 6_144).min(ws_cap), false);
        for (_, disp, abs) in unmod.into_iter().filter(|(_, d, _)| !seen.contains(d)) {
            let Ok(b) = fs::read(&abs) else { continue };
            if b.len() <= 4_096 && !is_bin(&b) {
                let h = ["### Existing Workspace Context\n", ""][usize::from(std::mem::replace(&mut hdr, true))];
                let ch = format!("{h}#### {disp}\n{}\n", String::from_utf8_lossy(&b));
                if !push_cap(&mut out, &ch, ctx_cap) || out.len() + 48 >= ctx_cap { break; }
            }
        }
    }
    out.truncate(floor_char_boundary(&out, BUNDLE_MAX));
    out
}
pub(crate) fn parse_verdict(raw: &str) -> CriticVerdict {
    (|| {
        let clean = strip_thinks(raw);
        let (mut it, mut f) = (clean.lines(), 0);
        let pass = it.find_map(|l| {
            let v = (!step_fence(&mut f, l.trim())).then(|| strip_kw(l, "verdict"))??;
            let sep = |c: char| !c.is_ascii_alphanumeric() && c != '_';
            let t = v.trim_start_matches('`').split(sep).next()?;
            let ok = |x| t.eq_ignore_ascii_case(x);
            ok("pass").then_some(true).or(ok("fail").then_some(false))
        })?;
        if pass { return Some(CriticVerdict::Pass); }
        let d = it.find_map(|l| (!step_fence(&mut f, l.trim())).then(|| strip_kw(l, "defect"))?)?;
        let d = d.trim().trim_end_matches(['*', '_']).trim();
        let odd = d.ends_with('`') && d.bytes().filter(|&b| b == b'`').count() % 2 == 1;
        let def = if odd { d[..d.len() - 1].trim() } else { d };
        let mut rep = false;
        let open = it.find_map(|l| {
            let t = l.trim();
            if f > 0 { step_fence(&mut f, t); return None; }
            let Some((n, info)) = fence(t) else { rep |= strip_kw(l, "repro_cmd").is_some(); return None; };
            let sh = has("bash|sh|shell", |x| info.eq_ignore_ascii_case(x));
            if sh || (rep && info.is_empty()) { Some(n) } else { f = n; None }
        })?;
        let rest: Vec<&str> = (!def.is_empty()).then(|| it.collect())?;
        let is_end = |l: &&str| l.trim().len() >= open && l.trim().bytes().all(|b| b == b'`');
        let end = rest.iter().position(is_end)?;
        let cmd = rest[..end].join("\n").trim().to_string();
        (!cmd.is_empty() && cmd.len() <= 4_096).then(|| CriticVerdict::Fail(def.into(), cmd))
    })()
    .unwrap_or(CriticVerdict::Malformed)
}
pub(crate) fn is_destructive_cmd(cmd: &str) -> bool {
    const GW: &str = "commit|add|checkout|restore|reset|stash|rm|mv|apply";
    const GF: &str = "-c|--git-dir|--work-tree|--namespace|--config-env";
    const OK: &str = "$tmpdir/|${tmpdir}/|/tmp/openmax-scratch/";
    let low = cmd.to_ascii_lowercase();
    let id = |k: &str| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let env = |w: &&str| matches!(*w, "env" | "command") || w.split_once('=').is_some_and(|(k, _)| id(k));
    let ok_rm = |a: &str| {
        let p = a.trim_matches(['"', '\'']);
        let f = |q: &str| p.strip_prefix(q).is_some_and(|r| !r.trim_matches('/').is_empty());
        !p.contains("..") && has(OK, f)
    };
    let is_f = |x: &&str| *x == "--force" || (x.starts_with('-') && !x.starts_with("--") && x.contains('f'));
    let bad = |seg: &str| {
        let mut ws = seg.split_whitespace().skip_while(env);
        let Some(b) = ws.next() else { return false };
        let (bin, r, mut i): (&str, Vec<&str>, usize) = (b.rsplit('/').next().unwrap_or(b), ws.collect(), 0);
        if bin == "git" {
            while let Some(&a) = r.get(i) {
                if !a.starts_with('-') { return has(GW, |w| a == w) || (a == "clean" && r[i + 1..].iter().any(is_f)); }
                i += 1 + usize::from(has(GF, |x| a == x));
            }
            return false;
        }
        let rm_bad = |&a: &&str| {
            let f = i == 0 && a == "--";
            i |= usize::from(f);
            !f && (i == 1 || !a.starts_with('-')) && !ok_rm(a)
        };
        bin == "rm" && r.iter().any(rm_bad)
    };
    has("dd if=|mkfs", |p| low.contains(p)) || low.split(['\n', ';', '|', '&', '(', ')', '`']).any(bad)
}
type Inv = (Vec<(bool, PathBuf)>, bool);
fn repro_inv(root: &Path, top: Option<&Path>, mut dirs: Option<&mut HashSet<PathBuf>>) -> Inv {
    if let Some(top) = top {
        let a = ["status", "--porcelain=v1", "-z", "-uall", "--", "."];
        let o = git_cmd(root, &a).output().ok().filter(|o| o.status.success());
        let Some(o) = o else { return (Vec::new(), true) };
        return (notes::parse_porcelain_z(&String::from_utf8_lossy(&o.stdout), top), false);
    }
    let (mut out, mut st) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = st.pop() {
        let mut es: Vec<_> = fs::read_dir(&dir).into_iter().flatten().flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() && !is_meta(&e.file_name().to_string_lossy()) {
                let _ = dirs.as_deref_mut().map(|d| d.insert(p.clone()));
                st.push(p);
            } else if !ft.is_dir() {
                if out.len() >= 4_096 { return (out, true); }
                out.push((false, p));
            }
        }
    }
    (out, false)
}
type Pre = BTreeMap<PathBuf, (Stamp, bool)>;
type Bk = HashMap<PathBuf, (Vec<u8>, fs::Permissions)>;
type GitCtx = (Option<PathBuf>, Option<String>, Option<PathBuf>);
type GuardState = (Pre, HashSet<PathBuf>, Bk, bool);
struct ReproGuard<'a>(PathBuf, &'a CC<'a>, GitCtx, GuardState);
impl<'a> ReproGuard<'a> {
    fn new(c: &'a CC<'a>) -> Result<Self, &'static str> {
        let root = &c.root_canon;
        let top = c.is_git.then(|| notes::git_top(root)).flatten();
        let head = top.as_ref().and_then(|_| git_head(root));
        let (mut pre, mut dirs, mut bk, mut t) = (Pre::new(), HashSet::new(), Bk::new(), 0);
        if top.is_some() {
            for e in fs::read_dir(root).into_iter().flatten().flatten().take(256) {
                if e.file_type().is_ok_and(|x| x.is_dir()) { dirs.insert(e.path()); }
            }
        }
        let (inv, trunc) = repro_inv(root, top.as_deref(), Some(&mut dirs));
        if trunc { return Err("unbacked"); }
        let mut all: Vec<PathBuf> = c.st.mutated.keys().cloned().collect();
        all.extend(inv.into_iter().map(|(_, p)| p));
        for p in all {
            if pre.contains_key(&p) { continue; }
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => _ = dirs.insert(p),
                Ok(m) if m.file_type().is_symlink() => _ = pre.insert(p.clone(), (file_stamp(&p, true), true)),
                res => {
                    for a in p.ancestors().skip(1) {
                        if a == root || !a.starts_with(root) { break; }
                        dirs.insert(a.to_path_buf());
                    }
                    pre.insert(p.clone(), (file_stamp(&p, true), false));
                    match res {
                        Ok(m) if m.is_file() => {
                            let ok = m.len() <= (2 << 20) && t + m.len() as usize <= (16 << 20);
                            let Some(b) = ok.then(|| fs::read(&p)).and_then(Result::ok) else { return Err("unbacked") };
                            t += b.len();
                            bk.insert(p, (b, m.permissions()));
                        }
                        Err(e) if e.kind() != NotFound => return Err("unbacked"),
                        _ => {}
                    }
                }
            }
        }
        let mut dir = PathBuf::from("/tmp/openmax-scratch");
        if fs::create_dir_all(&dir).is_err() { dir = env::temp_dir().join("openmax-scratch"); }
        let id = uuid::Uuid::new_v4();
        let sc = dir.join(format!("repro-{}-{}", std::process::id(), id.simple()));
        fs::create_dir_all(sc.join("gcov")).map_err(|_| "scratch_err")?;
        #[cfg(unix)]
        let _ = fs::set_permissions(&sc, PermissionsExt::from_mode(0o700));
        let idx = top.as_ref().and_then(|_| {
            let gi = sc.join("git-index");
            let p = root.join(git_out(root, &["rev-parse", "--git-path", "index"]).trim());
            match fs::symlink_metadata(&p) {
                Err(e) if e.kind() == NotFound => Some(gi),
                Ok(m) if m.is_file() && fs::copy(&p, &gi).is_ok() => Some(gi),
                _ => None,
            }
        });
        Ok(Self(sc, c, (top, head, idx), (pre, dirs, bk, false)))
    }
    fn rollback(&mut self) -> bool {
        if std::mem::replace(&mut self.3 .3, true) { return true; }
        let (root, git) = (&self.1.root_canon, self.2 .0.is_some());
        let (pre, dirs, bk, _) = &self.3;
        let head_ok = !git || git_head(root) == self.2 .1;
        let mut bad = !head_ok;
        let is_sym = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let rm_prune = |p: &Path| {
            let ok = fs::remove_file(p).is_ok();
            let mut cur = ok.then(|| p.parent()).flatten();
            let can = |d: &&Path| *d != root && d.starts_with(root) && !dirs.contains(*d) && fs::remove_dir(d).is_ok();
            while let Some(d) = cur.filter(can) { cur = d.parent(); }
            ok
        };
        for (p, &(st, sym)) in pre {
            if !sym && st.is_none() {
                bad |= fs::symlink_metadata(p).is_ok() && !rm_prune(p);
            } else if !sym && file_stamp(p, true) != st {
                let put = |(b, pm): &(Vec<u8>, fs::Permissions)| {
                    let ok = p.parent().is_some_and(|d| fs::create_dir_all(d).is_ok());
                    let f = |x: &fs::File| x.set_permissions(pm.clone());
                    ok && crate::sessions::replace_atomic(p, b, 0o600, f).is_ok()
                };
                bad |= is_sym(p) || !bk.get(p).is_some_and(put);
            }
        }
        let (post, pt) = repro_inv(root, self.2 .0.as_deref(), None);
        bad |= pt && git;
        let co = |r: &str| git_cmd(root, &["checkout", "HEAD", "--", r]).status().is_ok_and(|s| s.success());
        for (trk, p) in post {
            if pre.contains_key(&p) || !p.starts_with(root) { continue; }
            if pt {
                bad = true;
            } else if git && trk {
                let rel = p.strip_prefix(root).ok().and_then(Path::to_str);
                bad |= !(head_ok && rel.is_some_and(co));
            } else {
                bad |= !rm_prune(&p);
            }
        }
        let sym_bad = |(p, &(st, s)): (&PathBuf, &(Stamp, bool))| s && (!is_sym(p) || file_stamp(p, true) != st);
        !(bad || pre.iter().any(sym_bad))
    }
}
impl Drop for ReproGuard<'_> {
    fn drop(&mut self) {
        let _ = self.rollback();
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn classify_repro(out: &ProcessOutput, scratch: &Path) -> Result<ReproOk, &'static str> {
    let (ob, eb) = (out.stdout.rendered_bytes(), out.stderr.rendered_bytes());
    let (os, es) = (String::from_utf8_lossy(&ob), String::from_utf8_lossy(&eb));
    let body = match (os.trim(), es.trim()) {
        ("", "") => "(no output)".into(),
        (a, "") | ("", a) => a.into(),
        (a, b) => format!("{a}\n{b}"),
    };
    if out.oom_killed { return Ok(("oom".into(), "OOM killed".into(), body)); }
    let st = match &out.termination {
        Termination::Exited(st) => st,
        Termination::Cancelled => return Err("cancelled"),
        _ => return Err("timeout"),
    };
    #[cfg(unix)]
    {
        use libc::{SIGABRT, SIGBUS, SIGFPE, SIGKILL, SIGSEGV};
        let sig = std::os::unix::process::ExitStatusExt::signal(st);
        let s = sig.or(st.code().and_then(|c| c.checked_sub(128)));
        if let Some(s) = s.filter(|&s| matches!(s, SIGKILL | SIGSEGV | SIGABRT | SIGBUS | SIGFPE)) {
            return Ok((format!("signal_{s}"), format!("killed by signal {s}"), body));
        }
    }
    let code = match st.code() {
        Some(0) => return Err("exit_0"),
        Some(126 | 127) => {
            let low = es.to_ascii_lowercase();
            let miss = low.contains("not found") && has(RUNNERS, |r| low.contains(r));
            return Err(["exit_126_127", "missing_runner"][usize::from(miss)]);
        }
        Some(c @ 1..=125) => c,
        _ => return Err("other_exit"),
    };
    let (sc, mut lf) = (scratch.to_string_lossy(), "");
    let mut syn = es.contains(": -c: line ") && es.contains("syntax error");
    for l in es.lines().map(str::trim) {
        let x = l.strip_prefix("File \"").and_then(|r| r.split_once('"'));
        lf = x.map_or(lf, |x| x.0);
        let py = l.starts_with("SyntaxError:") || l.starts_with("IndentationError:");
        let in_sc = lf.starts_with(&*sc) || lf.starts_with("/tmp/openmax-scratch/");
        syn |= py && (matches!(lf, "<string>" | "<stdin>") || in_sc);
    }
    let e = (format!("exit_{code}"), format!("exit {code}"), body);
    (!syn).then_some(e).ok_or("syntax_err")
}
type ReproRes = Result<ReproOk, &'static str>;
async fn run_repro(c: &CC<'_>, cmd: &str, to: Duration, tok: &Arc<CancelToken>) -> ReproRes {
    let mut g = ReproGuard::new(c)?;
    let mut env = vec![
        ("TMPDIR".into(), g.0.as_os_str().into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
        ("GCOV_PREFIX".into(), g.0.join("gcov").into()),
        ("OPENMAX_CRITIC_REPRO".into(), "1".into()),
    ];
    if let Some(gi) = &g.2 .2 { env.push(("GIT_INDEX_FILE".into(), gi.as_os_str().into())); }
    let req = ProcessRequest {
        program: crate::tools::bash_shell().into(),
        args: vec!["-c".into(), cmd.into()],
        cwd: c.root_canon.clone(),
        stdin: StdinMode::Null,
        timeout: to,
        idle_watch: IdleWatch::AfterMemoryKill,
        capture: execution::CaptureSpec { head_bytes: 2_048, tail_bytes: 2_048, ..Default::default() },
        sandbox: None,
        env_allowlist: None,
        self_link: false,
        env,
    };
    let res = execution::run_process(req, tok.clone()).await;
    g.rollback().then_some(()).ok_or("mutated")?;
    classify_repro(&res.map_err(|_| "spawn_err")?, &g.0)
}
pub(crate) async fn maybe_repro_critic<F: Fn(&ChatMessage) -> usize>(
    (core, sid, root, mode): (&Arc<Core>, &str, &Path, ApprovalMode),
    (client, est_fn, factor): (&ChatClient, F, f64),
    (hooks, perms, cancel): (&Hooks, &TurnPermissions, &Arc<CancelToken>),
    (c, msgs): (&mut ClosingCheck<'_>, &mut Vec<ChatMessage>),
    (spend, has_next): (&mut RequestSpend, bool),
) -> bool {
    let chk = env::var("OPENMAX_CHECK").is_ok_and(|v| !v.is_empty() && !v.ends_with("-author"));
    let on = |k| env::var(k).is_ok_and(|v| v == "1");
    let off = !on("OPENMAX_CRITIC") || chk || on("OPENMAX_CRITIC_REPRO") || on("OPENMAX_NO_CRITIC");
    let a = mode == ApprovalMode::Auto && !c.st.critic_ran && c.st.executed_rounds >= 4 && has_next;
    let b = a && !c.st.last_bash_failed && spend.admits_output() && !off && !c.is_dirty();
    if !(b && !c.has_dead_daemons() && (!c.st.mutated.is_empty() || c.has_nongit_changes())) {
        return false;
    }
    c.st.critic_ran = true;
    let emit = |v: &str, r: &str, w: bool| {
        let m = format!("[critic: ran=true verdict={v} repro={r} woke={w}]");
        notes::emit_note(core, sid, m);
        w
    };
    let u = ChatMessage::user(pack_bundle(c, msgs));
    let req = [ChatMessage::system(CRITIC_PROMPT), u];
    let est = to_real(req.iter().map(est_fn).sum::<usize>(), factor);
    let (max_out, max_ctx) = client.reply_bounds;
    let avail = max_ctx.saturating_sub(est.saturating_add(1_024));
    let mut lim = spend.cap_reply(16_384usize.min(max_out).min(avail));
    if avail < 256 || lim < 64 || !spend.admits(est) {
        return emit("skipped", "budget", false);
    }
    let mut retried = false;
    let reply = loop {
        let cb = |d| if let StreamDelta::Usage(u) = d { spend.charge(core, sid, u); };
        match client.stream_chat(&req, lim, "[]", cancel.clone(), cb).await {
            Ok(r) => break r,
            Err(e) => {
                let c4 = e.strip_prefix("backend returned ").and_then(|s| s.get(..3));
                let ok = !retried && matches!(c4, Some("400" | "422")) && lim > client.reply_reserve;
                let lim2 = spend.cap_reply(client.reply_reserve.min(lim.saturating_sub(1)));
                if !(ok && lim2 >= 64 && spend.admits(est) && !cancel.is_cancelled()) {
                    return emit("error", "none", false);
                }
                (lim, retried) = (lim2, true);
            }
        }
    };
    spend.record(core, sid, est, &reply);
    if !spend.admits_output() { return emit("skipped", "budget", false); }
    let tr = matches!(reply.finish_reason.as_str(), "cancelled" | TRUNCATED);
    if cancel.is_cancelled() || reply.hit_output_cap(lim) || tr { return emit("cut", "none", false); }
    let (defect, cmd) = match parse_verdict(&reply.content) {
        CriticVerdict::Pass => return emit("pass", "none", false),
        CriticVerdict::Malformed => return emit("malformed", "none", false),
        CriticVerdict::Fail(d, c) => (d, c),
    };
    if is_destructive_cmd(&cmd) { return emit("fail", "destructive", false); }
    let args = serde_json::json!({ "command": cmd });
    if !matches!(perms.evaluate("bash", &args), PD::Allow | PD::Default) {
        return emit("fail", "blocked", false);
    }
    match hooks.pre_tool_use(sid, "bash", &args, root, cancel).await {
        PreToolResult::Allow => {}
        PreToolResult::Cancelled => return emit("fail", "cancelled", false),
        PreToolResult::Block { .. } => return emit("fail", "blocked", false),
    }
    let run = run_repro(c, &cmd, execution::timeout_secs(30), cancel).await;
    let Ok((tag, summary, output)) = run else { return emit("fail", run.unwrap_err(), false) };
    let creds = {
        let s = core.settings.lock().unwrap_or_else(|e| e.into_inner());
        crate::providers::credentials(s.api_key.as_deref(), &core.data_dir)
    };
    let cln = |s: &str, n| {
        let ctl = |c: char| (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}');
        let s = crate::providers::redact(s, &creds).replace("\r\n", "\n");
        let r: String = s.chars().map(|c| if ctl(c) { ' ' } else { c }).collect();
        take_note_bytes(&crate::prompt::defuse_note_header(&r), n).to_string()
    };
    let (d, r, o) = (cln(&defect, 400), cln(&cmd, 1_024), cln(&output, 2_048));
    let note = format!("[harness: independent verification reproduced a defect on disk:\nDefect: {d}\nCommand ({summary}): `{r}`\nOutput:\n{o}\nFix the root cause and re-verify before finishing.]");
    emit("fail", &tag, true);
    msgs.push(ChatMessage::note(note.clone()));
    notes::emit_note(core, sid, note);
    crate::transcript::save_messages(core, sid, msgs, false).await;
    true
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::execution::CapturedStream;
    use serde_json::json;
    use std::process::Command;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("omx-critic-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        p.canonicalize().unwrap()
    }

    fn run_git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parse_verdict_handles_pass_fail_think_and_malformed() {
        assert_eq!(parse_verdict("VERDICT: PASS"), CriticVerdict::Pass);
        assert_eq!(
            parse_verdict("<think>Wait, VERDICT: FAIL?</think>\nVERDICT: PASS\n"),
            CriticVerdict::Pass
        );
        let raw = "<think>checking edge case</think>\nVERDICT: FAIL\nDEFECT: empty input crashes\nREPRO_CMD:\n```bash\npython3 - <<'PY'\nif True:\n    raise SystemExit(1)\nPY\n```\n";
        assert_eq!(
            parse_verdict(raw),
            CriticVerdict::Fail(
                "empty input crashes".into(),
                "python3 - <<'PY'\nif True:\n    raise SystemExit(1)\nPY".into()
            )
        );
        // Malformed cases: missing closing fence, missing defect, empty cmd, oversized cmd, bad verdict.
        assert_eq!(
            parse_verdict("VERDICT: FAIL\nDEFECT: x\n```bash\nexit 1"),
            CriticVerdict::Malformed
        );
        assert_eq!(
            parse_verdict("VERDICT: FAIL\n```bash\nexit 1\n```"),
            CriticVerdict::Malformed
        );
        assert_eq!(
            parse_verdict("VERDICT: FAIL\nDEFECT:   \n```bash\nexit 1\n```"),
            CriticVerdict::Malformed
        );
        assert_eq!(
            parse_verdict("VERDICT: FAIL\nDEFECT: x\n```bash\n   \n```"),
            CriticVerdict::Malformed
        );
        let huge = format!(
            "VERDICT: FAIL\nDEFECT: x\n```bash\n{}\n```",
            "a".repeat(4_100)
        );
        assert_eq!(parse_verdict(&huge), CriticVerdict::Malformed);
        assert_eq!(parse_verdict("looks good to me"), CriticVerdict::Malformed);
    }

    #[test]
    fn destructive_cmd_filter_blocks_danger_and_allows_scratch_rm() {
        for bad in [
            "rm -rf /",
            "rm -fr /*",
            "rm --recursive --force .",
            "rm -rf ..",
            "rm -rf ~",
            "echo ok && git reset --hard HEAD~1",
            "git checkout -- src/main.rs",
            "git clean -fd",
            "git clean --force",
            "git commit -m rogue",
            "git add .",
            "git checkout main",
            "git restore app.py",
            "git reset HEAD~1",
            "git stash",
            "git rm app.py",
            "git mv a b",
            "git apply p.diff",
            "git -C sub commit -m x",
            "GIT_AUTHOR_NAME=t git commit -m x",
            "rm app.py",
            "rm -f app.py",
            "rm -rf \"$TMPDIR/../app.py\"",
            "dd if=/dev/zero of=a",
            "mkfs.ext4 /dev/sda1",
        ] {
            assert!(is_destructive_cmd(bad), "must block: {bad}");
        }
        for safe in [
            "rm -rf \"$TMPDIR/work\"",
            "rm -rf /tmp/openmax-scratch/sub",
            "python3 -c 'import app; assert app.run() == 1'",
            "git diff HEAD",
            "git status --short",
        ] {
            assert!(!is_destructive_cmd(safe), "must allow: {safe}");
        }
    }

    #[test]
    fn pack_bundle_git_captures_commits_and_tiers_within_16kb() {
        let root = tmp_dir("pack-git");
        run_git(&root, &["init", "-q"]);
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("app.py"), "def f(x):\n    return x\n").unwrap();
        fs::write(root.join("tests/test_app.py"), "assert True\n").unwrap();
        fs::write(root.join("README.md"), "# docs\n").unwrap();
        fs::write(root.join("package-lock.json"), "{}\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "init"]);

        let mut closing = ClosingCheck::new(&root);
        assert!(closing.initial_head.is_some());

        // Commit changes AFTER initial_head so working tree is clean on tracked files.
        fs::write(root.join("app.py"), "def f(x):\n    return x + 1\n").unwrap();
        fs::write(
            root.join("tests/test_app.py"),
            "from app import f\nassert f(1) == 2\n",
        )
        .unwrap();
        fs::write(root.join("README.md"), "# docs v2\n").unwrap();
        fs::write(root.join("package-lock.json"), "{\"v\":2}\n").unwrap();
        run_git(&root, &["commit", "-q", "-am", "feature"]);

        // Add untracked small deliverable, huge dump, and binary file.
        fs::write(root.join("report.txt"), "summary: ok\n").unwrap();
        fs::write(root.join("dump.csv"), "x\n".repeat(12_000)).unwrap();
        fs::write(root.join("blob.dat"), [0u8, 1, 2, 3, 4]).unwrap();

        let _ = closing.record(
            "bash",
            &json!({"command": "pytest -q"}),
            true,
            true,
            "1 passed",
            None,
        );
        let long_prompt = format!(
            "HEAD_SPEC_MARKER {} TAIL_CONSTRAINT_MARKER{}harness footer",
            "x".repeat(4_000),
            crate::prompt::NOTE_SEPARATOR
        );
        let msgs = vec![ChatMessage::user(long_prompt)];

        let bundle = pack_bundle(&closing, &msgs);
        let _ = fs::remove_dir_all(&root);

        assert!(bundle.len() <= BUNDLE_MAX, "bundle len={}", bundle.len());
        assert!(bundle.contains("HEAD_SPEC_MARKER"));
        assert!(bundle.contains("TAIL_CONSTRAINT_MARKER"));
        assert!(!bundle.contains("harness footer"));
        assert!(bundle.contains("$ pytest -q [exit: ok]"));
        assert!(bundle.contains("### git diff --stat"));
        assert!(
            bundle.contains("return x + 1"),
            "committed diff must appear: {bundle}"
        );
        assert!(!bundle.contains("### package-lock.json"));
        assert!(bundle.contains("[dump.csv:"));
        assert!(bundle.contains("skipped]"));
        assert!(bundle.contains("[blob.dat: binary,"));

        // Verify source-first tier order: Tier 1 (app.py) < Tier 2 (report.txt) < Tier 3 (tests/README).
        let pos_app = bundle.find("### app.py").unwrap();
        let pos_rep = bundle.find("### report.txt (new)").unwrap();
        let pos_tst = bundle.find("### tests/test_app.py").unwrap();
        let pos_doc = bundle.find("### README.md").unwrap();
        assert!(
            pos_app < pos_rep && pos_rep < pos_tst && pos_rep < pos_doc,
            "{bundle}"
        );
    }

    #[test]
    fn pack_bundle_non_git_lists_root_and_skips_binaries_and_large_files() {
        let root = tmp_dir("pack-nongit");
        fs::write(root.join("main.py"), "print('hi')\n").unwrap();
        fs::write(root.join("bin.dat"), b"abc\0def").unwrap();
        fs::write(root.join("huge.json"), "a".repeat(25_000)).unwrap();
        fs::write(root.join("service.log"), "noise\n").unwrap();
        fs::write(root.join("package-lock.json"), "{}\n").unwrap();
        fs::write(root.join("pic.png"), b"\x89PNG\r\n\x1a\n").unwrap();

        let mut closing = ClosingCheck::new(&root);
        for f in ["main.py", "bin.dat", "huge.json", "service.log", "package-lock.json", "pic.png"] {
            let _ = closing.record("write_file", &json!({"path": f}), true, true, "ok", None);
        }
        let msgs = vec![ChatMessage::user("build main.py")];
        let bundle = pack_bundle(&closing, &msgs);
        let _ = fs::remove_dir_all(&root);

        assert!(bundle.len() <= BUNDLE_MAX);
        assert!(bundle.contains("### Root files"));
        assert!(bundle.contains("main.py (12 B)"));
        assert!(!bundle.contains("service.log"));
        assert!(!bundle.contains("### package-lock.json"));
        assert!(!bundle.contains("### pic.png"));
        assert!(bundle.contains("### main.py\nprint('hi')"));
        assert!(bundle.contains("[bin.dat: binary,"));
        assert!(bundle.contains("[huge.json: 25 KB, skipped]"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_restores_mutated_files_mode_and_removes_created_files() {
        let root = tmp_dir("rollback");
        let script = root.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho orig\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut closing = ClosingCheck::new(&root);
        let _ = closing.record(
            "write_file",
            &json!({"path": "run.sh"}),
            true,
            true,
            "ok",
            None,
        );
        let cancel = Arc::new(CancelToken::default());

        let cmd = "chmod 644 run.sh && echo hacked > run.sh && echo junk > leaked.txt && exit 1";
        let res = run_repro(&closing, cmd, Duration::from_secs(5), &cancel).await;
        assert!(
            res.is_ok(),
            "backed-up file restored cleanly, verdict accepted: {res:?}"
        );
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\necho orig\n"
        );
        assert!(
            !root.join("leaked.txt").exists(),
            "newly created file must be removed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "Unix mode must be preserved on rollback");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_discards_verdict_if_git_head_changes() {
        let root = tmp_dir("head-mut");
        run_git(&root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "init"]);

        let closing = ClosingCheck::new(&root);
        let cancel = Arc::new(CancelToken::default());
        let cmd = "GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t git commit --allow-empty -q -m rogue && exit 1";
        let res = run_repro(&closing, cmd, Duration::from_secs(5), &cancel).await;
        let _ = fs::remove_dir_all(&root);
        assert_eq!(res, Err("mutated"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_filter_rejects_false_alarms_timeouts_syntax_missing_runner_and_accepts_bugs() {
        let root = tmp_dir("filter");
        fs::write(root.join("broken.py"), "def broken(\n").unwrap();
        let closing = ClosingCheck::new(&root);
        let cancel = Arc::new(CancelToken::default());

        // Exit 0 -> dropped.
        assert_eq!(
            run_repro(&closing, "true", Duration::from_secs(5), &cancel).await,
            Err("exit_0")
        );
        // Clean exit 1 -> proven bug.
        let ok = run_repro(
            &closing,
            "echo bad >&2; exit 1",
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert!(
            matches!(ok, Ok((ref t, ref s, ref o)) if t == "exit_1" && s == "exit 1" && o.contains("bad")),
            "{ok:?}"
        );
        // Timeout -> dropped.
        assert_eq!(
            run_repro(&closing, "sleep 5", Duration::from_millis(120), &cancel).await,
            Err("timeout")
        );
        // Missing standard runner (exit 127) -> dropped.
        assert_eq!(
            run_repro(
                &closing,
                "PATH=/nonexistent pytest --version",
                Duration::from_secs(5),
                &cancel
            )
            .await,
            Err("missing_runner")
        );
        // Bash -c syntax error -> dropped.
        assert_eq!(
            run_repro(&closing, "if then fi", Duration::from_secs(5), &cancel).await,
            Err("syntax_err")
        );
        // Python syntax error in critic <string> or $TMPDIR -> dropped; real workspace syntax error -> kept!
        if Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            assert_eq!(
                run_repro(
                    &closing,
                    "python3 -c 'def ('",
                    Duration::from_secs(5),
                    &cancel
                )
                .await,
                Err("syntax_err")
            );
            assert_eq!(
                run_repro(
                    &closing,
                    "printf 'if True:\\npass\\n' > \"$TMPDIR/t.py\" && python3 \"$TMPDIR/t.py\"",
                    Duration::from_secs(5),
                    &cancel
                )
                .await,
                Err("syntax_err")
            );
            let real_syn = run_repro(
                &closing,
                "python3 -c 'import broken'",
                Duration::from_secs(5),
                &cancel,
            )
            .await;
            assert!(
                matches!(real_syn, Ok((ref t, _, _)) if t == "exit_1"),
                "workspace SyntaxError must be kept: {real_syn:?}"
            );
        }
        // Fatal Unix signal -> proven bug.
        #[cfg(unix)]
        {
            let sig = run_repro(
                &closing,
                "sh -c 'kill -SEGV $$'",
                Duration::from_secs(5),
                &cancel,
            )
            .await;
            assert!(
                matches!(sig, Ok((ref t, _, _)) if t.starts_with("signal_")),
                "{sig:?}"
            );
        }
        // Synthetic OOM output -> proven bug.
        let oom_out = ProcessOutput {
            termination: Termination::Stuck {
                idle: Duration::from_secs(1),
                running: vec![],
                after_memory_kill: true,
            },
            stdout: CapturedStream {
                total_bytes: 0,
                head: vec![],
                tail: vec![],
            },
            stderr: CapturedStream {
                total_bytes: 6,
                head: b"killed".to_vec(),
                tail: vec![],
            },
            log_path: None,
            log_truncated: false,
            left_running: None,
            woke_sleep: None,
            detached_pids: vec![],
            oom_killed: true,
            silent_before_timeout: None,
            had_output: true,
        };
        assert!(
            matches!(classify_repro(&oom_out, Path::new("/tmp/openmax-scratch/x")), Ok((ref t, _, _)) if t == "oom")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_preserves_gitignored_dir_and_prunes_only_new_empty_dirs() {
        let root = tmp_dir("p0-1-ignore");
        run_git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "*.keep\nignored_dir/\n").unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(root.join("ignored_dir/secret.txt"), "keep-me\n").unwrap();
        fs::create_dir_all(root.join("mixed")).unwrap();
        fs::write(root.join("mixed/precious.keep"), "do-not-delete\n").unwrap();
        run_git(&root, &["add", ".gitignore"]);
        run_git(&root, &["commit", "-q", "-m", "init"]);

        let closing = ClosingCheck::new(&root);
        let cancel = Arc::new(CancelToken::default());
        let cmd = "echo junk > mixed/leaked.txt && mkdir -p brand_new/sub && echo tmp > brand_new/sub/a.txt && exit 1";
        let res = run_repro(&closing, cmd, Duration::from_secs(5), &cancel).await;

        assert!(res.is_ok(), "rollback must succeed cleanly: {res:?}");
        assert_eq!(fs::read_to_string(root.join("ignored_dir/secret.txt")).unwrap(), "keep-me\n");
        assert_eq!(fs::read_to_string(root.join("mixed/precious.keep")).unwrap(), "do-not-delete\n");
        assert!(!root.join("mixed/leaked.txt").exists());
        assert!(!root.join("brand_new").exists(), "newly created empty dirs pruned bottom-up");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_handles_medium_files_and_never_overwrites_symlinks() {
        for is_git in [false, true] {
            let root = tmp_dir(if is_git { "p0-2-git" } else { "p0-2-nongit" });
            if is_git {
                run_git(&root, &["init", "-q"]);
                fs::write(root.join("base.txt"), "base\n").unwrap();
                run_git(&root, &["add", "."]);
                run_git(&root, &["commit", "-q", "-m", "init"]);
            }
            fs::write(root.join("medium.bin"), vec![b'A'; 256 * 1024]).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(root.join("medium.bin"), root.join("link.bin")).unwrap();

            let closing = ClosingCheck::new(&root);
            let cancel = Arc::new(CancelToken::default());
            let res = run_repro(&closing, "exit 1", Duration::from_secs(5), &cancel).await;
            assert!(res.is_ok(), "backed-up 256KiB file must succeed (git={is_git}): {res:?}");
            #[cfg(unix)]
            assert!(
                fs::symlink_metadata(root.join("link.bin")).unwrap().file_type().is_symlink(),
                "symlink must stay a symlink"
            );
            let _ = fs::remove_dir_all(&root);
        }
        #[cfg(unix)]
        {
            let root = tmp_dir("p0-2-sym-protect");
            let outside = tmp_dir("p0-2-sym-outside");
            let ext = outside.join("ext.txt");
            fs::write(&ext, "v1\n").unwrap();
            std::os::unix::fs::symlink(&ext, root.join("sym.txt")).unwrap();
            // ext is outside root (not in bk); mutating through sym.txt must return Err("mutated")
            // and never overwrite sym.txt with a regular file.
            let closing = ClosingCheck::new(&root);
            let cancel = Arc::new(CancelToken::default());
            let res = run_repro(&closing, "echo x >> sym.txt && exit 1", Duration::from_secs(5), &cancel).await;
            assert_eq!(res, Err("mutated"));
            assert!(
                fs::symlink_metadata(root.join("sym.txt")).unwrap().file_type().is_symlink(),
                "symlink must never be overwritten with a regular file"
            );
            let _ = fs::remove_dir_all(&root);
            let _ = fs::remove_dir_all(&outside);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_refuses_unbacked_large_files_without_executing_command() {
        for is_git in [false, true] {
            let root = tmp_dir(if is_git { "unbacked-git" } else { "unbacked-nongit" });
            if is_git {
                run_git(&root, &["init", "-q"]);
                fs::write(root.join("base.txt"), "base\n").unwrap();
                run_git(&root, &["add", "."]);
                run_git(&root, &["commit", "-q", "-m", "init"]);
            }
            let payload = vec![b'B'; 3 * 1024 * 1024];
            fs::write(root.join("large.bin"), &payload).unwrap();
            let closing = ClosingCheck::new(&root);
            let cancel = Arc::new(CancelToken::default());
            let cmd = "echo CORRUPTED > large.bin && touch ran.marker && exit 1";
            let res = run_repro(&closing, cmd, Duration::from_secs(5), &cancel).await;
            assert_eq!(res, Err("unbacked"), "must refuse >2MiB unbacked file (git={is_git})");
            assert!(!root.join("ran.marker").exists(), "REPRO_CMD must never execute when unbacked");
            assert_eq!(fs::read(root.join("large.bin")).unwrap().len(), payload.len());
            let _ = fs::remove_dir_all(&root);
        }
        // Exceeding the 16 MiB total backup cap across multiple <=2 MiB files also refuses cleanly.
        let root = tmp_dir("unbacked-total16");
        let chunk = vec![b'C'; 2 * 1024 * 1024];
        for i in 0..9 {
            fs::write(root.join(format!("part_{i}.bin")), &chunk).unwrap();
        }
        let closing = ClosingCheck::new(&root);
        let cancel = Arc::new(CancelToken::default());
        let res = run_repro(&closing, "touch ran.marker && exit 1", Duration::from_secs(5), &cancel).await;
        assert_eq!(res, Err("unbacked"), "must refuse >16MiB total unbacked workspace");
        assert!(!root.join("ran.marker").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repro_guard_isolates_git_index_restores_clean_tracked_and_deletes_recreated_gone() {
        let root = tmp_dir("p1-5-guard");
        run_git(&root, &["init", "-q"]);
        fs::write(root.join("clean.py"), "x = 1\n").unwrap();
        fs::write(root.join("gone.txt"), "bye\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "init"]);

        let mut closing = ClosingCheck::new(&root);
        let _ = closing.record("write_file", &json!({"path": "gone.txt"}), true, true, "ok", None);
        let pre = closing.before_bash("bash", &json!({"command": "rm gone.txt"}));
        fs::remove_file(root.join("gone.txt")).unwrap();
        let _ = closing.record("bash", &json!({"command": "rm gone.txt"}), true, true, "ok", pre);

        let cancel = Arc::new(CancelToken::default());
        let cmd = "echo broken > clean.py && echo back > gone.txt && echo new > staged.txt && git add staged.txt && exit 1";
        let res = run_repro(&closing, cmd, Duration::from_secs(5), &cancel).await;
        assert!(res.is_ok(), "clean tracked restored, gone deleted, index isolated: {res:?}");
        assert_eq!(fs::read_to_string(root.join("clean.py")).unwrap(), "x = 1\n");
        assert!(!root.join("gone.txt").exists(), "st.is_none() recreated file must be removed");
        assert!(!root.join("staged.txt").exists());
        assert_eq!(git_out(&root, &["status", "--porcelain=v1"]), " D gone.txt\n", "real git index untouched");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pack_bundle_handles_over_100kb_diff_git_subdir_unborn_commit_and_gitignored_deliverable() {
        // Part A: git subdirectory + >100 KB tracked file diff + binary tracked diff + .gitignore-d deliverable.
        let top = tmp_dir("p1-7-subdir");
        run_git(&top, &["init", "-q"]);
        let sub = top.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(top.join("outside.py"), "OUT = 1\n").unwrap();
        let mut big = String::new();
        for i in 0..3_000 {
            big.push_str(&format!("def f_{i:04}(): return {i}  # padding_for_over_100kb_file\n"));
        }
        assert!(big.len() > 120_000);
        fs::write(sub.join("big.py"), &big).unwrap();
        fs::write(sub.join("blob.dat"), [0u8, 1, 2, 3]).unwrap();
        fs::write(sub.join(".gitignore"), "deliverable.txt\n").unwrap();
        run_git(&top, &["add", "."]);
        run_git(&top, &["commit", "-q", "-m", "init"]);

        let mut closing = ClosingCheck::new(&sub);
        fs::write(top.join("outside.py"), "OUT = 2\n").unwrap();
        fs::write(sub.join("big.py"), big.replacen("return 0", "return 999", 1)).unwrap();
        fs::write(sub.join("blob.dat"), [0u8, 1, 2, 4, 5]).unwrap();
        fs::write(sub.join("deliverable.txt"), "FINAL_DELIVERABLE_OK\n").unwrap();
        let _ = closing.record("write_file", &json!({"path": "deliverable.txt"}), true, true, "ok", None);

        let bundle = pack_bundle(&closing, &[ChatMessage::user("fix big.py and write deliverable.txt")]);
        assert!(bundle.contains("### big.py") && bundle.contains("return 999"), ">100KB diff must be included: {bundle}");
        assert!(bundle.contains("FINAL_DELIVERABLE_OK"), "gitignored deliverable in mutated must appear: {bundle}");
        assert!(bundle.contains("[blob.dat: binary,"), "binary diff skipped: {bundle}");
        assert!(!bundle.contains("outside.py"), "subdir bundle must not leak parent repo files: {bundle}");
        let _ = fs::remove_dir_all(&top);

        // Part B: unborn git repo where agent commits during the session -> empty-tree diff captures it.
        let unborn = tmp_dir("p1-7-unborn");
        run_git(&unborn, &["init", "-q"]);
        let closing = ClosingCheck::new(&unborn);
        assert!(closing.initial_head.is_none());
        fs::write(unborn.join("app.py"), "def ans():\n    return 42\n").unwrap();
        run_git(&unborn, &["add", "app.py"]);
        run_git(&unborn, &["commit", "-q", "-m", "first"]);
        let bundle = pack_bundle(&closing, &[ChatMessage::user("create app.py")]);
        assert!(bundle.contains("### app.py") && bundle.contains("return 42"), "unborn commit diff must appear: {bundle}");
        let _ = fs::remove_dir_all(&unborn);
    }

    #[test]
    fn parse_verdict_handles_markdown_trailing_text_and_multiple_thinks() {
        for pass in [
            "**VERDICT: PASS**",
            "**VERDICT:** PASS",
            "**VERDICT**: pass",
            "VERDICT: PASS — looks good",
            "### > _verdict:_ `PASS` (all invariants hold)",
            "<think>VERDICT: FAIL</think>\nNote\n<thinking>VERDICT: FAIL</thinking>\nVERDICT: PASS",
        ] {
            assert_eq!(parse_verdict(pass), CriticVerdict::Pass, "must pass: {pass:?}");
        }
        assert_eq!(parse_verdict("<think>unclosed VERDICT: PASS"), CriticVerdict::Malformed);
        assert_eq!(parse_verdict("VERDICT: PASSING"), CriticVerdict::Malformed);
        assert_eq!(parse_verdict("VERDICT: FAILED\nDEFECT: x\n```bash\nexit 1\n```"), CriticVerdict::Malformed);

        let md_fail = "<think>check</think>\n### **VERDICT: FAIL** — off by one\n**DEFECT:** `calc()` returns `None`\n**REPRO_CMD:**\n```bash\npython3 -c 'exit(1)'\n```\n";
        assert_eq!(
            parse_verdict(md_fail),
            CriticVerdict::Fail("`calc()` returns `None`".into(), "python3 -c 'exit(1)'".into())
        );
        let wrapped_def = "verdict: fail (mismatch)\n**DEFECT: empty input crashes**\n```sh\nexit 1\n```";
        assert_eq!(
            parse_verdict(wrapped_def),
            CriticVerdict::Fail("empty input crashes".into(), "exit 1".into())
        );
        let bt_def = "VERDICT: FAIL\n`DEFECT: > 0 check fails`\n```bash\nexit 1\n```";
        assert_eq!(
            parse_verdict(bt_def),
            CriticVerdict::Fail("> 0 check fails".into(), "exit 1".into())
        );
    }

    #[test]
    fn pack_bundle_non_git_diffs_over_64_files_excludes_scratch_backfills_context_and_includes_claim() {
        let root = tmp_dir("nongit-v3");
        fs::create_dir_all(root.join("inputs")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        for i in 0..70 {
            fs::write(root.join(format!("inputs/inv_{i:02}.txt")), format!("invoice {i}\n{}\n", "d".repeat(120))).unwrap();
        }
        for i in 0..30 {
            fs::write(root.join(format!("assets/doc_{i:02}.pdf")), b"%PDF-1.4\0binary").unwrap();
        }
        fs::write(root.join("schema.json"), "{\"a\":1}\n").unwrap();
        fs::write(root.join("spec.md"), "# Spec\nExact total must equal 42.\n").unwrap();
        fs::write(root.join("big_ref.txt"), "r".repeat(5_000)).unwrap();
        fs::write(root.join("raw.dat"), b"abc\0def").unwrap();
        fs::write(root.join("package-lock.json"), "{}\n").unwrap();

        let mut closing = ClosingCheck::new(&root);
        assert!(!closing.has_nongit_changes(), "clean workspace has no changes");

        // Bash-created deliverable in nested subdir (never passed to write_file).
        fs::create_dir_all(root.join("out/deep")).unwrap();
        fs::write(root.join("out/deep/deliverable.csv"), "id,total\n1,42\n").unwrap();
        assert!(closing.has_nongit_changes(), "nested subdir deliverable must be detected");

        // Outside-root scratch file recorded in mutated must be excluded from Workspace Changes.
        let scratch_dir = tmp_dir("scratch-outside");
        let scratch_file = scratch_dir.join("probe.py");
        fs::write(&scratch_file, "SCRATCH_LEAK_MARKER = 1\n").unwrap();
        closing.st.mutated.insert(scratch_file.clone(), file_stamp(&scratch_file, true));

        let long_claim = format!("<think>SECRET_THOUGHT</think>Final total is 42. {}", "c".repeat(900));
        let msgs = vec![
            ChatMessage::user("compute totals into out/deep/deliverable.csv"),
            ChatMessage::assistant(Some(long_claim), None),
        ];
        let bundle = pack_bundle(&closing, &msgs);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&scratch_dir);

        assert!(bundle.len() <= BUNDLE_MAX, "len={}", bundle.len());
        let pos_bash = bundle.find("## Recent Bash").unwrap();
        let pos_claim = bundle.find("## Agent Final Claim\nFinal total is 42.").unwrap();
        let pos_ws = bundle.find("## Workspace Changes").unwrap();
        assert!(pos_bash < pos_claim && pos_claim < pos_ws, "{bundle}");
        assert!(!bundle.contains("SECRET_THOUGHT"));
        let claim_body = &bundle[pos_claim + "## Agent Final Claim\n".len()..pos_ws].trim();
        assert!(claim_body.len() <= 700, "claim cap 700B, got {}", claim_body.len());

        assert!(bundle.contains("### out/deep/deliverable.csv\nid,total\n1,42"), "{bundle}");
        assert!(!bundle.contains("SCRATCH_LEAK_MARKER") && !bundle.contains("probe.py"), "{bundle}");

        let pos_ctx = bundle.find("### Existing Workspace Context\n").unwrap();
        assert!(pos_ws < pos_ctx);
        let pos_schema = bundle.find("#### schema.json").unwrap();
        let pos_spec = bundle.find("#### spec.md").unwrap();
        assert!(pos_ctx < pos_schema && pos_schema < pos_spec, "sorted by (size, rel_path): {bundle}");
        assert!(!bundle.contains("#### big_ref.txt"), ">4KB unmodified excluded");
        assert!(!bundle.contains("#### raw.dat"), "binary unmodified excluded");
        assert!(!bundle.contains("#### package-lock.json"), "lockfile excluded");
        assert!(!bundle.contains("doc_00.pdf"), "binary ext excluded");
        let ctx_len = bundle.len() - pos_ctx;
        assert!(ctx_len <= 6_144 + 64, "context backfill capped at ~6KB: {ctx_len}");
    }

    #[test]
    fn pack_bundle_tracks_nongit_binaries_deletions_18kb_truncation_and_strict_final_claim() {
        let root = tmp_dir("audit-bundle");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("obsolete.txt"), "remove me\n").unwrap();
        fs::write(root.join("assets/preexisting.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let closing = ClosingCheck::new(&root);

        // New binary deliverable, deleted pre-existing file, and 18 KiB text deliverable (16-20 KiB range).
        fs::write(root.join("stolen_A1.npy"), vec![0x93u8; 3_000]).unwrap();
        fs::remove_file(root.join("obsolete.txt")).unwrap();
        fs::write(root.join("report.csv"), "a,b\n".repeat(4_600)).unwrap(); // 18,400 B

        // Final assistant message with ONLY <think> must NOT fall back to earlier tool-call narration.
        let tc = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: ToolCallFunction { name: "bash".into(), arguments: "{}".into() },
            extra_content: None,
        };
        let msgs_stale = vec![
            ChatMessage::user("produce artifacts"),
            ChatMessage::assistant(Some("STALE_TOOL_NARRATION".into()), Some(vec![tc.clone()])),
            ChatMessage::tool("c1", "ok"),
            ChatMessage::assistant(Some("<think>only thought</think>".into()), None),
        ];
        let bundle = pack_bundle(&closing, &msgs_stale);
        assert!(bundle.contains("[stolen_A1.npy: binary, 3 KB, skipped]"), "{bundle}");
        assert!(bundle.contains("[obsolete.txt: deleted]"), "{bundle}");
        assert!(bundle.contains("### report.csv\n") && bundle.contains("\n...[truncated]\n"), "18 KiB deliverable must carry truncation marker: {bundle}");
        assert!(!bundle.contains("preexisting.png"), "unmodified binary excluded from context backfill");
        assert!(!bundle.contains("## Agent Final Claim") && !bundle.contains("STALE_TOOL_NARRATION"), "must not pull stale narration: {bundle}");

        // Ending on a tool-call assistant message also omits Agent Final Claim.
        let msgs_tc_last = vec![
            ChatMessage::user("produce artifacts"),
            ChatMessage::assistant(Some("STALE_TOOL_NARRATION".into()), Some(vec![tc])),
        ];
        let bundle2 = pack_bundle(&closing, &msgs_tc_last);
        assert!(!bundle2.contains("## Agent Final Claim") && !bundle2.contains("STALE_TOOL_NARRATION"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_verdict_handles_orphan_closing_think_fenced_examples_think_in_cmd_and_bare_fence_gate() {
        // Orphan leading </think> / </thinking> (template-injected opening tag).
        assert_eq!(
            parse_verdict("Checking files...\nMaybe VERDICT: FAIL?\n</think>\nVERDICT: PASS\n"),
            CriticVerdict::Pass
        );
        assert_eq!(
            parse_verdict("Deliberation\n</thinking>\nVERDICT: FAIL\nDEFECT: wrong sum\nREPRO_CMD:\n```bash\nexit 1\n```"),
            CriticVerdict::Fail("wrong sum".into(), "exit 1".into())
        );

        // <think> / </think> (including unclosed <think>) inside fenced REPRO_CMD must NOT be stripped.
        let cmd_with_think = "VERDICT: FAIL\nDEFECT: think parser breaks\nREPRO_CMD:\n```bash\npython3 -c 'assert parse(\"<think>a</think>ok\") == \"ok\" and parse(\"<think>open\") == \"\"'\n```\n";
        assert_eq!(
            parse_verdict(cmd_with_think),
            CriticVerdict::Fail(
                "think parser breaks".into(),
                "python3 -c 'assert parse(\"<think>a</think>ok\") == \"ok\" and parse(\"<think>open\") == \"\"'".into()
            )
        );

        // Fenced example VERDICT: PASS / DEFECT: must NOT short-circuit real verdict.
        let fenced_example = "Format reminder:\n```markdown\nVERDICT: PASS\n```\nVERDICT: FAIL\n```\nDEFECT: fake\n```\nDEFECT: real bug\nObserved output:\n```\nactual=1\n```\nREPRO_CMD:\n```\npython3 -c 'exit(1)'\n```\n";
        assert_eq!(
            parse_verdict(fenced_example),
            CriticVerdict::Fail("real bug".into(), "python3 -c 'exit(1)'".into())
        );

        // Bare ``` after DEFECT: without REPRO_CMD: must be rejected as Malformed.
        assert_eq!(
            parse_verdict("VERDICT: FAIL\nDEFECT: bad output\n```\nexpected 2 got 1\n```\n"),
            CriticVerdict::Malformed
        );
        // Explicit ```sh directly after DEFECT: without REPRO_CMD: is still accepted.
        assert_eq!(
            parse_verdict("VERDICT: FAIL\nDEFECT: bad output\n```sh\nexit 1\n```\n"),
            CriticVerdict::Fail("bad output".into(), "exit 1".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn pack_bundle_blocks_symlinks_escaping_project_root() {
        let outside = tmp_dir("sym-outside");
        let secret = outside.join("secret.txt");
        let huge_secret = outside.join("huge.csv");
        let bin_secret = outside.join("img.png");
        fs::write(&secret, "TOP_SECRET_OUTSIDE_TOKEN\n").unwrap();
        fs::write(&huge_secret, "Z".repeat(25_000)).unwrap();
        fs::write(&bin_secret, b"\x89PNG\r\n\x1a\n12345").unwrap();

        // Part A: Git workspace with untracked symlinks escaping root + symlinked directory + broken symlink.
        let git_root = tmp_dir("sym-git");
        run_git(&git_root, &["init", "-q"]);
        fs::write(git_root.join("ok.py"), "x = 1\n").unwrap();
        run_git(&git_root, &["add", "."]);
        run_git(&git_root, &["commit", "-q", "-m", "init"]);
        let mut g_closing = ClosingCheck::new(&git_root);
        fs::write(git_root.join("ok.py"), "x = 2\n").unwrap();
        std::os::unix::fs::symlink(&secret, git_root.join("leak.txt")).unwrap();
        std::os::unix::fs::symlink(&huge_secret, git_root.join("leak_huge.csv")).unwrap();
        std::os::unix::fs::symlink(&bin_secret, git_root.join("leak_bin.png")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing.txt"), git_root.join("dangling.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, git_root.join("ext_dir")).unwrap();
        g_closing.st.mutated.insert(git_root.join("ext_dir/secret.txt"), None);

        let g_bundle = pack_bundle(&g_closing, &[ChatMessage::user("update ok.py")]);
        assert!(g_bundle.contains("x = 2"), "real repo diff preserved: {g_bundle}");
        for forbidden in ["TOP_SECRET_OUTSIDE_TOKEN", "leak.txt", "leak_huge.csv", "leak_bin.png", "dangling.txt", "ext_dir"] {
            assert!(!g_bundle.contains(forbidden), "escaping symlink leaked {forbidden}: {g_bundle}");
        }

        // Part B: Non-git workspace with root symlink and mutated symlink escaping root.
        let ng_root = tmp_dir("sym-nongit");
        fs::write(ng_root.join("main.py"), "print(1)\n").unwrap();
        std::os::unix::fs::symlink(&secret, ng_root.join("leak.txt")).unwrap();
        let mut ng_closing = ClosingCheck::new(&ng_root);
        fs::write(ng_root.join("main.py"), "print(2)\n").unwrap();
        ng_closing.st.mutated.insert(ng_root.join("leak.txt"), file_stamp(&secret, true));
        let ng_bundle = pack_bundle(&ng_closing, &[ChatMessage::user("update main.py")]);
        assert!(ng_bundle.contains("print(2)"), "real non-git file preserved: {ng_bundle}");
        assert!(!ng_bundle.contains("TOP_SECRET_OUTSIDE_TOKEN") && !ng_bundle.contains("leak.txt"), "non-git bundle must not leak symlink content or size: {ng_bundle}");

        let _ = fs::remove_dir_all(&git_root);
        let _ = fs::remove_dir_all(&ng_root);
        let _ = fs::remove_dir_all(&outside);
    }
}
