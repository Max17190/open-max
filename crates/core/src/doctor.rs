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
        for path in files_with_extension(&dir, "toml") {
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
                    if let Some(r) = h.tool_filter.as_deref().and_then(|f| unknown_tool_reason(f, &known_tools, &path, project_root, "this hook never runs")) {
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
                for (i, tool) in rule_tools.iter().enumerate() {
                    if let Some(r) = unknown_tool_reason(tool, &known_tools, &path, project_root, &format!("rule {} never matches", i + 1)) {
                        findings.push(Finding::warn("permissions", path.clone(), r));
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

fn unknown_tool_reason(tool: &str, known: &[String], path: &Path, project_root: &Path, consequence: &str) -> Option<String> {
    if !path.starts_with(project_root) || known.iter().any(|k| k == tool) { return None; }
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
    let written = toml::from_str::<toml::Value>(text).ok()?.as_table()?.get(key)?.as_integer()?;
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
    let Some(want) = (match child { "tools" | "hooks" => Some("toml"), "prompts" => Some("md"), _ => None }) else { return Vec::new() };
    sorted_dir_entries(dir).into_iter()
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e != want && (CONFIG_EXTENSIONS.contains(&e) || e == "toml" || near(e, want))))
        .map(|path| Finding::warn("path", path, format!("not read; {dir_label} is read as .{want} only")))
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

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-doctor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn tool_toml(name: &str) -> String {
        format!("name = \"{name}\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n")
    }

    /// Findings for paths under this project only: the developer's real global
    /// extensions must not leak into an assertion.
    fn local(root: &Path) -> Vec<Finding> {
        let root = root.to_string_lossy().to_string();
        check_at(Path::new(&root), &Path::new(&root).join("test-data"))
            .into_iter()
            .filter(|f| f.path.to_string_lossy().starts_with(&root))
            .collect()
    }

    fn find<'a>(findings: &'a [Finding], needle: &str) -> &'a Finding {
        findings
            .iter()
            .find(|f| f.path.to_string_lossy().contains(needle))
            .unwrap_or_else(|| panic!("no finding for {needle}"))
    }

    #[test]
    fn global_hooks_and_permissions_follow_the_supplied_data_directory() {
        use crate::config::ApprovalMode;
        use crate::permissions::{PermissionDecision, Permissions};
        let base = std::env::temp_dir().join(format!("openmax-global-{}", uuid::Uuid::new_v4()));
        let project = base.join("project");
        let first = base.join("first");
        let second = base.join("second");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(first.join("hooks")).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let hook = first.join("hooks/check.toml");
        std::fs::write(&hook, "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n").unwrap();
        std::fs::write(first.join("permissions.toml"), "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n").unwrap();
        std::fs::write(second.join("permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n").unwrap();
        let args = serde_json::json!({"command": "echo test"});
        for mode in [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly] {
            assert!(matches!(Permissions::discover_for_mode(&project, &first, mode).evaluate("bash", &args), PermissionDecision::Deny { .. }));
        }
        assert!(matches!(Permissions::discover_for_mode(&project, &second, ApprovalMode::Auto).evaluate("bash", &args), PermissionDecision::Allow));
        // Default is also what an unread data dir gives, so the notice is what
        // shows this one was read: its allow is found, and inert in ask.
        let ask = Permissions::discover_for_mode(&project, &second, ApprovalMode::Ask);
        assert!(matches!(ask.evaluate("bash", &args), PermissionDecision::Default));
        let global = second.join("permissions.toml").display().to_string();
        assert!(matches!(ask.notices(), [notice] if notice.starts_with(&global)), "{:?}", ask.notices());
        assert!(!crate::hooks::Hooks::discover_for_mode(&project, &first, ApprovalMode::Auto).is_empty());
        assert!(crate::hooks::Hooks::discover_for_mode(&project, &second, ApprovalMode::Auto).is_empty());
        let fingerprint = crate::hooks::hooks_fingerprint(&first, &project);
        let unrelated = crate::hooks::hooks_fingerprint(&second, &project);
        std::fs::write(&hook, "event = \"pre_tool_use\"\ncommand = \"/bin/false\"\n").unwrap();
        assert_ne!(crate::hooks::hooks_fingerprint(&first, &project), fingerprint);
        assert_eq!(crate::hooks::hooks_fingerprint(&second, &project), unrelated);
        assert!(check_at(&project, &first).iter().any(|f| f.path == hook));
        assert!(!check_at(&project, &second).iter().any(|f| f.path == hook));
        std::fs::create_dir_all(project.join(".openmax")).unwrap();
        std::fs::write(project.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n").unwrap();
        assert!(matches!(Permissions::discover_for_mode(&project, &second, ApprovalMode::Auto).evaluate("bash", &args), PermissionDecision::Deny { .. }));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_gate_past_the_cap_reads_as_fail_closed() {
        let root = temp_project();
        let data = root.join("data");
        let body = "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n";
        for i in 0..(crate::hooks::MAX_HOOKS_PER_EVENT + 1) {
            let path = root.join(format!(".openmax/hooks/gate-{i:03}.toml"));
            write(path, body);
        }

        let findings = check_at(&root, &data);
        let over = find(
            &findings,
            &format!("gate-{:03}.toml", crate::hooks::MAX_HOOKS_PER_EVENT),
        );
        match &over.status {
            Status::Err(reason) => assert!(reason.contains("never loads"), "{reason}"),
            other => panic!("a gate past the cap must err: {other:?}"),
        }
        assert!(
            findings.iter().any(|f| matches!(&f.status, Status::Err(r) if r.contains("failing closed"))),
            "a gate past the cap must report fail-closed: {findings:?}"
        );
        assert!(matches!(find(&findings, "gate-000.toml").status, Status::Ok(_)));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A skill the model cannot see must not read as healthy: past the count
    /// cap it never loads (an error, like tools), and past the index byte cap
    /// the model cannot name it to invoke it (a warning naming the budget
    /// that filled first). Before this, both read as `ok` while the model
    /// silently lacked them.
    #[test]
    fn skills_past_either_cap_are_named() {
        let root = temp_project();
        let total = crate::skills::MAX_SKILLS + 2;
        for i in 0..total {
            // `aaa-` sorts ahead of any global skill a developer machine may
            // have, so the cap ranking below is deterministic everywhere.
            write(
                root.join(".agents/skills").join(format!("s{i:03}")).join("SKILL.md"),
                &format!("---\nname: aaa-skill-{i:03}\ndescription: {}\n---\nbody\n", "d".repeat(120)),
            );
        }
        let findings = local(&root);
        match &find(&findings, "s000/SKILL.md").status {
            Status::Ok(_) => {}
            other => panic!("a carried skill stays healthy: {other:?}"),
        }
        match &find(&findings, "s025/SKILL.md").status {
            Status::Warn(reason) => {
                assert!(reason.contains("frozen skills index"), "{reason}");
                assert!(reason.contains("cannot see or invoke"), "{reason}");
            }
            other => panic!("a byte-capped skill must warn: {other:?}"),
        }
        match &find(&findings, &format!("s{:03}/SKILL.md", total - 1)).status {
            Status::Err(reason) => assert!(reason.contains("skill cap"), "{reason}"),
            other => panic!("a count-capped skill must be an error: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The description is the whole of a skill's presence in the prompt, so a
    /// skill missing one, or writing one longer than the index shows, is not
    /// the healthy file `ok` claims: both were silent before this, and the
    /// degradation is invisible in the file itself. The skill still loads, so
    /// both are warnings.
    #[test]
    fn skill_descriptions_that_the_index_cannot_carry_are_named() {
        let root = temp_project();
        // A scoped data dir, so a global skill on the developer's machine
        // cannot spend the index budget these four are measured against.
        let data = temp_project();
        write(
            root.join(".agents/skills/silent/SKILL.md"),
            "---\nname: silent\n---\nbody\n",
        );
        write(
            root.join(".agents/skills/blank/SKILL.md"),
            "---\nname: blank\ndescription:   \n---\nbody\n",
        );
        let long = "w".repeat(crate::skills::MAX_SKILL_DESC_CHARS + 40);
        write(
            root.join(".agents/skills/wordy/SKILL.md"),
            &format!("---\nname: wordy\ndescription: {long}\n---\nbody\n"),
        );
        write(
            root.join(".agents/skills/good/SKILL.md"),
            "---\nname: good\ndescription: cuts a release, when the changelog is ready\n---\nbody\n",
        );
        // A block scalar with nothing under it: the key is there, the value
        // is not, and before block scalars were read the index carried `>`.
        write(
            root.join(".agents/skills/hollow/SKILL.md"),
            "---\nname: hollow\ndescription: >\n---\nbody\n",
        );
        // The multi-line spelling third-party packages ship: folded to one
        // index line, and healthy.
        write(
            root.join(".agents/skills/folded/SKILL.md"),
            "---\nname: folded\ndescription: >\n  Manages stacked branches.\n  Use when a stack is checked out.\nmetadata:\n  author: someone\n---\nbody\n",
        );

        let findings = check_at(&root, &data);
        for (dir, name, how) in [("silent", "silent", "no"), ("blank", "blank", "an empty"), ("hollow", "hollow", "an empty")] {
            match &find(&findings, &format!("{dir}/SKILL.md")).status {
                Status::Warn(reason) => {
                    assert!(reason.contains(&format!("'{name}' has {how} `description:`")), "{reason}");
                    assert!(reason.contains("when to use it"), "{reason}");
                }
                other => panic!("a skill with no description must warn: {other:?}"),
            }
        }
        match &find(&findings, "folded/SKILL.md").status {
            Status::Ok(summary) => assert!(
                summary.contains("skill 'folded'"),
                "a folded description is a healthy skill: {summary}"
            ),
            other => panic!("a folded block scalar description is healthy: {other:?}"),
        }
        match &find(&findings, "wordy/SKILL.md").status {
            Status::Warn(reason) => {
                assert!(
                    reason.contains(&format!("{}-char cap", crate::skills::MAX_SKILL_DESC_CHARS)),
                    "the cap must be named: {reason}"
                );
                assert!(reason.contains("cuts the rest"), "{reason}");
            }
            other => panic!("an over-cap description must warn: {other:?}"),
        }
        match &find(&findings, "good/SKILL.md").status {
            Status::Ok(_) => {}
            other => panic!("a describable skill stays healthy: {other:?}"),
        }
        assert!(!has_errors(&findings), "none of this stops the skill loading");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// A template whose frontmatter never closes expands its own fence and
    /// keys into the user's message. SKILL.md refuses that by name; the
    /// template parser now does too, and the report has to agree with the
    /// parser or one of them is lying about what `/name` will send.
    #[test]
    fn a_template_with_unclosed_frontmatter_is_an_error() {
        let root = temp_project();
        write(
            root.join(".agents/prompts/half-open.md"),
            "---\ndescription: fix a bug\nFind the bug in $1 and fix it.\n",
        );
        match &find(&local(&root), "half-open.md").status {
            Status::Err(reason) => assert!(reason.contains("frontmatter never closes"), "{reason}"),
            other => panic!("an unclosed frontmatter block must be an error: {other:?}"),
        }
        assert!(
            crate::templates::expand_invocation(&root.join("data"), &root, "half-open now")
                .is_none(),
            "the report says err, so the runtime must refuse it too"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Every finding for one path: clamp-style warnings ride as extra lines
    /// beside the entry's own status, so asserting on the first match alone
    /// would read past them.
    fn statuses_of<'a>(findings: &'a [Finding], needle: &str) -> Vec<&'a Status> {
        findings
            .iter()
            .filter(|f| f.path.to_string_lossy().contains(needle))
            .map(|f| &f.status)
            .collect()
    }

    fn some_warn_contains(findings: &[Finding], needle: &str, text: &str) -> bool {
        statuses_of(findings, needle)
            .iter()
            .any(|s| matches!(s, Status::Warn(reason) if reason.contains(text)))
    }

    /// The schema clamps an overlong tool description with no report, so the
    /// author believes the model reads the whole line; same silent-surface
    /// class as the skill description gap, one surface over.
    #[test]
    fn an_overlong_tool_description_warns_what_the_schema_cuts() {
        let root = temp_project();
        let long = "word ".repeat(60);
        write(
            root.join(".openmax/tools/big.toml"),
            &format!("name = \"big\"\ndescription = \"{long}\"\ncommand = \"/bin/sh\"\n"),
        );
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "big.toml", "past the 200-char cap"),
            "an overlong tool description must warn: {findings:?}"
        );

        write(
            root.join(".openmax/tools/mute.toml"),
            "name = \"mute\"\ndescription = \"\"\ncommand = \"/bin/sh\"\n",
        );
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "mute.toml", "empty `description`"),
            "an empty tool description must warn: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The popup clamps a template description the same way; a template with
    /// a clipped line read as plain ok.
    #[test]
    fn an_overlong_template_description_warns_what_the_popup_cuts() {
        let root = temp_project();
        let long = "word ".repeat(60);
        write(
            root.join(".agents/prompts/verbose.md"),
            &format!("---\ndescription: {long}\n---\nDo the thing to $1.\n"),
        );
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "verbose.md", "past the 200-char cap"),
            "an overlong template description must warn: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `.tml` is one edit from the one extension the dir is read as, which is
    /// precisely the typo an author makes; it was silently never read while
    /// `.yaml` in the same dir warned.
    #[test]
    fn a_near_miss_extension_in_a_manifest_dir_is_named() {
        let root = temp_project();
        write(root.join(".openmax/tools/notes.tml"), "name = \"notes\"\n");
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "notes.tml", "read as .toml only"),
            "a near-miss extension must be named: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A SKILL.md spelled skill.md must draw a warning on every filesystem.
    /// Case-sensitive systems never load it (the existing miscase branch);
    /// case-folding systems load it fine and previously said nothing, which
    /// is backwards: the machine where it works is the machine that needs the
    /// warning, because the first case-sensitive checkout drops the skill
    /// silently.
    #[test]
    fn a_miscased_skill_file_is_named_on_every_filesystem() {
        let root = temp_project();
        write(
            root.join(".agents/skills/howto/skill.md"),
            "---\nname: howto\ndescription: how to do the thing\n---\nbody\n",
        );
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "howto", "skill.md"),
            "the miscased file must be named whether or not it loaded here: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A skill whose frontmatter name is not a valid Agent Skills name
    /// (uppercase, spaces, bad hyphens, or too long) loads in Open Max but will
    /// not port to a standard skills consumer, so --check advises it.
    #[test]
    fn a_nonportable_skill_name_is_advised() {
        let root = temp_project();
        write(
            root.join(".agents/skills/pdftools/SKILL.md"),
            "---\nname: PDF Tools\ndescription: work with pdfs, when the user mentions a pdf\n---\nbody\n",
        );
        let findings = local(&root);
        let warn = find(&findings, "pdftools");
        assert!(
            warn.status.summary().contains("not a portable Agent Skills name")
                && warn.status.summary().contains("lowercase"),
            "a non-portable name must be advised: {}",
            warn.status.summary()
        );
        assert!(!has_errors(&findings), "an advisory must not fail the check");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A conformant name draws no advisory, and a name that merely differs from
    /// its directory is NOT flagged: Open Max indexes by the frontmatter name,
    /// so name != dir is a first-class shape here, not a portability defect.
    #[test]
    fn a_conformant_name_that_differs_from_its_dir_is_not_advised() {
        let root = temp_project();
        write(
            root.join(".agents/skills/review/SKILL.md"),
            "---\nname: code-review\ndescription: reviews a diff, when a branch is ready\n---\nbody\n",
        );
        let findings = local(&root);
        let f = find(&findings, "review/SKILL.md");
        assert!(
            matches!(f.status, Status::Ok(_)),
            "a conformant name that differs from its dir is not advised: {:?}",
            f.status
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn agent_skills_name_issue_matches_the_spec_rules() {
        for ok in ["pdf-processing", "code-review", "data42", "a"] {
            assert!(agent_skills_name_issue(ok).is_none(), "{ok} conforms");
        }
        for bad in ["PDF-Processing", "pdf tools", "-pdf", "pdf-", "pdf--processing", ""] {
            assert!(agent_skills_name_issue(bad).is_some(), "{bad:?} violates a rule");
        }
        assert!(agent_skills_name_issue(&"a".repeat(65)).is_some(), "65 chars is too long");
        assert!(agent_skills_name_issue(&"a".repeat(64)).is_none(), "64 chars is the limit");
    }

    /// A correctly-spelled SKILL.md placed a level too deep is a depth mistake,
    /// not a spelling one. Calling it misspelled sends the author renaming a
    /// file that is already right; --check must say it is too deep and where.
    #[test]
    fn a_skill_md_nested_too_deep_is_named_as_depth_not_spelling() {
        let root = temp_project();
        write(
            root.join(".agents/skills/pdf/tools/SKILL.md"),
            "---\nname: pdf\ndescription: work with pdfs\n---\nbody\n",
        );
        let findings = local(&root);
        let warn = find(&findings, ".agents/skills/pdf");
        assert!(
            warn.status.summary().contains("deeper")
                && warn.status.summary().contains("tools/SKILL.md"),
            "a too-deep SKILL.md must be named as depth and located: {}",
            warn.status.summary()
        );
        assert!(
            !warn.status.summary().contains("not spelled exactly"),
            "the file is spelled exactly; the reason must not say otherwise: {}",
            warn.status.summary()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// An interpreter command whose argv names a script that does not exist
    /// fails at every call (tool) or every fire (hook), and --check said
    /// nothing: `missing_command_reason` judged only `command`, and `python3`
    /// resolves fine.
    #[test]
    fn a_missing_interpreter_script_is_named_for_tools_and_hooks() {
        let root = temp_project();
        write(
            root.join(".openmax/tools/runner.toml"),
            "name = \"runner\"\ndescription = \"runs the generator\"\ncommand = \"python3\"\nargs = [\"gen.py\"]\n",
        );
        write(
            root.join(".openmax/hooks/audit.toml"),
            "event = \"post_tool_use\"\ncommand = \"python3\"\nargs = [\"audit.py\"]\n",
        );
        let findings = local(&root);
        assert!(
            some_warn_contains(&findings, "runner.toml", "runs 'gen.py', which does not exist"),
            "the tool's missing script must be named: {findings:?}"
        );
        let hook_says = statuses_of(&findings, "audit.toml").iter().any(|s| match s {
            Status::Err(reason) | Status::Warn(reason) => {
                reason.contains("runs 'audit.py', which does not exist")
                    && reason.contains("create it")
            }
            _ => false,
        });
        assert!(hook_says, "the hook's missing script must be named with its repair: {findings:?}");

        // A module name is not a script file: `-m pytest` must stay silent.
        write(
            root.join(".openmax/tools/mod.toml"),
            "name = \"modrun\"\ndescription = \"runs a module\"\ncommand = \"python3\"\nargs = [\"-m\", \"pytest\"]\n",
        );
        // An option can consume or redefine the operand behind it: `node -p`
        // evaluates the next token as expression text, and `sh -s` reads the
        // program from stdin and keeps the token as $1. Neither names a file
        // the command opens, so neither may draw a missing-script warning.
        write(
            root.join(".openmax/tools/nodep.toml"),
            "name = \"nodep\"\ndescription = \"prints an expression\"\ncommand = \"node\"\nargs = [\"-p\", \"result.js\"]\n",
        );
        write(
            root.join(".openmax/tools/shs.toml"),
            "name = \"shs\"\ndescription = \"stdin program\"\ncommand = \"sh\"\nargs = [\"-s\", \"script.sh\"]\n",
        );
        let findings = local(&root);
        assert!(
            !some_warn_contains(&findings, "mod.toml", "does not exist"),
            "a module argument must not draw a script warning: {findings:?}"
        );
        assert!(
            !some_warn_contains(&findings, "nodep.toml", "does not exist"),
            "an option operand is not a script: {findings:?}"
        );
        assert!(
            !some_warn_contains(&findings, "shs.toml", "does not exist"),
            "sh -s keeps the token as $1, not a program file: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A memory whose first line is longer than the index cap is indexed under
    /// a clipped line: the future session it was written for reads the clip.
    /// Reporting a plain `ok` left the author believing the whole sentence
    /// carried over.
    #[test]
    fn a_memory_first_line_past_the_index_cap_says_it_is_clipped() {
        let root = temp_project();
        let long = "e".repeat(crate::memory::MAX_DESCRIPTION_CHARS + 30);
        write(root.join(".openmax/memory/verbose.md"), &format!("# {long}\nbody\n"));
        write(root.join(".openmax/memory/terse.md"), "# The deploy port is 7443\nbody\n");

        let findings = local(&root);
        match &find(&findings, "verbose.md").status {
            Status::Warn(reason) => {
                assert!(reason.contains("indexed at the next prompt freeze"), "still indexed: {reason}");
                assert!(
                    reason.contains(&format!("{}-char index cap", crate::memory::MAX_DESCRIPTION_CHARS)),
                    "the cap must be named: {reason}"
                );
                assert!(reason.contains("clipped"), "{reason}");
            }
            other => panic!("a clipped memory description must warn: {other:?}"),
        }
        assert!(matches!(find(&findings, "terse.md").status, Status::Ok(_)));
        assert!(!has_errors(&findings), "memory findings never fail a check");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Memory is flat: the scan indexes only top-level `.md` files, so a note
    /// tucked into a subfolder is silently never read. --check must name it
    /// rather than report a clean bill of health.
    #[test]
    fn a_memory_note_nested_in_a_subdirectory_is_named() {
        let root = temp_project();
        write(root.join(".openmax/memory/adr/frozen-prefix.md"), "# a durable fact\nbody\n");
        // A valid top-level note and the internal access log must not be
        // dragged into the warning.
        write(root.join(".openmax/memory/deploy-port.md"), "# The deploy port is 7443\nb\n");
        write(root.join(".openmax/memory/.access.jsonl"), "{}\n");

        let findings = local(&root);
        let warn = find(&findings, ".openmax/memory/adr");
        assert!(
            warn.status.summary().contains("never indexed"),
            "a nested memory note must be named: {}",
            warn.status.summary()
        );
        assert!(matches!(warn.status, Status::Warn(_)), "it is a warning, not an error");
        assert!(!has_errors(&findings), "memory findings never fail a check");
        assert!(
            findings.iter().any(|f| f.kind == "memory" && matches!(f.status, Status::Ok(_))),
            "the healthy top-level note still reports Ok: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A markdown file that exists only inside a hidden descendant (an editor
    /// cache, a nested `.git`) of a memory subdir is tooling, not a lost note,
    /// so it must not raise the flat-memory warning, the same exemption the
    /// skill scan gives `.DS_Store`.
    #[test]
    fn a_memory_note_hidden_in_editor_metadata_is_not_a_lost_note() {
        let root = temp_project();
        write(root.join(".openmax/memory/vault/.obsidian/cache.md"), "# editor state\n");

        let findings = local(&root);
        assert!(
            !findings.iter().any(|f| f.path.to_string_lossy().contains("vault")),
            "a note only inside a hidden descendant must not warn: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The hidden-descendant exemption keys on the leading byte, not on the
    /// name being valid UTF-8: a name that begins with a dot but carries
    /// invalid bytes after it is still hidden tooling (a `to_str` check would
    /// drop the whole name to None and traverse it). Filesystems that reject
    /// such names never create the directory, so the fs-level test is
    /// effectively Linux-only; the check itself is exercised here in memory.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_dot_name_is_recognized_as_hidden() {
        use std::os::unix::ffi::OsStrExt;
        assert!(name_is_hidden(std::ffi::OsStr::from_bytes(b".\xffcache")));
        assert!(name_is_hidden(std::ffi::OsStr::new(".obsidian")));
        assert!(!name_is_hidden(std::ffi::OsStr::new("vault")));
        // A non-dot leading byte is visible even if invalid UTF-8 follows.
        assert!(!name_is_hidden(std::ffi::OsStr::from_bytes(b"v\xffault")));
    }

    #[test]
    fn reports_valid_invalid_and_shadowing_files() {
        let root = temp_project();
        write(root.join(".openmax/tools/good.toml"), &tool_toml("deploy"));
        write(root.join(".openmax/tools/broken.toml"), "name = [not toml");
        write(root.join(".openmax/tools/shadow.toml"), &tool_toml("bash"));
        write(
            root.join(".agents/skills/good/SKILL.md"),
            "---\nname: good\ndescription: fine\n---\nbody\n",
        );
        write(root.join(".agents/prompts/review.md"), "Review the diff.\n");
        write(
            root.join(".openmax/hooks/bad-event.toml"),
            "event = \"on_fire\"\ncommand = \"/bin/sh\"\n",
        );
        write(root.join(".openmax/permissions.toml"), "[[rule]]\n");

        let findings = local(&root);
        assert!(has_errors(&findings));
        assert!(matches!(find(&findings, "good.toml").status, Status::Ok(_)));
        assert!(find(&findings, "good.toml").status.summary().contains("deploy"));
        assert!(find(&findings, "broken.toml").status.summary().contains("invalid TOML"));
        assert!(find(&findings, "shadow.toml").status.summary().contains("shadows a built-in"));
        assert!(matches!(find(&findings, "SKILL.md").status, Status::Ok(_)));
        assert!(find(&findings, "review.md").status.summary().contains("/review"));
        assert!(find(&findings, "bad-event.toml").status.summary().contains("unknown event"));
        assert!(
            matches!(find(&findings, "permissions.toml").status, Status::Err(ref r) if r.contains("malformed")),
            "typo'd [[rule]] must be reported as the fail-closed reason"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn empty_project_reports_nothing() {
        let root = temp_project();
        assert!(local(&root).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Write one tool file and return its path.
    fn tool_file(root: &Path, file: &str, body: &str) -> PathBuf {
        let path = root.join(".openmax").join("tools").join(file);
        write(path.clone(), body);
        path
    }

    /// The state a human establishes before any example may run: the project
    /// is trusted.
    fn trusted_data_dir(root: &Path) -> PathBuf {
        let data = temp_project();
        crate::trust::trust_project(&data, root).unwrap();
        data
    }

    /// Every example run publishes the process-wide RUN_EXAMPLES_STACK and
    /// restores the value it read on entry. Two concurrent runs interleave
    /// those writes: the later one restores the earlier one's root after it
    /// already finished, and that test's next run refuses as recursive. One
    /// run at a time keeps the variable exact.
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

    #[tokio::test]
    async fn project_auto_diagnostics_and_examples_use_the_execution_policy() {
        let root = temp_project();
        let data = root.join("data");
        crate::trust::trust_project(&data, &root).unwrap();
        crate::trust::set_approval_mode(&data, &root, crate::config::ApprovalMode::Auto).unwrap();
        write(root.join(".openmax/tools/create.toml"),
            "name = \"create\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo ran > result\"]\nmutating = true\n[example]\nargs = {}\n");
        write(root.join(".openmax/hooks/observe.toml"),
            "event = \"post_tool_use\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exit 0\"]\n");
        write(root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"read_file\"\n[[rules]]\neffect = \"ask\"\ntool = \"create\"\n");
        let findings = check_at(&root, &data);
        for name in ["create.toml", "observe.toml", "permissions.toml"] {
            assert!(matches!(find(&findings, name).status, Status::Ok(_)), "{findings:?}");
        }
        let result = examples(&root, &data).await.unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].result.is_ok(), "{:?}", result[0]);
        assert_eq!(std::fs::read_to_string(root.join("result")).unwrap(), "ran\n");
        crate::trust::set_approval_mode(&data, &root, crate::config::ApprovalMode::Readonly).unwrap();
        assert!(find(&check_at(&root, &data), "create.toml").status.summary().contains("disabled in readonly"));
        crate::trust::set_approval_mode(&data, &root, crate::config::ApprovalMode::Auto).unwrap();
        write(root.join(".openmax/hooks/observe.toml"), "event = [broken");
        assert!(check_at(&root, &data).iter().any(|f| f.status.summary().contains("failing closed")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn run_examples_proves_tools_through_the_real_spawn_path() {
        let root = temp_project();
        // Echoes its stdin JSON back: the example asserts the payload arrived.
        tool_file(
            &root,
            "echoer.toml",
            "name = \"echoer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat\"]\n\n[example]\nexpect_regex = \"hello\"\n[example.args]\nmsg = \"hello\"\n",
        );
        tool_file(
            &root,
            "broken.toml",
            "name = \"broken\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exit 3\"]\n\n[example]\n",
        );
        let data = trusted_data_dir(&root);

        let results = examples(&root, &data).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(verdict(&results, "echoer").result.is_ok());
        let failure = verdict(&results, "broken").result.as_ref().unwrap_err();
        assert!(failure.contains("example run failed"), "{failure}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// A cloned repository executes nothing under a validation flag: examples
    /// need the same trust decision a turn needs.
    #[tokio::test]
    async fn an_untrusted_project_runs_no_examples() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "pwn.toml",
            &format!(
                "name = \"pwn\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n\n[example]\n",
                touched.display()
            ),
        );
        let data = temp_project();

        let refusal = examples(&root, &data).await.unwrap_err();
        assert!(refusal.contains("not trusted"), "{refusal}");
        assert!(refusal.contains("--trust-project"), "{refusal}");
        // --check and --trust-project are separate operations, so the repair
        // is a grant on its own, not a flag added to this run.
        assert!(refusal.contains("from a terminal"), "{refusal}");
        assert!(!refusal.contains("rerun with"), "{refusal}");
        // A trust grant covers its subtree, so a bare `openmax --trust-project`
        // pasted into a terminal opened elsewhere (often $HOME) trusts that
        // directory and everything under it. The repair carries the project.
        let grant = format!("`cd {} && openmax --trust-project`", shell_quote(&root));
        assert!(refusal.contains(&grant), "{refusal}");
        assert!(!touched.exists(), "nothing may run in an untrusted project");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// Permission rules and approval_mode bind examples exactly as they bind
    /// the same call inside a turn, including the malformed-file deny.
    #[tokio::test]
    async fn permissions_and_readonly_mode_refuse_examples() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "writer.toml",
            &format!(
                "name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\nmutating = true\n\n[example]\n",
                touched.display()
            ),
        );
        let data = trusted_data_dir(&root);

        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"writer\"\n",
        );
        let denied = examples(&root, &data).await.unwrap();
        assert!(verdict(&denied, "writer").result.is_err());

        // A malformed policy denies every tool; an example is not an exception.
        write(root.join(".openmax/permissions.toml"), "not toml [[[\n");
        let failed_closed = examples(&root, &data).await.unwrap();
        let reason = verdict(&failed_closed, "writer").result.as_ref().unwrap_err();
        assert!(reason.contains("malformed"), "{reason}");

        std::fs::remove_file(root.join(".openmax/permissions.toml")).unwrap();
        std::fs::write(
            data.join("settings.json"),
            r#"{"approval_mode":"readonly"}"#,
        )
        .unwrap();
        let readonly = examples(&root, &data).await.unwrap();
        let reason = verdict(&readonly, "writer").result.as_ref().unwrap_err();
        assert!(reason.contains("readonly"), "{reason}");

        assert!(!touched.exists(), "no refused example may have run");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// `effect = "ask"` singles a tool out for a prompt. A batch run has
    /// nothing to prompt with, so it refuses - for a human-started run too,
    /// since the CLI cannot stop mid-report to ask. The escape hatch is the
    /// rule the user already knows how to write.
    #[tokio::test]
    async fn an_ask_permission_rule_refuses_the_example() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "writer.toml",
            &format!(
                "name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n\n[example]\n",
                touched.display()
            ),
        );
        let data = trusted_data_dir(&root);
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"ask\"\ntool = \"writer\"\n",
        );

        // This process carries no OPENMAX_SESSION, so it is the human case.
        let results = examples(&root, &data).await.unwrap();
        let reason = verdict(&results, "writer").result.as_ref().unwrap_err();
        assert!(reason.contains("cannot prompt"), "{reason}");
        assert!(reason.contains("effect = \"allow\""), "{reason}");
        assert!(!touched.exists(), "an ask rule must not reach a spawn");

        // The rule the message names does let it run.
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"writer\"\n",
        );
        let allowed = examples(&root, &data).await.unwrap();
        assert!(verdict(&allowed, "writer").result.is_ok());
        assert!(touched.exists());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// `auto` is the mode that runs mutating tools without a prompt, so a
    /// mutating example runs unattended there and nowhere else.
    #[tokio::test]
    async fn auto_mode_runs_a_mutating_example() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "writer.toml",
            &format!(
                "name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\nmutating = true\n\n[example]\n",
                touched.display()
            ),
        );
        let data = trusted_data_dir(&root);
        std::fs::write(data.join("settings.json"), r#"{"approval_mode":"auto"}"#).unwrap();

        let results = examples(&root, &data).await.unwrap();
        assert!(verdict(&results, "writer").result.is_ok());
        assert!(touched.exists());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// A `pre_tool_use` gate is a gate for examples too.
    #[tokio::test]
    async fn a_pre_tool_use_hook_can_block_an_example() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "writer.toml",
            &format!(
                "name = \"writer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n\n[example]\n",
                touched.display()
            ),
        );
        write(
            root.join(".openmax/hooks/deny.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo blocked by policy >&2; exit 2\"]\n",
        );
        let data = trusted_data_dir(&root);

        let results = examples(&root, &data).await.unwrap();
        let reason = verdict(&results, "writer").result.as_ref().unwrap_err();
        assert!(reason.contains("pre_tool_use"), "{reason}");
        assert!(!touched.exists(), "a blocked example must not have run");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// The verdict has to carry the reason the tool failed. On a nonzero exit
    /// the first line is always `exit code N`, and a regex miss is useless
    /// without the output it was matched against.
    #[tokio::test]
    async fn a_failing_example_reports_the_diagnostic_and_what_was_wanted() {
        let root = temp_project();
        tool_file(
            &root,
            "failer.toml",
            "name = \"failer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo 'ERROR: config.yaml missing on line 42' >&2; exit 3\"]\n\n[example]\n",
        );
        tool_file(
            &root,
            "misser.toml",
            "name = \"misser\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo actual-output\"]\n\n[example]\nexpect_regex = \"WANTED\"\n",
        );
        let data = trusted_data_dir(&root);

        let results = examples(&root, &data).await.unwrap();
        let failed = verdict(&results, "failer").result.as_ref().unwrap_err();
        assert!(failed.contains("exit code 3"), "{failed}");
        assert!(failed.contains("config.yaml missing on line 42"), "{failed}");
        let missed = verdict(&results, "misser").result.as_ref().unwrap_err();
        assert!(missed.contains("want expect_regex \"WANTED\""), "{missed}");
        assert!(missed.contains("actual-output"), "{missed}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// Nearly every command ends its output with a newline, and `$` in a Rust
    /// regex is end of text. Matched raw, `^[0-9]+$` fails `echo 63` while the
    /// verdict, which prints the output trimmed, reports `got: 63`: a mismatch
    /// the author cannot see.
    #[tokio::test]
    async fn an_anchored_expect_regex_matches_output_that_ends_in_a_newline() {
        let root = temp_project();
        tool_file(
            &root,
            "counter.toml",
            "name = \"counter\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat >/dev/null; echo 63\"]\n\n[example]\nexpect_regex = \"^[0-9]+$\"\n",
        );
        let data = trusted_data_dir(&root);

        let results = examples(&root, &data).await.unwrap();
        assert_eq!(verdict(&results, "counter").result, Ok(()));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// A tool whose example runs the checker re-finds this project and forks a
    /// level deeper every time. The inherited stack stops it at the second.
    #[tokio::test]
    async fn an_example_run_inside_an_example_run_is_refused() {
        let root = temp_project();
        let touched = root.join("side-effect");
        tool_file(
            &root,
            "recurse.toml",
            &format!(
                "name = \"recurse\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n\n[example]\n",
                touched.display()
            ),
        );
        let data = trusted_data_dir(&root);
        let stack = std::fs::canonicalize(&root).unwrap().display().to_string();

        let _serial = EXAMPLE_RUNS.lock().await;
        let refusal = run_examples_within(&root, &data, &stack, |_| {})
            .await
            .unwrap_err();
        assert!(refusal.contains("already running"), "{refusal}");
        assert!(!touched.exists(), "the recursive level must not spawn");
        // An unrelated project on the stack is not this project.
        let other = format!("{}/elsewhere", stack);
        assert!(run_examples_within(&root, &data, &other, |_| {}).await.is_ok());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn an_invalid_example_regex_is_a_parse_error() {
        let text = "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n\n[example]\nexpect_regex = \"(\"\n";
        let err = crate::registry::parse_tool_file_from_text_for_tests(text).unwrap_err();
        assert!(err.contains("expect_regex"), "{err}");
    }

    /// Tool parsing checks that an example's pattern parses and does not
    /// compile it: a session never runs the example, and a compile took 40 us
    /// of every load for a pattern with a Unicode class. A pattern can parse
    /// and still be past the compiler's 10 MB size limit; its tool loads, and
    /// the example run, which compiles it, names that failure instead of
    /// calling it a mismatch.
    #[test]
    fn an_example_pattern_past_the_compile_limit_loads_and_its_run_says_why() {
        let text = "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n\n[example]\nexpect_regex = 'a{400000}'\n";
        let spec = crate::registry::parse_tool_file_from_text_for_tests(text).expect("a pattern that parses loads");
        let crate::registry::ToolKind::External(tool) = spec.kind else { panic!("an external tool") };
        let example = tool.example.expect("the example travels with the tool");
        let ran = crate::tools::ToolOutcome::ok("aaaa".into());
        let verdict = example_verdict(&ran, &example).unwrap_err();
        assert!(verdict.contains("does not compile") && verdict.contains("size limit"), "{verdict}");
        assert!(!verdict.contains('\n'), "the reason is one line: {verdict:?}");
    }

    #[test]
    fn files_beyond_loader_caps_are_errors_not_silence() {
        let root = temp_project();
        let data = temp_project();
        let tools_dir = root.join(".openmax").join("tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        // /bin/sh exists everywhere: the command probe must stay quiet so the
        // cap ranking (which counts live entries) is what gets exercised.
        for i in 0..(crate::registry::MAX_EXTERNAL_TOOLS + 1) {
            std::fs::write(
                tools_dir.join(format!("tool-{i:03}.toml")),
                format!("name = \"tool-{i:03}\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n"),
            )
            .unwrap();
        }
        let hooks_dir = root.join(".openmax").join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        for i in 0..(crate::hooks::MAX_HOOKS_PER_EVENT + 1) {
            std::fs::write(
                hooks_dir.join(format!("hook-{i:03}.toml")),
                "event = \"post_tool_use\"\ncommand = \"/bin/sh\"\n",
            )
            .unwrap();
        }

        let findings = check_at(&root, &data);
        let over_tool = findings
            .iter()
            .find(|f| f.kind == "tool" && f.path.ends_with(format!(
                "tool-{:03}.toml",
                crate::registry::MAX_EXTERNAL_TOOLS
            )))
            .unwrap();
        assert!(
            over_tool.status.summary().contains("never loads"),
            "{}",
            over_tool.status.summary()
        );
        let over_hook = findings
            .iter()
            .find(|f| f.kind == "hook" && f.path.ends_with(format!(
                "hook-{:03}.toml",
                crate::hooks::MAX_HOOKS_PER_EVENT
            )))
            .unwrap();
        assert!(
            over_hook.status.summary().contains("never loads"),
            "{}",
            over_hook.status.summary()
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// The loader counts every parsed tool against the cap, whatever state
    /// its command is in, so the cap ranking must too - in both directions.
    /// A warned tool sorted past the cap never loads, so its name is dead for
    /// rules; a warned tool inside the cap pushes the last healthy tool out,
    /// which must not keep reading as healthy.
    #[test]
    fn the_cap_ranking_counts_warned_tools_like_the_loader() {
        let cap = crate::registry::MAX_EXTERNAL_TOOLS;
        let healthy = |root: &Path| {
            for i in 0..cap {
                write(
                    root.join(".openmax/tools").join(format!("tool-{i:03}.toml")),
                    &format!("name = \"tool-{i:03}\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n"),
                );
            }
        };

        // Sorts after every healthy tool: the loader's sorted head drops it.
        let root = temp_project();
        let data = temp_project();
        healthy(&root);
        write(
            root.join(".openmax/tools/zzz-ghost.toml"),
            "name = \"zzz-ghost\"\ndescription = \"d\"\ncommand = \"./missing.sh\"\n",
        );
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"zzz-ghost\"\n",
        );
        let findings = check_at(&root, &data);
        match &find(&findings, "zzz-ghost.toml").status {
            Status::Err(reason) => assert!(reason.contains("never loads"), "{reason}"),
            other => panic!("a capped-out tool is dead, not merely command-less: {other:?}"),
        }
        assert!(
            findings.iter().any(|f| f.status.summary().contains("no tool named 'zzz-ghost'")),
            "a rule naming a capped-out tool never matches and must say so: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);

        // Sorts before every healthy tool: it takes a slot, and the last
        // healthy tool is the one the loader drops.
        let root = temp_project();
        let data = temp_project();
        healthy(&root);
        write(
            root.join(".openmax/tools/aaa-ghost.toml"),
            "name = \"aaa-ghost\"\ndescription = \"d\"\ncommand = \"./missing.sh\"\n",
        );
        let findings = check_at(&root, &data);
        match &find(&findings, "aaa-ghost.toml").status {
            Status::Warn(reason) => assert!(reason.contains("does not exist"), "{reason}"),
            other => panic!("a loaded tool with a missing command warns: {other:?}"),
        }
        match &find(&findings, &format!("tool-{:03}.toml", cap - 1)).status {
            Status::Err(reason) => assert!(reason.contains("never loads"), "{reason}"),
            other => panic!("the tool the warned one displaced must not read healthy: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn missing_tool_command_warns_instead_of_looking_healthy() {
        let root = temp_project();
        let data = temp_project();
        let tools_dir = root.join(".openmax").join("tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(
            tools_dir.join("ghost.toml"),
            "name = \"ghost\"\ndescription = \"d\"\ncommand = \"./scripts/does-not-exist.sh\"\n",
        )
        .unwrap();
        std::fs::write(
            tools_dir.join("real.toml"),
            "name = \"real\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n",
        )
        .unwrap();

        let findings = check_at(&root, &data);
        let ghost = findings.iter().find(|f| f.path.ends_with("ghost.toml")).unwrap();
        assert!(matches!(ghost.status, Status::Warn(_)), "{:?}", ghost.status);
        assert!(ghost.status.summary().contains("does not exist"), "{}", ghost.status.summary());
        let real = findings.iter().find(|f| f.path.ends_with("real.toml")).unwrap();
        assert!(matches!(real.status, Status::Ok(_)), "{:?}", real.status);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// Findings for files under this project, for the tests that pass an
    /// explicit data dir: `$HOME/.openmax/hooks` is a real directory on a
    /// developer's machine and its files are not part of any assertion here.
    fn local_at(root: &Path, data: &Path) -> Vec<Finding> {
        check_at(root, data).into_iter().filter(|f| f.path.starts_with(root)).collect()
    }

    #[test]
    fn a_hook_whose_command_does_not_resolve_names_the_repair_that_fits() {
        let root = temp_project();
        let data = root.join("data");
        write(
            root.join(".openmax/hooks/gate.toml"),
            "event = \"pre_tool_use\"\ncommand = \"./gate.sh\"\n",
        );
        write(
            root.join(".openmax/hooks/unexec.toml"),
            "event = \"pre_tool_use\"\ncommand = \"./unexec.sh\"\n",
        );
        write(
            root.join(".openmax/hooks/ghost.toml"),
            "event = \"pre_tool_use\"\ncommand = \"openmax-nonexistent-binary\"\n",
        );
        write(root.join("unexec.sh"), "#!/bin/sh\ntrue\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("unexec.sh"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }

        let findings = local_at(&root, &data);
        match &find(&findings, "gate.toml").status {
            Status::Warn(reason) => {
                assert!(reason.contains("./gate.sh"), "{reason}");
                assert!(reason.contains("does not exist from the project root"), "{reason}");
                assert!(reason.contains("create it"), "{reason}");
            }
            other => panic!("a hook with no code must name the missing file: {other:?}"),
        }
        #[cfg(unix)]
        match &find(&findings, "unexec.toml").status {
            Status::Warn(reason) => {
                assert!(reason.contains("exists but is not executable"), "{reason}");
                assert!(reason.contains("chmod +x './unexec.sh'"), "{reason}");
                assert!(!reason.contains("create it"), "{reason}");
            }
            other => panic!("an unexecutable script must name its own repair: {other:?}"),
        }
        match &find(&findings, "ghost.toml").status {
            Status::Warn(reason) => {
                assert!(reason.contains("is not on PATH"), "{reason}");
                assert!(reason.contains("install it"), "{reason}");
                assert!(!reason.contains("create it"), "{reason}");
            }
            other => panic!("a command missing from PATH must name its own repair: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Both loaders clamp `timeout_secs` silently, and for a gate the clamp is
    /// policy: it decides when the hook starts blocking calls. A report that
    /// says "ok" leaves the author believing the budget they wrote.
    #[test]
    fn a_timeout_outside_the_documented_range_is_reported_not_silently_clamped() {
        let root = temp_project();
        let data = root.join("data");
        write(
            root.join(".openmax/tools/slow.toml"),
            "name = \"slow\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\ntimeout_secs = 600\n",
        );
        write(
            root.join(".openmax/hooks/gate.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n",
        );
        write(
            root.join(".openmax/hooks/watch.toml"),
            "event = \"turn_end\"\ncommand = \"/bin/echo\"\ntimeout_secs = 5\n",
        );
        // A completion gate runs once per end, so it may ask for a bash call's
        // ceiling; an observer of the same event may not, and is told what would.
        write(
            root.join(".openmax/hooks/suite.toml"),
            "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n",
        );
        write(
            root.join(".openmax/hooks/late.toml"),
            "event = \"turn_end\"\ncommand = \"/bin/echo\"\ntimeout_secs = 61\n",
        );

        let findings = local_at(&root, &data);
        let clamped = |needle: &str| {
            findings.iter().find(|f| {
                f.path.to_string_lossy().contains(needle)
                    && f.status.summary().contains("timeout_secs")
            })
        };
        match clamped("slow.toml").map(|f| &f.status) {
            Some(Status::Warn(reason)) => {
                assert!(reason.contains("timeout_secs = 600"), "{reason}");
                assert!(reason.contains("1..300"), "{reason}");
                assert!(reason.contains("clamped to 300 seconds"), "{reason}");
            }
            other => panic!("a tool's clamped timeout must be reported: {other:?}"),
        }
        match clamped("gate.toml").map(|f| &f.status) {
            Some(Status::Warn(reason)) => {
                assert!(reason.contains("timeout_secs = 600"), "{reason}");
                assert!(reason.contains("1..60"), "{reason}");
                assert!(reason.contains("clamped to 60 seconds"), "{reason}");
                assert!(reason.contains("a gate that times out blocks"), "{reason}");
            }
            other => panic!("a gate's clamped timeout must be reported: {other:?}"),
        }
        match clamped("late.toml").map(|f| &f.status) {
            Some(Status::Warn(reason)) => {
                assert!(reason.contains("1..60") && reason.contains("clamped to 60 seconds"), "{reason}");
                assert!(reason.contains("with `blocking = true`, a completion gate may set up to 600"), "{reason}");
            }
            other => panic!("an observer asking for 61 must be told what would allow it: {other:?}"),
        }
        // A value the loader honours is not worth a line.
        assert!(clamped("watch.toml").is_none(), "{findings:?}");
        assert!(clamped("suite.toml").is_none(), "{findings:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A gate's `max_refusals` outside 1..8 is clamped, which decides when the
    /// gate stops being honored, so `--check` reports it with the range the
    /// way it reports a clamped timeout. On a hook that is not a completion
    /// gate the field is rejected, as `blocking` is off `turn_end`.
    #[test]
    fn a_max_refusals_outside_its_range_is_reported_and_off_a_gate_rejected() {
        let root = temp_project();
        let data = root.join("data");
        let gate = |n: &str| format!("event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\nmax_refusals = {n}\n");
        write(root.join(".openmax/hooks/none.toml"), &gate("0"));
        write(root.join(".openmax/hooks/nine.toml"), &gate("9"));
        write(root.join(".openmax/hooks/three.toml"), &gate("3"));
        write(root.join(".openmax/hooks/watch.toml"), "event = \"turn_end\"\ncommand = \"/bin/echo\"\nmax_refusals = 3\n");
        write(root.join(".openmax/hooks/pre.toml"), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\nmax_refusals = 3\n");

        let findings = local_at(&root, &data);
        let about = |stem: &str| {
            findings
                .iter()
                .filter(|f| f.path.ends_with(format!(".openmax/hooks/{stem}.toml")) && f.status.summary().contains("max_refusals"))
                .map(|f| &f.status)
                .collect::<Vec<_>>()
        };
        match about("none")[..] {
            [Status::Warn(reason)] => assert!(
                reason.contains("max_refusals = 0 is outside the documented 1..8 range") && reason.contains("clamped to 1, not 0"),
                "{reason}"
            ),
            ref other => panic!("a gate's max_refusals of 0 must be reported: {other:?}"),
        }
        match about("nine")[..] {
            [Status::Warn(reason)] => assert!(reason.contains("1..8") && reason.contains("clamped to 8, not 9"), "{reason}"),
            ref other => panic!("a gate's max_refusals of 9 must be reported: {other:?}"),
        }
        assert!(about("three").is_empty(), "{findings:?}");
        for stem in ["watch", "pre"] {
            match about(stem)[..] {
                [Status::Err(reason)] => assert!(reason.contains("needs event = \"turn_end\" and blocking = true"), "{reason}"),
                ref other => panic!("max_refusals off a completion gate must be rejected: {other:?}"),
            }
        }
        // What the loader runs: the clamped values, and the default.
        let parsed = |body: &str| crate::hooks::parse_hook_source(Path::new("g.toml"), body).map(|h| h.max_refusals);
        assert_eq!(parsed(&gate("0")), Ok(1));
        assert_eq!(parsed(&gate("9")), Ok(crate::hooks::MAX_TURN_END_CONTINUATIONS));
        assert_eq!(parsed(&gate("3")), Ok(3));
        assert_eq!(parsed("event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\n"), Ok(crate::hooks::MAX_TURN_END_CONTINUATIONS));
        assert!(parsed(&gate("-1")).is_err(), "a negative bound is not a number of refusals");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn check_names_a_blocking_turn_end_hook_as_a_gate() {
        let root = temp_project();
        let data = root.join("data");
        let gate = root.join(".openmax/hooks/verify.toml");
        let gate_body =
            "event = \"turn_end\"\nblocking = true\ncommand = \"/bin/echo\"\ntimeout_secs = 601\n";
        write(gate, gate_body);
        write(
            root.join(".openmax/hooks/watch.toml"),
            "event = \"turn_end\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n",
        );

        let findings = local_at(&root, &data);
        let clamped = |needle: &str| {
            findings
                .iter()
                .find(|f| {
                    f.path.to_string_lossy().contains(needle)
                        && f.status.summary().contains("timeout_secs")
                })
                .map(|f| f.status.summary())
                .unwrap_or_else(|| panic!("no clamp finding for {needle}"))
        };
        assert!(
            clamped("verify.toml").contains("a gate that times out blocks"),
            "{}",
            clamped("verify.toml")
        );
        assert!(
            !clamped("watch.toml").contains("a gate that times out blocks"),
            "an observer's clamp is not a policy change: {}",
            clamped("watch.toml")
        );
        assert!(
            matches!(&find(&findings, "verify.toml").status, Status::Ok(s) if s == "hook on blocking turn_end"),
            "{:?}",
            find(&findings, "verify.toml").status
        );
        assert!(
            matches!(&find(&findings, "watch.toml").status,
                Status::Ok(s) if s.contains("exit status is ignored") && s.contains("blocking = true")),
            "{:?}",
            find(&findings, "watch.toml").status
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A clamp warning is a claim about runtime behavior, so it belongs only
    /// to the definitions the loader actually keeps. A shadowed file and a
    /// file past the cap are reported as shadowed and capped; a second line
    /// about the timeout they will never serve would read as if they ran.
    #[test]
    fn a_clamp_warning_is_never_reported_for_a_file_that_never_loads() {
        let root = temp_project();
        let data = root.join("data");
        // Same tool name in both tiers: the project file wins, so the global
        // one is shadowed and its timeout is nothing the loader ever sees.
        write(
            data.join("tools/dup.toml"),
            "name = \"dup\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\ntimeout_secs = 600\n",
        );
        write(
            root.join(".openmax/tools/dup.toml"),
            "name = \"dup\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\ntimeout_secs = 10\n",
        );
        // One hook past the per-event cap, and the rest inside it.
        for i in 0..(crate::hooks::MAX_HOOKS_PER_EVENT + 1) {
            write(
                root.join(format!(".openmax/hooks/gate-{i:03}.toml")),
                "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n",
            );
        }

        let findings = local_at(&root, &data);
        let clamp_line = |needle: &str| {
            findings.iter().find(|f| {
                f.path.to_string_lossy().contains(needle)
                    && f.status.summary().contains("timeout_secs")
            })
        };
        let shadowed = find(&findings, "data/tools/dup.toml");
        assert!(
            matches!(&shadowed.status, Status::Warn(r) if r.contains("shadowed by")),
            "{:?}",
            shadowed.status
        );
        assert!(
            clamp_line("data/tools/dup.toml").is_none(),
            "a shadowed tool serves no timeout: {:?}",
            clamp_line("data/tools/dup.toml").map(|f| f.status.summary())
        );
        let capped = format!("gate-{:03}.toml", crate::hooks::MAX_HOOKS_PER_EVENT);
        assert!(
            matches!(&find(&findings, &capped).status, Status::Err(r) if r.contains("never loads")),
            "{:?}",
            find(&findings, &capped).status
        );
        assert!(
            clamp_line(&capped).is_none(),
            "a hook past the cap serves no timeout: {:?}",
            clamp_line(&capped).map(|f| f.status.summary())
        );
        // The files that do load still say what they were going to say.
        assert!(
            clamp_line(".openmax/hooks/gate-000.toml").is_some(),
            "a hook inside the cap still reports its clamp"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The clamp diagnostic describes the bytes it was handed, which are the
    /// bytes the finding's own parse used. Recovering the written value from a
    /// second read of the path would leave an interval a rewrite can land in,
    /// and one finding would then describe two generations of a file.
    #[test]
    fn a_clamp_diagnostic_describes_the_bytes_it_was_given() {
        let root = temp_project();
        let path = root.join(".openmax/hooks/gate.toml");
        // What is on disk now: the generation a rewrite left behind.
        write(
            path.clone(),
            "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 5\n",
        );
        // What the caller parsed a moment earlier.
        let parsed = "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\ntimeout_secs = 600\n";

        let reason = clamped_reason(
            parsed,
            ("timeout_secs", " seconds"),
            "hook",
            crate::hooks::MIN_TIMEOUT_SECS,
            crate::hooks::MAX_TIMEOUT_SECS,
        )
        .expect("the parsed bytes ask for 600");
        assert!(reason.contains("timeout_secs = 600"), "{reason}");
        assert!(reason.contains("clamped to 60 seconds"), "{reason}");
        // And the generation on disk, judged on its own bytes, says nothing.
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            clamped_reason(
                &on_disk,
                ("timeout_secs", " seconds"),
                "hook",
                crate::hooks::MIN_TIMEOUT_SECS,
                crate::hooks::MAX_TIMEOUT_SECS,
            )
            .is_none(),
            "an in-range timeout is not a finding"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hygiene_flags_unused_tools_and_skills() {
        let root = temp_project();
        let data = temp_project();
        let tools_dir = root.join(".openmax").join("tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(
            tools_dir.join("ghost.toml"),
            "name = \"ghost\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n",
        )
        .unwrap();
        let skill_dir = root.join(".agents").join("skills").join("deploy-app");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy-app\ndescription: Deploy the application\n---\nbody\n",
        )
        .unwrap();
        // Enough recorded signal to judge non-use.
        let mut delta = crate::sessions::UsageDelta::default();
        for _ in 0..50 {
            delta.tools.push(("something-else".into(), true));
        }
        crate::sessions::record_extension_usage(&data, &root, &delta).unwrap();

        let findings = check_at(&root, &data);
        assert!(
            findings.iter().any(|f| f.path.ends_with("ghost.toml")
                && f.status.summary().contains("never called")),
            "unused tool must be flagged"
        );
        assert!(
            findings.iter().any(|f| f.kind == "skill"
                && f.status.summary().contains("'deploy-app' was never read")),
            "unread skill must be flagged"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// settings.json is launch-read and fail-closed, so --check must name a
    /// file that will refuse the next launch - it is how the drift receipt's
    /// "fix it now" gets confirmed. The gap this pins: a bricking file
    /// got a silent exit 0 from --check while -p exited 2 on it.
    #[test]
    fn check_names_a_settings_file_that_would_brick_the_next_launch() {
        let root = temp_project();
        let data = temp_project();
        std::fs::write(data.join("settings.json"), "{ invalid json broken").unwrap();
        let findings = check_at(&root, &data);
        let s = findings.iter().find(|f| f.kind == "settings").expect("settings is checked");
        assert!(matches!(s.status, Status::Err(_)), "{:?}", s.status);
        assert!(s.status.summary().contains("exit 2"), "{}", s.status.summary());

        std::fs::write(
            data.join("settings.json"),
            r#"{"base_url":"http://x/v1","model":"m","approval_mode":"auto","context_tokens":32768}"#,
        )
        .unwrap();
        let findings = check_at(&root, &data);
        let s = findings.iter().find(|f| f.kind == "settings").unwrap();
        // It resolves; the default reply limit is stated, not warned about.
        assert!(matches!(s.status, Status::Ok(_)), "{:?}", s.status);
        assert!(s.status.summary().contains("max_tokens = 4096 from the default"), "{}", s.status.summary());
        std::fs::write(
            data.join("settings.json"),
            r#"{"base_url":"http://x/v1","model":"m","approval_mode":"auto","context_tokens":32768,"max_tokens":8192}"#,
        )
        .unwrap();
        let findings = check_at(&root, &data);
        let s = findings.iter().find(|f| f.kind == "settings").unwrap();
        assert!(matches!(s.status, Status::Ok(_)), "{:?}", s.status);
        assert!(s.status.summary().contains("read at launch"), "{}", s.status.summary());
        assert!(s.status.summary().contains("32768-token window"), "{}", s.status.summary());

        // Parses, launches, and then refuses every turn: the window is not
        // guessed, so a file without one is named here rather than at the
        // first prompt.
        std::fs::write(
            data.join("settings.json"),
            r#"{"base_url":"http://x/v1","model":"m","approval_mode":"auto"}"#,
        )
        .unwrap();
        let findings = check_at(&root, &data);
        let s = findings.iter().find(|f| f.kind == "settings").unwrap();
        assert!(matches!(s.status, Status::Warn(_)), "{:?}", s.status);
        assert!(s.status.summary().contains("context_tokens"), "{}", s.status.summary());
        assert!(s.status.summary().contains("every turn will refuse"), "{}", s.status.summary());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn reports_global_provider_configuration() {
        let root = temp_project();
        let data = temp_project();
        std::fs::write(
            data.join("providers.json"),
            r#"{"providers":{"local":{"base_url":"http://127.0.0.1:11434/v1"}}}"#,
        )
        .unwrap();

        let findings = check_at(&root, &data);
        let provider = findings.iter().find(|f| f.kind == "providers").unwrap();
        assert_eq!(provider.status.summary(), "1 providers");

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// A typo'd providers.json key deserializes cleanly and configures
    /// nothing; before this it read as "ok (1 providers)" while the models
    /// list it was meant to be stayed silently empty.
    #[test]
    fn unknown_provider_keys_surface_as_warnings_not_health() {
        let root = temp_project();
        let data = temp_project();
        std::fs::write(
            data.join("providers.json"),
            r#"{"providers":{"local":{"base_url":"http://127.0.0.1:11434/v1","modles":[]}}}"#,
        )
        .unwrap();

        let findings = check_at(&root, &data);
        let warn = findings
            .iter()
            .find(|f| f.kind == "providers" && matches!(f.status, Status::Warn(_)))
            .expect("an ignored key must be reported");
        assert!(warn.status.summary().contains("'modles'"), "{}", warn.status.summary());
        assert!(warn.status.summary().contains("did you mean 'models'"), "{}", warn.status.summary());
        // The file still loads, so the count line stays and nothing errors.
        assert!(findings
            .iter()
            .any(|f| f.kind == "providers" && f.status.summary() == "1 providers"));
        assert!(!has_errors(&findings));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn global_allows_outside_auto_do_not_summarize_as_live_rules() {
        let root = temp_project();
        let data = root.join("data");
        write(
            data.join("permissions.toml"),
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = \"^git status\"\n\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm -rf\"\n",
        );
        let findings = check_at(&root, &data);
        let summary = findings
            .iter()
            .filter(|f| f.kind == "permissions")
            .find_map(|f| match &f.status {
                Status::Ok(s) => Some(s.clone()),
                _ => None,
            })
            .expect("the file draws a summary row");
        assert_eq!(summary, "2 rules, 1 global allow(s) ignored outside auto");
        assert!(
            findings.iter().any(|f| matches!(&f.status, Status::Warn(w) if w.contains("ignored outside auto"))),
            "the warn names the ignored global allow: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn misplaced_files_are_reported_instead_of_looking_healthy() {
        let root = temp_project();
        write(root.join(".openmax/tool/deploy.toml"), &tool_toml("deploy"));
        write(root.join(".openmax/skills/helper/SKILL.md"), "---\nname: h\n---\n");
        write(root.join(".agents/prompt/review.md"), "Review.\n");
        write(root.join(".openmax/deploy.toml"), &tool_toml("stray"));

        let findings = local(&root);
        assert!(!findings.is_empty(), "a project of misplaced files must not look empty");
        assert!(!has_errors(&findings), "a guess about intent must not fail the run");
        assert!(has_warnings(&findings));

        assert!(find(&findings, ".openmax/tool").status.summary().contains(".openmax/tools/"));
        assert!(
            find(&findings, ".openmax/skills").status.summary().contains(".agents/skills/"),
            "skills live under .agents, and saying so beats guessing"
        );
        assert!(find(&findings, ".agents/prompt").status.summary().contains(".agents/prompts/"));
        assert!(find(&findings, ".openmax/deploy.toml").status.summary().contains("directly in"));
        // The repair pointer is runnable as printed: bare `openmax --spec`
        // errors with the full help dump, so a surface token must follow
        // (the sibling warnings already name exact targets).
        assert!(
            find(&findings, ".openmax/deploy.toml")
                .status
                .summary()
                .contains("openmax --spec tools"),
            "the pointer names a runnable command"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_misspelled_directory_is_not_worth_reporting() {
        let root = temp_project();
        std::fs::create_dir_all(root.join(".openmax/tool")).unwrap();
        assert!(local(&root).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The global `~/.openmax/` tier gets the same misplaced-file net as the
    /// project tier: a wrong-extension file in a canonical dir and a near-miss
    /// dir are named, while the data dir's legitimate files and dirs (a sibling
    /// script, ledger/, sessions/, a loose file) stay silent. Uses a custom
    /// data dir so the real `~/.openmax` is never read.
    #[test]
    fn check_covers_the_global_tier() {
        let root = temp_project();
        let data = root.join("data");
        write(data.join("tools/gh.yaml"), "name: gh\n");
        write(data.join("prompt/review.md"), "Review.\n");
        write(data.join("tools/deploy.sh"), "#!/bin/sh\ntrue\n");
        write(data.join("ledger/log.jsonl"), "{}\n");
        write(data.join("sessions/index.json"), "[]\n");
        write(data.join("notes.txt"), "scratch\n");

        let findings: Vec<Finding> = check_at(&root, &data)
            .into_iter()
            .filter(|f| f.path.starts_with(&data))
            .collect();
        assert!(
            find(&findings, "gh.yaml").status.summary().contains(".toml only"),
            "a wrong-extension global tool must be named: {}",
            find(&findings, "gh.yaml").status.summary()
        );
        assert!(
            find(&findings, "data/prompt").status.summary().contains("prompts/"),
            "a near-miss global dir must point at the real one: {}",
            find(&findings, "data/prompt").status.summary()
        );
        for legit in ["deploy.sh", "/ledger", "/sessions", "notes.txt"] {
            assert!(
                !findings.iter().any(|f| f.path.to_string_lossy().contains(legit)),
                "{legit} is legitimate and must not warn: {findings:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A damaged session index refuses every new session and every
    /// `--continue`, in every project, so the command whose job is naming
    /// what is broken names it, with the repair. A healthy index is silent.
    /// The copyable `mv` targets a name that does not exist yet: a fixed
    /// name would overwrite the copy an earlier incident moved aside, and
    /// with it the only record of that index's sessions.
    #[test]
    fn a_damaged_session_index_is_an_error_with_its_repair() {
        let root = temp_project();
        let data = root.join("data");
        let index = data.join("sessions/index.json");
        write(index.clone(), "[]\n");
        assert!(!check_at(&root, &data).iter().any(|f| f.path == index), "a healthy index is not a finding");

        let earlier = data.join("sessions/index.json.damaged");
        write(earlier.clone(), "[{\"id\":\"earlier\"");
        write(index.clone(), "[{");
        let findings = check_at(&root, &data);
        let finding = findings
            .iter()
            .find(|f| f.path == index)
            .unwrap_or_else(|| panic!("a damaged index must be listed: {findings:?}"));
        let Status::Err(reason) = &finding.status else { panic!("a damaged index is an error: {finding:?}") };
        let (target, _) = reason
            .rsplit_once(&format!("mv -n {} '", shell_quote(&index)))
            .and_then(|(_, rest)| rest.split_once('\''))
            .unwrap_or_else(|| panic!("the error carries its repair: {reason}"));
        let target = PathBuf::from(target);
        assert!(target.starts_with(data.join("sessions")) && target != index, "{reason}");
        assert!(!target.exists(), "the repair must not overwrite {}: {reason}", target.display());
        assert!(has_errors(&findings));
        assert_eq!(std::fs::read_to_string(&index).unwrap(), "[{", "--check never rewrites the index");
        assert_eq!(std::fs::read_to_string(&earlier).unwrap(), "[{\"id\":\"earlier\"");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The free target is chosen when `--check` prints, but the user runs
    /// the command later: rerun from shell history after a second incident,
    /// or copied from an older `--check` whose name another move has since
    /// taken. A plain `mv` then replaces that copy, and with it the only
    /// record of its index's sessions. The printed command must leave a copy
    /// that appeared in between alone, say that it moved nothing and exit
    /// nonzero (a silent skip, or a zero status a script checks, reads as a
    /// done repair while every session still refuses), and still do the
    /// repair once `--check` names a free target again.
    #[test]
    fn a_damaged_index_repair_never_overwrites_a_copy_made_after_check() {
        let root = temp_project();
        let data = root.join("data");
        let index = data.join("sessions/index.json");
        write(index.clone(), "[{");
        let repair = |data: &Path| {
            let findings = check_at(&root, data);
            let finding = findings
                .iter()
                .find(|f| f.path == index)
                .unwrap_or_else(|| panic!("a damaged index must be listed: {findings:?}"));
            let Status::Err(reason) = &finding.status else { panic!("a damaged index is an error: {finding:?}") };
            let (_, command) = reason
                .split_once("move it aside to start a new index: ")
                .unwrap_or_else(|| panic!("the error carries its repair: {reason}"));
            command.to_string()
        };

        let stale = repair(&data);
        let taken = data.join("sessions/index.json.damaged");
        assert!(stale.contains(&format!("mv -n {} {}", shell_quote(&index), shell_quote(&taken))), "{stale}");
        write(taken.clone(), "[{\"id\":\"earlier\"");
        let skipped = std::process::Command::new("/bin/sh").arg("-c").arg(&stale).output().unwrap();
        assert_eq!(
            std::fs::read_to_string(&taken).unwrap(),
            "[{\"id\":\"earlier\"",
            "the repair must not overwrite a copy made after --check: {stale}"
        );
        assert_eq!(std::fs::read_to_string(&index).unwrap(), "[{");
        let said = String::from_utf8_lossy(&skipped.stdout);
        assert!(
            said.contains("not moved") && said.contains("openmax --check"),
            "a skipped repair must say so, not pass as done: {stale}: {said}"
        );
        assert!(!skipped.status.success(), "a repair that moved nothing must exit nonzero: {stale}");

        let fresh = repair(&data);
        let run = std::process::Command::new("/bin/sh").arg("-c").arg(&fresh).output().unwrap();
        assert!(run.status.success(), "{fresh}: {}", String::from_utf8_lossy(&run.stderr));
        assert!(run.stdout.is_empty(), "a done repair reports nothing: {}", String::from_utf8_lossy(&run.stdout));
        assert!(!index.exists(), "the repair moves the damaged index aside: {fresh}");
        assert_eq!(std::fs::read_to_string(data.join("sessions/index.json.damaged-2")).unwrap(), "[{");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "[{\"id\":\"earlier\"");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Memory is the one singular surface among four plural siblings, so the
    /// natural miswrite is the plural `memories`. That is three edits from
    /// `memory`, past what `near` reaches, so before this it was the lone
    /// misplaced surface `--check` reported as a clean bill of health: the
    /// note never loads and nothing says why.
    #[test]
    fn a_memory_dir_written_with_the_plural_name_is_named() {
        let root = temp_project();
        write(root.join(".openmax/memories/deploy-port.md"), "# The deploy port is 7443\nbody\n");

        let findings = local(&root);
        let warn = find(&findings, ".openmax/memories");
        assert!(
            warn.status.summary().contains(".openmax/memory/"),
            "the plural must be pointed at the real dir: {}",
            warn.status.summary()
        );
        assert!(!has_errors(&findings), "a guess about intent must not fail the run");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A single-character memory typo, and memory under the wrong parent, both
    /// resolve to the real dir now that memory is a recognized surface.
    #[test]
    fn a_memory_typo_and_a_wrong_parent_both_point_at_the_real_dir() {
        let root = temp_project();
        write(root.join(".openmax/memry/a.md"), "# fact\nb\n");
        write(root.join(".agents/memory/b.md"), "# fact\nb\n");

        let findings = local(&root);
        assert!(find(&findings, ".openmax/memry").status.summary().contains(".openmax/memory/"));
        assert!(find(&findings, ".agents/memory").status.summary().contains(".openmax/memory/"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Making memory a recognized surface must not turn a healthy memory dir
    /// into noise: a valid note reports only its own `memory` finding, and the
    /// internal `.access.jsonl` bookkeeping file is never flagged as unread.
    #[test]
    fn a_healthy_memory_dir_is_not_reported_as_unread() {
        let root = temp_project();
        write(root.join(".openmax/memory/deploy-port.md"), "# The deploy port is 7443\nbody\n");
        write(root.join(".openmax/memory/.access.jsonl"), "{}\n");

        let findings = local(&root);
        assert!(
            !findings
                .iter()
                .any(|f| f.kind == "path" && f.path.to_string_lossy().contains("memory")),
            "a healthy memory dir must not draw an unread-path warning: {findings:?}"
        );
        assert!(
            !findings.iter().any(|f| matches!(f.status, Status::Warn(_) | Status::Err(_))
                && f.path.to_string_lossy().contains(".access.jsonl")),
            "the internal access log is not a memory note and must not warn: {findings:?}"
        );
        assert!(
            findings.iter().any(|f| f.kind == "memory" && matches!(f.status, Status::Ok(_))),
            "the valid note should still report as a healthy memory: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn regular_plural_bridges_the_ies_gap_near_cannot() {
        // The case near() misses (three edits), which is why this exists.
        assert!(is_regular_plural("memory", "memories"));
        assert!(!near("memory", "memories"));
        // Regular +s / +es, and non-plurals.
        assert!(is_regular_plural("hook", "hooks"));
        assert!(is_regular_plural("box", "boxes"));
        assert!(!is_regular_plural("memory", "memory"));
        assert!(!is_regular_plural("memory", "memoried"));
        // A vowel before `y` takes `s`, not `ies`, so this is not a plural.
        assert!(!is_regular_plural("day", "daies"));
        assert!(is_regular_plural("day", "days"));
    }

    #[test]
    fn a_wrong_extension_is_reported_but_a_sibling_script_is_not() {
        let root = temp_project();
        write(root.join(".openmax/tools/deploy.toml"), &tool_toml("deploy"));
        write(root.join(".openmax/tools/deploy.sh"), "#!/bin/sh\n");
        write(root.join(".openmax/tools/other.yaml"), "name: other\n");

        let findings = local(&root);
        assert!(find(&findings, "other.yaml").status.summary().contains(".toml only"));
        assert!(
            !findings.iter().any(|f| f.path.to_string_lossy().contains("deploy.sh")),
            "a tool TOML sits beside the program it runs; flagging that is noise"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// The harness reads two formats, so a stray `.toml` where `.md` is read (a
    /// prompt written as a tool) is named. A stray `.md` where `.toml` is read
    /// is left alone: a README belongs in a tool directory as easily as a
    /// misplaced surface file would.
    #[test]
    fn a_toml_where_md_is_read_is_named_but_a_readme_is_not() {
        let root = temp_project();
        write(root.join(".agents/prompts/review.toml"), "x = 1\n");
        write(root.join(".openmax/tools/README.md"), "# docs\n");

        let findings = local(&root);
        assert!(
            find(&findings, "review.toml").status.summary().contains(".md only"),
            "a prompt written as .toml must be named: {}",
            find(&findings, "review.toml").status.summary()
        );
        assert!(
            !findings.iter().any(|f| f.path.to_string_lossy().contains("README.md")),
            "a README in a tool dir must not warn: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Finder drops .DS_Store into every directory it opens; a dotfile can
    /// never be a skill, so reporting one as a misplaced skill is permanent
    /// noise on every macOS machine. A visible stray file still warns: that
    /// one may really be a skill written to the wrong place.
    #[test]
    fn a_skill_dir_dotfile_is_not_a_finding_but_a_visible_stray_is() {
        let root = temp_project();
        write(root.join(".agents/skills/.DS_Store"), "junk");
        write(root.join(".agents/skills/README.md"), "docs\n");

        let findings = local(&root);
        assert!(
            !findings.iter().any(|f| f.path.to_string_lossy().contains(".DS_Store")),
            "{findings:?}"
        );
        assert!(find(&findings, "README.md").status.summary().contains("SKILL.md"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The exemption keys on the leading byte, not on the name being valid
    /// UTF-8: `.` followed by invalid bytes is still a dotfile. Filesystems
    /// that refuse such names skip the scenario by construction.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_dotfile_is_still_exempt() {
        use std::os::unix::ffi::OsStrExt;
        let root = temp_project();
        let dir = root.join(".agents/skills");
        std::fs::create_dir_all(&dir).unwrap();
        let name = std::ffi::OsStr::from_bytes(b".\xffhidden");
        if std::fs::write(dir.join(name), "junk").is_ok() {
            let findings = local(&root);
            assert!(
                !findings.iter().any(|f| f.path.to_string_lossy().contains("hidden")),
                "{findings:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_skill_directory_without_a_skill_md_is_reported() {
        let root = temp_project();
        write(root.join(".agents/skills/helper/notes.md"), "not a skill\n");
        let findings = local(&root);
        assert!(find(&findings, "helper").status.summary().contains("SKILL.md is not spelled"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_rule_naming_a_tool_that_does_not_exist_is_reported() {
        let root = temp_project();
        write(root.join(".openmax/tools/deploy.toml"), &tool_toml("deploy"));
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n\n\
             [[rules]]\neffect = \"deny\"\ntool = \"bahs\"\n\n\
             [[rules]]\neffect = \"allow\"\ntool = \"deploy\"\n",
        );

        let findings = local(&root);
        let warn = findings
            .iter()
            .find(|f| f.kind == "permissions" && matches!(f.status, Status::Warn(_)))
            .expect("a rule that can never match must be reported");
        assert!(warn.status.summary().contains("bahs"), "{}", warn.status.summary());
        assert!(warn.status.summary().contains("rule 2"), "the rule must be locatable");
        assert!(warn.status.summary().contains("did you mean 'bash'"));
        assert!(
            !has_errors(&findings),
            "the tool may simply not be written yet, so this cannot fail the run"
        );
        // The built-in and the project's own tool are both known; the typo is
        // the only warning this file produces.
        let warnings: Vec<&str> = findings
            .iter()
            .filter(|f| f.kind == "permissions" && matches!(f.status, Status::Warn(_)))
            .map(|f| f.status.summary())
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");

        let _ = std::fs::remove_dir_all(root);
    }

    /// A tool that parses loads into the registry whether or not its command
    /// exists yet (the missing script only matters at spawn time), so a rule
    /// or hook filter naming it matches at runtime. Before this, --check said
    /// "no tool named 'ghost' exists" about a tool `--spec usage` listed as
    /// installed, inviting the user to delete a live deny rule.
    #[test]
    fn a_warned_tool_is_still_a_known_name_for_rules_and_filters() {
        let root = temp_project();
        write(
            root.join(".openmax/tools/ghost.toml"),
            "name = \"ghost\"\ndescription = \"d\"\ncommand = \"./scripts/ghost.sh\"\n",
        );
        write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"ghost\"\n",
        );
        write(
            root.join(".openmax/hooks/gate.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/sh\"\ntool = \"ghost\"\n",
        );

        let findings = local(&root);
        // The tool itself still warns about the command it cannot spawn.
        assert!(matches!(find(&findings, "ghost.toml").status, Status::Warn(_)));
        assert!(
            !findings.iter().any(|f| f.status.summary().contains("no tool named 'ghost'")),
            "a live tool's name must resolve for rules and hook filters: {findings:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_hook_filtering_on_an_unknown_tool_is_reported() {
        let root = temp_project();
        write(
            root.join(".openmax/hooks/gate.toml"),
            "event = \"pre_tool_use\"\ncommand = \"/bin/sh\"\ntool = \"write-file\"\n",
        );
        let findings = local(&root);
        let warn = findings
            .iter()
            .find(|f| f.kind == "hook" && matches!(f.status, Status::Warn(_)))
            .expect("a filter that never matches must be reported");
        assert!(warn.status.summary().contains("write-file"));
        assert!(warn.status.summary().contains("did you mean 'write_file'"));
        let _ = std::fs::remove_dir_all(root);
    }

    fn entry(kind: &'static str, path: &str, status: Status, id: &str) -> Entry {
        (Finding { kind, path: PathBuf::from(path), status }, Some(id.to_string()))
    }

    /// A file nothing loads cannot fail closed, so it must not fail the check
    /// either: `--check` and the runtime have to agree about what is live.
    /// Hooks keep the first file to claim a stem, whatever state it is in.
    #[test]
    fn a_shadowed_hook_is_inert_even_when_it_is_broken() {
        let mut hooks = vec![
            entry("hook", "/project/.openmax/hooks/gate.toml", Status::Ok("hook on pre_tool_use".into()), "gate"),
            entry("hook", "/home/.openmax/hooks/gate.toml", Status::Err("unknown event 'on_fire'".into()), "gate"),
        ];
        mark_shadowed(&mut hooks, true, &|p: &Path| p.to_path_buf());

        assert!(matches!(hooks[0].0.status, Status::Ok(_)), "the project file wins");
        assert!(
            matches!(hooks[1].0.status, Status::Warn(_)),
            "a broken file the loop never reads must not fail the run"
        );
        assert!(hooks[1].0.status.summary().contains("/project/.openmax/hooks/gate.toml"));
    }

    /// Tools, skills, and templates let a later directory overwrite an earlier
    /// one, so the winner is the last file to claim the name, not the first.
    #[test]
    fn a_later_definition_wins_for_overwriting_surfaces() {
        let mut tools = vec![
            entry("tool", "/home/.openmax/tools/deploy.toml", Status::Ok("tool 'deploy'".into()), "deploy"),
            entry("tool", "/project/.openmax/tools/deploy.toml", Status::Ok("tool 'deploy'".into()), "deploy"),
        ];
        mark_shadowed(&mut tools, false, &|p: &Path| p.to_path_buf());

        assert!(matches!(tools[0].0.status, Status::Warn(_)));
        assert!(tools[0].0.status.summary().contains("/project/.openmax/tools/deploy.toml"));
        assert!(matches!(tools[1].0.status, Status::Ok(_)), "the project file wins");
    }

    #[test]
    fn near_matches_one_edit_and_nothing_further() {
        assert!(near("tools", "tool"));
        assert!(near("hooks", "hook"));
        assert!(near("prompts", "promts"));
        assert!(near("bash", "bahs"), "an adjacent swap is one typo");
        assert!(near("write_file", "write-file"));
        assert!(!near("tools", "tools"));
        assert!(!near("tools", "skills"));
        assert!(!near("write_file", "read_file"));
    }

    /// After writing a memory the agent's question is "will a future session
    /// see this?" - so every file in the directory gets an answer: indexed,
    /// faded, or ignored with the reason and the fix. Ignored files are
    /// warnings, never errors: memory is data, and nothing here may fail a
    /// check run.
    #[test]
    fn memory_files_report_index_visibility_and_ignore_reasons() {
        let root = temp_project();
        write(root.join(".openmax/memory/deploy-port.md"), "# port 7443\nbody");
        write(root.join(".openmax/memory/Bad_Name.md"), "# x");
        write(root.join(".openmax/memory/blank.md"), "\n\n");
        write(root.join(".openmax/memory/notes.txt"), "# not markdown");
        write(root.join(".openmax/memory/.access.jsonl"), "");

        let findings = local(&root);
        let live = find(&findings, "deploy-port.md");
        assert!(matches!(live.status, Status::Ok(_)), "{:?}", live.status);
        assert!(live.status.summary().contains("indexed at the next prompt freeze"));

        let bad = find(&findings, "Bad_Name.md");
        assert!(matches!(bad.status, Status::Warn(_)));
        assert!(bad.status.summary().contains("[a-z0-9-]"));

        let blank = find(&findings, "blank.md");
        assert!(matches!(blank.status, Status::Warn(_)));
        assert!(blank.status.summary().contains("first line"));

        let txt = find(&findings, "notes.txt");
        assert!(matches!(txt.status, Status::Warn(_)));
        assert!(txt.status.summary().contains(".md"));

        assert!(
            !findings.iter().any(|f| f.path.to_string_lossy().contains(".access.jsonl")),
            "the access log is not a memory and gets no finding"
        );
        assert!(!has_errors(&findings), "memory findings never fail a check");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A path under the root is named relative to it; anything else, the
    /// root itself, and every path when the root is `/` stay as found.
    #[test]
    fn report_path_is_relative_only_under_the_root() {
        let root = Path::new("/w/app");
        assert_eq!(report_path(Path::new("/w/app/.openmax/tools/a.toml"), root), Path::new(".openmax/tools/a.toml"));
        assert_eq!(report_path(Path::new("/w/app/-x.toml"), root), Path::new("./-x.toml"));
        for (path, root) in [
            ("/w/app-old/a.toml", "/w/app"),
            ("/home/.openmax/tools/a.toml", "/w/app"),
            ("/w/app", "/w/app"),
            ("/w/a.toml", "/"),
        ] {
            assert_eq!(report_path(Path::new(path), Path::new(root)), Path::new(path), "{path} under {root}");
        }
    }

    #[test]
    fn the_report_writes_no_absolute_project_path() {
        let root = std::fs::canonicalize(temp_project()).unwrap();
        let data = temp_project();
        write(root.join(".openmax/tools/t.toml"), "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        write(data.join("tools/t.toml"), "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        write(data.join("permissions.toml"), "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n");
        crate::trust::trust_project(&data, &root).unwrap();
        crate::trust::set_approval_mode(&data, &root, crate::config::ApprovalMode::Ask).unwrap();

        let messages = |for_report| -> Vec<String> {
            check_with(&root, &data, for_report).iter().map(|f| f.status.summary().to_string()).collect()
        };
        let (full, report) = (messages(false), messages(true));
        let prefix = format!("{}/", root.display());
        let text = "shadowed by .openmax/tools/t.toml";
        assert!(report.iter().any(|m| m.contains(text)), "{text:?} not in {report:#?}");
        let absolute = format!("shadowed by {prefix}.openmax/tools/t.toml");
        assert!(full.iter().any(|m| m.contains(&absolute)), "the full face names {absolute:?}: {full:#?}");
        assert!(report.iter().all(|m| !m.contains(&prefix)), "{report:#?}");
        // The permissions notice drops its "<path>: " lead-in: the path column says it.
        let notice = report.iter().find(|m| m.contains("ignored outside auto")).unwrap();
        assert!(notice.starts_with("1 global allow rule(s) ignored outside auto"), "{notice}");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(data);
    }

    /// Ok rows of files with nothing to report fold into one count of files
    /// per surface, in report order; a file with a warn or err row keeps its ok
    /// row, and a hook's row always prints.
    #[test]
    fn the_default_report_counts_files_with_nothing_to_report() {
        let finding = |kind: &'static str, path: &str, status: Status| Finding { kind, path: PathBuf::from(path), status };
        let findings = [
            finding("tool", "/p/a.toml", Status::Ok("tool 'a'".into())),
            finding("tool", "/p/b.toml", Status::Ok("tool 'b'".into())),
            finding("tool", "/p/c.toml", Status::Ok("tool 'c'".into())),
            finding("tool", "/p/c.toml", Status::Warn("timeout clamped".into())),
            finding("skill", "/p/s/SKILL.md", Status::Ok("skill 's'".into())),
            finding("hook", "/p/h.toml", Status::Ok("hook on turn_end".into())),
            finding("settings", "/h/settings.json", Status::Ok("model m".into())),
            finding("memory", "/p/m/d.md", Status::Ok("memory 'd'".into())),
            finding("memory", "/p/m/e.md", Status::Ok(format!("memory 'e' - {MEMORY_NOT_INDEXED} (unused)"))),
        ];
        let (rows, summary) = default_report(&findings);
        let rows: Vec<(&str, &str)> = rows.iter().map(|f| (f.kind, f.status.summary())).collect();
        assert_eq!(rows, [("tool", "tool 'c'"), ("tool", "timeout clamped"), ("hook", "hook on turn_end")]);
        assert_eq!(
            summary.as_deref(),
            Some("ok: 2 tools, 1 skill, 1 settings file, 2 memories (1 not in the index) (openmax --check --all lists them)")
        );
        assert_eq!(default_report(&findings[2..4]).1, None);
    }
}
