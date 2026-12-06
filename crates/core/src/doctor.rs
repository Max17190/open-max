use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use crate::config::{self, ApprovalMode, Settings};
use crate::hooks::{self, HookEvent};
use crate::notes::has_tok;
use crate::providers::{self, WireApi};
use crate::registry::{self, ToolKind};
use crate::text::one_line;
use crate::{memory, permissions, prompt, sessions, skills, templates, tools, trust};
#[derive(Debug)]
pub enum Status { Ok(String), Warn(String), Err(String) }
impl Status {
    pub fn summary(&self) -> &str { match self { Self::Ok(s) | Self::Warn(s) | Self::Err(s) => s } }
    pub fn as_str(&self) -> &'static str { match self { Self::Ok(_) => "ok", Self::Warn(_) => "warn", Self::Err(_) => "err" } }
}
#[derive(Debug)]
pub struct Finding { pub kind: &'static str, pub path: PathBuf, pub status: Status }
fn fnd(kind: &'static str, path: PathBuf, status: Status) -> Finding { Finding { kind, path, status } }
fn fwarn(kind: &'static str, path: PathBuf, m: impl Into<String>) -> Finding { fnd(kind, path, Status::Warn(m.into())) }
fn ferr(kind: &'static str, path: PathBuf, m: impl Into<String>) -> Finding { fnd(kind, path, Status::Err(m.into())) }
pub fn has_errors(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Err(_))) }
pub fn has_warnings(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Warn(_))) }
const MEMORY_NOT_INDEXED: &str = "faded from the index";
pub fn default_report(findings: &[Finding]) -> (Vec<&Finding>, Option<String>) {
    let flagged: HashSet<_> = findings.iter().filter(|f| !matches!(f.status, Status::Ok(_))).map(|f| f.path.as_path()).collect();
    let (mut rows, mut counted, mut not_idx) = (Vec::new(), Vec::<(&str, Vec<&Path>)>::new(), 0usize);
    for f in findings {
        if !matches!(f.status, Status::Ok(_)) || f.kind == "hook" || flagged.contains(f.path.as_path()) { rows.push(f); continue; }
        not_idx += usize::from(f.kind == "memory" && f.status.summary().contains(MEMORY_NOT_INDEXED));
        match counted.iter_mut().find(|(k, _)| *k == f.kind) {
            Some((_, ps)) => if !ps.contains(&f.path.as_path()) { ps.push(&f.path); }
            None => counted.push((f.kind, vec![&f.path])),
        }
    }
    if counted.is_empty() { return (rows, None); }
    let tail = if not_idx > 0 { format!(" ({not_idx} not in the index)") } else { String::new() };
    let counts: Vec<String> = counted.into_iter().map(|(k, ps)| match (k, ps.len()) {
        ("memory", 1) => format!("1 memory{tail}"),
        ("memory", n) => format!("{n} memories{tail}"),
        (k, n) => format!("{n} {k}{}{}", if k.ends_with('s') { " file" } else { "" }, if n == 1 { "" } else { "s" }),
    }).collect();
    (rows, Some(format!("ok: {} (openmax --check --all lists them)", counts.join(", "))))
}
pub fn report_path(path: &Path, root: &Path) -> PathBuf {
    let Ok(r) = path.strip_prefix(root) else { return path.to_path_buf() };
    if root.parent().is_none() || r.as_os_str().is_empty() { return path.to_path_buf(); }
    if r.to_string_lossy().starts_with('-') { Path::new(".").join(r) } else { r.to_path_buf() }
}
pub fn check(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, false, None, None) }
pub fn check_for_report(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, true, None, None) }
type Entry = (Finding, Option<String>);
fn record_refs(refs: &mut Option<&mut HashSet<PathBuf>>, root: &Path, cmd: &str, args: &[String]) {
    let Some(set) = refs.as_deref_mut() else { return };
    for raw in std::iter::once(cmd).chain(args.iter().map(String::as_str)) {
        if raw.is_empty() || raw.starts_with('-') { continue; }
        let p = root.join(raw);
        if let Ok(c) = fs::canonicalize(&p) { set.insert(c); }
        set.insert(p);
    }
}
fn ext_candidates(dirs: &[PathBuf], rev_rank: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        let mut ps: Vec<PathBuf> = rd.flatten().filter_map(|e| {
            let p = e.path();
            if !registry::is_tool_candidate(&p) { return None; }
            let is_file = e.file_type().ok().map_or_else(|| p.is_file(), |ft| ft.is_file() || (ft.is_symlink() && p.is_file()));
            is_file.then_some(p)
        }).collect();
        ps.sort();
        ps.sort_by_key(|p| if rev_rank { 2 - hooks::hook_ext_rank(p) } else { hooks::hook_ext_rank(p) });
        out.extend(ps);
    }
    out
}
struct PathCache {
    dirs: Vec<PathBuf>,
    found: HashMap<String, bool>,
}
impl PathCache {
    fn new() -> Self {
        let dirs = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        Self { dirs, found: HashMap::new() }
    }
    fn has_cmd(&mut self, cmd: &str) -> bool {
        if let Some(&hit) = self.found.get(cmd) { return hit; }
        let ok = self.dirs.iter().any(|d| d.join(cmd).is_file());
        self.found.insert(cmd.to_string(), ok);
        ok
    }
    fn missing_command(&mut self, command: &str, root: &Path) -> Option<(String, String)> {
        let cmd = command.trim();
        if cmd.is_empty() { return None; }
        let shown = one_line(cmd);
        if cmd.contains('/') {
            let path = root.join(cmd);
            if !path.is_file() { return Some(("create it".into(), format!("command '{shown}' does not exist from the project root"))); }
            if !fs::metadata(&path).is_ok_and(|m| registry::is_exec(&m)) {
                return Some((format!("run `chmod +x {}`", shell_quote(Path::new(cmd))), format!("command '{shown}' exists but is not executable")));
            }
            return None;
        }
        (!self.has_cmd(cmd)).then(|| ("install it".into(), format!("command '{shown}' is not on PATH")))
    }
    fn missing_target(&mut self, command: &str, args: &[String], root: &Path) -> Option<(String, String)> {
        self.missing_command(command, root).or_else(|| {
            let s = hooks::missing_interpreter_script_in(command, args, root, &self.dirs)?;
            Some(("create it".into(), format!("command '{}' runs '{}', which does not exist from the project root", one_line(command.trim()), one_line(s))))
        })
    }
}
fn check_with(root: &Path, data: &Path, for_report: bool, mode_ov: Option<ApprovalMode>, mut refs: Option<&mut HashSet<PathBuf>>) -> Vec<Finding> {
    let shown = |p: &Path| if for_report { report_path(p, root) } else { p.to_path_buf() };
    let mut findings = Vec::new();
    let mut pcache = PathCache::new();
    let mode = mode_ov.unwrap_or_else(|| {
        let def = config::load(data).map_or(ApprovalMode::Ask, |s| s.approval_mode);
        trust::approval_mode(data, root, def).unwrap_or_else(|r| { findings.push(ferr("trust", data.join("trust.json"), r)); ApprovalMode::Ask })
    });
    let (mut tf, mut tmeta, mut tclamps) = (Vec::<Entry>::new(), Vec::new(), Vec::new());
    for path in ext_candidates(&registry::external_tool_dirs(data, root), true) {
        let Some(read) = read_ext_candidate(&path) else { continue };
        let mut id = None;
        let st = match read.and_then(|t| registry::parse_tool_source_with_meta(&path, &t)) {
            Ok((s, _, _)) if tools::TOOL_NAMES.contains(&s.name.as_str()) => Status::Err(format!("'{}' shadows a built-in tool and is ignored", s.name)),
            Ok((s, raw_d, raw_to)) => {
                id = Some(s.name.clone());
                tmeta.push((s.name.clone(), path.clone()));
                let i = tf.len();
                tclamps.extend(clamped_num(raw_to, "timeout_secs", "tool", registry::MIN_TIMEOUT_SECS, registry::MAX_TIMEOUT_SECS).into_iter().chain(desc_issue(raw_d.as_deref(), &s.name, 0)).map(|r| (i, r)));
                let miss = match &s.kind {
                    ToolKind::External(e) => {
                        if registry::is_tool_manifest(&path) { record_refs(&mut refs, root, &e.command, &e.args); }
                        pcache.missing_target(&e.command, &e.args, root)
                    }
                    ToolKind::Builtin => None,
                };
                match miss {
                    Some((_, r)) => Status::Warn(r),
                    None if mode == ApprovalMode::Readonly && s.mutating => Status::Warn(format!("tool '{}' is mutating and disabled in readonly", s.name)),
                    None => Status::Ok(format!("tool '{}'", s.name)),
                }
            }
            Err(r) => Status::Err(r),
        };
        tf.push((fnd("tool", path, st), id));
    }
    let tshad = mark_shadowed(&mut tf, false, &shown);
    let tcap = mark_beyond_cap(&mut tf, registry::MAX_EXTERNAL_TOOLS, &tshad, |_| true, "tool cap");
    let mut known: Vec<String> = tools::TOOL_NAMES.iter().map(|s| (*s).into()).collect();
    for (f, id) in &tf { if !matches!(f.status, Status::Err(_)) { known.extend(id.clone()); } }
    let tex: Vec<_> = tclamps.into_iter().filter(|(i, _)| !tshad.contains(i) && !tcap.contains(i)).map(|(i, r)| fwarn("tool", tf[i].0.path.clone(), r)).collect();
    findings.extend(tf.into_iter().map(|(f, _)| f).chain(tex));
    let (mut sf, mut smeta, mut snotes, mut sk_by_name) = (Vec::<Entry>::new(), Vec::new(), Vec::new(), HashMap::<String, skills::SkillSpec>::new());
    for dir in skills::skill_dirs(data, root) {
        for e in sorted_dir_entries(&dir) {
            if e.is_file() {
                if !e.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                    findings.push(fwarn("path", e, "a skill is a directory holding a SKILL.md, so this file is not read"));
                }
                continue;
            }
            let path = e.join("SKILL.md");
            if !path.is_file() {
                if !dir_is_empty(&e) {
                    let msg = miscased_skill_file(&e)
                        .map(|f| format!("no skill loads from here: SKILL.md is not spelled exactly, but {} is", f.file_name().unwrap_or_default().to_string_lossy()))
                        .or_else(|| find_in_dir(&e, |p| p.file_name().is_some_and(|n| n == "SKILL.md")).map(|d| format!("no skill loads from here: a skill's SKILL.md sits at the top of its directory, but the only one is deeper, at {}", d.display())))
                        .unwrap_or_else(|| "no skill loads from here: SKILL.md is not spelled exactly".into());
                    findings.push(fwarn("path", e, msg));
                }
                continue;
            }
            let mut id = None;
            let st = match registry::read_utf8_text(&path).and_then(|t| skills::parse_skill_source(&path, &t).map(|s| (t, s))) {
                Ok((text, s)) => {
                    id = Some(s.name.clone());
                    smeta.push((s.name.clone(), path.clone()));
                    let i = sf.len();
                    snotes.extend(desc_issue(skills::raw_description(&text).as_deref(), &s.name, 1).into_iter().chain(agent_skills_name_issue(&s.name)).map(|r| (i, r)));
                    if let Some(found) = miscased_skill_file(&e) {
                        let f = found.file_name().unwrap_or_default().to_string_lossy();
                        let exact = fs::read_dir(&e).ok().is_some_and(|rd| rd.flatten().any(|x| x.file_name() == "SKILL.md"));
                        let m = if exact { format!("'{}' also holds {f}, which is never read and collides with SKILL.md on a case-folding filesystem; keep exactly one", s.name) }
                            else { format!("'{}' loads from {f} because this filesystem folds case; a case-sensitive checkout drops the skill silently, so rename it SKILL.md", s.name) };
                        snotes.push((i, m));
                    }
                    let label = format!("skill '{}'", s.name);
                    sk_by_name.insert(s.name.clone(), s);
                    Status::Ok(label)
                }
                Err(r) => Status::Err(r),
            };
            sf.push((fnd("skill", path, st), id));
        }
    }
    let sshad = mark_shadowed(&mut sf, false, &shown);
    mark_beyond_cap(&mut sf, skills::MAX_SKILLS, &sshad, |_| true, "skill cap");
    let mut sk_live: Vec<_> = sk_by_name.into_values().collect();
    sk_live.sort_by(|a, b| a.name.cmp(&b.name));
    sk_live.truncate(skills::MAX_SKILLS);
    for (name, c) in prompt::skill_index_costs(root, &sk_live) {
        if c != 0 { continue; }
        for (f, id) in &mut sf {
            if id.as_deref() == Some(name.as_str()) && matches!(f.status, Status::Ok(_)) {
                f.status = Status::Warn(format!("'{name}' parses but is not in the frozen skills index: the {}-byte index budget fills before it, so the model cannot see or invoke it; shorten earlier descriptions or delete skills", prompt::MAX_SKILLS_BYTES));
            }
        }
    }
    for (i, r) in snotes { if matches!(sf[i].0.status, Status::Ok(_)) { sf[i].0.status = Status::Warn(r); } }
    findings.extend(sf.into_iter().map(|(f, _)| f));
    let (mut tplf, mut tplnotes) = (Vec::<Entry>::new(), Vec::new());
    for dir in templates::template_dirs(data, root) {
        for path in sorted_dir_entries(&dir) {
            if !path.is_file() || registry::ext_str(&path) != "md" { continue; }
            let mut id = None;
            let st = match registry::read_utf8_text(&path).and_then(|t| templates::parse_template_source(&path, &t).map(|v| (t, v))) {
                Ok((text, t)) => {
                    id = Some(t.name.clone());
                    let pfx = format!("/{}", t.name);
                    if let Some(r) = desc_issue(templates::raw_description(&text).as_deref(), &pfx, 2) { tplnotes.push((tplf.len(), r)); }
                    Status::Ok(format!("template /{}", t.name))
                }
                Err(r) => Status::Err(r),
            };
            tplf.push((fnd("template", path, st), id));
        }
    }
    mark_shadowed(&mut tplf, false, &shown);
    for (i, r) in tplnotes { if matches!(tplf[i].0.status, Status::Ok(_)) { tplf[i].0.status = Status::Warn(r); } }
    findings.extend(tplf.into_iter().map(|(f, _)| f));
    let (mut hf, mut hev, mut hex, mut hcl, mut hparsed) = (Vec::<Entry>::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for path in ext_candidates(&hooks::hook_dirs(data, root), false) {
        let Some(read) = read_ext_candidate(&path) else { continue };
        let id = registry::stem_str(&path).map(str::to_string);
        let st = match read.and_then(|t| hooks::parse_hook_source_with_meta(&path, &t)) {
            Ok((h, raw_to, raw_mr)) => {
                for f in h.tool_filters() {
                    if let Some(r) = unknown_tool_reason(f, &known, &path, root, "this hook never runs", false) { hex.push(fwarn("hook", path.clone(), r)); }
                }
                let (i, mt) = (hf.len(), hooks::max_timeout_secs(h.event, h.blocking));
                if let Some(mut r) = clamped_num(raw_to, "timeout_secs", "hook", hooks::MIN_TIMEOUT_SECS, mt) {
                    if h.gates() { r.push_str("; a gate that times out blocks"); }
                    else if h.event == HookEvent::TurnEnd { r.push_str(&format!("; with `blocking = true`, a completion gate may set up to {}", tools::BASH_MAX_TIMEOUT_SECS)); }
                    hcl.push((i, r));
                }
                if let Some(r) = clamped_num(raw_mr, "max_refusals", "gate's max_refusals", 1, hooks::MAX_TURN_END_CONTINUATIONS as u64) { hcl.push((i, r)); }
                hev.push(Some(h.event.as_str()));
                let st = if h.is_declarative() { Status::Ok(format!("declarative hook on {}", h.event.as_str())) }
                else {
                    if registry::is_tool_manifest(&path) { record_refs(&mut refs, root, &h.command, &h.args); }
                    match pcache.missing_target(&h.command, &h.args, root) {
                        Some((rep, r)) => Status::Warn(format!("{r}; {rep}")),
                        None if h.event == HookEvent::TurnEnd && !h.blocking => Status::Ok("hook on turn_end (observer: exit status is ignored; `blocking = true` gates completion)".into()),
                        None => Status::Ok(format!("hook on {}", hooks::shape_name(h.event.as_str(), h.blocking))),
                    }
                };
                hparsed.push((path.clone(), Ok(h)));
                st
            }
            Err(r) => {
                hev.push(None);
                hparsed.push((path.clone(), Err(r.clone())));
                Status::Err(r)
            }
        };
        hf.push((fnd("hook", path, st), id));
    }
    let hshad = mark_shadowed(&mut hf, true, &shown);
    let mut hcap = HashSet::new();
    for e in HookEvent::ALL {
        let (ev, lbl) = (e.as_str(), format!("{} hook cap", e.as_str()));
        hcap.extend(mark_beyond_cap(&mut hf, hooks::MAX_HOOKS_PER_EVENT, &hshad, |i| hev.get(i).copied().flatten() == Some(ev), &lbl));
    }
    if let Some(r) = hooks::Hooks::from_parsed(hparsed).fail_closed_reason() { hex.push(ferr("hook", root.join(".openmax/hooks"), r)); }
    for (i, r) in hcl { if !hshad.contains(&i) && !hcap.contains(&i) { hex.push(fwarn("hook", hf[i].0.path.clone(), r)); } }
    findings.extend(hf.into_iter().map(|(f, _)| f).chain(hex));
    for path in permissions::permission_files(data, root) {
        let Some(res) = permissions::check_file_for_mode(&path, data, mode) else { continue };
        match res {
            Ok((rtools, ign)) => {
                for (i, ts) in rtools.iter().enumerate() {
                    let cons = format!("rule {} never matches", i + 1);
                    for t in ts { if let Some(r) = unknown_tool_reason(t, &known, &path, root, &cons, true) { findings.push(fwarn("permissions", path.clone(), r)); } }
                }
                let mut tail = String::new();
                if let Some((reason, d)) = ign {
                    let pfx = format!("{}: ", path.display());
                    let msg = if for_report { reason.strip_prefix(&pfx).unwrap_or(&reason).into() } else { reason };
                    findings.push(fwarn("permissions", path.clone(), msg));
                    if d > 0 { tail = format!(", {d} global allow(s) ignored outside auto"); }
                }
                findings.push(fnd("permissions", path, Status::Ok(format!("{} rules{tail}", rtools.len()))));
            }
            Err(r) => findings.push(ferr("permissions", path, r)),
        }
    }
    for dir in [root.join(".openmax"), data.to_path_buf()] {
        let (toml_p, json_p) = (dir.join("permissions.toml"), dir.join("permissions.json"));
        if fs::symlink_metadata(&toml_p).is_ok() && fs::symlink_metadata(&json_p).is_ok() {
            findings.push(fwarn("permissions", json_p, format!("shadowed by {}, which takes precedence over permissions.json in the same directory", shown(&toml_p).display())));
        }
    }
    if mode_ov.is_some() {
        findings.extend(memory_findings(root).into_iter().chain(unread_paths(root, None)));
        return findings;
    }
    let ppath = providers::providers_path(data);
    if let Some(res) = providers::check_file(&ppath) {
        match res {
            Ok((n, uks)) => {
                for r in uks { findings.push(fwarn("providers", ppath.clone(), r)); }
                findings.push(fnd("providers", ppath, Status::Ok(format!("{n} providers"))));
            }
            Err(r) => findings.push(ferr("providers", ppath, r)),
        }
    }
    let spath = config::settings_path(data);
    if spath.exists() {
        let st = match config::load(data) {
            Err(r) => Status::Err(format!("{r}; the next launch will refuse to start (exit 2) until this parses")),
            Ok(s) => match providers::resolve(&s, data) {
                Err(r) => Status::Warn(format!("parses, but every turn will refuse until this resolves: {}; read at launch, not hot (openmax --spec settings)", r.to_string().lines().next().unwrap_or_default().trim_end_matches('.'))),
                Ok(ep) => {
                    let def = Settings::default().max_tokens;
                    let ent = ep.provider.as_ref().and_then(|p| providers::load_providers(data).remove(p)).and_then(|p| p.models.into_iter().find(|m| m.id == ep.model)?.max_tokens);
                    let from = if s.max_tokens != def { "settings" } else if ent.is_some_and(|e| e <= ep.max_tokens) { "the model entry" } else if ep.chatgpt.is_some() { "the default, a local reserve on this route" } else if ep.wire_api == WireApi::ChatCompletions || ent.is_some() { "the default" } else { "" };
                    let src = if ent.is_some() { "the model entry" } else if ep.reports_cuts && ep.reply_ceiling > 4 * def { "a quarter of the window" } else { "four times the default" };
                    let up = if ep.reply_ceiling > ep.max_tokens { format!(", raised up to {} ({src}) while replies are cut in a row", ep.reply_ceiling) } else { String::new() };
                    let via = ep.provider.as_deref().unwrap_or("base_url");
                    let row = format!("model {} via {via}, {}-token window, reply limit max_tokens = {}", ep.model, ep.context_tokens, ep.max_tokens);
                    if !from.is_empty() { Status::Ok(format!("{row} from {from}{up}; read at launch, not hot (openmax --spec settings)")) }
                    else { Status::Warn(format!("{row}, the default{up}: a reply longer than the limit, its reasoning included, is cut, and once the limit can grow no further, four more cuts in a row before any tool call end the turn; set max_tokens on the model's providers.json entry to its documented output maximum, the most a reply may be raised to (4096 counts as chosen only on the entry, since every settings save writes 4096 when it is unset); read at launch, not hot (openmax --spec settings)")) }
                }
            },
        };
        findings.push(fnd("settings", spath, st));
    }
    if let Some((path, reason)) = sessions::index_damage(data) {
        let ext = |n| if n == 1 { "json.damaged".into() } else { format!("json.damaged-{n}") };
        let aside = (1..).map(|n| path.with_extension(ext(n))).find(|p| fs::symlink_metadata(p).is_err()).unwrap();
        let idx = shell_quote(&path);
        findings.push(ferr("sessions", path, format!("{reason}; close every openmax, then move it aside to start a new index: mv -n {idx} {} && test ! -e {idx} || {{ echo 'the index was not moved; run openmax --check again'; false; }}", shell_quote(&aside))));
    }
    findings.extend(memory_findings(root));
    findings.extend(unread_paths(root, Some(data)));
    findings.extend(hygiene_findings(root, data, &tmeta, &smeta));
    if findings.iter().any(|f| !matches!(f.status, Status::Ok(_))) && trust::is_trusted(data, root) == Ok(false) {
        let m = format!("this project is not trusted, so these rows were graded in {} mode, the settings default; `{}` trusts it in auto mode", mode.as_str(), trust_command(root));
        findings.insert(0, fwarn("trust", root.to_path_buf(), m));
    }
    findings
}
pub fn shell_quote(path: &Path) -> String { format!("'{}'", path.to_string_lossy().replace('\'', "'\\''")) }
pub fn trust_command(project: &Path) -> String { format!("cd {} && openmax --trust-project", shell_quote(project)) }
fn find_in_dir(dir: &Path, pred: fn(&Path) -> bool) -> Option<PathBuf> {
    for p in fs::read_dir(dir).ok()?.flatten().map(|e| e.path()) {
        let Some(name) = registry::name_str(&p).filter(|n| !n.starts_with('.')) else { continue };
        if p.is_dir() { if let Some(f) = find_in_dir(&p, pred) { return Some(PathBuf::from(name).join(f)); } }
        else if pred(&p) { return Some(PathBuf::from(name)); }
    }
    None
}
fn memory_findings(project_root: &Path) -> Vec<Finding> {
    let (mut out, dir) = (Vec::new(), project_root.join(memory::MEMORY_DIR));
    let Some((root, target)) = memory::project_memory_dir(project_root) else {
        if dir.is_dir() { out.push(fwarn("memory", dir, "memory directory must resolve inside the project")); }
        return out;
    };
    let Ok(rd) = fs::read_dir(target) else { return out };
    let scan = memory::scan(project_root, memory::unix_now());
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let (path, name) = (dir.join(&fname), fname.to_string_lossy());
        if name.starts_with('.') { continue; }
        let tgt = memory::local_path(&root, &entry.path());
        if let Some(t) = tgt.as_ref().filter(|p| p.is_dir()) {
            if find_in_dir(t, |p| registry::ext_str(p) == "md").is_some() {
                out.push(fwarn("memory", path, format!("memory is flat: .md notes under {name}/ are never indexed; move them directly into .openmax/memory/")));
            }
            continue;
        }
        let (stem, is_file) = (registry::stem_str(&path).unwrap_or_default(), tgt.is_some_and(|p| p.is_file()));
        if let Some(m) = scan.entries.iter().find(|e| e.name == stem && is_file) {
            let vis = if m.in_index { "indexed at the next prompt freeze (session start, /reload, or any refreeze); a running session sees it once its prefix rebuilds".into() }
                else { format!("{MEMORY_NOT_INDEXED} (unused; a read_file revives it)") };
            let st = if m.description_clipped() { Status::Warn(format!("memory '{stem}' is {vis}, but its first line runs past the {}-char index cap: the line a future session reads is clipped there, so keep it a one-line summary and put the rest in the body", memory::MAX_DESCRIPTION_CHARS)) }
                else { Status::Ok(format!("memory '{stem}' — {vis}")) };
            out.push(fnd("memory", path, st));
            continue;
        }
        let reason = if registry::ext_str(&path) != "md" { "only .md files are memories; this file is never indexed" }
            else if stem.is_empty() || stem.len() > 64 || !stem.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') { "memory names are 1-64 chars of [a-z0-9-]; rename it to be indexed" }
            else if !is_file { "memory must resolve to a regular file inside the project" }
            else { "no describable first line; give it one non-empty line to be indexed" };
        out.push(fwarn("memory", path, reason));
    }
    out
}
#[derive(Debug)]
pub struct ExampleVerdict { pub tool: String, pub path: PathBuf, pub result: Result<(), String> }
const RUN_EXAMPLES_STACK: &str = "OPENMAX_RUN_EXAMPLES";
const EXAMPLE_DETAIL_CHARS: usize = 2_000;
pub async fn run_examples(root: &Path, data: &Path, report: impl FnMut(&ExampleVerdict)) -> Result<Vec<ExampleVerdict>, String> {
    let stack = std::env::var(RUN_EXAMPLES_STACK).unwrap_or_default();
    run_examples_within(root, data, &stack, report).await
}
async fn run_examples_within(root: &Path, data: &Path, stack: &str, mut report: impl FnMut(&ExampleVerdict)) -> Result<Vec<ExampleVerdict>, String> {
    use crate::{hooks::PreToolResult, permissions::PermissionDecision};
    let rkey = crate::state::canonical_root(root).display().to_string();
    if stack.lines().any(|r| r == rkey) { return Err(format!("examples for {rkey} are already running in a parent process; an example must not invoke openmax --run-examples")); }
    if !trust::is_trusted(data, root)? { return Err(format!("project {} is not trusted; inspect it, then trust it once from a terminal with `{}`", root.display(), trust_command(root))); }
    let settings = config::load(data)?;
    let ctx = providers::resolve(&settings, data).ok().map(|e| e.context_tokens);
    let caps = tools::OutputCaps::from_settings(&settings, ctx);
    let mode = trust::approval_mode(data, root, settings.approval_mode)?;
    let hooks = hooks::Hooks::discover_for_mode(root, data, mode);
    let perms = permissions::Permissions::discover_for_mode(root, data, mode);
    let reg = registry::Registry::build(data, root);
    let spawned = std::env::var_os("OPENMAX_SESSION").is_some();
    let cancel = std::sync::Arc::new(crate::state::CancelToken::default());
    watch_cancel_signals(cancel.clone());
    let outer = std::env::var_os(RUN_EXAMPLES_STACK);
    std::env::set_var(RUN_EXAMPLES_STACK, if stack.is_empty() { rkey } else { format!("{stack}\n{rkey}") });
    let mut results = Vec::new();
    for spec in &reg.tools {
        let ToolKind::External(ext) = &spec.kind else { continue };
        let Some(ex) = &ext.example else { continue };
        let result = match hooks.pre_tool_use("check", &spec.name, &ex.args, root, &cancel).await {
            PreToolResult::Block { reason } => Err(format!("blocked by pre_tool_use: {reason}")),
            PreToolResult::Cancelled => Err("cancelled".into()),
            PreToolResult::Allow => match perms.evaluate(&spec.name, &ex.args) {
                PermissionDecision::Deny { reason } => Err(reason),
                PermissionDecision::Ask if mode != ApprovalMode::Auto => Err("permission rule requires human approval of this tool; examples cannot prompt (change the rule to effect = \"allow\" to run it unattended)".into()),
                _ if spec.mutating && mode == ApprovalMode::Readonly => Err("approval_mode is readonly; mutating tools are disabled".into()),
                _ if spec.mutating && mode == ApprovalMode::Ask && spawned => Err("approval_mode is ask and this process was started from an agent session; ask the user to run openmax --check --run-examples".into()),
                _ => example_verdict(&reg.execute(&spec.name, &ex.args, data, root, caps, cancel.clone()).await, ex),
            },
        };
        let v = ExampleVerdict { tool: spec.name.clone(), path: ext.source_path.clone(), result };
        report(&v);
        results.push(v);
        if cancel.is_cancelled() { break; }
    }
    match outer { Some(v) => std::env::set_var(RUN_EXAMPLES_STACK, v), None => std::env::remove_var(RUN_EXAMPLES_STACK) }
    Ok(results)
}
fn example_verdict(outcome: &tools::ToolOutcome, example: &registry::ToolExample) -> Result<(), String> {
    let d = || detail(&outcome.output);
    if !outcome.ok { return Err(format!("example run failed; got:\n{}", d())); }
    let Some(pat) = &example.expect_regex else { return Ok(()) };
    let re = regex::Regex::new(pat).map_err(|e| one_line(&format!("example.expect_regex does not compile: {e}")))?;
    if re.is_match(outcome.output.trim_end()) { Ok(()) } else { Err(format!("want expect_regex {pat:?}, got:\n{}", d())) }
}
fn detail(output: &str) -> String {
    let text = output.trim_end();
    if text.is_empty() { return "        (no output)".into(); }
    let start = text.char_indices().rev().nth(EXAMPLE_DETAIL_CHARS - 1).map_or(0, |(i, _)| i);
    let mut lines: Vec<String> = (start > 0).then(|| "        ...".into()).into_iter().collect();
    lines.extend(text[start..].lines().map(|l| format!("        {l}")));
    lines.join("\n")
}
#[cfg(unix)]
fn watch_cancel_signals(cancel: std::sync::Arc<crate::state::CancelToken>) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut int), Ok(mut term)) = (signal(SignalKind::interrupt()), signal(SignalKind::terminate())) else { return };
    tokio::spawn(async move {
        let mut fired = false;
        loop {
            tokio::select! { _ = int.recv() => {} _ = term.recv() => {} }
            if fired { crate::execution::kill_process_groups(); std::process::exit(130); }
            fired = true;
            cancel.cancel();
        }
    });
}
#[cfg(not(unix))]
fn watch_cancel_signals(_: std::sync::Arc<crate::state::CancelToken>) {}
fn hygiene_findings(root: &Path, data: &Path, tools: &[(String, PathBuf)], skills: &[(String, PathBuf)]) -> Vec<Finding> {
    let Some(u) = sessions::load_extension_usage(data, root).ok().filter(|u| u.total_calls >= 50) else { return Vec::new() };
    let (mut out, tot) = (Vec::new(), u.total_calls);
    for (k, es, map, msg) in [
        ("tool", tools, &u.tools, format!("called across {tot} recorded calls; its schema is pure prompt tax - consider deleting it")),
        ("skill", skills, &u.skills, format!("read across {tot} recorded calls; consider deleting or merging it")),
    ] {
        for (n, p) in es {
            if map.get(n).map_or(0, |e| e.calls) == 0 { out.push(fwarn(k, p.clone(), format!("'{n}' was never {msg}"))); }
        }
    }
    out
}
fn unknown_tool_reason(tool: &str, known: &[String], path: &Path, root: &Path, cons: &str, wild: bool) -> Option<String> {
    if (wild && tool == "*") || !path.starts_with(root) || known.iter().any(|k| k == tool) { return None; }
    let hint = if !wild && tool == "*" {
        " (omit tool/tools to match all tools)".into()
    } else {
        known.iter().find(|k| near(k, tool)).map_or(String::new(), |k| format!(", did you mean '{k}'"))
    };
    Some(format!("no tool named '{}' exists in this project, so {cons}{hint}", one_line(tool)))
}
pub(crate) fn missing_command_reason(command: &str, root: &Path) -> Option<(String, String)> {
    let cmd = command.trim();
    if cmd.is_empty() { return None; }
    let shown = one_line(cmd);
    if cmd.contains('/') {
        let path = root.join(cmd);
        if !path.is_file() { return Some(("create it".into(), format!("command '{shown}' does not exist from the project root"))); }
        if !fs::metadata(&path).is_ok_and(|m| registry::is_exec(&m)) {
            return Some((format!("run `chmod +x {}`", shell_quote(Path::new(cmd))), format!("command '{shown}' exists but is not executable")));
        }
        return None;
    }
    let found = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()));
    (!found).then(|| ("install it".into(), format!("command '{shown}' is not on PATH")))
}
fn clamped_num(raw: Option<i64>, key: &str, what: &str, min: u64, max: u64) -> Option<String> {
    let w = raw?;
    let eff = w.clamp(min as i64, max as i64);
    let unit = if key == "timeout_secs" { " seconds" } else { "" };
    (w != eff).then(|| format!("{key} = {w} is outside the documented {min}..{max} range, so this {what} is clamped to {eff}{unit}, not {w}"))
}
fn desc_issue(raw: Option<&str>, name: &str, kind: u8) -> Option<String> {
    const SPEC: [(usize, &str, &str, &str); 3] = [
        (registry::MAX_EXTERNAL_DESC_CHARS, "description", "the schema", ", so whatever the tail says never reaches the model"),
        (skills::MAX_SKILL_DESC_CHARS, "description:", "the frozen skills index", ", so whatever the tail says (often the \"when\") never reaches the model"),
        (templates::MAX_TEMPLATE_DESC_CHARS, "description:", "the completion popup", ""),
    ];
    let (cap, fld, wh, tail) = SPEC[kind as usize];
    let w = match (kind, raw.map(str::trim)) {
        (1, None | Some("")) => return Some(format!("'{name}' has {} `description:`, so its line in the frozen skills index is a bare name: the index line cannot say when to use it, and the model has nothing else to go on", if raw.is_some() { "an empty" } else { "no" })),
        (0, Some("")) => return Some(format!("'{name}' has an empty `description`: the schema line is the model's only knowledge of this tool, and it says nothing")),
        (_, None) => return None,
        _ => raw.unwrap(),
    };
    let n = w.chars().count();
    (n > cap).then(|| format!("'{name}' has a {n}-char `{fld}`, past the {cap}-char cap: {wh} shows the first {cap} chars and cuts the rest{tail}"))
}
fn mark_shadowed(entries: &mut [Entry], first_wins: bool, shown: &dyn Fn(&Path) -> PathBuf) -> HashSet<usize> {
    let mut win = HashMap::new();
    for (i, (_, id)) in entries.iter().enumerate() {
        if let Some(id) = id.as_ref().filter(|id| !first_wins || !win.contains_key(*id)) { win.insert(id.clone(), i); }
    }
    let mut sh = HashSet::new();
    for i in 0..entries.len() {
        let Some(id) = entries[i].1.as_deref() else { continue };
        let Some(&w) = win.get(id).filter(|&&w| w != i) else { continue };
        entries[i].0.status = Status::Warn(format!("shadowed by {}, where {} '{id}' resolves", shown(&entries[w].0.path).display(), entries[i].0.kind));
        sh.insert(i);
    }
    sh
}
fn mark_beyond_cap(entries: &mut [Entry], cap: usize, shad: &HashSet<usize>, scope: impl Fn(usize) -> bool, what: &str) -> HashSet<usize> {
    let mut live: Vec<_> = entries.iter().enumerate().filter(|(i, _)| !shad.contains(i) && scope(*i)).filter_map(|(i, (_, id))| Some((id.clone()?, i))).collect();
    live.sort();
    live.into_iter().skip(cap).map(|(id, i)| {
        entries[i].0.status = Status::Err(format!("'{id}' is beyond the {cap}-file {what} and never loads: consolidate or delete files"));
        i
    }).collect()
}
const PROJECT_DIRS: &[(&str, &str)] = &[(".openmax", "tools"), (".openmax", "hooks"), (".openmax", "memory"), (".agents", "skills"), (".agents", "prompts")];
const GLOBAL_DIRS: &str = "tools|hooks|skills|prompts";
const CONFIG_EXTS: &str = "yaml|yml|json|ini|cfg|conf|txt|toml";
fn push_wrong_ext(out: &mut Vec<Finding>, dir: &Path, child: &str, label: &str) {
    let (ok, fmt) = match child {
        "tools" | "hooks" => ("toml|json|py|sh|bash|js|mjs", ".toml, .json, or @openmax script"),
        "prompts" => ("md", ".md"),
        _ => return,
    };
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(PathBuf, bool, bool)> = rd.flatten().map(|e| {
        let p = e.path();
        let (is_dir, is_file) = match e.file_type() {
            Ok(ft) if ft.is_dir() => (true, false),
            Ok(ft) if ft.is_file() => (false, true),
            _ => (p.is_dir(), p.is_file()),
        };
        (p, is_dir, is_file)
    }).collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (p, is_dir, is_file) in entries {
        if is_dir {
            if registry::name_str(&p).is_some_and(|n| !n.starts_with('.') && n != "__pycache__") {
                out.push(fwarn("path", p, format!("{label} is flat: subdirectories are not scanned; move files directly into {label}")));
            }
            continue;
        }
        let e = registry::ext_str(&p);
        if is_file && !e.is_empty() && !has_tok(ok, e) && (has_tok(CONFIG_EXTS, e) || ok.split('|').any(|w| near(e, w))) {
            out.push(fwarn("path", p, format!("not read; {label} is read as {fmt} only")));
        }
    }
}
fn unread_paths(root: &Path, data_dir: Option<&Path>) -> Vec<Finding> {
    let mut out = Vec::new();
    for parent in [".openmax", ".agents"] {
        for path in sorted_dir_entries(&root.join(parent)) {
            let Some(name) = registry::name_str(&path).map(str::to_string) else { continue };
            let n = name.as_str();
            if path.is_file() {
                if !(parent == ".openmax" && matches!(n, "permissions.toml" | "permissions.json")) && matches!(registry::ext_str(&path), "toml" | "md") {
                    out.push(fwarn("path", path, format!("nothing reads files directly in {parent}/; run openmax --spec tools (or skills, prompts, hooks, permissions, memory) for where each surface lives")));
                }
            } else if PROJECT_DIRS.contains(&(parent, n)) {
                push_wrong_ext(&mut out, &path, n, &format!("{parent}/{n}/"));
            } else if !dir_is_empty(&path) {
                let msg = PROJECT_DIRS.iter().find(|(p, c)| *c == n && *p != parent).map(|(o, _)| format!("not read; {n} live in {o}/{n}/"))
                    .or_else(|| PROJECT_DIRS.iter().find(|(p, c)| *p == parent && (near(c, n) || (*c == "memory" && n == "memories"))).map(|(_, c)| format!("not read; did you mean {parent}/{c}/")));
                if let Some(m) = msg { out.push(fwarn("path", path, m)); }
            }
        }
    }
    for path in data_dir.into_iter().flat_map(sorted_dir_entries) {
        let Some(name) = path.is_dir().then(|| registry::name_str(&path)).flatten() else { continue };
        if has_tok(GLOBAL_DIRS, name) { push_wrong_ext(&mut out, &path, name, &format!("the global {name}/")); }
        else if !dir_is_empty(&path) {
            if let Some(c) = GLOBAL_DIRS.split('|').find(|c| near(c, name)) { out.push(fwarn("path", path, format!("not read; did you mean the global {c}/"))); }
        }
    }
    out
}
pub(crate) fn is_ext_rel(rel: &str) -> bool { rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/") }
pub(crate) fn rel_ext_path(raw: &str, root: &Path) -> Option<String> {
    let rel = Path::new(raw).strip_prefix(root).unwrap_or_else(|_| Path::new(raw)).to_string_lossy();
    let rel = rel.strip_prefix("./").unwrap_or(&rel);
    (rel.starts_with(".openmax/") || rel.starts_with(".agents/")).then(|| rel.into())
}
pub fn validate_written_paths(paths: &[String], root: &Path, data_dir: &Path, mode: ApprovalMode) -> Vec<String> {
    let targets: Vec<_> = paths.iter().filter_map(|p| rel_ext_path(p, root)).map(|r| (root.join(&r), r)).collect();
    if targets.is_empty() { return Vec::new(); }
    let (mut refs, mut out) = (HashSet::new(), Vec::new());
    let findings = check_with(root, data_dir, false, Some(mode), Some(&mut refs));
    for (abs, rel) in &targets {
        let before = out.len();
        for f in &findings {
            let hit = f.path == *abs || (f.path.is_dir() && abs.starts_with(&f.path) && matches!(f.kind, "path" | "memory"));
            if !matches!(f.status, Status::Ok(_)) && hit { out.push(format!("{rel}: {}", f.status.summary())); }
        }
        let no_hdr = out.len() == before && abs.is_file() && is_ext_rel(rel) && registry::is_script_ext(abs)
            && registry::read_script_if_marked(abs).is_none();
        if no_hdr && !refs.contains(abs) && !refs.contains(&crate::state::canonical_root(abs)) {
            out.push(format!("{rel}: script has no '@openmax' header in first 32 lines (add `# @openmax {{...}}` or reference it from a manifest)"));
        }
    }
    out
}
fn agent_skills_name_issue(name: &str) -> Option<String> {
    let len = name.chars().count();
    let why: Vec<_> = [
        (len == 0 || len > 64, "must be 1 to 64 characters"),
        (!name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "may hold only lowercase letters, digits, and hyphens"),
        (name.starts_with('-') || name.ends_with('-'), "must not start or end with a hyphen"),
        (name.contains("--"), "must not contain consecutive hyphens"),
    ].into_iter().filter_map(|(bad, m)| bad.then_some(m)).collect();
    (!why.is_empty()).then(|| format!("skill name '{name}' is not a portable Agent Skills name ({}); Open Max loads it, but a standard skills consumer will not", why.join("; ")))
}
fn miscased_skill_file(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| registry::name_str(p).is_some_and(|n| n != "SKILL.md" && n.eq_ignore_ascii_case("SKILL.md")))
}
fn dir_is_empty(dir: &Path) -> bool { fs::read_dir(dir).map_or(true, |mut rd| rd.next().is_none()) }
pub(crate) fn near(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (long, short) = if a.len() >= b.len() { (&a, &b) } else { (&b, &a) };
    if a == b || long.len() - short.len() > 1 { return false; }
    let Some(i) = (0..short.len()).find(|&i| long[i] != short[i]) else { return true };
    if long.len() > short.len() { return long[i + 1..] == short[i..]; }
    long[i + 1..] == short[i + 1..] || (i + 1 < long.len() && long[i] == short[i + 1] && long[i + 1] == short[i] && long[i + 2..] == short[i + 2..])
}
fn read_ext_candidate(path: &Path) -> Option<Result<String, String>> {
    if registry::is_script_ext(path) {
        return match registry::read_script_if_marked(path)? {
            Ok(b) => Some(String::from_utf8(b).map_err(|_| "not valid UTF-8".into())),
            Err(_) => None,
        };
    }
    Some(registry::read_utf8_text(path))
}
pub(crate) fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let mut ps: Vec<_> = fs::read_dir(dir).ok().into_iter().flatten().flatten().map(|e| e.path()).collect();
    ps.sort();
    ps
}
#[cfg(test)]
pub(crate) fn check_at(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check(project_root, data_dir) }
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
        fn path(&self) -> &Path { &self.0 }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf { self.0.join(p) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn write(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn tool_toml(name: &str) -> String {
        format!("name = \"{name}\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n")
    }

    fn local(root: &Path) -> Vec<Finding> {
        check_at(root, &root.join("test-data")).into_iter().filter(|f| f.path.starts_with(root)).collect()
    }

    fn find<'a>(findings: &'a [Finding], needle: &str) -> &'a Finding {
        findings.iter().find(|f| f.path.to_string_lossy().contains(needle))
            .unwrap_or_else(|| panic!("no finding for {needle} in {findings:?}"))
    }

    fn has_warn(findings: &[Finding], needle: &str, text: &str) -> bool {
        findings.iter().any(|f| {
            f.path.to_string_lossy().contains(needle) && matches!(&f.status, Status::Warn(r) if r.contains(text))
        })
    }

    static EXAMPLE_RUNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn examples(root: &Path, data: &Path) -> Result<Vec<ExampleVerdict>, String> {
        let _serial = EXAMPLE_RUNS.lock().await;
        run_examples(root, data, |_| {}).await
    }

    fn verdict<'a>(results: &'a [ExampleVerdict], tool: &str) -> &'a ExampleVerdict {
        results.iter().find(|v| v.tool == tool).unwrap_or_else(|| panic!("no verdict for {tool}"))
    }

    #[test]
    fn global_data_dir_isolation_and_permissions_summary() {
        use crate::config::ApprovalMode;
        use crate::permissions::{PermissionDecision, Permissions};
        let base = TempDir::new();
        let (project, first, second) = (base.join("project"), base.join("first"), base.join("second"));
        std::fs::create_dir_all(&project).unwrap();
        let hook = first.join("hooks/check.toml");
        write(hook.clone(), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n");
        write(first.join("permissions.toml"), "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n");
        write(second.join("permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\n");

        let args = serde_json::json!({"command": "echo test"});
        for mode in [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly] {
            assert!(matches!(Permissions::discover_for_mode(&project, &first, mode).evaluate("bash", &args), PermissionDecision::Deny { .. }));
        }
        assert!(matches!(Permissions::discover_for_mode(&project, &second, ApprovalMode::Auto).evaluate("bash", &args), PermissionDecision::Allow));
        let ask = Permissions::discover_for_mode(&project, &second, ApprovalMode::Ask);
        assert!(matches!(ask.evaluate("bash", &args), PermissionDecision::Default));
        assert_eq!(ask.notices().len(), 1);

        let findings = check_at(&project, &second);
        assert!(findings.iter().any(|f| f.kind == "permissions" && matches!(&f.status, Status::Warn(w) if w.contains("ignored outside auto"))));

        assert!(!crate::hooks::Hooks::discover_for_mode(&project, &first, ApprovalMode::Auto).is_empty());
        assert!(crate::hooks::Hooks::discover_for_mode(&project, &second, ApprovalMode::Auto).is_empty());
        let (fp1, fp2) = (crate::hooks::hooks_fingerprint(&first, &project), crate::hooks::hooks_fingerprint(&second, &project));
        write(hook.clone(), "event = \"pre_tool_use\"\ncommand = \"/bin/false\"\n");
        assert_ne!(crate::hooks::hooks_fingerprint(&first, &project), fp1);
        assert_eq!(crate::hooks::hooks_fingerprint(&second, &project), fp2);
        assert!(check_at(&project, &first).iter().any(|f| f.path == hook));
        assert!(!check_at(&project, &second).iter().any(|f| f.path == hook));
    }

    #[test]
    fn caps_fail_closed_gates_and_warned_tool_ranking() {
        let (root, data) = (TempDir::new(), TempDir::new());
        for i in 0..=crate::hooks::MAX_HOOKS_PER_EVENT {
            write(root.join(format!(".openmax/hooks/gate-{i:03}.toml")), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n");
            write(root.join(format!(".openmax/hooks/obs-{i:03}.toml")), "event = \"post_tool_use\"\ncommand = \"/bin/sh\"\n");
        }
        let findings = check_at(root.path(), data.path());
        let capped = format!("gate-{:03}.toml", crate::hooks::MAX_HOOKS_PER_EVENT);
        assert!(matches!(&find(&findings, &capped).status, Status::Err(r) if r.contains("never loads")));
        assert!(findings.iter().any(|f| matches!(&f.status, Status::Err(r) if r.contains("failing closed"))));
        assert!(has_warn(&findings, "gate-000.toml", "timeout_secs") && !has_warn(&findings, &capped, "timeout_secs"));

        let cap = crate::registry::MAX_EXTERNAL_TOOLS;
        for (extra, extra_capped) in [("zzz-ghost.toml", true), ("aaa-ghost.toml", false)] {
            let (r, d) = (TempDir::new(), TempDir::new());
            for i in 0..cap {
                write(r.join(format!(".openmax/tools/tool-{i:03}.toml")), &tool_toml(&format!("tool-{i:03}")));
            }
            let name = extra.trim_end_matches(".toml");
            write(r.join(".openmax/tools").join(extra), &format!("name = \"{name}\"\ndescription = \"d\"\ncommand = \"./missing.sh\"\n"));
            let f = check_at(r.path(), d.path());
            if extra_capped {
                assert!(matches!(&find(&f, extra).status, Status::Err(s) if s.contains("never loads")));
            } else {
                assert!(matches!(find(&f, extra).status, Status::Warn(_)));
                assert!(matches!(&find(&f, &format!("tool-{:03}.toml", cap - 1)).status, Status::Err(s) if s.contains("never loads")));
            }
        }

        let sr = TempDir::new();
        for i in 0..(crate::skills::MAX_SKILLS + 2) {
            write(sr.join(format!(".agents/skills/s{i:03}/SKILL.md")), &format!("---\nname: aaa-s-{i:03}\ndescription: {}\n---\nbody\n", "d".repeat(120)));
        }
        let sf = local(sr.path());
        assert!(matches!(find(&sf, "s000/SKILL.md").status, Status::Ok(_)));
        assert!(matches!(find(&sf, "s025/SKILL.md").status, Status::Warn(_)));
        assert!(matches!(find(&sf, &format!("s{:03}/SKILL.md", crate::skills::MAX_SKILLS + 1)).status, Status::Err(_)));
    }

    #[test]
    fn validation_shadowing_and_damaged_index_repair() {
        let (root, data) = (TempDir::new(), TempDir::new());
        assert!(local(root.path()).is_empty());
        write(root.join(".openmax/tools/good.toml"), &tool_toml("deploy"));
        write(root.join(".openmax/tools/broken.toml"), "name = [not toml");
        write(root.join(".openmax/tools/shadow.toml"), &tool_toml("bash"));
        write(root.join(".agents/prompts/half-open.md"), "---\ndescription: fix\nBody.\n");
        write(root.join(".openmax/hooks/bad-event.toml"), "event = \"on_fire\"\ncommand = \"/bin/sh\"\n");
        write(root.join(".openmax/hooks/bad-mr.toml"), "event = \"turn_end\"\ncommand = \"/bin/echo\"\nmax_refusals = 3\n");
        write(root.join(".openmax/permissions.toml"), "[[rule]]\n");
        write(data.join("settings.json"), "{ broken");
        let f = check_at(root.path(), data.path());
        assert!(has_errors(&f));
        assert!(matches!(find(&f, "good.toml").status, Status::Ok(_)));
        for bad in ["broken.toml", "shadow.toml", "half-open.md", "bad-event.toml", "bad-mr.toml", "permissions.toml", "settings.json"] {
            assert!(matches!(find(&f, bad).status, Status::Err(_)), "{bad}");
        }

        // mark_shadowed: hooks keep first (even when shadowed is Err); tools keep last.
        let mk = |k: &'static str, p: &str, s: Status, id: &str| (Finding { kind: k, path: PathBuf::from(p), status: s }, Some(id.to_string()));
        let mut hooks = vec![mk("hook", "/p/g.toml", Status::Ok("ok".into()), "g"), mk("hook", "/h/g.toml", Status::Err("bad".into()), "g")];
        mark_shadowed(&mut hooks, true, &|p: &Path| p.to_path_buf());
        assert!(matches!(hooks[0].0.status, Status::Ok(_)) && matches!(hooks[1].0.status, Status::Warn(_)));
        let mut tools = vec![mk("tool", "/h/d.toml", Status::Ok("ok".into()), "d"), mk("tool", "/p/d.toml", Status::Ok("ok".into()), "d")];
        mark_shadowed(&mut tools, false, &|p: &Path| p.to_path_buf());
        assert!(matches!(tools[0].0.status, Status::Warn(_)) && matches!(tools[1].0.status, Status::Ok(_)));

        // Damaged index repair uses mv -n, never clobbers an intervening backup, exits nonzero if skipped.
        let index = data.join("sessions/index.json");
        write(index.clone(), "[{");
        let cmd = || {
            let f = check_at(root.path(), data.path());
            let Status::Err(r) = &find(&f, "index.json").status else { panic!() };
            r.split_once("move it aside to start a new index: ").unwrap().1.to_string()
        };
        let stale = cmd();
        let taken = data.join("sessions/index.json.damaged");
        write(taken.clone(), "keep");
        assert!(!std::process::Command::new("/bin/sh").arg("-c").arg(&stale).status().unwrap().success());
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "keep");
        assert!(std::process::Command::new("/bin/sh").arg("-c").arg(cmd()).status().unwrap().success());
        assert!(!index.exists() && std::fs::read_to_string(data.join("sessions/index.json.damaged-2")).unwrap() == "[{");
    }

    #[tokio::test]
    async fn run_examples_security_trust_policy_and_recursion() {
        let (root, data) = (TempDir::new(), TempDir::new());
        let touched = root.join("side-effect");
        write(root.join(".openmax/tools/writer.toml"), &format!("name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\nmutating = true\n[example]\n", touched.display()));

        let refusal = examples(root.path(), data.path()).await.unwrap_err();
        assert!(refusal.contains("not trusted") && refusal.contains(&format!("`cd {} && openmax --trust-project`", shell_quote(root.path()))));
        assert!(!touched.exists());

        crate::trust::trust_project(data.path(), root.path()).unwrap();
        for perm in ["[[rules]]\neffect = \"deny\"\ntool = \"writer\"\n", "not toml [[[\n", "[[rules]]\neffect = \"ask\"\ntool = \"writer\"\n"] {
            write(root.join(".openmax/permissions.toml"), perm);
            assert!(verdict(&examples(root.path(), data.path()).await.unwrap(), "writer").result.is_err());
        }
        std::fs::remove_file(root.join(".openmax/permissions.toml")).unwrap();

        crate::trust::set_approval_mode(data.path(), root.path(), crate::config::ApprovalMode::Readonly).unwrap();
        assert!(verdict(&examples(root.path(), data.path()).await.unwrap(), "writer").result.is_err());

        crate::trust::set_approval_mode(data.path(), root.path(), crate::config::ApprovalMode::Auto).unwrap();
        write(root.join(".openmax/hooks/deny.toml"), "event = \"pre_tool_use\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exit 2\"]\n");
        assert!(verdict(&examples(root.path(), data.path()).await.unwrap(), "writer").result.is_err());
        std::fs::remove_file(root.join(".openmax/hooks/deny.toml")).unwrap();

        let canon = std::fs::canonicalize(root.path()).unwrap().display().to_string();
        {
            let _serial = EXAMPLE_RUNS.lock().await;
            assert!(run_examples_within(root.path(), data.path(), &canon, |_| {}).await.is_err());
        }
        assert!(!touched.exists());

        write(root.join(".openmax/tools/echoer.toml"), "name = \"echoer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat\"]\n[example]\nexpect_regex = \"hello\"\n[example.args]\nmsg = \"hello\"\n");
        write(root.join(".openmax/tools/failer.toml"), "name = \"failer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo ERR >&2; exit 3\"]\n[example]\n");
        write(root.join(".openmax/tools/misser.toml"), "name = \"misser\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo actual\"]\n[example]\nexpect_regex = \"WANTED\"\n");
        let results = examples(root.path(), data.path()).await.unwrap();
        assert!(touched.exists() && verdict(&results, "writer").result.is_ok() && verdict(&results, "echoer").result.is_ok());
        assert!(verdict(&results, "failer").result.is_err() && verdict(&results, "misser").result.is_err());

        // Invalid regex fails parse; huge pattern reports single-line size-limit error at run.
        assert!(crate::registry::parse_tool_file_from_text_for_tests("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n[example]\nexpect_regex = \"(\"\n").is_err());
        let big = crate::registry::parse_tool_file_from_text_for_tests("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n[example]\nexpect_regex = 'a{400000}'\n").unwrap();
        let crate::registry::ToolKind::External(tool) = big.kind else { panic!() };
        let err = example_verdict(&crate::tools::ToolOutcome::ok("aaaa".into()), tool.example.as_ref().unwrap()).unwrap_err();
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
        assert!(!msgs.iter().any(|m| m.contains("not read;")), "json tool must not warn wrong ext: {msgs:?}");
        assert!(!msgs.iter().any(|m| m.contains("no tool named '*'") && m.contains("rule 1")), "wildcard in permissions must not warn: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("no tool named 'typo_tool'") && m.contains("rule 2 never matches")), "rule index must be 2, not 3: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("Ok(\"2 rules\")")), "must report true 2 rules, not 3: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("no tool named '*'") && m.contains("this hook never runs")), "wildcard in hook must warn: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("timeout_secs = 9999")), "clamped timeout in json tool must warn: {msgs:?}");
        write(root.join(".openmax/tools/a.toml"), "name = \"same\"\ndescription = \"toml\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo t\"]\n");
        write(root.join(".openmax/tools/z.json"), r#"{"name":"same","description":"json","command":"/bin/sh","args":["-c","echo j"]}"#);
        let fs2 = check(root.path(), data.path());
        assert!(fs2.iter().any(|f| f.path.ends_with("z.json") && matches!(&f.status, Status::Warn(w) if w.contains("a.toml"))), "{fs2:?}");
    }

    #[test]
    fn self_ext_100x_doctor_diagnostics_and_single_pass_speed() {
        let (root, data) = (TempDir::new(), TempDir::new());
        write(root.join(".openmax/tools/nested/tool.toml"), &tool_toml("nested"));
        write(root.join(".openmax/hooks/nested/hk.toml"), "event = \"pre_tool_use\"\ncommand = \"/bin/true\"\n");
        write(root.join(".agents/prompts/nested/p.md"), "Body\n");
        write(root.join(".openmax/tools/__pycache__/cached.pyc"), "bin");
        write(root.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n");
        write(root.join(".openmax/permissions.json"), r#"{"rules":[{"effect":"allow","tool":"bash"}]}"#);
        write(root.join(".openmax/hooks/wild.toml"), "event = \"pre_tool_use\"\ntool = \"*\"\ncommand = \"/bin/true\"\n");

        let fs = check(root.path(), data.path());
        assert!(has_warn(&fs, ".openmax/tools/nested", "subdirectories are not scanned"), "{fs:?}");
        assert!(has_warn(&fs, ".openmax/hooks/nested", "subdirectories are not scanned"), "{fs:?}");
        assert!(has_warn(&fs, ".agents/prompts/nested", "subdirectories are not scanned"), "{fs:?}");
        assert!(!fs.iter().any(|f| f.path.to_string_lossy().contains("__pycache__")), "__pycache__ must not warn: {fs:?}");
        assert!(has_warn(&fs, "permissions.json", "shadowed by"), "{fs:?}");
        assert!(has_warn(&fs, "wild.toml", "(omit tool/tools to match all tools)"), "{fs:?}");

        // Single-pass benchmark: 105 extensions + 240 KiB unmarked helper script.
        let (broot, bdata) = (TempDir::new(), TempDir::new());
        for i in 0..40 {
            write(broot.join(format!(".openmax/tools/t-{i:03}.toml")), &format!("name = \"t-{i:03}\"\ndescription = \"tool {i}\"\ncommand = \"sh\"\n"));
        }
        for i in 0..35 {
            write(broot.join(format!(".agents/skills/s-{i:03}/SKILL.md")), &format!("---\nname: s-{i:03}\ndescription: skill {i}\n---\nBody\n"));
        }
        for i in 0..30 {
            write(broot.join(format!(".openmax/hooks/h-{i:03}.toml")), "event = \"post_tool_use\"\ncommand = \"sh\"\n");
        }
        write(broot.join(".openmax/tools/vendor_lib.py"), &"x = 1\n".repeat(40_000));
        let _ = check(broot.path(), bdata.path()); // warm OS dcache
        let t0 = std::time::Instant::now();
        let bf = check(broot.path(), bdata.path());
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[bench 100x] doctor::check on 105 extensions + 240KB unmarked helper: {ms:.2} ms ({} findings)", bf.len());
        assert!(bf.len() >= 105);
    }
}
