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
    pub fn summary(&self) -> &str {
        match self { Status::Ok(s) | Status::Warn(s) | Status::Err(s) => s }
    }
    pub fn as_str(&self) -> &'static str {
        match self { Status::Ok(_) => "ok", Status::Warn(_) => "warn", Status::Err(_) => "err" }
    }
}
#[derive(Debug)]
pub struct Finding { pub kind: &'static str, pub path: PathBuf, pub status: Status }
impl Finding {
    fn ok(kind: &'static str, path: PathBuf, msg: impl Into<String>) -> Self {
        Self { kind, path, status: Status::Ok(msg.into()) }
    }
    fn warn(kind: &'static str, path: PathBuf, msg: impl Into<String>) -> Self {
        Self { kind, path, status: Status::Warn(msg.into()) }
    }
    fn err(kind: &'static str, path: PathBuf, msg: impl Into<String>) -> Self {
        Self { kind, path, status: Status::Err(msg.into()) }
    }
}
pub fn has_errors(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Err(_))) }
pub fn has_warnings(findings: &[Finding]) -> bool { findings.iter().any(|f| matches!(f.status, Status::Warn(_))) }
const MEMORY_NOT_INDEXED: &str = "faded from the index";
pub fn default_report(findings: &[Finding]) -> (Vec<&Finding>, Option<String>) {
    let flagged: Vec<&Path> = findings.iter().filter(|f| !matches!(f.status, Status::Ok(_))).map(|f| f.path.as_path()).collect();
    let (mut rows, mut counted, mut not_indexed) = (Vec::new(), Vec::<(&str, Vec<&Path>)>::new(), 0usize);
    for f in findings {
        if !matches!(f.status, Status::Ok(_)) || f.kind == "hook" || flagged.contains(&f.path.as_path()) {
            rows.push(f);
            continue;
        }
        if f.kind == "memory" && f.status.summary().contains(MEMORY_NOT_INDEXED) { not_indexed += 1; }
        match counted.iter_mut().find(|(k, _)| *k == f.kind) {
            Some((_, paths)) if paths.contains(&f.path.as_path()) => {}
            Some((_, paths)) => paths.push(&f.path),
            None => counted.push((f.kind, vec![&f.path])),
        }
    }
    if counted.is_empty() { return (rows, None); }
    let counts: Vec<String> = counted.into_iter().map(|(kind, paths)| match (kind, paths.len()) {
        ("memory", n) => {
            let noun = if n == 1 { "memory" } else { "memories" };
            if not_indexed == 0 { format!("{n} {noun}") } else { format!("{n} {noun} ({not_indexed} not in the index)") }
        }
        (k, 1) if k.ends_with('s') => format!("1 {k} file"),
        (k, n) if k.ends_with('s') => format!("{n} {k} files"),
        (k, 1) => format!("1 {k}"),
        (k, n) => format!("{n} {k}s"),
    }).collect();
    (rows, Some(format!("ok: {} (openmax --check --all lists them)", counts.join(", "))))
}
pub fn report_path(path: &Path, root: &Path) -> PathBuf {
    match path.strip_prefix(root) {
        Ok(rest) if root.parent().is_none() || rest.as_os_str().is_empty() => path.to_path_buf(),
        Ok(rest) if rest.to_string_lossy().starts_with('-') => Path::new(".").join(rest),
        Ok(rest) => rest.to_path_buf(),
        Err(_) => path.to_path_buf(),
    }
}
pub fn check(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, false) }
pub fn check_for_report(project_root: &Path, data_dir: &Path) -> Vec<Finding> { check_with(project_root, data_dir, true) }
type Entry = (Finding, Option<String>);
fn check_with(project_root: &Path, data_dir: &Path, for_report: bool) -> Vec<Finding> {
    let shown = |p: &Path| if for_report { report_path(p, project_root) } else { p.to_path_buf() };
    let mut findings = Vec::new();
    let default = config::load(data_dir).map_or(ApprovalMode::Ask, |s| s.approval_mode);
    let mode = match trust::approval_mode(data_dir, project_root, default) {
        Ok(m) => m,
        Err(r) => { findings.push(Finding::err("trust", data_dir.join("trust.json"), r)); ApprovalMode::Ask }
    };
    let (mut tools_found, mut tool_meta, mut tool_clamps) = (Vec::<Entry>::new(), Vec::new(), Vec::new());
    for dir in registry::external_tool_dirs(data_dir, project_root) {
        let mut paths: Vec<_> = sorted_dir_entries(&dir).into_iter().filter(|p| p.is_file() && registry::is_tool_manifest(p)).collect();
        paths.sort_by_key(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"));
        for path in paths {
            let mut id = None;
            let status = match read_and_parse(&path, registry::parse_tool_source) {
                Ok((_, s)) if tools::TOOL_NAMES.contains(&s.name.as_str()) => {
                    Status::Err(format!("'{}' shadows a built-in tool and is ignored", s.name))
                }
                Ok((text, s)) => {
                    id = Some(s.name.clone());
                    tool_meta.push((s.name.clone(), path.clone()));
                    if let Some(r) = clamped_reason(&text, ("timeout_secs", " seconds"), "tool", registry::MIN_TIMEOUT_SECS, registry::MAX_TIMEOUT_SECS) {
                        tool_clamps.push((tools_found.len(), r));
                    }
                    if let Some(r) = tool_description_gap(&text, &s.name) {
                        tool_clamps.push((tools_found.len(), r));
                    }
                    let missing = match &s.kind {
                        ToolKind::External(ext) => missing_target_reason(&ext.command, &ext.args, project_root),
                        ToolKind::Builtin => None,
                    };
                    match missing {
                        Some((_, r)) => Status::Warn(r),
                        None if mode == ApprovalMode::Readonly && s.mutating => Status::Warn(format!("tool '{}' is mutating and disabled in readonly", s.name)),
                        None => Status::Ok(format!("tool '{}'", s.name)),
                    }
                }
                Err(r) => Status::Err(r),
            };
            tools_found.push((Finding { kind: "tool", path, status }, id));
        }
    }
    let tool_shadows = mark_shadowed(&mut tools_found, false, &shown);
    let tool_capped = mark_beyond_cap(&mut tools_found, registry::MAX_EXTERNAL_TOOLS, &tool_shadows, |_| true, "tool cap");
    let known_tools: Vec<String> = tools::TOOL_NAMES.iter().map(|s| (*s).to_string())
        .chain(tools_found.iter().filter(|(f, _)| !matches!(f.status, Status::Err(_))).filter_map(|(_, id)| id.clone()))
        .collect();
    let tool_extras = clamp_findings("tool", &tools_found, tool_clamps, &tool_shadows, &tool_capped);
    findings.extend(tools_found.into_iter().map(|(f, _)| f));
    findings.extend(tool_extras);
    let (mut skills_found, mut skill_meta, mut skill_notes) = (Vec::<Entry>::new(), Vec::new(), Vec::new());
    for dir in skills::skill_dirs(data_dir, project_root) {
        for entry in sorted_dir_entries(&dir) {
            if entry.is_file() {
                if !entry.file_name().is_some_and(name_is_hidden) {
                    findings.push(Finding::warn("path", entry, "a skill is a directory holding a SKILL.md, so this file is not read"));
                }
                continue;
            }
            let path = entry.join("SKILL.md");
            if !path.is_file() {
                if !dir_is_empty(&entry) {
                    let msg = if let Some(found) = miscased_skill_file(&entry) {
                        format!("no skill loads from here: SKILL.md is not spelled exactly, but {} is", found.file_name().unwrap_or_default().to_string_lossy())
                    } else if let Some(deep) = nested_skill_md(&entry) {
                        format!("no skill loads from here: a skill's SKILL.md sits at the top of its directory, but the only one is deeper, at {}", deep.display())
                    } else {
                        "no skill loads from here: SKILL.md is not spelled exactly".into()
                    };
                    findings.push(Finding::warn("path", entry, msg));
                }
                continue;
            }
            let mut id = None;
            let status = match read_and_parse(&path, skills::parse_skill_source) {
                Ok((text, s)) => {
                    id = Some(s.name.clone());
                    skill_meta.push((s.name.clone(), path.clone()));
                    if let Some(r) = skill_description_gap(&text, &s.name) { skill_notes.push((skills_found.len(), r)); }
                    if let Some(found) = miscased_skill_file(&entry) {
                        let found = found.file_name().unwrap_or_default().to_string_lossy().to_string();
                        let exact = fs::read_dir(&entry).ok().is_some_and(|rd| rd.flatten().any(|e| e.file_name() == "SKILL.md"));
                        let reason = if exact {
                            format!("'{}' also holds {found}, which is never read and collides with SKILL.md on a case-folding filesystem; keep exactly one", s.name)
                        } else {
                            format!("'{}' loads from {found} because this filesystem folds case; a case-sensitive checkout drops the skill silently, so rename it SKILL.md", s.name)
                        };
                        skill_notes.push((skills_found.len(), reason));
                    }
                    if let Some(r) = agent_skills_name_issue(&s.name) { skill_notes.push((skills_found.len(), r)); }
                    Status::Ok(format!("skill '{}'", s.name))
                }
                Err(r) => Status::Err(r),
            };
            skills_found.push((Finding { kind: "skill", path, status }, id));
        }
    }
    let skill_shadows = mark_shadowed(&mut skills_found, false, &shown);
    mark_beyond_cap(&mut skills_found, skills::MAX_SKILLS, &skill_shadows, |_| true, "skill cap");
    for (name, chars) in prompt::skill_index_costs(project_root, &skills::discover(data_dir, project_root)) {
        if chars > 0 { continue; }
        for (f, id) in &mut skills_found {
            if id.as_deref() == Some(name.as_str()) && matches!(f.status, Status::Ok(_)) {
                f.status = Status::Warn(format!(
                    "'{name}' parses but is not in the frozen skills index: the {}-byte index budget fills before it, so the model cannot see or invoke it; shorten earlier descriptions or delete skills",
                    prompt::MAX_SKILLS_BYTES
                ));
            }
        }
    }
    apply_ok_notes(&mut skills_found, skill_notes);
    findings.extend(skills_found.into_iter().map(|(f, _)| f));
    let (mut templates_found, mut template_notes) = (Vec::<Entry>::new(), Vec::new());
    for dir in templates::template_dirs(data_dir, project_root) {
        for path in files_with_extension(&dir, "md") {
            let mut id = None;
            let status = match read_and_parse(&path, templates::parse_template_source) {
                Ok((text, t)) => {
                    id = Some(t.name.clone());
                    if let Some(r) = template_description_gap(&text, &t.name) { template_notes.push((templates_found.len(), r)); }
                    Status::Ok(format!("template /{}", t.name))
                }
                Err(r) => Status::Err(r),
            };
            templates_found.push((Finding { kind: "template", path, status }, id));
        }
    }
    mark_shadowed(&mut templates_found, false, &shown);
    apply_ok_notes(&mut templates_found, template_notes);
    findings.extend(templates_found.into_iter().map(|(f, _)| f));
    let (mut hooks_found, mut hook_events, mut hook_extras, mut hook_clamps) =
        (Vec::<Entry>::new(), Vec::<Option<&'static str>>::new(), Vec::new(), Vec::new());
    for dir in hooks::hook_dirs(data_dir, project_root) {
        for path in files_with_extension(&dir, "toml") {
            let id = path.file_stem().and_then(|s| s.to_str()).map(str::to_string);
            let status = match read_and_parse(&path, hooks::parse_hook_source) {
                Ok((text, h)) => {
                    if let Some(r) = h.tool_filter.as_deref().and_then(|f| unknown_tool_reason(f, &known_tools, &path, project_root, "this hook never runs", false)) {
                        hook_extras.push(Finding::warn("hook", path.clone(), r));
                    }
                    let max_t = hooks::max_timeout_secs(h.event, h.blocking);
                    if let Some(mut r) = clamped_reason(&text, ("timeout_secs", " seconds"), "hook", hooks::MIN_TIMEOUT_SECS, max_t) {
                        if h.gates() {
                            r.push_str("; a gate that times out blocks");
                        } else if h.event == HookEvent::TurnEnd {
                            r.push_str(&format!("; with `blocking = true`, a completion gate may set up to {}", tools::BASH_MAX_TIMEOUT_SECS));
                        }
                        hook_clamps.push((hooks_found.len(), r));
                    }
                    if let Some(r) = clamped_reason(&text, ("max_refusals", ""), "gate's max_refusals", 1, hooks::MAX_TURN_END_CONTINUATIONS as u64) {
                        hook_clamps.push((hooks_found.len(), r));
                    }
                    hook_events.push(Some(h.event.as_str()));
                    match missing_target_reason(&h.command, &h.args, project_root) {
                        Some((repair, reason)) => Status::Warn(format!("{reason}; {repair}")),
                        None if h.event == HookEvent::TurnEnd && !h.blocking => {
                            Status::Ok("hook on turn_end (observer: exit status is ignored; `blocking = true` gates completion)".into())
                        }
                        None => Status::Ok(format!("hook on {}", hooks::shape_name(h.event.as_str(), h.blocking))),
                    }
                }
                Err(r) => { hook_events.push(None); Status::Err(r) }
            };
            hooks_found.push((Finding { kind: "hook", path, status }, id));
        }
    }
    let hook_shadows = mark_shadowed(&mut hooks_found, true, &shown);
    let mut hook_capped = HashSet::new();
    for event in HookEvent::ALL {
        let ev = event.as_str();
        hook_capped.extend(mark_beyond_cap(
            &mut hooks_found, hooks::MAX_HOOKS_PER_EVENT, &hook_shadows,
            |i| hook_events.get(i).copied().flatten() == Some(ev), &format!("{ev} hook cap"),
        ));
    }
    if let Some(r) = hooks::Hooks::discover_for_mode(project_root, data_dir, mode).fail_closed_reason() {
        hook_extras.push(Finding::err("hook", project_root.join(".openmax/hooks"), r));
    }
    hook_extras.extend(clamp_findings("hook", &hooks_found, hook_clamps, &hook_shadows, &hook_capped));
    findings.extend(hooks_found.into_iter().map(|(f, _)| f));
    findings.extend(hook_extras);
    for path in permissions::permission_files(data_dir, project_root) {
        let Some(result) = permissions::check_file_for_mode(&path, data_dir, mode) else { continue };
        match result {
            Ok((rule_tools, ignored_verdict)) => {
                for (i, tools) in rule_tools.iter().enumerate() {
                    for tool in tools {
                        if let Some(r) = unknown_tool_reason(tool, &known_tools, &path, project_root, &format!("rule {} never matches", i + 1), true) {
                            findings.push(Finding::warn("permissions", path.clone(), r));
                        }
                    }
                }
                let ignored = match ignored_verdict {
                    Some((reason, dropped)) => {
                        let reason = if for_report {
                            reason.strip_prefix(&format!("{}: ", path.display())).unwrap_or(&reason).to_string()
                        } else { reason };
                        findings.push(Finding::warn("permissions", path.clone(), reason));
                        dropped
                    }
                    None => 0,
                };
                let summary = if ignored > 0 {
                    format!("{} rules, {ignored} global allow(s) ignored outside auto", rule_tools.len())
                } else { format!("{} rules", rule_tools.len()) };
                findings.push(Finding::ok("permissions", path, summary));
            }
            Err(r) => findings.push(Finding::err("permissions", path, r)),
        }
    }
    let path = providers::providers_path(data_dir);
    if let Some(result) = providers::check_file(&path) {
        match result {
            Ok((n, unknown_keys)) => {
                for r in unknown_keys { findings.push(Finding::warn("providers", path.clone(), r)); }
                findings.push(Finding::ok("providers", path, format!("{n} providers")));
            }
            Err(r) => findings.push(Finding::err("providers", path, r)),
        }
    }
    let settings_path = config::settings_path(data_dir);
    if settings_path.exists() {
        let status = match config::load(data_dir) {
            Ok(settings) => match providers::resolve(&settings, data_dir) {
                Ok(ep) => {
                    let default_max = Settings::default().max_tokens;
                    let entry = ep.provider.as_ref()
                        .and_then(|p| providers::load_providers(data_dir).remove(p))
                        .and_then(|p| p.models.into_iter().find(|m| m.id == ep.model)?.max_tokens);
                    let from = if settings.max_tokens != default_max { "settings" }
                        else if entry.is_some_and(|e| e <= ep.max_tokens) { "the model entry" }
                        else if ep.chatgpt.is_some() { "the default, a local reserve on this route" }
                        else if ep.wire_api == WireApi::ChatCompletions || entry.is_some() { "the default" }
                        else { "" };
                    let source = if entry.is_some() { "the model entry" }
                        else if ep.reports_cuts && ep.reply_ceiling > 4 * default_max { "a quarter of the window" }
                        else { "four times the default" };
                    let raised = if ep.reply_ceiling > ep.max_tokens {
                        format!(", raised up to {} ({source}) while replies are cut in a row", ep.reply_ceiling)
                    } else { String::new() };
                    let row = format!(
                        "model {} via {}, {}-token window, reply limit max_tokens = {}",
                        ep.model, ep.provider.as_deref().unwrap_or("base_url"), ep.context_tokens, ep.max_tokens
                    );
                    if !from.is_empty() {
                        Status::Ok(format!("{row} from {from}{raised}; read at launch, not hot (openmax --spec settings)"))
                    } else {
                        Status::Warn(format!("{row}, the default{raised}: a reply longer than the limit, its reasoning included, is cut, and once the limit can grow no further, four more cuts in a row before any tool call end the turn; set max_tokens on the model's providers.json entry to its documented output maximum, the most a reply may be raised to (4096 counts as chosen only on the entry, since every settings save writes 4096 when it is unset); read at launch, not hot (openmax --spec settings)"))
                    }
                }
                Err(r) => Status::Warn(format!(
                    "parses, but every turn will refuse until this resolves: {}; read at launch, not hot (openmax --spec settings)",
                    r.to_string().lines().next().unwrap_or_default().trim_end_matches('.')
                )),
            },
            Err(r) => Status::Err(format!("{r}; the next launch will refuse to start (exit 2) until this parses")),
        };
        findings.push(Finding { kind: "settings", path: settings_path, status });
    }
    if let Some((path, reason)) = sessions::index_damage(data_dir) {
        let mut aside = path.with_extension("json.damaged");
        let mut n = 1;
        while fs::symlink_metadata(&aside).is_ok() {
            n += 1;
            aside = path.with_extension(format!("json.damaged-{n}"));
        }
        let index = shell_quote(&path);
        findings.push(Finding::err(
            "sessions", path,
            format!("{reason}; close every openmax, then move it aside to start a new index: mv -n {index} {} && test ! -e {index} || {{ echo 'the index was not moved; run openmax --check again'; false; }}", shell_quote(&aside)),
        ));
    }
    findings.extend(memory_findings(project_root));
    findings.extend(unread_paths(project_root));
    findings.extend(global_unread_paths(data_dir));
    findings.extend(hygiene_findings(project_root, data_dir, &tool_meta, &skill_meta));
    if findings.iter().any(|f| !matches!(f.status, Status::Ok(_))) && trust::is_trusted(data_dir, project_root) == Ok(false) {
        findings.insert(0, Finding::warn(
            "trust", project_root.to_path_buf(),
            format!("this project is not trusted, so these rows were graded in {} mode, the settings default; `{}` trusts it in auto mode", mode.as_str(), trust_command(project_root)),
        ));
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
        let path = dir.join(entry.file_name());
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let target = memory::local_path(&root, &entry.path());
        if let Some(target) = target.as_ref().filter(|p| p.is_dir()) {
            if !name.starts_with('.') && dir_has_md(target) {
                findings.push(Finding::warn("memory", path, format!("memory is flat: .md notes under {name}/ are never indexed; move them directly into .openmax/memory/")));
            }
            continue;
        }
        if name.starts_with('.') { continue; }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let is_local_file = target.is_some_and(|p| p.is_file());
        if let Some(m) = scan.entries.iter().find(|e| e.name == stem && is_local_file) {
            let vis = if m.in_index {
                "indexed at the next prompt freeze (session start, /reload, or any refreeze); a running session sees it once its prefix rebuilds".to_string()
            } else { format!("{MEMORY_NOT_INDEXED} (unused; a read_file revives it)") };
            let status = if m.description_clipped() {
                Status::Warn(format!(
                    "memory '{stem}' is {vis}, but its first line runs past the {}-char index cap: the line a future session reads is clipped there, so keep it a one-line summary and put the rest in the body",
                    memory::MAX_DESCRIPTION_CHARS
                ))
            } else { Status::Ok(format!("memory '{stem}' — {vis}")) };
            findings.push(Finding { kind: "memory", path, status });
            continue;
        }
        let reason = if path.extension().and_then(|e| e.to_str()) != Some("md") {
            "only .md files are memories; this file is never indexed"
        } else if !stem.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') || stem.is_empty() || stem.len() > 64 {
            "memory names are 1-64 chars of [a-z0-9-]; rename it to be indexed"
        } else if !is_local_file {
            "memory must resolve to a regular file inside the project"
        } else {
            "no describable first line; give it one non-empty line to be indexed"
        };
        findings.push(Finding::warn("memory", path, reason));
    }
    findings
}
#[derive(Debug)]
pub struct ExampleVerdict { pub tool: String, pub path: PathBuf, pub result: Result<(), String> }
const RUN_EXAMPLES_STACK: &str = "OPENMAX_RUN_EXAMPLES";
const EXAMPLE_DETAIL_CHARS: usize = 2_000;
pub async fn run_examples(
    project_root: &Path, data_dir: &Path, report: impl FnMut(&ExampleVerdict),
) -> Result<Vec<ExampleVerdict>, String> {
    let stack = std::env::var(RUN_EXAMPLES_STACK).unwrap_or_default();
    run_examples_within(project_root, data_dir, &stack, report).await
}
async fn run_examples_within(
    project_root: &Path, data_dir: &Path, stack: &str, mut report: impl FnMut(&ExampleVerdict),
) -> Result<Vec<ExampleVerdict>, String> {
    use crate::hooks::PreToolResult;
    use crate::permissions::PermissionDecision;
    let root_key = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf()).display().to_string();
    if stack.lines().any(|r| r == root_key) {
        return Err(format!("examples for {root_key} are already running in a parent process; an example must not invoke openmax --run-examples"));
    }
    if !trust::is_trusted(data_dir, project_root)? {
        return Err(format!("project {} is not trusted; inspect it, then trust it once from a terminal with `{}`", project_root.display(), trust_command(project_root)));
    }
    let settings = config::load(data_dir)?;
    let window = providers::resolve(&settings, data_dir).ok().map(|e| e.context_tokens);
    let caps = tools::OutputCaps::from_settings(&settings, window);
    let mode = trust::approval_mode(data_dir, project_root, settings.approval_mode)?;
    let hooks = hooks::Hooks::discover_for_mode(project_root, data_dir, mode);
    let perms = permissions::Permissions::discover_for_mode(project_root, data_dir, mode);
    let agent_spawned = std::env::var_os("OPENMAX_SESSION").is_some();
    let registry = registry::Registry::build(data_dir, project_root);
    let cancel = std::sync::Arc::new(crate::state::CancelToken::default());
    watch_cancel_signals(cancel.clone());
    let outer = std::env::var_os(RUN_EXAMPLES_STACK);
    std::env::set_var(RUN_EXAMPLES_STACK, if stack.is_empty() { root_key } else { format!("{stack}\n{root_key}") });
    let mut results = Vec::new();
    for spec in &registry.tools {
        let ToolKind::External(ext) = &spec.kind else { continue };
        let Some(example) = &ext.example else { continue };
        let gate_err = match hooks.pre_tool_use("check", &spec.name, &example.args, project_root, &cancel).await {
            PreToolResult::Block { reason } => Some(format!("blocked by pre_tool_use: {reason}")),
            PreToolResult::Cancelled => Some("cancelled".into()),
            PreToolResult::Allow => match perms.evaluate(&spec.name, &example.args) {
                PermissionDecision::Deny { reason } => Some(reason),
                PermissionDecision::Ask if mode != ApprovalMode::Auto => {
                    Some("permission rule requires human approval of this tool; examples cannot prompt (change the rule to effect = \"allow\" to run it unattended)".into())
                }
                _ if spec.mutating && mode == ApprovalMode::Readonly => Some("approval_mode is readonly; mutating tools are disabled".into()),
                _ if spec.mutating && mode == ApprovalMode::Ask && agent_spawned => {
                    Some("approval_mode is ask and this process was started from an agent session; ask the user to run openmax --check --run-examples".into())
                }
                _ => None,
            },
        };
        let result = match gate_err {
            Some(reason) => Err(reason),
            None => example_verdict(&registry.execute(&spec.name, &example.args, data_dir, project_root, caps, cancel.clone()).await, example),
        };
        let verdict = ExampleVerdict { tool: spec.name.clone(), path: ext.source_path.clone(), result };
        report(&verdict);
        results.push(verdict);
        if cancel.is_cancelled() { break; }
    }
    match outer {
        Some(v) => std::env::set_var(RUN_EXAMPLES_STACK, v),
        None => std::env::remove_var(RUN_EXAMPLES_STACK),
    }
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
    let (Ok(mut interrupt), Ok(mut terminate)) = (signal(SignalKind::interrupt()), signal(SignalKind::terminate())) else { return };
    tokio::spawn(async move {
        let mut fired = false;
        loop {
            tokio::select! { _ = interrupt.recv() => {} _ = terminate.recv() => {} }
            if fired { crate::execution::kill_process_groups(); std::process::exit(130); }
            fired = true;
            cancel.cancel();
        }
    });
}
#[cfg(not(unix))]
fn watch_cancel_signals(_: std::sync::Arc<crate::state::CancelToken>) {}
fn hygiene_findings(project_root: &Path, data_dir: &Path, tools: &[(String, PathBuf)], skills: &[(String, PathBuf)]) -> Vec<Finding> {
    const MIN_SIGNAL_CALLS: u64 = 50;
    let Ok(usage) = sessions::load_extension_usage(data_dir, project_root) else { return Vec::new() };
    if usage.total_calls < MIN_SIGNAL_CALLS { return Vec::new(); }
    let mut findings = Vec::new();
    for (kind, entries, map, verb, tail) in [
        ("tool", tools, &usage.tools, "called", "; its schema is pure prompt tax - consider deleting it"),
        ("skill", skills, &usage.skills, "read", "; consider deleting or merging it"),
    ] {
        for (name, path) in entries {
            if map.get(name).map_or(0, |e| e.calls) == 0 {
                findings.push(Finding::warn(kind, path.clone(), format!("'{name}' was never {verb} across {} recorded calls{tail}", usage.total_calls)));
            }
        }
    }
    findings
}
fn unknown_tool_reason(tool: &str, known: &[String], path: &Path, project_root: &Path, consequence: &str, allow_wildcard: bool) -> Option<String> {
    if (allow_wildcard && tool == "*") || !path.starts_with(project_root) || known.iter().any(|k| k == tool) { return None; }
    let hint = known.iter().find(|k| near(k, tool)).map_or(String::new(), |k| format!(", did you mean '{k}'"));
    Some(format!("no tool named '{tool}' exists in this project, so {consequence}{hint}"))
}
pub(crate) fn missing_command_reason(command: &str, project_root: &Path) -> Option<(String, String)> {
    let command = command.trim();
    if command.is_empty() { return None; }
    if command.contains('/') {
        let path = if Path::new(command).is_absolute() { PathBuf::from(command) } else { project_root.join(command) };
        if !path.is_file() {
            return Some(("create it".into(), format!("command '{command}' does not exist from the project root")));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if !fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
                return Some((format!("run `chmod +x {}`", shell_quote(Path::new(command))), format!("command '{command}' exists but is not executable")));
            }
        }
        return None;
    }
    let found = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(command).is_file()));
    (!found).then(|| ("install it".into(), format!("command '{command}' is not on PATH")))
}
fn missing_target_reason(command: &str, args: &[String], project_root: &Path) -> Option<(String, String)> {
    missing_command_reason(command, project_root).or_else(|| {
        let script = hooks::missing_interpreter_script(command, args, project_root)?;
        Some(("create it".into(), format!("command '{}' runs '{script}', which does not exist from the project root", command.trim())))
    })
}
fn apply_ok_notes(entries: &mut [Entry], notes: Vec<(usize, String)>) {
    for (i, r) in notes {
        if matches!(entries[i].0.status, Status::Ok(_)) { entries[i].0.status = Status::Warn(r); }
    }
}
fn clamp_findings(kind: &'static str, entries: &[Entry], clamps: Vec<(usize, String)>, shadowed: &HashSet<usize>, capped: &HashSet<usize>) -> Vec<Finding> {
    clamps.into_iter().filter(|(i, _)| !shadowed.contains(i) && !capped.contains(i))
        .map(|(i, r)| Finding::warn(kind, entries[i].0.path.clone(), r)).collect()
}
fn clamped_reason(text: &str, (key, unit): (&str, &str), what: &str, min: u64, max: u64) -> Option<String> {
    let written = toml::from_str::<toml::Value>(text).ok().and_then(|v| v.as_table()?.get(key)?.as_integer())
        .or_else(|| serde_json::from_str::<serde_json::Value>(text).ok()?.get(key)?.as_i64())?;
    let eff = written.clamp(min as i64, max as i64);
    (written != eff).then(|| format!("{key} = {written} is outside the documented {min}..{max} range, so this {what} is clamped to {eff}{unit}, not {written}"))
}
fn desc_cap(written: &str, cap: usize, prefix: &str, field: &str, where_: &str, tail: &str) -> Option<String> {
    let chars = written.chars().count();
    (chars > cap).then(|| format!("'{prefix}' has a {chars}-char `{field}`, past the {cap}-char cap: {where_} shows the first {cap} chars and cuts the rest{tail}"))
}
fn tool_description_gap(text: &str, name: &str) -> Option<String> {
    let w = registry::raw_description(text)?;
    if w.trim().is_empty() {
        return Some(format!("'{name}' has an empty `description`: the schema line is the model's only knowledge of this tool, and it says nothing"));
    }
    desc_cap(&w, registry::MAX_EXTERNAL_DESC_CHARS, name, "description", "the schema", ", so whatever the tail says never reaches the model")
}
fn template_description_gap(text: &str, name: &str) -> Option<String> {
    let w = templates::raw_description(text)?;
    desc_cap(&w, templates::MAX_TEMPLATE_DESC_CHARS, &format!("/{name}"), "description:", "the completion popup", "")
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
    let mut winner = HashMap::new();
    for (i, (_, id)) in entries.iter().enumerate() {
        let Some(id) = id else { continue };
        if first_wins && winner.contains_key(id) { continue; }
        winner.insert(id.clone(), i);
    }
    let shadowed: Vec<_> = entries.iter().enumerate().filter_map(|(i, (_, id))| {
        let id = id.as_ref()?;
        let w = *winner.get(id)?;
        (w != i).then(|| (i, id.clone(), entries[w].0.path.clone()))
    }).collect();
    let mut indices = HashSet::new();
    for (i, id, wpath) in shadowed {
        indices.insert(i);
        let kind = entries[i].0.kind;
        entries[i].0.status = Status::Warn(format!("shadowed by {}, where {kind} '{id}' resolves", shown(&wpath).display()));
    }
    indices
}
fn mark_beyond_cap(
    entries: &mut [Entry], cap: usize, shadowed: &HashSet<usize>, in_scope: impl Fn(usize) -> bool, what: &str,
) -> HashSet<usize> {
    let mut live: Vec<_> = entries.iter().enumerate()
        .filter(|(i, _)| !shadowed.contains(i) && in_scope(*i))
        .filter_map(|(i, (_, id))| id.clone().map(|id| (id, i)))
        .collect();
    live.sort();
    let mut marked = HashSet::new();
    for (id, i) in live.into_iter().skip(cap) {
        marked.insert(i);
        entries[i].0.status = Status::Err(format!("'{id}' is beyond the {cap}-file {what} and never loads: consolidate or delete files"));
    }
    marked
}
const PROJECT_DIRS: &[(&str, &str)] = &[(".openmax", "tools"), (".openmax", "hooks"), (".openmax", "memory"), (".agents", "skills"), (".agents", "prompts")];
const GLOBAL_DIRS: &[&str] = &["tools", "hooks", "skills", "prompts"];
const CONFIG_EXTENSIONS: &[&str] = &["yaml", "yml", "json", "ini", "cfg", "conf", "txt"];
fn wrong_ext_for(dir: &Path, child: &str, dir_label: &str) -> Vec<Finding> {
    let (ok, label): (&[&str], &str) = match child {
        "tools" => (&["toml", "json"], ".toml or .json"),
        "hooks" => (&["toml"], ".toml"),
        "prompts" => (&["md"], ".md"),
        _ => return Vec::new(),
    };
    sorted_dir_entries(dir).into_iter()
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| !ok.contains(&e) && (CONFIG_EXTENSIONS.contains(&e) || e == "toml" || ok.iter().any(|w| near(e, w)))))
        .map(|path| Finding::warn("path", path, format!("not read; {dir_label} is read as {label} only")))
        .collect()
}
fn unread_paths(project_root: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    for parent in [".openmax", ".agents"] {
        for path in sorted_dir_entries(&project_root.join(parent)) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
            let name = name.as_str();
            if path.is_file() {
                if (parent, name) != (".openmax", "permissions.toml") && path.extension().is_some_and(|e| e == "toml" || e == "md") {
                    out.push(Finding::warn("path", path, format!("nothing reads files directly in {parent}/; run openmax --spec tools (or skills, prompts, hooks, permissions, memory) for where each surface lives")));
                }
            } else if PROJECT_DIRS.contains(&(parent, name)) {
                out.extend(wrong_ext_for(&path, name, &format!("{parent}/{name}/")));
            } else if !dir_is_empty(&path) {
                if let Some((other, _)) = PROJECT_DIRS.iter().find(|(p, c)| *c == name && *p != parent) {
                    out.push(Finding::warn("path", path, format!("not read; {name} live in {other}/{name}/")));
                } else if let Some((_, c)) = PROJECT_DIRS.iter().find(|(p, c)| *p == parent && (near(c, name) || is_regular_plural(c, name))) {
                    out.push(Finding::warn("path", path, format!("not read; did you mean {parent}/{c}/")));
                }
            }
        }
    }
    out
}
fn global_unread_paths(data_dir: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    for path in sorted_dir_entries(data_dir) {
        if !path.is_dir() { continue; }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if let Some(&canon) = GLOBAL_DIRS.iter().find(|&&c| c == name) {
            out.extend(wrong_ext_for(&path, canon, &format!("the global {canon}/")));
        } else if !dir_is_empty(&path) {
            if let Some(canon) = GLOBAL_DIRS.iter().find(|c| near(c, name)) {
                out.push(Finding::warn("path", path, format!("not read; did you mean the global {canon}/")));
            }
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
    ].into_iter().filter_map(|(bad, msg)| bad.then_some(msg)).collect();
    (!issues.is_empty()).then(|| format!(
        "skill name '{name}' is not a portable Agent Skills name ({}); Open Max loads it, but a standard skills consumer will not",
        issues.join("; ")
    ))
}
fn miscased_skill_file(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n != "SKILL.md" && n.eq_ignore_ascii_case("SKILL.md"))
    })
}
fn dir_is_empty(dir: &Path) -> bool { fs::read_dir(dir).map_or(true, |mut rd| rd.next().is_none()) }
fn nested_skill_md(dir: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if name.starts_with('.') { continue; }
        if path.is_dir() {
            if let Some(found) = nested_skill_md(&path) { return Some(PathBuf::from(name).join(found)); }
        } else if name == "SKILL.md" { return Some(PathBuf::from(name)); }
    }
    None
}
pub(crate) fn near(a: &str, b: &str) -> bool {
    if a == b { return false; }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (long, short) = if a.len() >= b.len() { (&a, &b) } else { (&b, &a) };
    if long.len() - short.len() > 1 { return false; }
    let (mut i, mut j, mut edited) = (0, 0, false);
    while i < long.len() && j < short.len() {
        if long[i] == short[j] { i += 1; j += 1; continue; }
        if edited { return false; }
        edited = true;
        if long.len() == short.len() {
            let step = if i + 1 < long.len() && long[i] == short[j + 1] && long[i + 1] == short[j] { 2 } else { 1 };
            i += step; j += step;
        } else { i += 1; }
    }
    true
}
fn is_regular_plural(singular: &str, candidate: &str) -> bool {
    let plural = match singular.strip_suffix('y') {
        Some(stem) if stem.ends_with(|c: char| !"aeiou".contains(c)) => format!("{stem}ies"),
        _ if singular.ends_with(['s', 'x', 'z']) || singular.ends_with("ch") || singular.ends_with("sh") => format!("{singular}es"),
        _ => format!("{singular}s"),
    };
    candidate == plural
}
fn read_and_parse<T>(path: &Path, parse: fn(&Path, &str) -> Result<T, String>) -> Result<(String, T), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse(path, &text).map(|v| (text, v))
}
fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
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
