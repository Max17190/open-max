use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use crate::config::{self, ApprovalMode, Settings};
use crate::hooks::{self, HookEvent};
use crate::providers::{self, WireApi};
use crate::registry::{self, ToolKind};
use crate::{memory, permissions, prompt, sessions, skills, templates, tools, trust};
#[derive(Debug)]
pub enum Status { Ok(String), Warn(String), Err(String) }
impl Status {
    pub fn summary(&self) -> &str { match self { Self::Ok(s) | Self::Warn(s) | Self::Err(s) => s } }
    pub fn as_str(&self) -> &'static str { match self { Self::Ok(_) => "ok", Self::Warn(_) => "warn", Self::Err(_) => "err" } }
}
#[derive(Debug)]
pub struct Finding { pub kind: &'static str, pub path: PathBuf, pub status: Status }
impl Finding {
    fn new(kind: &'static str, path: PathBuf, status: Status) -> Self { Self { kind, path, status } }
    fn ok(kind: &'static str, path: PathBuf, m: impl Into<String>) -> Self { Self::new(kind, path, Status::Ok(m.into())) }
    fn warn(kind: &'static str, path: PathBuf, m: impl Into<String>) -> Self { Self::new(kind, path, Status::Warn(m.into())) }
    fn err(kind: &'static str, path: PathBuf, m: impl Into<String>) -> Self { Self::new(kind, path, Status::Err(m.into())) }
}
pub fn has_errors(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Err(_))) }
pub fn has_warnings(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Warn(_))) }
const MEMORY_NOT_INDEXED: &str = "faded from the index";
pub fn default_report(findings: &[Finding]) -> (Vec<&Finding>, Option<String>) {
    let flagged: HashSet<&Path> = findings.iter().filter(|f| !matches!(f.status, Status::Ok(_))).map(|f| f.path.as_path()).collect();
    let (mut rows, mut counted, mut not_idx) = (Vec::new(), Vec::<(&str, Vec<&Path>)>::new(), 0usize);
    for f in findings {
        if !matches!(f.status, Status::Ok(_)) || f.kind == "hook" || flagged.contains(f.path.as_path()) {
            rows.push(f);
            continue;
        }
        not_idx += usize::from(f.kind == "memory" && f.status.summary().contains(MEMORY_NOT_INDEXED));
        match counted.iter_mut().find(|(k, _)| *k == f.kind) {
            Some((_, ps)) if !ps.contains(&f.path.as_path()) => ps.push(&f.path),
            Some(_) => {}
            None => counted.push((f.kind, vec![&f.path])),
        }
    }
    if counted.is_empty() { return (rows, None); }
    let counts: Vec<String> = counted.into_iter().map(|(k, ps)| match (k, ps.len()) {
        ("memory", n) => format!("{n} {}{}", if n == 1 { "memory" } else { "memories" }, if not_idx == 0 { String::new() } else { format!(" ({not_idx} not in the index)") }),
        (k, 1) if k.ends_with('s') => format!("1 {k} file"),
        (k, n) if k.ends_with('s') => format!("{n} {k} files"),
        (k, 1) => format!("1 {k}"),
        (k, n) => format!("{n} {k}s"),
    }).collect();
    (rows, Some(format!("ok: {} (openmax --check --all lists them)", counts.join(", "))))
}
pub fn report_path(path: &Path, root: &Path) -> PathBuf {
    match path.strip_prefix(root) {
        Ok(r) if root.parent().is_some() && !r.as_os_str().is_empty() => {
            if r.to_string_lossy().starts_with('-') { Path::new(".").join(r) } else { r.to_path_buf() }
        }
        _ => path.to_path_buf(),
    }
}
pub fn check(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, false, None, None) }
pub fn check_for_report(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, true, None, None) }
type Entry = (Finding, Option<String>);
fn record_refs(refs: &mut Option<&mut HashSet<PathBuf>>, root: &Path, cmd: &str, args: &[String]) {
    let Some(set) = refs.as_deref_mut() else { return };
    for raw in std::iter::once(cmd).chain(args.iter().map(String::as_str)).filter(|r| !r.is_empty() && !r.starts_with('-')) {
        let p = root.join(raw);
        if let Ok(c) = fs::canonicalize(&p) { set.insert(c); }
        set.insert(p);
    }
}
fn check_with(root: &Path, data: &Path, for_report: bool, mode_ov: Option<ApprovalMode>, mut refs: Option<&mut HashSet<PathBuf>>) -> Vec<Finding> {
    let shown = |p: &Path| if for_report { report_path(p, root) } else { p.to_path_buf() };
    let mut findings = Vec::new();
    let mode = mode_ov.unwrap_or_else(|| {
        let def = config::load(data).map_or(ApprovalMode::Ask, |s| s.approval_mode);
        trust::approval_mode(data, root, def).unwrap_or_else(|r| { findings.push(Finding::err("trust", data.join("trust.json"), r)); ApprovalMode::Ask })
    });
    let (mut tf, mut tmeta, mut tclamps) = (Vec::<Entry>::new(), Vec::new(), Vec::new());
    for dir in registry::external_tool_dirs(data, root) {
        let mut ps: Vec<_> = sorted_dir_entries(&dir).into_iter().filter(|p| p.is_file() && registry::is_tool_candidate(p)).collect();
        ps.sort_by_key(|p| 2 - hooks::hook_ext_rank(p));
        for path in ps {
            let Some(read) = read_ext_candidate(&path) else { continue };
            let mut id = None;
            let status = match read.and_then(|t| registry::parse_tool_source(&path, &t).map(|s| (t, s))) {
                Ok((_, s)) if tools::TOOL_NAMES.contains(&s.name.as_str()) => Status::Err(format!("'{}' shadows a built-in tool and is ignored", s.name)),
                Ok((text, s)) => {
                    id = Some(s.name.clone());
                    tmeta.push((s.name.clone(), path.clone()));
                    let i = tf.len();
                    tclamps.extend(clamped_reason(&text, ("timeout_secs", " seconds"), "tool", registry::MIN_TIMEOUT_SECS, registry::MAX_TIMEOUT_SECS).into_iter().chain(tool_description_gap(&text, &s.name)).map(|r| (i, r)));
                    let miss = match &s.kind {
                        ToolKind::External(e) => {
                            if registry::is_tool_manifest(&path) { record_refs(&mut refs, root, &e.command, &e.args); }
                            missing_target_reason(&e.command, &e.args, root)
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
            tf.push((Finding::new("tool", path, status), id));
        }
    }
    let tshad = mark_shadowed(&mut tf, false, &shown);
    let tcap = mark_beyond_cap(&mut tf, registry::MAX_EXTERNAL_TOOLS, &tshad, |_| true, "tool cap");
    let known: Vec<String> = tools::TOOL_NAMES.iter().map(|s| (*s).into()).chain(tf.iter().filter(|(f, _)| !matches!(f.status, Status::Err(_))).filter_map(|(_, id)| id.clone())).collect();
    let tex = clamp_findings("tool", &tf, tclamps, &tshad, &tcap);
    findings.extend(tf.into_iter().map(|(f, _)| f).chain(tex));
    let (mut sf, mut smeta, mut snotes) = (Vec::<Entry>::new(), Vec::new(), Vec::new());
    for dir in skills::skill_dirs(data, root) {
        for e in sorted_dir_entries(&dir) {
            if e.is_file() {
                if !e.file_name().is_some_and(name_is_hidden) { findings.push(Finding::warn("path", e, "a skill is a directory holding a SKILL.md, so this file is not read")); }
                continue;
            }
            let path = e.join("SKILL.md");
            if !path.is_file() {
                if !dir_is_empty(&e) {
                    let msg = miscased_skill_file(&e).map(|f| format!("no skill loads from here: SKILL.md is not spelled exactly, but {} is", f.file_name().unwrap_or_default().to_string_lossy()))
                        .or_else(|| nested_skill_md(&e).map(|d| format!("no skill loads from here: a skill's SKILL.md sits at the top of its directory, but the only one is deeper, at {}", d.display())))
                        .unwrap_or_else(|| "no skill loads from here: SKILL.md is not spelled exactly".into());
                    findings.push(Finding::warn("path", e, msg));
                }
                continue;
            }
            let mut id = None;
            let status = match read_and_parse(&path, skills::parse_skill_source) {
                Ok((text, s)) => {
                    id = Some(s.name.clone());
                    smeta.push((s.name.clone(), path.clone()));
                    let i = sf.len();
                    snotes.extend(skill_description_gap(&text, &s.name).into_iter().chain(agent_skills_name_issue(&s.name)).map(|r| (i, r)));
                    if let Some(found) = miscased_skill_file(&e) {
                        let f = found.file_name().unwrap_or_default().to_string_lossy();
                        let exact = fs::read_dir(&e).ok().is_some_and(|rd| rd.flatten().any(|x| x.file_name() == "SKILL.md"));
                        snotes.push((i, if exact { format!("'{}' also holds {f}, which is never read and collides with SKILL.md on a case-folding filesystem; keep exactly one", s.name) } else { format!("'{}' loads from {f} because this filesystem folds case; a case-sensitive checkout drops the skill silently, so rename it SKILL.md", s.name) }));
                    }
                    Status::Ok(format!("skill '{}'", s.name))
                }
                Err(r) => Status::Err(r),
            };
            sf.push((Finding::new("skill", path, status), id));
        }
    }
    let sshad = mark_shadowed(&mut sf, false, &shown);
    mark_beyond_cap(&mut sf, skills::MAX_SKILLS, &sshad, |_| true, "skill cap");
    for (name, _) in prompt::skill_index_costs(root, &skills::discover(data, root)).into_iter().filter(|(_, c)| *c == 0) {
        for (f, _) in sf.iter_mut().filter(|(f, id)| id.as_deref() == Some(name.as_str()) && matches!(f.status, Status::Ok(_))) {
            f.status = Status::Warn(format!("'{name}' parses but is not in the frozen skills index: the {}-byte index budget fills before it, so the model cannot see or invoke it; shorten earlier descriptions or delete skills", prompt::MAX_SKILLS_BYTES));
        }
    }
    apply_ok_notes(&mut sf, snotes);
    findings.extend(sf.into_iter().map(|(f, _)| f));
    let (mut tplf, mut tplnotes) = (Vec::<Entry>::new(), Vec::new());
    for dir in templates::template_dirs(data, root) {
        for path in files_with_extension(&dir, "md") {
            let mut id = None;
            let status = match read_and_parse(&path, templates::parse_template_source) {
                Ok((text, t)) => {
                    id = Some(t.name.clone());
                    tplnotes.extend(template_description_gap(&text, &t.name).map(|r| (tplf.len(), r)));
                    Status::Ok(format!("template /{}", t.name))
                }
                Err(r) => Status::Err(r),
            };
            tplf.push((Finding::new("template", path, status), id));
        }
    }
    mark_shadowed(&mut tplf, false, &shown);
    apply_ok_notes(&mut tplf, tplnotes);
    findings.extend(tplf.into_iter().map(|(f, _)| f));
    let (mut hf, mut hev, mut hex, mut hcl) = (Vec::<Entry>::new(), Vec::new(), Vec::new(), Vec::new());
    for dir in hooks::hook_dirs(data, root) {
        let mut ps: Vec<_> = sorted_dir_entries(&dir).into_iter().filter(|p| p.is_file() && registry::is_tool_candidate(p)).collect();
        ps.sort_by_key(|p| hooks::hook_ext_rank(p));
        for path in ps {
            let Some(read) = read_ext_candidate(&path) else { continue };
            let id = path.file_stem().and_then(|s| s.to_str()).map(str::to_string);
            let status = match read.and_then(|t| hooks::parse_hook_source(&path, &t).map(|h| (t, h))) {
                Ok((text, h)) => {
                    hex.extend(h.tool_filters().iter().filter_map(|f| unknown_tool_reason(f, &known, &path, root, "this hook never runs", false)).map(|r| Finding::warn("hook", path.clone(), r)));
                    let (i, max_t) = (hf.len(), hooks::max_timeout_secs(h.event, h.blocking));
                    if let Some(mut r) = clamped_reason(&text, ("timeout_secs", " seconds"), "hook", hooks::MIN_TIMEOUT_SECS, max_t) {
                        if h.gates() { r.push_str("; a gate that times out blocks"); } else if h.event == HookEvent::TurnEnd { r.push_str(&format!("; with `blocking = true`, a completion gate may set up to {}", tools::BASH_MAX_TIMEOUT_SECS)); }
                        hcl.push((i, r));
                    }
                    hcl.extend(clamped_reason(&text, ("max_refusals", ""), "gate's max_refusals", 1, hooks::MAX_TURN_END_CONTINUATIONS as u64).map(|r| (i, r)));
                    hev.push(Some(h.event.as_str()));
                    if h.is_declarative() { Status::Ok(format!("declarative hook on {}", h.event.as_str())) } else {
                        if registry::is_tool_manifest(&path) { record_refs(&mut refs, root, &h.command, &h.args); }
                        match missing_target_reason(&h.command, &h.args, root) {
                            Some((rep, r)) => Status::Warn(format!("{r}; {rep}")),
                            None if h.event == HookEvent::TurnEnd && !h.blocking => Status::Ok("hook on turn_end (observer: exit status is ignored; `blocking = true` gates completion)".into()),
                            None => Status::Ok(format!("hook on {}", hooks::shape_name(h.event.as_str(), h.blocking))),
                        }
                    }
                }
                Err(r) => { hev.push(None); Status::Err(r) }
            };
            hf.push((Finding::new("hook", path, status), id));
        }
    }
    let hshad = mark_shadowed(&mut hf, true, &shown);
    let mut hcap = HashSet::new();
    for e in HookEvent::ALL {
        let ev = e.as_str();
        hcap.extend(mark_beyond_cap(&mut hf, hooks::MAX_HOOKS_PER_EVENT, &hshad, |i| hev.get(i).copied().flatten() == Some(ev), &format!("{ev} hook cap")));
    }
    if let Some(r) = hooks::Hooks::discover_for_mode(root, data, mode).fail_closed_reason() { hex.push(Finding::err("hook", root.join(".openmax/hooks"), r)); }
    hex.extend(clamp_findings("hook", &hf, hcl, &hshad, &hcap));
    findings.extend(hf.into_iter().map(|(f, _)| f).chain(hex));
    for path in permissions::permission_files(data, root) {
        let Some(res) = permissions::check_file_for_mode(&path, data, mode) else { continue };
        match res {
            Ok((rtools, ign)) => {
                for (i, ts) in rtools.iter().enumerate() {
                    let cons = format!("rule {} never matches", i + 1);
                    findings.extend(ts.iter().filter_map(|t| unknown_tool_reason(t, &known, &path, root, &cons, true)).map(|r| Finding::warn("permissions", path.clone(), r)));
                }
                let drop_n = ign.map_or(0, |(reason, d)| {
                    let msg = if for_report { reason.strip_prefix(&format!("{}: ", path.display())).unwrap_or(&reason).into() } else { reason };
                    findings.push(Finding::warn("permissions", path.clone(), msg));
                    d
                });
                let sum = if drop_n > 0 { format!("{} rules, {drop_n} global allow(s) ignored outside auto", rtools.len()) } else { format!("{} rules", rtools.len()) };
                findings.push(Finding::ok("permissions", path, sum));
            }
            Err(r) => findings.push(Finding::err("permissions", path, r)),
        }
    }
    if mode_ov.is_some() {
        findings.extend(memory_findings(root).into_iter().chain(unread_paths(root)));
        return findings;
    }
    let ppath = providers::providers_path(data);
    if let Some(res) = providers::check_file(&ppath) {
        match res {
            Ok((n, uks)) => {
                findings.extend(uks.into_iter().map(|r| Finding::warn("providers", ppath.clone(), r)));
                findings.push(Finding::ok("providers", ppath, format!("{n} providers")));
            }
            Err(r) => findings.push(Finding::err("providers", ppath, r)),
        }
    }
    let spath = config::settings_path(data);
    if spath.exists() {
        let status = match config::load(data) {
            Err(r) => Status::Err(format!("{r}; the next launch will refuse to start (exit 2) until this parses")),
            Ok(s) => match providers::resolve(&s, data) {
                Err(r) => Status::Warn(format!("parses, but every turn will refuse until this resolves: {}; read at launch, not hot (openmax --spec settings)", r.to_string().lines().next().unwrap_or_default().trim_end_matches('.'))),
                Ok(ep) => {
                    let def = Settings::default().max_tokens;
                    let ent = ep.provider.as_ref().and_then(|p| providers::load_providers(data).remove(p)).and_then(|p| p.models.into_iter().find(|m| m.id == ep.model)?.max_tokens);
                    let from = if s.max_tokens != def { "settings" } else if ent.is_some_and(|e| e <= ep.max_tokens) { "the model entry" } else if ep.chatgpt.is_some() { "the default, a local reserve on this route" } else if ep.wire_api == WireApi::ChatCompletions || ent.is_some() { "the default" } else { "" };
                    let src = if ent.is_some() { "the model entry" } else if ep.reports_cuts && ep.reply_ceiling > 4 * def { "a quarter of the window" } else { "four times the default" };
                    let up = if ep.reply_ceiling > ep.max_tokens { format!(", raised up to {} ({src}) while replies are cut in a row", ep.reply_ceiling) } else { String::new() };
                    let row = format!("model {} via {}, {}-token window, reply limit max_tokens = {}", ep.model, ep.provider.as_deref().unwrap_or("base_url"), ep.context_tokens, ep.max_tokens);
                    if !from.is_empty() { Status::Ok(format!("{row} from {from}{up}; read at launch, not hot (openmax --spec settings)")) }
                    else { Status::Warn(format!("{row}, the default{up}: a reply longer than the limit, its reasoning included, is cut, and once the limit can grow no further, four more cuts in a row before any tool call end the turn; set max_tokens on the model's providers.json entry to its documented output maximum, the most a reply may be raised to (4096 counts as chosen only on the entry, since every settings save writes 4096 when it is unset); read at launch, not hot (openmax --spec settings)")) }
                }
            },
        };
        findings.push(Finding::new("settings", spath, status));
    }
    if let Some((path, reason)) = sessions::index_damage(data) {
        let aside = (1..).map(|n| path.with_extension(if n == 1 { "json.damaged".into() } else { format!("json.damaged-{n}") })).find(|p| fs::symlink_metadata(p).is_err()).unwrap();
        let idx = shell_quote(&path);
        findings.push(Finding::err("sessions", path, format!("{reason}; close every openmax, then move it aside to start a new index: mv -n {idx} {} && test ! -e {idx} || {{ echo 'the index was not moved; run openmax --check again'; false; }}", shell_quote(&aside))));
    }
    findings.extend(memory_findings(root).into_iter().chain(unread_paths(root)).chain(global_unread_paths(data)).chain(hygiene_findings(root, data, &tmeta, &smeta)));
    if findings.iter().any(|f| !matches!(f.status, Status::Ok(_))) && trust::is_trusted(data, root) == Ok(false) {
        findings.insert(0, Finding::warn("trust", root.to_path_buf(), format!("this project is not trusted, so these rows were graded in {} mode, the settings default; `{}` trusts it in auto mode", mode.as_str(), trust_command(root))));
    }
    findings
}
pub fn shell_quote(path: &Path) -> String { format!("'{}'", path.to_string_lossy().replace('\'', "'\\''")) }
pub fn trust_command(project: &Path) -> String { format!("cd {} && openmax --trust-project", shell_quote(project)) }
fn name_is_hidden(name: &std::ffi::OsStr) -> bool { name.to_string_lossy().starts_with('.') }
fn dir_has_md(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return false };
    rd.flatten().map(|e| e.path()).filter(|p| !p.file_name().is_some_and(name_is_hidden))
        .any(|p| if p.is_dir() { dir_has_md(&p) } else { p.extension().is_some_and(|e| e == "md") })
}
fn memory_findings(project_root: &Path) -> Vec<Finding> {
    let mut findings = Vec::new();
    let dir = project_root.join(memory::MEMORY_DIR);
    let Some((root, target)) = memory::project_memory_dir(project_root) else {
        if dir.is_dir() { findings.push(Finding::warn("memory", dir, "memory directory must resolve inside the project")); }
        return findings;
    };
    let Ok(rd) = fs::read_dir(target) else { return findings };
    let scan = memory::scan(project_root, memory::unix_now());
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let (path, name) = (dir.join(&fname), fname.to_string_lossy());
        if name.starts_with('.') { continue; }
        let tgt = memory::local_path(&root, &entry.path());
        if let Some(t) = tgt.as_ref().filter(|p| p.is_dir()) {
            if dir_has_md(t) { findings.push(Finding::warn("memory", path, format!("memory is flat: .md notes under {name}/ are never indexed; move them directly into .openmax/memory/"))); }
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let is_file = tgt.is_some_and(|p| p.is_file());
        if let Some(m) = scan.entries.iter().find(|e| e.name == stem && is_file) {
            let vis = if m.in_index { "indexed at the next prompt freeze (session start, /reload, or any refreeze); a running session sees it once its prefix rebuilds".to_string() }
                else { format!("{MEMORY_NOT_INDEXED} (unused; a read_file revives it)") };
            let st = if m.description_clipped() {
                Status::Warn(format!("memory '{stem}' is {vis}, but its first line runs past the {}-char index cap: the line a future session reads is clipped there, so keep it a one-line summary and put the rest in the body", memory::MAX_DESCRIPTION_CHARS))
            } else { Status::Ok(format!("memory '{stem}' — {vis}")) };
            findings.push(Finding::new("memory", path, st));
            continue;
        }
        let reason = if path.extension().and_then(|e| e.to_str()) != Some("md") { "only .md files are memories; this file is never indexed" }
            else if stem.is_empty() || stem.len() > 64 || !stem.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') { "memory names are 1-64 chars of [a-z0-9-]; rename it to be indexed" }
            else if !is_file { "memory must resolve to a regular file inside the project" }
            else { "no describable first line; give it one non-empty line to be indexed" };
        findings.push(Finding::warn("memory", path, reason));
    }
    findings
}
#[derive(Debug)]
pub struct ExampleVerdict { pub tool: String, pub path: PathBuf, pub result: Result<(), String> }
const RUN_EXAMPLES_STACK: &str = "OPENMAX_RUN_EXAMPLES";
const EXAMPLE_DETAIL_CHARS: usize = 2_000;
pub async fn run_examples(root: &Path, data: &Path, report: impl FnMut(&ExampleVerdict)) -> Result<Vec<ExampleVerdict>, String> {
    run_examples_within(root, data, &std::env::var(RUN_EXAMPLES_STACK).unwrap_or_default(), report).await
}
async fn run_examples_within(root: &Path, data: &Path, stack: &str, mut report: impl FnMut(&ExampleVerdict)) -> Result<Vec<ExampleVerdict>, String> {
    use crate::{hooks::PreToolResult, permissions::PermissionDecision};
    let rkey = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()).display().to_string();
    if stack.lines().any(|r| r == rkey) { return Err(format!("examples for {rkey} are already running in a parent process; an example must not invoke openmax --run-examples")); }
    if !trust::is_trusted(data, root)? { return Err(format!("project {} is not trusted; inspect it, then trust it once from a terminal with `{}`", root.display(), trust_command(root))); }
    let settings = config::load(data)?;
    let caps = tools::OutputCaps::from_settings(&settings, providers::resolve(&settings, data).ok().map(|e| e.context_tokens));
    let mode = trust::approval_mode(data, root, settings.approval_mode)?;
    let (hooks, perms, reg) = (hooks::Hooks::discover_for_mode(root, data, mode), permissions::Permissions::discover_for_mode(root, data, mode), registry::Registry::build(data, root));
    let (spawned, cancel) = (std::env::var_os("OPENMAX_SESSION").is_some(), std::sync::Arc::new(crate::state::CancelToken::default()));
    watch_cancel_signals(cancel.clone());
    let outer = std::env::var_os(RUN_EXAMPLES_STACK);
    std::env::set_var(RUN_EXAMPLES_STACK, if stack.is_empty() { rkey } else { format!("{stack}\n{rkey}") });
    let mut results = Vec::new();
    for spec in &reg.tools {
        let ToolKind::External(ext) = &spec.kind else { continue };
        let Some(ex) = &ext.example else { continue };
        let gate = match hooks.pre_tool_use("check", &spec.name, &ex.args, root, &cancel).await {
            PreToolResult::Block { reason } => Some(format!("blocked by pre_tool_use: {reason}")),
            PreToolResult::Cancelled => Some("cancelled".into()),
            PreToolResult::Allow => match perms.evaluate(&spec.name, &ex.args) {
                PermissionDecision::Deny { reason } => Some(reason),
                PermissionDecision::Ask if mode != ApprovalMode::Auto => Some("permission rule requires human approval of this tool; examples cannot prompt (change the rule to effect = \"allow\" to run it unattended)".into()),
                _ if spec.mutating && mode == ApprovalMode::Readonly => Some("approval_mode is readonly; mutating tools are disabled".into()),
                _ if spec.mutating && mode == ApprovalMode::Ask && spawned => Some("approval_mode is ask and this process was started from an agent session; ask the user to run openmax --check --run-examples".into()),
                _ => None,
            },
        };
        let result = match gate {
            Some(r) => Err(r),
            None => example_verdict(&reg.execute(&spec.name, &ex.args, data, root, caps, cancel.clone()).await, ex),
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
    if !outcome.ok { return Err(format!("example run failed; got:\n{}", detail(&outcome.output))); }
    let Some(pat) = &example.expect_regex else { return Ok(()) };
    let re = regex::Regex::new(pat).map_err(|e| crate::text::one_line(&format!("example.expect_regex does not compile: {e}")))?;
    if re.is_match(outcome.output.trim_end()) { Ok(()) } else { Err(format!("want expect_regex {pat:?}, got:\n{}", detail(&outcome.output))) }
}
fn detail(output: &str) -> String {
    let text = output.trim_end();
    if text.is_empty() { return "        (no output)".into(); }
    let start = text.char_indices().rev().take(EXAMPLE_DETAIL_CHARS).last().map_or(0, |(i, _)| i);
    let mut lines = if start > 0 { vec!["        ...".into()] } else { Vec::new() };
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
    let Ok(u) = sessions::load_extension_usage(data, root) else { return Vec::new() };
    if u.total_calls < 50 { return Vec::new(); }
    let mut out = Vec::new();
    for (k, es, map, verb, tail) in [
        ("tool", tools, &u.tools, "called", "; its schema is pure prompt tax - consider deleting it"),
        ("skill", skills, &u.skills, "read", "; consider deleting or merging it"),
    ] {
        for (n, p) in es.iter().filter(|(n, _)| map.get(n).map_or(0, |e| e.calls) == 0) {
            out.push(Finding::warn(k, p.clone(), format!("'{n}' was never {verb} across {} recorded calls{tail}", u.total_calls)));
        }
    }
    out
}
fn unknown_tool_reason(tool: &str, known: &[String], path: &Path, root: &Path, cons: &str, wild: bool) -> Option<String> {
    if (wild && tool == "*") || !path.starts_with(root) || known.iter().any(|k| k == tool) { return None; }
    let hint = known.iter().find(|k| near(k, tool)).map_or(String::new(), |k| format!(", did you mean '{k}'"));
    Some(format!("no tool named '{tool}' exists in this project, so {cons}{hint}"))
}
pub(crate) fn missing_command_reason(command: &str, root: &Path) -> Option<(String, String)> {
    let cmd = command.trim();
    if cmd.is_empty() { return None; }
    if cmd.contains('/') {
        let path = root.join(cmd);
        if !path.is_file() { return Some(("create it".into(), format!("command '{cmd}' does not exist from the project root"))); }
        #[cfg(unix)]
        if !fs::metadata(&path).is_ok_and(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0) {
            return Some((format!("run `chmod +x {}`", shell_quote(Path::new(cmd))), format!("command '{cmd}' exists but is not executable")));
        }
        return None;
    }
    let found = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()));
    (!found).then(|| ("install it".into(), format!("command '{cmd}' is not on PATH")))
}
fn missing_target_reason(command: &str, args: &[String], root: &Path) -> Option<(String, String)> {
    missing_command_reason(command, root).or_else(|| {
        let s = hooks::missing_interpreter_script(command, args, root)?;
        Some(("create it".into(), format!("command '{}' runs '{s}', which does not exist from the project root", command.trim())))
    })
}
fn apply_ok_notes(entries: &mut [Entry], notes: Vec<(usize, String)>) {
    for (i, r) in notes { if matches!(entries[i].0.status, Status::Ok(_)) { entries[i].0.status = Status::Warn(r); } }
}
fn clamp_findings(kind: &'static str, es: &[Entry], clamps: Vec<(usize, String)>, shad: &HashSet<usize>, cap: &HashSet<usize>) -> Vec<Finding> {
    clamps.into_iter().filter(|(i, _)| !shad.contains(i) && !cap.contains(i)).map(|(i, r)| Finding::warn(kind, es[i].0.path.clone(), r)).collect()
}
fn clamped_reason(text: &str, (key, unit): (&str, &str), what: &str, min: u64, max: u64) -> Option<String> {
    let w = toml::from_str::<toml::Value>(text).ok().and_then(|v| v.as_table()?.get(key)?.as_integer())
        .or_else(|| serde_json::from_str::<serde_json::Value>(text).ok()?.get(key)?.as_i64())
        .or_else(|| registry::extract_openmax_header(text).ok().flatten().and_then(|h| serde_json::from_str::<serde_json::Value>(&h).ok()?.get(key)?.as_i64()))?;
    let eff = w.clamp(min as i64, max as i64);
    (w != eff).then(|| format!("{key} = {w} is outside the documented {min}..{max} range, so this {what} is clamped to {eff}{unit}, not {w}"))
}
fn desc_cap(w: &str, cap: usize, pfx: &str, fld: &str, where_: &str, tail: &str) -> Option<String> {
    let n = w.chars().count();
    (n > cap).then(|| format!("'{pfx}' has a {n}-char `{fld}`, past the {cap}-char cap: {where_} shows the first {cap} chars and cuts the rest{tail}"))
}
fn tool_description_gap(text: &str, name: &str) -> Option<String> {
    let w = registry::raw_description(text)?;
    if w.trim().is_empty() { return Some(format!("'{name}' has an empty `description`: the schema line is the model's only knowledge of this tool, and it says nothing")); }
    desc_cap(&w, registry::MAX_EXTERNAL_DESC_CHARS, name, "description", "the schema", ", so whatever the tail says never reaches the model")
}
fn template_description_gap(text: &str, name: &str) -> Option<String> {
    desc_cap(&templates::raw_description(text)?, templates::MAX_TEMPLATE_DESC_CHARS, &format!("/{name}"), "description:", "the completion popup", "")
}
fn skill_description_gap(text: &str, name: &str) -> Option<String> {
    let w = skills::raw_description(text);
    if w.as_deref().is_none_or(|s| s.trim().is_empty()) {
        let how = if w.is_some() { "an empty" } else { "no" };
        return Some(format!("'{name}' has {how} `description:`, so its line in the frozen skills index is a bare name: the index line cannot say when to use it, and the model has nothing else to go on"));
    }
    desc_cap(&w.unwrap_or_default(), skills::MAX_SKILL_DESC_CHARS, name, "description:", "the frozen skills index", ", so whatever the tail says (often the \"when\") never reaches the model")
}
fn mark_shadowed(entries: &mut [Entry], first_wins: bool, shown: &dyn Fn(&Path) -> PathBuf) -> HashSet<usize> {
    let mut win = HashMap::new();
    for (i, (_, id)) in entries.iter().enumerate() {
        if let Some(id) = id.as_ref().filter(|id| !first_wins || !win.contains_key(*id)) { win.insert(id.clone(), i); }
    }
    let sh: Vec<_> = entries.iter().enumerate().filter_map(|(i, (_, id))| {
        let (id, w) = (id.as_ref()?, *win.get(id.as_ref()?)?);
        (w != i).then(|| (i, id.clone(), entries[w].0.path.clone()))
    }).collect();
    sh.into_iter().map(|(i, id, wp)| {
        let k = entries[i].0.kind;
        entries[i].0.status = Status::Warn(format!("shadowed by {}, where {k} '{id}' resolves", shown(&wp).display()));
        i
    }).collect()
}
fn mark_beyond_cap(entries: &mut [Entry], cap: usize, shad: &HashSet<usize>, scope: impl Fn(usize) -> bool, what: &str) -> HashSet<usize> {
    let mut live: Vec<_> = entries.iter().enumerate().filter(|(i, _)| !shad.contains(i) && scope(*i)).filter_map(|(i, (_, id))| id.clone().map(|id| (id, i))).collect();
    live.sort();
    live.into_iter().skip(cap).map(|(id, i)| {
        entries[i].0.status = Status::Err(format!("'{id}' is beyond the {cap}-file {what} and never loads: consolidate or delete files"));
        i
    }).collect()
}
const PROJECT_DIRS: &[(&str, &str)] = &[(".openmax", "tools"), (".openmax", "hooks"), (".openmax", "memory"), (".agents", "skills"), (".agents", "prompts")];
const GLOBAL_DIRS: &[&str] = &["tools", "hooks", "skills", "prompts"];
const CONFIG_EXTENSIONS: &[&str] = &["yaml", "yml", "json", "ini", "cfg", "conf", "txt"];
fn wrong_ext_for(dir: &Path, child: &str, label: &str) -> Vec<Finding> {
    let (ok, fmt): (&[&str], &str) = match child {
        "tools" | "hooks" => (&["toml", "json", "py", "sh", "bash", "js", "mjs"], ".toml, .json, or @openmax script"),
        "prompts" => (&["md"], ".md"),
        _ => return Vec::new(),
    };
    sorted_dir_entries(dir).into_iter()
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| !ok.contains(&e) && (CONFIG_EXTENSIONS.contains(&e) || e == "toml" || ok.iter().any(|w| near(e, w)))))
        .map(|p| Finding::warn("path", p, format!("not read; {label} is read as {fmt} only")))
        .collect()
}
fn unread_paths(root: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    for parent in [".openmax", ".agents"] {
        for path in sorted_dir_entries(&root.join(parent)) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
            let n = name.as_str();
            if path.is_file() {
                if !(parent == ".openmax" && matches!(n, "permissions.toml" | "permissions.json")) && path.extension().is_some_and(|e| e == "toml" || e == "md") {
                    out.push(Finding::warn("path", path, format!("nothing reads files directly in {parent}/; run openmax --spec tools (or skills, prompts, hooks, permissions, memory) for where each surface lives")));
                }
            } else if PROJECT_DIRS.contains(&(parent, n)) { out.extend(wrong_ext_for(&path, n, &format!("{parent}/{n}/"))); }
            else if !dir_is_empty(&path) {
                let msg = PROJECT_DIRS.iter().find(|(p, c)| *c == n && *p != parent).map(|(o, _)| format!("not read; {n} live in {o}/{n}/"))
                    .or_else(|| PROJECT_DIRS.iter().find(|(p, c)| *p == parent && (near(c, n) || is_regular_plural(c, n))).map(|(_, c)| format!("not read; did you mean {parent}/{c}/")));
                if let Some(m) = msg { out.push(Finding::warn("path", path, m)); }
            }
        }
    }
    out
}
pub fn validate_written_paths(paths: &[String], root: &Path, data_dir: &Path, mode: ApprovalMode) -> Vec<String> {
    let targets: Vec<(String, PathBuf)> = paths.iter().filter_map(|raw| {
        let p = Path::new(raw);
        let rel = p.strip_prefix(root).unwrap_or(p).to_string_lossy();
        let rel = rel.strip_prefix("./").unwrap_or(&rel);
        (rel.starts_with(".openmax/") || rel.starts_with(".agents/")).then(|| (rel.into(), root.join(rel)))
    }).collect();
    if targets.is_empty() { return Vec::new(); }
    let mut refs = HashSet::new();
    let findings = check_with(root, data_dir, false, Some(mode), Some(&mut refs));
    let mut out = Vec::new();
    for (rel, abs) in &targets {
        let before = out.len();
        for f in findings.iter().filter(|f| !matches!(f.status, Status::Ok(_)) && (f.path == *abs || (f.path.is_dir() && abs.starts_with(&f.path) && matches!(f.kind, "path" | "memory")))) {
            out.push(format!("{rel}: {}", f.status.summary()));
        }
        let no_hdr = out.len() == before && abs.is_file() && registry::is_script_ext(abs)
            && (rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/"))
            && fs::read_to_string(abs).ok().is_some_and(|t| matches!(registry::extract_openmax_header(&t), Ok(None)));
        if no_hdr && !refs.contains(abs) && !fs::canonicalize(abs).ok().is_some_and(|c| refs.contains(&c)) {
            out.push(format!("{rel}: script has no '@openmax' header in first 32 lines (add `# @openmax {{...}}` or reference it from a manifest)"));
        }
    }
    out
}
fn global_unread_paths(data_dir: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    for path in sorted_dir_entries(data_dir) {
        let Some(name) = path.is_dir().then(|| path.file_name().and_then(|n| n.to_str())).flatten() else { continue };
        if let Some(&c) = GLOBAL_DIRS.iter().find(|&&c| c == name) { out.extend(wrong_ext_for(&path, c, &format!("the global {c}/"))); }
        else if !dir_is_empty(&path) {
            if let Some(c) = GLOBAL_DIRS.iter().find(|c| near(c, name)) { out.push(Finding::warn("path", path, format!("not read; did you mean the global {c}/"))); }
        }
    }
    out
}
fn agent_skills_name_issue(name: &str) -> Option<String> {
    let len = name.chars().count();
    let issues: Vec<&str> = [
        (len == 0 || len > 64, "must be 1 to 64 characters"),
        (!name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "may hold only lowercase letters, digits, and hyphens"),
        (name.starts_with('-') || name.ends_with('-'), "must not start or end with a hyphen"),
        (name.contains("--"), "must not contain consecutive hyphens"),
    ].into_iter().filter_map(|(b, m)| b.then_some(m)).collect();
    (!issues.is_empty()).then(|| format!("skill name '{name}' is not a portable Agent Skills name ({}); Open Max loads it, but a standard skills consumer will not", issues.join("; ")))
}
fn miscased_skill_file(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n != "SKILL.md" && n.eq_ignore_ascii_case("SKILL.md")))
}
fn dir_is_empty(dir: &Path) -> bool { fs::read_dir(dir).map_or(true, |mut rd| rd.next().is_none()) }
fn nested_skill_md(dir: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.')) else { continue };
        if path.is_dir() { if let Some(f) = nested_skill_md(&path) { return Some(PathBuf::from(name).join(f)); } }
        else if name == "SKILL.md" { return Some(PathBuf::from(name)); }
    }
    None
}
pub(crate) fn near(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (long, short) = if a.len() >= b.len() { (&a, &b) } else { (&b, &a) };
    if a == b || long.len() - short.len() > 1 { return false; }
    let Some(i) = (0..short.len()).find(|&i| long[i] != short[i]) else { return true };
    if long.len() > short.len() { return long[i + 1..] == short[i..]; }
    long[i + 1..] == short[i + 1..] || (i + 1 < long.len() && long[i] == short[i + 1] && long[i + 1] == short[i] && long[i + 2..] == short[i + 2..])
}
fn is_regular_plural(s: &str, cand: &str) -> bool {
    let pl = match s.strip_suffix('y') {
        Some(st) if st.ends_with(|c: char| !"aeiou".contains(c)) => format!("{st}ies"),
        _ if s.ends_with(['s', 'x', 'z']) || s.ends_with("ch") || s.ends_with("sh") => format!("{s}es"),
        _ => format!("{s}s"),
    };
    cand == pl
}
fn read_and_parse<T>(path: &Path, parse: fn(&Path, &str) -> Result<T, String>) -> Result<(String, T), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse(path, &text).map(|v| (text, v))
}
fn read_ext_candidate(path: &Path) -> Option<Result<String, String>> {
    match fs::read_to_string(path) {
        Ok(t) if registry::is_script_ext(path) && matches!(registry::extract_openmax_header(&t), Ok(None)) => None,
        Ok(t) => Some(Ok(t)),
        Err(_) if registry::is_script_ext(path) => None,
        Err(e) => Some(Err(format!("unreadable: {e}"))),
    }
}
fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let mut ps: Vec<_> = fs::read_dir(dir).ok().into_iter().flatten().flatten().map(|e| e.path()).collect();
    ps.sort();
    ps
}
fn files_with_extension(dir: &Path, ext: &str) -> Vec<PathBuf> {
    sorted_dir_entries(dir).into_iter().filter(|p| p.extension().is_some_and(|e| e == ext) && p.is_file()).collect()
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
}
