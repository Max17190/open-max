use crate::config::{self, ApprovalMode, Settings};
use crate::hooks::{self, HookEvent};
use crate::providers::{self, WireApi};
use crate::registry::{
    self, ext_str, is_tool_manifest, name_str, read_utf8_text, stem_str, ToolKind,
};
use crate::shell::has_tok;
use crate::state::CancelToken;
use crate::text::one_line;
use crate::util::plural;
use crate::{memory, permissions, prompt, sessions, skills, templates, tools, trust};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[derive(Debug)]
pub enum Status {
    Ok(String),
    Warn(String),
    Err(String),
}
impl Status {
    pub fn summary(&self) -> &str {
        match self {
            Self::Ok(s) | Self::Warn(s) | Self::Err(s) => s,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok(_) => "ok",
            Self::Warn(_) => "warn",
            Self::Err(_) => "err",
        }
    }
}
#[derive(Debug)]
pub struct Finding {
    pub kind: &'static str,
    pub path: PathBuf,
    pub status: Status,
}
type Entry = (Finding, Option<String>);
type Notes = Vec<(usize, String)>;
fn fnd(kind: &'static str, path: PathBuf, status: Status) -> Finding {
    Finding { kind, path, status }
}
fn fwarn(k: &'static str, p: PathBuf, m: impl Into<String>) -> Finding {
    fnd(k, p, Status::Warn(m.into()))
}
fn ferr(k: &'static str, p: PathBuf, m: impl Into<String>) -> Finding {
    fnd(k, p, Status::Err(m.into()))
}
pub fn has_errors(fs: &[Finding]) -> bool {
    fs.iter().any(|f| matches!(f.status, Status::Err(_)))
}
pub fn has_warnings(fs: &[Finding]) -> bool {
    fs.iter().any(|f| matches!(f.status, Status::Warn(_)))
}
const MEMORY_NOT_INDEXED: &str = "faded from the index";
pub fn default_report(fs: &[Finding]) -> (Vec<&Finding>, Option<String>) {
    let bad = |f: &&Finding| !matches!(f.status, Status::Ok(_));
    let flag: HashSet<_> = fs.iter().filter(bad).map(|f| f.path.as_path()).collect();
    let (mut rows, mut cnt, mut unidx) = (vec![], Vec::<(&str, Vec<&Path>)>::new(), 0usize);
    for f in fs {
        let p = f.path.as_path();
        if bad(&f) || f.kind == "hook" || flag.contains(p) {
            rows.push(f);
            continue;
        }
        unidx += usize::from(f.kind == "memory" && f.status.summary().contains(MEMORY_NOT_INDEXED));
        match cnt.iter_mut().find(|(k, _)| *k == f.kind) {
            Some((_, ps)) if !ps.contains(&p) => ps.push(p),
            Some(_) => {}
            None => cnt.push((f.kind, vec![p])),
        }
    }
    if cnt.is_empty() {
        return (rows, None);
    }
    let tail = if unidx > 0 {
        format!(" ({unidx} not in the index)")
    } else {
        String::new()
    };
    let fmt = |(k, ps): (&str, Vec<&Path>)| match (k, ps.len()) {
        ("memory", n) => format!("{n} {}{tail}", plural(n, "memory", "memories")),
        (k, n) => {
            let f = if k.ends_with('s') { " file" } else { "" };
            format!("{n} {k}{f}{}", plural(n, "", "s"))
        }
    };
    let s = cnt.into_iter().map(fmt).collect::<Vec<_>>().join(", ");
    let line = format!("ok: {s} (openmax --check --all lists them)");
    (rows, Some(line))
}
pub fn report_path(p: &Path, r: &Path) -> PathBuf {
    let Ok(rel) = p.strip_prefix(r) else {
        return p.to_path_buf();
    };
    if r.parent().is_none() || rel.as_os_str().is_empty() {
        return p.to_path_buf();
    }
    if rel.to_string_lossy().starts_with('-') {
        Path::new(".").join(rel)
    } else {
        rel.to_path_buf()
    }
}
pub fn check(r: &Path, d: &Path) -> Vec<Finding> {
    check_with(r, d, false, None, None)
}
pub fn check_for_report(r: &Path, d: &Path) -> Vec<Finding> {
    check_with(r, d, true, None, None)
}
fn rd(d: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(d).into_iter().flatten().flatten()
}
fn dir_typed(d: &Path) -> Vec<(PathBuf, bool, bool)> {
    let mut es: Vec<_> = rd(d)
        .map(|e| {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => (p, true, false),
                Ok(t) if t.is_file() => (p, false, true),
                _ => {
                    let (is_d, is_f) = (p.is_dir(), p.is_file());
                    (p, is_d, is_f)
                }
            }
        })
        .collect();
    es.sort_by(|a, b| a.0.cmp(&b.0));
    es
}
fn ext_candidates(dirs: &[PathBuf], rev: bool) -> Vec<(PathBuf, Result<String, String>)> {
    let mut out = vec![];
    for d in dirs {
        let mut ps: Vec<_> = dir_typed(d)
            .into_iter()
            .filter_map(|(p, _, f)| (f && registry::is_tool_candidate(&p)).then_some(p))
            .collect();
        ps.sort_by_key(|p| {
            if rev {
                2 - hooks::hook_ext_rank(p)
            } else {
                hooks::hook_ext_rank(p)
            }
        });
        for p in ps {
            if let Some(r) = read_ext_candidate(&p) {
                out.push((p, r));
            }
        }
    }
    out
}
struct PathCache(Vec<PathBuf>, HashMap<String, bool>);
impl PathCache {
    fn new() -> Self {
        let ds = std::env::var_os("PATH")
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default();
        Self(ds, HashMap::new())
    }
    fn missing_cmd(&mut self, cmd: &str, r: &Path) -> Option<(String, String)> {
        let (c, mk) = (cmd.trim(), |a: &str, b: String| Some((a.into(), b)));
        if c.is_empty() {
            return None;
        }
        let sh = one_line(c);
        if c.contains('/') {
            let p = r.join(c);
            if !p.is_file() {
                return mk(
                    "create it",
                    format!("command '{sh}' does not exist from the project root"),
                );
            }
            if fs::metadata(&p).is_ok_and(|m| registry::is_exec(&m)) {
                return None;
            }
            let (q, m) = (
                shell_quote(Path::new(c)),
                format!("command '{sh}' exists but is not executable"),
            );
            return mk(&format!("run `chmod +x {q}`"), m);
        }
        let ok = match self.1.get(c) {
            Some(&h) => h,
            None => {
                let v = self.0.iter().any(|d| d.join(c).is_file());
                self.1.insert(c.into(), v);
                v
            }
        };
        if ok {
            None
        } else {
            mk("install it", format!("command '{sh}' is not on PATH"))
        }
    }
    fn missing(&mut self, cmd: &str, args: &[String], r: &Path) -> Option<(String, String)> {
        if let Some(m) = self.missing_cmd(cmd, r) {
            return Some(m);
        }
        let s = one_line(hooks::missing_interpreter_script_in(cmd, args, r, &self.0)?);
        let m = format!(
            "command '{}' runs '{s}', which does not exist from the project root",
            one_line(cmd.trim())
        );
        Some(("create it".into(), m))
    }
}
pub(crate) fn missing_command_reason(cmd: &str, r: &Path) -> Option<(String, String)> {
    PathCache::new().missing_cmd(cmd, r)
}
fn rec_refs(
    refs: &mut Option<&mut HashSet<PathBuf>>,
    p: &Path,
    r: &Path,
    cmd: &str,
    args: &[String],
) {
    let Some(set) = is_tool_manifest(p).then_some(refs.as_deref_mut()).flatten() else {
        return;
    };
    for raw in std::iter::once(cmd).chain(args.iter().map(String::as_str)) {
        if raw.is_empty() || raw.starts_with('-') {
            continue;
        }
        let abs = r.join(raw);
        set.extend(fs::canonicalize(&abs).ok());
        set.insert(abs);
    }
}
fn emit(out: &mut Vec<Finding>, mut es: Vec<Entry>, sk: Option<&HashSet<usize>>, ns: Notes) {
    let mut ex = vec![];
    for (i, r) in ns {
        match sk {
            None if matches!(es[i].0.status, Status::Ok(_)) => es[i].0.status = Status::Warn(r),
            Some(s) if !s.contains(&i) => ex.push(fwarn(es[i].0.kind, es[i].0.path.clone(), r)),
            _ => {}
        }
    }
    out.extend(es.into_iter().map(|(f, _)| f).chain(ex));
}
fn check_settings(data: &Path) -> Option<Finding> {
    let sp = config::settings_path(data);
    if !sp.exists() {
        return None;
    }
    let s = match config::load(data) {
        Ok(s) => s,
        Err(r) => {
            let m = format!("{r}; the next launch will refuse to start (exit 2) until this parses");
            return Some(ferr("settings", sp, m));
        }
    };
    let ep = match providers::resolve(&s, data) {
        Ok(ep) => ep,
        Err(r) => {
            let rs = r.to_string();
            let l = rs.lines().next().unwrap_or_default().trim_end_matches('.');
            let m = format!("parses, but every turn will refuse until this resolves: {l}; read at launch, not hot (openmax --spec settings)");
            return Some(fwarn("settings", sp, m));
        }
    };
    let def = Settings::default().max_tokens;
    let (rc, mt, ctx, m) = (
        ep.reply_ceiling,
        ep.max_tokens,
        ep.context_tokens,
        &ep.model,
    );
    let prov = ep
        .provider
        .as_deref()
        .and_then(|p| providers::load_providers(data).remove(p));
    let ent = prov.and_then(|p| p.models.into_iter().find(|x| x.id == *m)?.max_tokens);
    let from = match () {
        _ if s.max_tokens != def => "settings",
        _ if ent.is_some_and(|e| e <= mt) => "the model entry",
        _ if ep.chatgpt.is_some() => "the default, a local reserve on this route",
        _ if ep.wire_api == WireApi::ChatCompletions || ent.is_some() => "the default",
        _ => "",
    };
    let src = match (ent.is_some(), ep.reports_cuts && rc > 4 * def) {
        (true, _) => "the model entry",
        (_, true) => "a quarter of the window",
        _ => "four times the default",
    };
    let via = ep.provider.as_deref().unwrap_or("base_url");
    let up =
        (rc > mt).then(|| format!(", raised up to {rc} ({src}) while replies are cut in a row"));
    let up = up.as_deref().unwrap_or("");
    let row = format!("model {m} via {via}, {ctx}-token window, reply limit max_tokens = {mt}");
    let st = if !from.is_empty() {
        Status::Ok(format!(
            "{row} from {from}{up}; read at launch, not hot (openmax --spec settings)"
        ))
    } else {
        Status::Warn(format!("{row}, the default{up}: a reply longer than the limit, its reasoning included, is cut, and once the limit can grow no further, four more cuts in a row before any tool call end the turn; set max_tokens on the model's providers.json entry to its documented output maximum, the most a reply may be raised to (4096 counts as chosen only on the entry, since every settings save writes 4096 when it is unset); read at launch, not hot (openmax --spec settings)"))
    };
    Some(fnd("settings", sp, st))
}
fn check_with(
    root: &Path,
    data: &Path,
    rep: bool,
    ov: Option<ApprovalMode>,
    mut refs: Option<&mut HashSet<PathBuf>>,
) -> Vec<Finding> {
    let shown = |p: &Path| if rep { report_path(p, root) } else { p.into() };
    let (mut fs, mut pc) = (vec![], PathCache::new());
    let mode = ov.unwrap_or_else(|| {
        let def = config::load(data).map_or(ApprovalMode::Ask, |s| s.approval_mode);
        trust::approval_mode(data, root, def).unwrap_or_else(|r| {
            fs.push(ferr("trust", data.join("trust.json"), r));
            ApprovalMode::Ask
        })
    });
    let (mut tf, mut tmeta, mut tn) = (vec![], vec![], vec![]);
    for (p, read) in ext_candidates(&registry::external_tool_dirs(data, root), true) {
        let (s, rd, rto) = match read.and_then(|t| registry::parse_tool_source_with_meta(&p, &t)) {
            Ok(v) => v,
            Err(r) => {
                tf.push((ferr("tool", p, r), None));
                continue;
            }
        };
        let (i, n) = (tf.len(), &s.name);
        if tools::TOOL_NAMES.contains(&n.as_str()) {
            let m = format!("'{n}' shadows a built-in tool and is ignored");
            tf.push((ferr("tool", p, m), None));
            continue;
        }
        tmeta.push((n.clone(), p.clone()));
        push_clamped(&mut tn, i, rto, 0, registry::MAX_TIMEOUT_SECS, "");
        tn.extend(desc_issue(rd.as_deref(), n, 0).map(|r| (i, r)));
        let miss = match &s.kind {
            ToolKind::External(e) => {
                rec_refs(&mut refs, &p, root, &e.command, &e.args);
                pc.missing(&e.command, &e.args, root)
            }
            ToolKind::Builtin => None,
        };
        let st = match miss {
            Some((_, r)) => Status::Warn(r),
            None if mode == ApprovalMode::Readonly && s.mutating => {
                Status::Warn(format!("tool '{n}' is mutating and disabled in readonly"))
            }
            None => Status::Ok(format!("tool '{n}'")),
        };
        tf.push((fnd("tool", p, st), Some(s.name)));
    }
    let mut tsk = mark_shadowed(&mut tf, false, &shown);
    let tcap = mark_beyond_cap(
        &mut tf,
        registry::MAX_EXTERNAL_TOOLS,
        &tsk,
        |_| true,
        "tool cap",
    );
    tsk.extend(tcap);
    let mut known: Vec<String> = tools::TOOL_NAMES.iter().map(|s| (*s).into()).collect();
    for (f, id) in &tf {
        if !matches!(f.status, Status::Err(_)) {
            known.extend(id.clone());
        }
    }
    emit(&mut fs, tf, Some(&tsk), tn);
    let (mut sf, mut smeta, mut sn, mut by) = (vec![], vec![], vec![], HashMap::new());
    for dir in skills::skill_dirs(data, root) {
        for (e, _, is_f) in dir_typed(&dir) {
            if is_f {
                if !name_str(&e).is_some_and(|n| n.starts_with('.')) {
                    let m = "a skill is a directory holding a SKILL.md, so this file is not read";
                    fs.push(fwarn("path", e, m));
                }
                continue;
            }
            let p = e.join("SKILL.md");
            if !p.is_file() {
                if !dir_is_empty(&e) {
                    let msg = if let Some(f) = miscased_skill(&e) {
                        format!(
                            "no skill loads from here: SKILL.md is not spelled exactly, but {f} is"
                        )
                    } else if let Some(d) = find_in_dir(&e, |x| name_str(x) == Some("SKILL.md")) {
                        format!("no skill loads from here: a skill's SKILL.md sits at the top of its directory, but the only one is deeper, at {}", d.display())
                    } else {
                        "no skill loads from here: SKILL.md is not spelled exactly".into()
                    };
                    fs.push(fwarn("path", e, msg));
                }
                continue;
            }
            let parsed =
                read_utf8_text(&p).and_then(|t| skills::parse_skill_source(&p, &t).map(|s| (t, s)));
            let (text, s) = match parsed {
                Ok(v) => v,
                Err(r) => {
                    sf.push((ferr("skill", p, r), None));
                    continue;
                }
            };
            let (i, n) = (sf.len(), s.name.clone());
            smeta.push((n.clone(), p.clone()));
            sn.extend(desc_issue(skills::raw_description(&text).as_deref(), &n, 1).map(|r| (i, r)));
            sn.extend(agent_skills_name_issue(&n).map(|r| (i, r)));
            if let Some(f) = miscased_skill(&e) {
                let m = if rd(&e).any(|x| x.file_name() == "SKILL.md") {
                    format!("'{n}' also holds {f}, which is never read and collides with SKILL.md on a case-folding filesystem; keep exactly one")
                } else {
                    format!("'{n}' loads from {f} because this filesystem folds case; a case-sensitive checkout drops the skill silently, so rename it SKILL.md")
                };
                sn.push((i, m));
            }
            by.insert(n.clone(), s);
            sf.push((fnd("skill", p, Status::Ok(format!("skill '{n}'"))), Some(n)));
        }
    }
    let sshad = mark_shadowed(&mut sf, false, &shown);
    mark_beyond_cap(&mut sf, skills::MAX_SKILLS, &sshad, |_| true, "skill cap");
    let mut live: Vec<_> = by.into_values().collect();
    live.sort_by(|a, b| a.name.cmp(&b.name));
    live.truncate(skills::MAX_SKILLS);
    let (mut idx, cap) = (vec![], prompt::MAX_SKILLS_BYTES);
    for (n, c) in prompt::skill_index_costs(root, &live) {
        if c > 0 {
            continue;
        }
        let m = format!("'{n}' parses but is not in the frozen skills index: the {cap}-byte index budget fills before it, so the model cannot see or invoke it; shorten earlier descriptions or delete skills");
        for (i, (_, id)) in sf.iter().enumerate() {
            if id.as_deref() == Some(&n) {
                idx.push((i, m.clone()));
            }
        }
    }
    idx.extend(sn);
    emit(&mut fs, sf, None, idx);
    let (mut tpf, mut tpn) = (vec![], vec![]);
    for dir in templates::template_dirs(data, root) {
        for (p, _, is_f) in dir_typed(&dir) {
            if !is_f || ext_str(&p) != "md" {
                continue;
            }
            let parsed = read_utf8_text(&p)
                .and_then(|t| templates::parse_template_source(&p, &t).map(|v| (t, v)));
            let (text, t) = match parsed {
                Ok(v) => v,
                Err(r) => {
                    tpf.push((ferr("template", p, r), None));
                    continue;
                }
            };
            let (lbl, i) = (format!("/{}", t.name), tpf.len());
            tpn.extend(
                desc_issue(templates::raw_description(&text).as_deref(), &lbl, 2).map(|r| (i, r)),
            );
            tpf.push((
                fnd("template", p, Status::Ok(format!("template {lbl}"))),
                Some(t.name),
            ));
        }
    }
    mark_shadowed(&mut tpf, false, &shown);
    emit(&mut fs, tpf, None, tpn);
    let (mut hf, mut hev, mut hex, mut hcl, mut hp) = (vec![], vec![], vec![], vec![], vec![]);
    for (p, read) in ext_candidates(&hooks::hook_dirs(data, root), false) {
        let id = stem_str(&p).map(str::to_string);
        let (h, rto, rmr) = match read.and_then(|t| hooks::parse_hook_source_with_meta(&p, &t)) {
            Ok(v) => v,
            Err(r) => {
                hev.push(None);
                hp.push((p.clone(), Err(r.clone())));
                hf.push((ferr("hook", p, r), id));
                continue;
            }
        };
        for f in h.tool_filters() {
            let r = unknown_tool_reason(f, &known, &p, root, "this hook never runs", false);
            hex.extend(r.map(|m| fwarn("hook", p.clone(), m)));
        }
        let (i, ev) = (hf.len(), h.event.as_str());
        let tail = match (h.gates(), h.event == HookEvent::TurnEnd) {
            (true, _) => "; a gate that times out blocks".into(),
            (_, true) => format!(
                "; with `blocking = true`, a completion gate may set up to {}",
                tools::BASH_MAX_TIMEOUT_SECS
            ),
            _ => String::new(),
        };
        push_clamped(
            &mut hcl,
            i,
            rto,
            1,
            hooks::max_timeout_secs(h.event, h.blocking),
            &tail,
        );
        push_clamped(
            &mut hcl,
            i,
            rmr,
            2,
            hooks::MAX_TURN_END_CONTINUATIONS as u64,
            "",
        );
        hev.push(Some(ev));
        let st = if h.is_declarative() {
            Status::Ok(format!("declarative hook on {ev}"))
        } else {
            rec_refs(&mut refs, &p, root, &h.command, &h.args);
            match pc.missing(&h.command, &h.args, root) {
                Some((rep, r)) => Status::Warn(format!("{r}; {rep}")),
                None if h.event == HookEvent::TurnEnd && !h.blocking => Status::Ok("hook on turn_end (observer: exit status is ignored; `blocking = true` gates completion)".into()),
                None => Status::Ok(format!("hook on {}", hooks::shape_name(ev, h.blocking))),
            }
        };
        hp.push((p.clone(), Ok(h)));
        hf.push((fnd("hook", p, st), id));
    }
    let hshad = mark_shadowed(&mut hf, true, &shown);
    let mut hsk = hshad.clone();
    for e in HookEvent::ALL {
        let (ev, what) = (e.as_str(), format!("{} hook cap", e.as_str()));
        let over = mark_beyond_cap(
            &mut hf,
            hooks::MAX_HOOKS_PER_EVENT,
            &hshad,
            |i| hev[i] == Some(ev),
            &what,
        );
        hsk.extend(over);
    }
    let fc = hooks::Hooks::from_parsed(hp).fail_closed_reason();
    hex.extend(fc.map(|r| ferr("hook", root.join(".openmax/hooks"), r)));
    emit(&mut fs, hf, Some(&hsk), hcl);
    fs.extend(hex);
    for p in permissions::permission_files(data, root) {
        let Some(res) = permissions::check_file_for_mode(&p, data, mode) else {
            continue;
        };
        let (rts, ign) = match res {
            Ok(v) => v,
            Err(r) => {
                fs.push(ferr("permissions", p, r));
                continue;
            }
        };
        for (i, ts) in rts.iter().enumerate() {
            let c = format!("rule {} never matches", i + 1);
            for t in ts {
                let r = unknown_tool_reason(t, &known, &p, root, &c, true);
                fs.extend(r.map(|m| fwarn("permissions", p.clone(), m)));
            }
        }
        let mut tail = String::new();
        if let Some((r, d)) = ign {
            let pfx = format!("{}: ", p.display());
            let m = if rep {
                r.strip_prefix(&pfx).unwrap_or(&r).into()
            } else {
                r
            };
            fs.push(fwarn("permissions", p.clone(), m));
            if d > 0 {
                tail = format!(", {d} global allow(s) ignored outside auto");
            }
        }
        let m = format!("{} rules{tail}", rts.len());
        fs.push(fnd("permissions", p, Status::Ok(m)));
    }
    for dir in [root.join(".openmax"), data.to_path_buf()] {
        let (tp, jp) = (dir.join("permissions.toml"), dir.join("permissions.json"));
        if fs::symlink_metadata(&tp).is_ok() && fs::symlink_metadata(&jp).is_ok() {
            let sd = shown(&tp).display().to_string();
            let m = format!("shadowed by {sd}, which takes precedence over permissions.json in the same directory");
            fs.push(fwarn("permissions", jp, m));
        }
    }
    if ov.is_some() {
        fs.extend(memory_findings(root));
        fs.extend(unread_paths(root, None));
        return fs;
    }
    let pp = providers::providers_path(data);
    match providers::check_file(&pp) {
        Some(Ok((n, uks))) => {
            fs.extend(uks.into_iter().map(|r| fwarn("providers", pp.clone(), r)));
            fs.push(fnd("providers", pp, Status::Ok(format!("{n} providers"))));
        }
        Some(Err(r)) => fs.push(ferr("providers", pp, r)),
        None => {}
    }
    fs.extend(check_settings(data));
    if let Some((p, r)) = sessions::index_damage(data) {
        let ext = |n| {
            if n == 1 {
                "json.damaged".into()
            } else {
                format!("json.damaged-{n}")
            }
        };
        let aside = (1..)
            .map(|n| p.with_extension(ext(n)))
            .find(|x| fs::symlink_metadata(x).is_err())
            .unwrap();
        let (idx, aq) = (shell_quote(&p), shell_quote(&aside));
        let m = format!("{r}; close every openmax, then move it aside to start a new index: mv -n {idx} {aq} && test ! -e {idx} || {{ echo 'the index was not moved; run openmax --check again'; false; }}");
        fs.push(ferr("sessions", p, m));
    }
    fs.extend(memory_findings(root));
    fs.extend(unread_paths(root, Some(data)));
    fs.extend(hygiene_findings(root, data, &tmeta, &smeta));
    if fs.iter().any(|f| !matches!(f.status, Status::Ok(_)))
        && trust::is_trusted(data, root) == Ok(false)
    {
        let (ms, tc) = (mode.as_str(), trust_command(root));
        let m = format!("this project is not trusted, so these rows were graded in {ms} mode, the settings default; `{tc}` trusts it in auto mode");
        fs.insert(0, fwarn("trust", root.to_path_buf(), m));
    }
    fs
}
pub fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}
pub fn trust_command(project: &Path) -> String {
    format!("cd {} && openmax --trust-project", shell_quote(project))
}
fn find_in_dir(dir: &Path, pred: fn(&Path) -> bool) -> Option<PathBuf> {
    for p in rd(dir).map(|e| e.path()) {
        let Some(n) = name_str(&p).filter(|n| !n.starts_with('.')) else {
            continue;
        };
        if p.is_dir() {
            if let Some(f) = find_in_dir(&p, pred) {
                return Some(PathBuf::from(n).join(f));
            }
        } else if pred(&p) {
            return Some(PathBuf::from(n));
        }
    }
    None
}
fn is_slug_bytes(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn memory_findings(proot: &Path) -> Vec<Finding> {
    let (mut out, dir) = (vec![], proot.join(memory::MEMORY_DIR));
    let Some((root, tgt)) = memory::project_memory_dir(proot) else {
        let m = "memory directory must resolve inside the project";
        if dir.is_dir() {
            out.push(fwarn("memory", dir, m));
        }
        return out;
    };
    let scan = memory::scan(proot, memory::unix_now());
    for e in rd(&tgt) {
        let fnm = e.file_name();
        let (p, n) = (dir.join(&fnm), fnm.to_string_lossy());
        if n.starts_with('.') {
            continue;
        }
        let loc = memory::local_path(&root, &e.path());
        if let Some(t) = loc.as_ref().filter(|x| x.is_dir()) {
            let m = format!("memory is flat: .md notes under {n}/ are never indexed; move them directly into .openmax/memory/");
            if find_in_dir(t, |x| ext_str(x) == "md").is_some() {
                out.push(fwarn("memory", p, m));
            }
            continue;
        }
        let stem = stem_str(&p).unwrap_or_default();
        let is_f = loc.is_some_and(|x| x.is_file());
        if let Some(m) = scan.entries.iter().find(|x| x.name == stem && is_f) {
            let vis = if m.in_index {
                "indexed at the next prompt freeze (session start, /reload, or any refreeze); a running session sees it once its prefix rebuilds".into()
            } else {
                format!("{MEMORY_NOT_INDEXED} (unused; a read_file revives it)")
            };
            let cap = memory::MAX_DESCRIPTION_CHARS;
            let st = if m.description_clipped() {
                Status::Warn(format!("memory '{stem}' is {vis}, but its first line runs past the {cap}-char index cap: the line a future session reads is clipped there, so keep it a one-line summary and put the rest in the body"))
            } else {
                Status::Ok(format!("memory '{stem}' — {vis}"))
            };
            out.push(fnd("memory", p, st));
            continue;
        }
        let bad = stem.is_empty() || stem.len() > 64 || !is_slug_bytes(stem);
        let r = match (ext_str(&p) != "md", bad, !is_f) {
            (true, ..) => "only .md files are memories; this file is never indexed",
            (_, true, _) => "memory names are 1-64 chars of [a-z0-9-]; rename it to be indexed",
            (_, _, true) => "memory must resolve to a regular file inside the project",
            _ => "no describable first line; give it one non-empty line to be indexed",
        };
        out.push(fwarn("memory", p, r));
    }
    out
}
#[derive(Debug)]
pub struct ExampleVerdict {
    pub tool: String,
    pub path: PathBuf,
    pub result: Result<(), String>,
}
const RUN_EXAMPLES_STACK: &str = "OPENMAX_RUN_EXAMPLES";
const EXAMPLE_DETAIL_CHARS: usize = 2_000;
pub async fn run_examples(
    r: &Path,
    d: &Path,
    rep: impl FnMut(&ExampleVerdict),
) -> Result<Vec<ExampleVerdict>, String> {
    let st = std::env::var(RUN_EXAMPLES_STACK).unwrap_or_default();
    run_examples_within(r, d, &st, rep).await
}
async fn run_examples_within(
    r: &Path,
    d: &Path,
    st: &str,
    mut rep: impl FnMut(&ExampleVerdict),
) -> Result<Vec<ExampleVerdict>, String> {
    use crate::{hooks::PreToolResult as Pre, permissions::PermissionDecision as Dec};
    let rk = crate::state::canonical_root(r).display().to_string();
    if st.lines().any(|x| x == rk) {
        return Err(format!("examples for {rk} are already running in a parent process; an example must not invoke openmax --run-examples"));
    }
    if !trust::is_trusted(d, r)? {
        let (rd, tc) = (r.display(), trust_command(r));
        return Err(format!("project {rd} is not trusted; inspect it, then trust it once from a terminal with `{tc}`"));
    }
    let s = config::load(d)?;
    let ctx = providers::resolve(&s, d).ok().map(|e| e.context_tokens);
    let caps = tools::OutputCaps::from_settings(&s, ctx);
    let mode = trust::approval_mode(d, r, s.approval_mode)?;
    let hks = hooks::Hooks::discover_for_mode(r, d, mode);
    let perms = permissions::Permissions::discover_for_mode(r, d, mode);
    let reg = registry::Registry::build(d, r);
    let sp = std::env::var_os("OPENMAX_SESSION").is_some();
    let cancel = Arc::new(CancelToken::default());
    let outer = std::env::var_os(RUN_EXAMPLES_STACK);
    watch_cancel_signals(cancel.clone());
    let next = if st.is_empty() {
        rk
    } else {
        format!("{st}\n{rk}")
    };
    std::env::set_var(RUN_EXAMPLES_STACK, next);
    let mut out = vec![];
    for t in &reg.tools {
        let ToolKind::External(ext) = &t.kind else {
            continue;
        };
        let Some(ex) = &ext.example else { continue };
        let result = match hks.pre_tool_use("check", &t.name, &ex.args, r, &cancel).await {
            Pre::Block { reason } => Err(format!("blocked by pre_tool_use: {reason}")),
            Pre::Cancelled => Err("cancelled".into()),
            Pre::Allow => match perms.evaluate(&t.name, &ex.args) {
                Dec::Deny { reason } => Err(reason),
                Dec::Ask if mode != ApprovalMode::Auto => Err("permission rule requires human approval of this tool; examples cannot prompt (change the rule to effect = \"allow\" to run it unattended)".into()),
                _ if t.mutating && mode == ApprovalMode::Readonly => Err("approval_mode is readonly; mutating tools are disabled".into()),
                _ if t.mutating && mode == ApprovalMode::Ask && sp => Err("approval_mode is ask and this process was started from an agent session; ask the user to run openmax --check --run-examples".into()),
                _ => example_verdict(&reg.execute(&t.name, &ex.args, d, r, caps, cancel.clone()).await, ex),
            },
        };
        let v = ExampleVerdict {
            tool: t.name.clone(),
            path: ext.source_path.clone(),
            result,
        };
        rep(&v);
        out.push(v);
        if cancel.is_cancelled() {
            break;
        }
    }
    match outer {
        Some(v) => std::env::set_var(RUN_EXAMPLES_STACK, v),
        None => std::env::remove_var(RUN_EXAMPLES_STACK),
    }
    Ok(out)
}
fn example_verdict(out: &tools::ToolOutcome, ex: &registry::ToolExample) -> Result<(), String> {
    if !out.ok {
        return Err(format!("example run failed; got:\n{}", detail(&out.output)));
    }
    let Some(pat) = &ex.expect_regex else {
        return Ok(());
    };
    let re = regex::Regex::new(pat)
        .map_err(|e| one_line(&format!("example.expect_regex does not compile: {e}")))?;
    if re.is_match(out.output.trim_end()) {
        return Ok(());
    }
    let d = detail(&out.output);
    Err(format!("want expect_regex {pat:?}, got:\n{d}"))
}
fn detail(output: &str) -> String {
    let t = output.trim_end();
    if t.is_empty() {
        return "        (no output)".into();
    }
    let s = t
        .char_indices()
        .rev()
        .nth(EXAMPLE_DETAIL_CHARS - 1)
        .map_or(0, |(i, _)| i);
    let pfx = (s > 0).then(|| "        ...".into()).into_iter();
    pfx.chain(t[s..].lines().map(|l| format!("        {l}")))
        .collect::<Vec<_>>()
        .join("\n")
}
#[cfg(unix)]
fn watch_cancel_signals(cancel: Arc<CancelToken>) {
    use tokio::signal::unix::{signal, SignalKind as Sk};
    let (Ok(mut i), Ok(mut t)) = (signal(Sk::interrupt()), signal(Sk::terminate())) else {
        return;
    };
    tokio::spawn(async move {
        let mut fired = false;
        loop {
            tokio::select! { _ = i.recv() => {} _ = t.recv() => {} }
            if fired {
                crate::execution::kill_process_groups();
                std::process::exit(130);
            }
            fired = true;
            cancel.cancel();
        }
    });
}
#[cfg(not(unix))]
fn watch_cancel_signals(_: Arc<CancelToken>) {}
fn hygiene_findings(
    r: &Path,
    d: &Path,
    ts: &[(String, PathBuf)],
    ss: &[(String, PathBuf)],
) -> Vec<Finding> {
    let Some(u) = sessions::load_extension_usage(d, r)
        .ok()
        .filter(|u| u.total_calls >= 50)
    else {
        return vec![];
    };
    let (mut out, tot) = (vec![], u.total_calls);
    let rows = [
        ("tool", ts, &u.tools, format!("called across {tot} recorded calls; its schema is pure prompt tax - consider deleting it")),
        ("skill", ss, &u.skills, format!("read across {tot} recorded calls; consider deleting or merging it")),
    ];
    for (k, es, map, msg) in rows {
        for (n, p) in es {
            if map.get(n).map_or(0, |e| e.calls) == 0 {
                out.push(fwarn(k, p.clone(), format!("'{n}' was never {msg}")));
            }
        }
    }
    out
}
fn unknown_tool_reason(
    t: &str,
    known: &[String],
    p: &Path,
    r: &Path,
    cons: &str,
    wild: bool,
) -> Option<String> {
    if (wild && t == "*") || !p.starts_with(r) || known.iter().any(|k| k == t) {
        return None;
    }
    let hint = match (!wild && t == "*", known.iter().find(|k| near(k, t))) {
        (true, _) => " (omit tool/tools to match all tools)".into(),
        (_, Some(k)) => format!(", did you mean '{k}'"),
        _ => String::new(),
    };
    let sh = one_line(t);
    Some(format!(
        "no tool named '{sh}' exists in this project, so {cons}{hint}"
    ))
}
fn push_clamped(ns: &mut Notes, i: usize, raw: Option<i64>, k: u8, max: u64, tail: &str) {
    let Some(w) = raw else { return };
    let eff = w.clamp(1, max as i64);
    if w == eff {
        return;
    }
    let (key, what, u) = match k {
        0 => ("timeout_secs", "tool", " seconds"),
        1 => ("timeout_secs", "hook", " seconds"),
        _ => ("max_refusals", "gate's max_refusals", ""),
    };
    ns.push((i, format!("{key} = {w} is outside the documented 1..{max} range, so this {what} is clamped to {eff}{u}, not {w}{tail}")));
}
fn desc_issue(raw: Option<&str>, name: &str, kind: u8) -> Option<String> {
    let (cap, fld, wh, tail) = match kind {
        0 => (
            registry::MAX_EXTERNAL_DESC_CHARS,
            "description",
            "the schema",
            ", so whatever the tail says never reaches the model",
        ),
        1 => (
            skills::MAX_SKILL_DESC_CHARS,
            "description:",
            "the frozen skills index",
            ", so whatever the tail says (often the \"when\") never reaches the model",
        ),
        _ => (
            templates::MAX_TEMPLATE_DESC_CHARS,
            "description:",
            "the completion popup",
            "",
        ),
    };
    let w = match (kind, raw.map(str::trim)) {
        (1, None | Some("")) => {
            let a = if raw.is_some() { "an empty" } else { "no" };
            return Some(format!("'{name}' has {a} `description:`, so its line in the frozen skills index is a bare name: the index line cannot say when to use it, and the model has nothing else to go on"));
        }
        (0, Some("")) => return Some(format!("'{name}' has an empty `description`: the schema line is the model's only knowledge of this tool, and it says nothing")),
        (_, None) => return None,
        _ => raw.unwrap(),
    };
    let n = w.chars().count();
    (n > cap).then(|| format!("'{name}' has a {n}-char `{fld}`, past the {cap}-char cap: {wh} shows the first {cap} chars and cuts the rest{tail}"))
}
fn mark_shadowed(
    es: &mut [Entry],
    first: bool,
    shown: &dyn Fn(&Path) -> PathBuf,
) -> HashSet<usize> {
    let mut win = HashMap::new();
    for (i, (_, id)) in es.iter().enumerate() {
        if let Some(id) = id.as_ref().filter(|id| !first || !win.contains_key(*id)) {
            win.insert(id.clone(), i);
        }
    }
    let mut sh = HashSet::new();
    for i in 0..es.len() {
        let Some(id) = es[i].1.as_deref() else {
            continue;
        };
        let Some(&w) = win.get(id).filter(|&&w| w != i) else {
            continue;
        };
        let (k, wd) = (es[i].0.kind, shown(&es[w].0.path).display().to_string());
        es[i].0.status = Status::Warn(format!("shadowed by {wd}, where {k} '{id}' resolves"));
        sh.insert(i);
    }
    sh
}
fn mark_beyond_cap(
    es: &mut [Entry],
    cap: usize,
    sh: &HashSet<usize>,
    sc: impl Fn(usize) -> bool,
    what: &str,
) -> HashSet<usize> {
    let mut live: Vec<_> = es
        .iter()
        .enumerate()
        .filter(|(i, _)| !sh.contains(i) && sc(*i))
        .filter_map(|(i, (_, id))| Some((id.clone()?, i)))
        .collect();
    live.sort();
    live.into_iter().skip(cap).map(|(id, i)| {
        es[i].0.status = Status::Err(format!("'{id}' is beyond the {cap}-file {what} and never loads: consolidate or delete files"));
        i
    }).collect()
}
const PROJECT_DIRS: &[(&str, &str)] = &[
    (".openmax", "tools"),
    (".openmax", "hooks"),
    (".openmax", "memory"),
    (".agents", "skills"),
    (".agents", "prompts"),
];
const GLOBAL_DIRS: &str = "tools|hooks|skills|prompts";
const CONFIG_EXTS: &str = "yaml|yml|json|ini|cfg|conf|txt|toml";
fn push_wrong_ext(out: &mut Vec<Finding>, dir: &Path, child: &str, lbl: &str) {
    let (ok, fmt) = match child {
        "tools" | "hooks" => (
            "toml|json|py|sh|bash|js|mjs",
            ".toml, .json, or @openmax script",
        ),
        "prompts" => ("md", ".md"),
        _ => return,
    };
    for (p, is_d, is_f) in dir_typed(dir) {
        if is_d {
            if name_str(&p).is_some_and(|n| !n.starts_with('.') && n != "__pycache__") {
                out.push(fwarn("path", p, format!("{lbl} is flat: subdirectories are not scanned; move files directly into {lbl}")));
            }
            continue;
        }
        let e = ext_str(&p);
        if is_f
            && !e.is_empty()
            && !has_tok(ok, e)
            && (has_tok(CONFIG_EXTS, e) || ok.split('|').any(|w| near(e, w)))
        {
            let m = format!("not read; {lbl} is read as {fmt} only");
            out.push(fwarn("path", p, m));
        }
    }
}
fn unread_paths(root: &Path, data: Option<&Path>) -> Vec<Finding> {
    let mut out = vec![];
    for par in [".openmax", ".agents"] {
        for (p, _, is_f) in dir_typed(&root.join(par)) {
            let Some(n) = name_str(&p).map(str::to_string) else {
                continue;
            };
            let ns = n.as_str();
            if is_f {
                let skip =
                    par == ".openmax" && matches!(ns, "permissions.toml" | "permissions.json");
                if !skip && matches!(ext_str(&p), "toml" | "md") {
                    out.push(fwarn("path", p, format!("nothing reads files directly in {par}/; run openmax --spec tools (or skills, prompts, hooks, permissions, memory) for where each surface lives")));
                }
            } else if PROJECT_DIRS.contains(&(par, ns)) {
                push_wrong_ext(&mut out, &p, ns, &format!("{par}/{ns}/"));
            } else if !dir_is_empty(&p) {
                let mv = PROJECT_DIRS
                    .iter()
                    .find(|(o, c)| *c == ns && *o != par)
                    .map(|(o, _)| format!("not read; {ns} live in {o}/{ns}/"));
                let ty = || {
                    PROJECT_DIRS
                        .iter()
                        .find(|(o, c)| {
                            *o == par && (near(c, ns) || (*c == "memory" && ns == "memories"))
                        })
                        .map(|(_, c)| format!("not read; did you mean {par}/{c}/"))
                };
                out.extend(mv.or_else(ty).map(|m| fwarn("path", p, m)));
            }
        }
    }
    for (p, is_d, _) in data.into_iter().flat_map(dir_typed) {
        let Some(n) = is_d.then(|| name_str(&p)).flatten() else {
            continue;
        };
        if has_tok(GLOBAL_DIRS, n) {
            push_wrong_ext(&mut out, &p, n, &format!("the global {n}/"));
        } else if !dir_is_empty(&p) {
            let hit = GLOBAL_DIRS.split('|').find(|c| near(c, n));
            out.extend(
                hit.map(|c| fwarn("path", p, format!("not read; did you mean the global {c}/"))),
            );
        }
    }
    out
}
pub(crate) fn is_ext_rel(rel: &str) -> bool {
    rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/")
}
pub(crate) fn rel_ext_path(raw: &str, root: &Path) -> Option<String> {
    let rel = Path::new(raw)
        .strip_prefix(root)
        .unwrap_or_else(|_| Path::new(raw))
        .to_string_lossy();
    let rel = rel.strip_prefix("./").unwrap_or(&rel);
    (rel.starts_with(".openmax/") || rel.starts_with(".agents/")).then(|| rel.into())
}
pub fn validate_written_paths(ps: &[String], r: &Path, d: &Path, m: ApprovalMode) -> Vec<String> {
    let tgts: Vec<_> = ps
        .iter()
        .filter_map(|p| rel_ext_path(p, r))
        .map(|x| (r.join(&x), x))
        .collect();
    if tgts.is_empty() {
        return vec![];
    }
    let (mut refs, mut out) = (HashSet::new(), vec![]);
    let fs = check_with(r, d, false, Some(m), Some(&mut refs));
    for (abs, rel) in &tgts {
        let before = out.len();
        for f in &fs {
            if matches!(f.status, Status::Ok(_)) {
                continue;
            }
            let hit = f.path == *abs
                || (f.path.is_dir()
                    && abs.starts_with(&f.path)
                    && matches!(f.kind, "path" | "memory"));
            if hit {
                out.push(format!("{rel}: {}", f.status.summary()));
            }
        }
        let um =
            out.len() == before && abs.is_file() && is_ext_rel(rel) && registry::is_script_ext(abs);
        if um
            && registry::read_script_if_marked(abs).is_none()
            && !refs.contains(abs)
            && !refs.contains(&crate::state::canonical_root(abs))
        {
            out.push(format!("{rel}: script has no '@openmax' header in first 32 lines (add `# @openmax {{...}}` or reference it from a manifest)"));
        }
    }
    out
}
fn agent_skills_name_issue(name: &str) -> Option<String> {
    let (len, bad_c) = (name.chars().count(), !is_slug_bytes(name));
    let mut why = vec![];
    for (b, m) in [
        (len == 0 || len > 64, "must be 1 to 64 characters"),
        (
            bad_c,
            "may hold only lowercase letters, digits, and hyphens",
        ),
        (
            name.starts_with('-') || name.ends_with('-'),
            "must not start or end with a hyphen",
        ),
        (name.contains("--"), "must not contain consecutive hyphens"),
    ] {
        if b {
            why.push(m);
        }
    }
    (!why.is_empty()).then(|| format!("skill name '{name}' is not a portable Agent Skills name ({}); Open Max loads it, but a standard skills consumer will not", why.join("; ")))
}
fn miscased_skill(d: &Path) -> Option<String> {
    rd(d).find_map(|e| {
        let s = e.file_name().to_string_lossy().into_owned();
        (s != "SKILL.md" && s.eq_ignore_ascii_case("SKILL.md")).then_some(s)
    })
}
fn dir_is_empty(d: &Path) -> bool {
    fs::read_dir(d).map_or(true, |mut r| r.next().is_none())
}
pub(crate) fn near(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (l, s) = if a.len() >= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    if a == b || l.len() - s.len() > 1 {
        return false;
    }
    let Some(i) = (0..s.len()).find(|&i| l[i] != s[i]) else {
        return true;
    };
    if l.len() > s.len() {
        return l[i + 1..] == s[i..];
    }
    l[i + 1..] == s[i + 1..]
        || (i + 1 < l.len() && l[i] == s[i + 1] && l[i + 1] == s[i] && l[i + 2..] == s[i + 2..])
}
fn read_ext_candidate(p: &Path) -> Option<Result<String, String>> {
    match registry::read_ext_bytes(p)? {
        Ok(b) => Some(String::from_utf8(b).map_err(|_| "not valid UTF-8".into())),
        Err(e) => (!registry::is_script_ext(p)).then(|| Err(format!("unreadable: {e}"))),
    }
}
pub(crate) fn sorted_dir_entries(d: &Path) -> Vec<PathBuf> {
    let mut ps: Vec<_> = rd(d).map(|e| e.path()).collect();
    ps.sort();
    ps
}
#[cfg(test)]
pub(crate) fn check_at(project_root: &Path, data_dir: &Path) -> Vec<Finding> {
    check(project_root, data_dir)
}
#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-doctor-{}", uuid::Uuid::new_v4()));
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

    fn write(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn tool_toml(name: &str) -> String {
        format!("name = \"{name}\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n")
    }

    fn local(root: &Path) -> Vec<Finding> {
        check_at(root, &root.join("test-data"))
            .into_iter()
            .filter(|f| f.path.starts_with(root))
            .collect()
    }

    fn find<'a>(findings: &'a [Finding], needle: &str) -> &'a Finding {
        findings
            .iter()
            .find(|f| f.path.to_string_lossy().contains(needle))
            .unwrap_or_else(|| panic!("no finding for {needle} in {findings:?}"))
    }

    fn has_warn(findings: &[Finding], needle: &str, text: &str) -> bool {
        findings.iter().any(|f| {
            f.path.to_string_lossy().contains(needle)
                && matches!(&f.status, Status::Warn(r) if r.contains(text))
        })
    }

    static EXAMPLE_RUNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn examples(root: &Path, data: &Path) -> Result<Vec<ExampleVerdict>, String> {
        let _serial = EXAMPLE_RUNS.lock().await;
        run_examples(root, data, |_| {}).await
    }

    fn verdict<'a>(results: &'a [ExampleVerdict], tool: &str) -> &'a ExampleVerdict {
        results
            .iter()
            .find(|v| v.tool == tool)
            .unwrap_or_else(|| panic!("no verdict for {tool}"))
    }

    #[test]
    fn global_data_dir_isolation_and_permissions_summary() {
        use crate::config::ApprovalMode;
        use crate::permissions::{PermissionDecision, Permissions};
        let base = TempDir::new();
        let (project, first, second) = (
            base.join("project"),
            base.join("first"),
            base.join("second"),
        );
        std::fs::create_dir_all(&project).unwrap();
        let hook = first.join("hooks/check.toml");
        write(
            hook.clone(),
            "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
        );
        write(
            first.join("permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        write(second.join("permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\n");

        let args = serde_json::json!({"command": "echo test"});
        for mode in [
            ApprovalMode::Auto,
            ApprovalMode::Ask,
            ApprovalMode::Readonly,
        ] {
            assert!(matches!(
                Permissions::discover_for_mode(&project, &first, mode).evaluate("bash", &args),
                PermissionDecision::Deny { .. }
            ));
        }
        assert!(matches!(
            Permissions::discover_for_mode(&project, &second, ApprovalMode::Auto)
                .evaluate("bash", &args),
            PermissionDecision::Allow
        ));
        let ask = Permissions::discover_for_mode(&project, &second, ApprovalMode::Ask);
        assert!(matches!(
            ask.evaluate("bash", &args),
            PermissionDecision::Default
        ));
        assert_eq!(ask.notices().len(), 1);

        let findings = check_at(&project, &second);
        assert!(findings.iter().any(|f| f.kind == "permissions"
            && matches!(&f.status, Status::Warn(w) if w.contains("ignored outside auto"))));

        assert!(
            !crate::hooks::Hooks::discover_for_mode(&project, &first, ApprovalMode::Auto)
                .is_empty()
        );
        assert!(
            crate::hooks::Hooks::discover_for_mode(&project, &second, ApprovalMode::Auto)
                .is_empty()
        );
        let (fp1, fp2) = (
            crate::hooks::hooks_fingerprint(&first, &project),
            crate::hooks::hooks_fingerprint(&second, &project),
        );
        write(
            hook.clone(),
            "event = \"pre_tool_use\"\ncommand = \"/bin/false\"\n",
        );
        assert_ne!(crate::hooks::hooks_fingerprint(&first, &project), fp1);
        assert_eq!(crate::hooks::hooks_fingerprint(&second, &project), fp2);
        assert!(check_at(&project, &first).iter().any(|f| f.path == hook));
        assert!(!check_at(&project, &second).iter().any(|f| f.path == hook));
    }

    #[test]
    fn caps_fail_closed_gates_and_warned_tool_ranking() {
        let (root, data) = (TempDir::new(), TempDir::new());
        for i in 0..=crate::hooks::MAX_HOOKS_PER_EVENT {
            write(
                root.join(format!(".openmax/hooks/gate-{i:03}.toml")),
                "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n",
            );
            write(
                root.join(format!(".openmax/hooks/obs-{i:03}.toml")),
                "event = \"post_tool_use\"\ncommand = \"/bin/sh\"\n",
            );
        }
        let findings = check_at(root.path(), data.path());
        let capped = format!("gate-{:03}.toml", crate::hooks::MAX_HOOKS_PER_EVENT);
        assert!(
            matches!(&find(&findings, &capped).status, Status::Err(r) if r.contains("never loads"))
        );
        assert!(findings
            .iter()
            .any(|f| matches!(&f.status, Status::Err(r) if r.contains("failing closed"))));
        assert!(
            has_warn(&findings, "gate-000.toml", "timeout_secs")
                && !has_warn(&findings, &capped, "timeout_secs")
        );

        let cap = crate::registry::MAX_EXTERNAL_TOOLS;
        for (extra, extra_capped) in [("zzz-ghost.toml", true), ("aaa-ghost.toml", false)] {
            let (r, d) = (TempDir::new(), TempDir::new());
            for i in 0..cap {
                write(
                    r.join(format!(".openmax/tools/tool-{i:03}.toml")),
                    &tool_toml(&format!("tool-{i:03}")),
                );
            }
            let name = extra.trim_end_matches(".toml");
            write(
                r.join(".openmax/tools").join(extra),
                &format!("name = \"{name}\"\ndescription = \"d\"\ncommand = \"./missing.sh\"\n"),
            );
            let f = check_at(r.path(), d.path());
            if extra_capped {
                assert!(
                    matches!(&find(&f, extra).status, Status::Err(s) if s.contains("never loads"))
                );
            } else {
                assert!(matches!(find(&f, extra).status, Status::Warn(_)));
                assert!(
                    matches!(&find(&f, &format!("tool-{:03}.toml", cap - 1)).status, Status::Err(s) if s.contains("never loads"))
                );
            }
        }

        let sr = TempDir::new();
        for i in 0..(crate::skills::MAX_SKILLS + 2) {
            write(
                sr.join(format!(".agents/skills/s{i:03}/SKILL.md")),
                &format!(
                    "---\nname: aaa-s-{i:03}\ndescription: {}\n---\nbody\n",
                    "d".repeat(120)
                ),
            );
        }
        let sf = local(sr.path());
        assert!(matches!(find(&sf, "s000/SKILL.md").status, Status::Ok(_)));
        assert!(matches!(find(&sf, "s025/SKILL.md").status, Status::Warn(_)));
        assert!(matches!(
            find(
                &sf,
                &format!("s{:03}/SKILL.md", crate::skills::MAX_SKILLS + 1)
            )
            .status,
            Status::Err(_)
        ));
    }

    #[test]
    fn validation_shadowing_and_damaged_index_repair() {
        let (root, data) = (TempDir::new(), TempDir::new());
        assert!(local(root.path()).is_empty());
        write(root.join(".openmax/tools/good.toml"), &tool_toml("deploy"));
        write(root.join(".openmax/tools/broken.toml"), "name = [not toml");
        write(root.join(".openmax/tools/shadow.toml"), &tool_toml("bash"));
        write(
            root.join(".agents/prompts/half-open.md"),
            "---\ndescription: fix\nBody.\n",
        );
        write(
            root.join(".openmax/hooks/bad-event.toml"),
            "event = \"on_fire\"\ncommand = \"/bin/sh\"\n",
        );
        write(
            root.join(".openmax/hooks/bad-mr.toml"),
            "event = \"turn_end\"\ncommand = \"/bin/echo\"\nmax_refusals = 3\n",
        );
        write(root.join(".openmax/permissions.toml"), "[[rule]]\n");
        write(data.join("settings.json"), "{ broken");
        let f = check_at(root.path(), data.path());
        assert!(has_errors(&f));
        assert!(matches!(find(&f, "good.toml").status, Status::Ok(_)));
        for bad in [
            "broken.toml",
            "shadow.toml",
            "half-open.md",
            "bad-event.toml",
            "bad-mr.toml",
            "permissions.toml",
            "settings.json",
        ] {
            assert!(matches!(find(&f, bad).status, Status::Err(_)), "{bad}");
        }

        // mark_shadowed: hooks keep first (even when shadowed is Err); tools keep last.
        let mk = |k: &'static str, p: &str, s: Status, id: &str| {
            (
                Finding {
                    kind: k,
                    path: PathBuf::from(p),
                    status: s,
                },
                Some(id.to_string()),
            )
        };
        let mut hooks = vec![
            mk("hook", "/p/g.toml", Status::Ok("ok".into()), "g"),
            mk("hook", "/h/g.toml", Status::Err("bad".into()), "g"),
        ];
        mark_shadowed(&mut hooks, true, &|p: &Path| p.to_path_buf());
        assert!(
            matches!(hooks[0].0.status, Status::Ok(_))
                && matches!(hooks[1].0.status, Status::Warn(_))
        );
        let mut tools = vec![
            mk("tool", "/h/d.toml", Status::Ok("ok".into()), "d"),
            mk("tool", "/p/d.toml", Status::Ok("ok".into()), "d"),
        ];
        mark_shadowed(&mut tools, false, &|p: &Path| p.to_path_buf());
        assert!(
            matches!(tools[0].0.status, Status::Warn(_))
                && matches!(tools[1].0.status, Status::Ok(_))
        );

        // Damaged index repair uses mv -n, never clobbers an intervening backup, exits nonzero if skipped.
        let index = data.join("sessions/index.json");
        write(index.clone(), "[{");
        let cmd = || {
            let f = check_at(root.path(), data.path());
            let Status::Err(r) = &find(&f, "index.json").status else {
                panic!()
            };
            r.split_once("move it aside to start a new index: ")
                .unwrap()
                .1
                .to_string()
        };
        let stale = cmd();
        let taken = data.join("sessions/index.json.damaged");
        write(taken.clone(), "keep");
        assert!(!std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&stale)
            .status()
            .unwrap()
            .success());
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "keep");
        assert!(std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd())
            .status()
            .unwrap()
            .success());
        assert!(
            !index.exists()
                && std::fs::read_to_string(data.join("sessions/index.json.damaged-2")).unwrap()
                    == "[{"
        );
    }

    #[tokio::test]
    async fn run_examples_security_trust_policy_and_recursion() {
        let (root, data) = (TempDir::new(), TempDir::new());
        let touched = root.join("side-effect");
        write(root.join(".openmax/tools/writer.toml"), &format!("name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\nmutating = true\n[example]\n", touched.display()));

        let refusal = examples(root.path(), data.path()).await.unwrap_err();
        assert!(
            refusal.contains("not trusted")
                && refusal.contains(&format!(
                    "`cd {} && openmax --trust-project`",
                    shell_quote(root.path())
                ))
        );
        assert!(!touched.exists());

        crate::trust::trust_project(data.path(), root.path()).unwrap();
        for perm in [
            "[[rules]]\neffect = \"deny\"\ntool = \"writer\"\n",
            "not toml [[[\n",
            "[[rules]]\neffect = \"ask\"\ntool = \"writer\"\n",
        ] {
            write(root.join(".openmax/permissions.toml"), perm);
            assert!(
                verdict(&examples(root.path(), data.path()).await.unwrap(), "writer")
                    .result
                    .is_err()
            );
        }
        std::fs::remove_file(root.join(".openmax/permissions.toml")).unwrap();

        crate::trust::set_approval_mode(
            data.path(),
            root.path(),
            crate::config::ApprovalMode::Readonly,
        )
        .unwrap();
        assert!(
            verdict(&examples(root.path(), data.path()).await.unwrap(), "writer")
                .result
                .is_err()
        );

        crate::trust::set_approval_mode(
            data.path(),
            root.path(),
            crate::config::ApprovalMode::Auto,
        )
        .unwrap();
        write(
            root.join(".openmax/hooks/deny.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exit 2\"]\n",
        );
        assert!(
            verdict(&examples(root.path(), data.path()).await.unwrap(), "writer")
                .result
                .is_err()
        );
        std::fs::remove_file(root.join(".openmax/hooks/deny.toml")).unwrap();

        let canon = std::fs::canonicalize(root.path())
            .unwrap()
            .display()
            .to_string();
        {
            let _serial = EXAMPLE_RUNS.lock().await;
            assert!(
                run_examples_within(root.path(), data.path(), &canon, |_| {})
                    .await
                    .is_err()
            );
        }
        assert!(!touched.exists());

        write(root.join(".openmax/tools/echoer.toml"), "name = \"echoer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat\"]\n[example]\nexpect_regex = \"hello\"\n[example.args]\nmsg = \"hello\"\n");
        write(root.join(".openmax/tools/failer.toml"), "name = \"failer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo ERR >&2; exit 3\"]\n[example]\n");
        write(root.join(".openmax/tools/misser.toml"), "name = \"misser\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo actual\"]\n[example]\nexpect_regex = \"WANTED\"\n");
        let results = examples(root.path(), data.path()).await.unwrap();
        assert!(
            touched.exists()
                && verdict(&results, "writer").result.is_ok()
                && verdict(&results, "echoer").result.is_ok()
        );
        assert!(
            verdict(&results, "failer").result.is_err()
                && verdict(&results, "misser").result.is_err()
        );

        // Invalid regex fails parse; huge pattern reports single-line size-limit error at run.
        assert!(crate::registry::parse_tool_file_from_text_for_tests("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n[example]\nexpect_regex = \"(\"\n").is_err());
        let big = crate::registry::parse_tool_file_from_text_for_tests("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n[example]\nexpect_regex = 'a{400000}'\n").unwrap();
        let crate::registry::ToolKind::External(tool) = big.kind else {
            panic!()
        };
        let err = example_verdict(
            &crate::tools::ToolOutcome::ok("aaaa".into()),
            tool.example.as_ref().unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("size limit") && !err.contains('\n'));
    }

    #[test]
    fn apex_v10_doctor_validates_json_tools_and_wildcard_permissions() {
        let root = TempDir::new();
        let data = TempDir::new();
        write(
            root.join(".openmax/tools/hello.json"),
            r#"{"name":"hello","description":"say hi","command":"/bin/sh","args":["-c","echo hi"],"timeout_secs":9999}"#,
        );
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntools = [\"*\", \"hello\"]\n\n[[rules]]\neffect = \"deny\"\ntool = \"typo_tool\"\n",
        );
        write(
            root.join(".openmax/hooks/star.toml"),
            "event = \"pre_tool_use\"\ntool = \"*\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"true\"]\n",
        );
        let fs = check(root.path(), data.path());
        let msgs: Vec<String> = fs.iter().map(|f| format!("{:?}", f.status)).collect();
        assert!(
            !msgs.iter().any(|m| m.contains("not read;")),
            "json tool must not warn wrong ext: {msgs:?}"
        );
        assert!(
            !msgs
                .iter()
                .any(|m| m.contains("no tool named '*'") && m.contains("rule 1")),
            "wildcard in permissions must not warn: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("no tool named 'typo_tool'")
                    && m.contains("rule 2 never matches")),
            "rule index must be 2, not 3: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("Ok(\"2 rules\")")),
            "must report true 2 rules, not 3: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("no tool named '*'") && m.contains("this hook never runs")),
            "wildcard in hook must warn: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("timeout_secs = 9999")),
            "clamped timeout in json tool must warn: {msgs:?}"
        );
        write(root.join(".openmax/tools/a.toml"), "name = \"same\"\ndescription = \"toml\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo t\"]\n");
        write(
            root.join(".openmax/tools/z.json"),
            r#"{"name":"same","description":"json","command":"/bin/sh","args":["-c","echo j"]}"#,
        );
        let fs2 = check(root.path(), data.path());
        assert!(
            fs2.iter().any(|f| f.path.ends_with("z.json")
                && matches!(&f.status, Status::Warn(w) if w.contains("a.toml"))),
            "{fs2:?}"
        );
    }

    #[test]
    fn self_ext_100x_doctor_diagnostics_and_single_pass_speed() {
        let (root, data) = (TempDir::new(), TempDir::new());
        write(
            root.join(".openmax/tools/nested/tool.toml"),
            &tool_toml("nested"),
        );
        write(
            root.join(".openmax/hooks/nested/hk.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/true\"\n",
        );
        write(root.join(".agents/prompts/nested/p.md"), "Body\n");
        write(root.join(".openmax/tools/__pycache__/cached.pyc"), "bin");
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        write(
            root.join(".openmax/permissions.json"),
            r#"{"rules":[{"effect":"allow","tool":"bash"}]}"#,
        );
        write(
            root.join(".openmax/hooks/wild.toml"),
            "event = \"pre_tool_use\"\ntool = \"*\"\ncommand = \"/bin/true\"\n",
        );

        let fs = check(root.path(), data.path());
        assert!(
            has_warn(
                &fs,
                ".openmax/tools/nested",
                "subdirectories are not scanned"
            ),
            "{fs:?}"
        );
        assert!(
            has_warn(
                &fs,
                ".openmax/hooks/nested",
                "subdirectories are not scanned"
            ),
            "{fs:?}"
        );
        assert!(
            has_warn(
                &fs,
                ".agents/prompts/nested",
                "subdirectories are not scanned"
            ),
            "{fs:?}"
        );
        assert!(
            !fs.iter()
                .any(|f| f.path.to_string_lossy().contains("__pycache__")),
            "__pycache__ must not warn: {fs:?}"
        );
        assert!(has_warn(&fs, "permissions.json", "shadowed by"), "{fs:?}");
        assert!(
            has_warn(&fs, "wild.toml", "(omit tool/tools to match all tools)"),
            "{fs:?}"
        );

        // Single-pass benchmark: 105 extensions + 240 KiB unmarked helper script.
        let (broot, bdata) = (TempDir::new(), TempDir::new());
        for i in 0..40 {
            write(
                broot.join(format!(".openmax/tools/t-{i:03}.toml")),
                &format!("name = \"t-{i:03}\"\ndescription = \"tool {i}\"\ncommand = \"sh\"\n"),
            );
        }
        for i in 0..35 {
            write(
                broot.join(format!(".agents/skills/s-{i:03}/SKILL.md")),
                &format!("---\nname: s-{i:03}\ndescription: skill {i}\n---\nBody\n"),
            );
        }
        for i in 0..30 {
            write(
                broot.join(format!(".openmax/hooks/h-{i:03}.toml")),
                "event = \"post_tool_use\"\ncommand = \"sh\"\n",
            );
        }
        write(
            broot.join(".openmax/tools/vendor_lib.py"),
            &"x = 1\n".repeat(40_000),
        );
        let _ = check(broot.path(), bdata.path()); // warm OS dcache
        let t0 = std::time::Instant::now();
        let bf = check(broot.path(), bdata.path());
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[bench 100x] doctor::check on 105 extensions + 240KB unmarked helper: {ms:.2} ms ({} findings)", bf.len());
        assert!(bf.len() >= 105);
    }
}
