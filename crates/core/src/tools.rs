//! The seven built-in tools and their wire schemas.
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use crate::client::truncate;
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessOutput, ProcessRequest, StdinMode, Termination};
use crate::state::CancelToken;
use crate::text::{ceil_char_boundary, floor_char_boundary};
use ignore::gitignore::Gitignore;
use serde_json::{json, Value};
use similar::{ChangeTag, DiffTag, TextDiff};
const MAX_RESULTS: usize = 200;
const MAX_GREP_RESULTS: usize = 45;
const MAX_GREP_PER_FILE: usize = 8;
const MAX_GREP_BYTES: usize = 8 * 1024;
const MAX_GREP_CONTEXT: usize = 5;
const MAX_GREP_CONTEXT_CLAMP_HITS: usize = 15;
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_WINDOW_OUTPUT_BYTES: usize = 10 * 1024;
const MAX_VERIFY_OUTPUT_BYTES: usize = 4 * 1024;
const BASH_INLINE_CAP_BYTES: usize = 8 * 1024;
const BASH_SPILL_PREVIEW_BYTES: usize = 5 * 1024;
const HEAD_SHARE_DIVISOR: usize = 4;
const DEFAULT_READ_LINES: usize = 500;
const LARGE_WINDOW_READ_LINES: usize = 800;
const MAX_READ_LINES: usize = 1_500;
const OUTLINE_HEAD_LINES: usize = 180;
const OUTLINE_MAX_BYTES: usize = 3 * 1024;
const OUTLINE_MAX_ENTRIES: usize = 80;
const GREP_SPARSE_MAX_HITS: usize = 5;
const GREP_SPARSE_MAX_FILES: usize = 3;
const GREP_BLOCK_MAX_LINES: usize = 35;
const MAX_READ_BYTES: usize = 16_384;
const MAX_BATCH_READ_BYTES: usize = 32_768;
const MAX_BATCH_FILE_READ_BYTES: usize = 12 * 1024;
const EOF_CLAMP_TAIL_LINES: usize = 100;
const MAX_LARGE_WINDOW_READ_BYTES: usize = 32_768;
const LARGE_WINDOW_READ_THRESHOLD: usize = 128_000;
const MAX_DIR_ENTRIES: usize = 200;
const MAX_LIST_DIR_BYTES: usize = 8 * 1024;

/// Output limits threaded into command-running tools and `read_file`.
#[derive(Clone, Copy)]
pub struct OutputCaps {
    pub command_bytes: usize,
    pub(crate) explicit_output_bytes: Option<usize>,
    pub(crate) large_window: bool,
    pub(crate) allow_outside_root: bool,
    pub images: bool,
    pub idle_watch: IdleWatch,
}
impl Default for OutputCaps {
    fn default() -> Self {
        Self {
            command_bytes: MAX_OUTPUT_BYTES,
            explicit_output_bytes: None,
            large_window: false,
            allow_outside_root: false,
            images: false,
            idle_watch: IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(DEFAULT_STUCK_IDLE_SECS)),
        }
    }
}
impl OutputCaps {
    pub fn from_settings(settings: &crate::config::Settings, window_tokens: Option<usize>) -> Self {
        let explicit_output_bytes = settings.max_output_bytes.map(|b| b.max(1_000));
        let large_window = window_tokens.is_some_and(|t| t >= LARGE_WINDOW_READ_THRESHOLD);
        let command_bytes = match (explicit_output_bytes, window_tokens) {
            (Some(b), _) => b,
            (None, Some(t)) => (t.saturating_mul(3) / 8).clamp(MAX_OUTPUT_BYTES, MAX_WINDOW_OUTPUT_BYTES),
            (None, None) => MAX_OUTPUT_BYTES,
        };
        let idle_watch = match settings.stuck_command_secs {
            None => IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(DEFAULT_STUCK_IDLE_SECS)),
            Some(0) => IdleWatch::Off,
            Some(secs) => IdleWatch::AfterIdle(Duration::from_secs(secs.max(MIN_STUCK_SECS))),
        };
        Self { command_bytes, explicit_output_bytes, large_window, allow_outside_root: false, images: settings.image_input == Some(true), idle_watch }
    }
    pub(crate) fn read_bytes(self) -> usize {
        let cap = if self.large_window { MAX_LARGE_WINDOW_READ_BYTES } else { MAX_READ_BYTES };
        self.explicit_output_bytes.map_or(cap, |b| b.min(cap))
    }
    pub(crate) fn batch_read_bytes(self) -> usize {
        self.explicit_output_bytes.map_or(MAX_BATCH_READ_BYTES, |b| b.min(MAX_BATCH_READ_BYTES))
    }
    pub(crate) fn default_read_lines(self) -> usize {
        if self.large_window { LARGE_WINDOW_READ_LINES } else { DEFAULT_READ_LINES }
    }
}
const DEFAULT_STUCK_IDLE_SECS: u64 = 180;
const MIN_STUCK_SECS: u64 = 30;
const MAX_LINE_CHARS: usize = 500;
const MAX_FILE_BYTES: u64 = 1_500_000;
#[derive(Clone, serde::Serialize)]
pub struct DiffInfo {
    pub path: String,
    pub diff: String,
    pub added: usize,
    pub removed: usize,
}
#[derive(Clone, Default)]
pub(crate) struct ReadSnapshot {
    path: PathBuf,
    stamp: [u8; 32],
    lines: Vec<String>,
    shown_spans: Vec<(usize, usize)>,
    total_lines: usize,
    hit_eof: bool,
    byte_capped: bool,
    is_empty: bool,
    outlined_unranged: bool,
    outlined_full: bool,
    is_ranged: bool,
    is_explicit_window: bool,
    req_window: Option<(usize, usize)>,
    batch_span: Option<(usize, usize)>,
    from_write: bool,
    prev_stamp: Option<[u8; 32]>,
}
#[derive(Clone, Default)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    pub diff: Option<DiffInfo>,
    pub process_bytes: Option<u64>,
    pub process_truncated: bool,
    pub images: Vec<crate::types::Image>,
    pub(crate) read_stamp: Option<[u8; 32]>,
    pub(crate) read_snapshots: Vec<ReadSnapshot>,
    pub(crate) shell_sub_outcomes: Vec<(String, ToolOutcome)>,
}
impl ToolOutcome {
    pub(crate) fn ok(output: String) -> Self { Self { ok: true, output, ..Self::default() } }
    pub(crate) fn err(output: impl Into<String>) -> Self { Self { ok: false, output: output.into(), ..Self::default() } }
    pub(crate) fn from_killed_process(output: impl Into<String>, process: &ProcessOutput) -> Self {
        let produced = process.stdout.total_bytes.saturating_add(process.stderr.total_bytes);
        Self::from_process(false, output.into(), process, produced > 0)
    }
    pub(crate) fn from_process(ok: bool, output: String, process: &ProcessOutput, truncated: bool) -> Self {
        Self { ok, output, process_bytes: Some(process.stdout.total_bytes.saturating_add(process.stderr.total_bytes)), process_truncated: truncated, ..Self::default() }
    }
}
pub fn is_mutating(name: &str) -> bool { matches!(name, "write_file" | "edit_file" | "bash") }
pub const TOOL_NAMES: &[&str] = &["list_dir", "read_file", "write_file", "edit_file", "glob", "grep", "bash"];
pub fn verify_command(args: &Value) -> Option<&str> {
    args["verify"].as_str().map(str::trim).filter(|s| !s.is_empty())
}
pub fn parse_bash_commands(args: &Value) -> Result<Vec<String>, String> {
    if let Some(cmd) = args["command"].as_str().filter(|c| !c.trim().is_empty()) {
        return Ok(vec![cmd.to_string()]);
    }
    if let Some(arr) = args["commands"].as_array() {
        let cmds: Vec<String> = arr.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string).collect();
        if !cmds.is_empty() { return Ok(cmds); }
    }
    Err("missing required argument: command".into())
}
fn parse_usize_value(v: &Value) -> Option<usize> {
    v.as_u64().and_then(|n| usize::try_from(n).ok()).or_else(|| v.as_str()?.trim().parse::<usize>().ok())
}
fn parse_json_array(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(arr) => Some(arr.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}
pub(crate) fn parse_read_ranges(args: &Value) -> Result<Option<Vec<(usize, usize)>>, String> {
    if args["ranges"].is_null() { return Ok(None); }
    let bad = || "ranges must be a non-empty list of [start, end] line pairs".to_string();
    let items = parse_json_array(&args["ranges"]).filter(|a| !a.is_empty()).ok_or_else(bad)?;
    let raw_pairs: Vec<(usize, usize)> = if items.len().is_multiple_of(2) && items.iter().all(|v| parse_usize_value(v).is_some()) {
        items.as_chunks::<2>().0.iter().map(|[a, b]| (parse_usize_value(a).unwrap(), parse_usize_value(b).unwrap())).collect()
    } else {
        items.iter().enumerate().map(|(i, item)| {
            match item {
                Value::Array(a) if a.len() == 2 => parse_usize_value(&a[0]).zip(parse_usize_value(&a[1])),
                Value::Array(a) if a.len() == 1 => parse_usize_value(&a[0]).map(|n| (n, n)),
                Value::Object(_) => item.get("start").or_else(|| item.get("start_line")).and_then(parse_usize_value)
                    .zip(item.get("end").or_else(|| item.get("end_line")).and_then(parse_usize_value)),
                _ => None,
            }
            .ok_or_else(|| format!("ranges[{i}] must be [start, end] or {{start, end}} with 1-based line numbers"))
        }).collect::<Result<_, _>>()?
    };
    raw_pairs.into_iter().enumerate().map(|(i, (rs, re))| {
        let (s, e) = (rs.max(1), re.max(1));
        if e < s { Err(format!("ranges[{i}] end ({re}) is before start ({rs})")) } else { Ok((s, e)) }
    }).collect::<Result<Vec<_>, _>>().map(Some)
}
fn with_canonical_path_key(args: &Value) -> Cow<'_, Value> {
    if args["path"].as_str().is_some_and(|p| !p.trim().is_empty()) { return Cow::Borrowed(args); }
    if let Some(file) = args["file"].as_str().filter(|p| !p.trim().is_empty()) {
        let mut cloned = args.clone();
        if let Some(obj) = cloned.as_object_mut() { obj.insert("path".into(), Value::String(file.to_string())); }
        return Cow::Owned(cloned);
    }
    Cow::Borrowed(args)
}
fn parse_batch_entries(args: &Value, allow_str: bool, bad: &str, item_err: &str) -> Result<Vec<Value>, String> {
    if args["files"].is_null() { return Ok(vec![args.clone()]); }
    let items = parse_json_array(&args["files"]).ok_or_else(|| bad.to_string())?;
    let mut entries = Vec::with_capacity(items.len() + 1);
    if file_path_arg(args).is_some() { entries.push(args.clone()); }
    for (i, item) in items.into_iter().enumerate() {
        match item {
            Value::Object(_) => entries.push(item),
            Value::String(s) if allow_str && !s.trim().is_empty() => entries.push(json!({"path": s})),
            _ => return Err(format!("files[{i}] {item_err}")),
        }
    }
    if entries.is_empty() { return Err(bad.to_string()); }
    Ok(entries)
}
fn parse_edit_file_entries(args: &Value) -> Result<Vec<Value>, String> {
    parse_batch_entries(args, false, "files must be a non-empty list of {path, old_string, new_string} or {path, edits|content} objects", "must be an object with path and old_string/new_string, edits, or content")
}
fn parse_read_file_entries(args: &Value) -> Result<Vec<Value>, String> {
    parse_batch_entries(args, true, "files must be a non-empty list of {path, offset?, limit?, ranges?} objects", "must be an object with path")
}
pub(crate) fn edit_target_paths(args: &Value) -> Vec<String> {
    let mut paths: Vec<String> = file_path_arg(args).map(str::to_string).into_iter().collect();
    if let Some(items) = parse_json_array(&args["files"]) {
        paths.extend(items.iter().filter_map(file_path_arg).map(str::to_string));
    }
    if let Some(ops) = args.get("patch").and_then(Value::as_str).and_then(|t| parse_patch_with_path(t, file_path_arg(args)).ok()).map(|(o, _)| o) {
        for (p, _) in ops.iter().flat_map(|op| op.target_paths_with_write_flag()) {
            if !paths.iter().any(|x| x == p) { paths.push(p.to_string()); }
        }
    }
    paths
}
pub(crate) fn read_target_paths(args: &Value) -> Vec<String> {
    let mut paths: Vec<String> = file_path_arg(args).map(str::to_string).into_iter().collect();
    if let Some(items) = parse_json_array(&args["files"]) {
        paths.extend(items.iter().filter_map(|i| file_path_arg(i).or_else(|| i.as_str().filter(|s| !s.trim().is_empty()))).map(str::to_string));
    }
    paths
}
pub(crate) fn bash_commands_for_notes(args: &Value) -> Vec<String> {
    args["command"].as_str().map(|s| vec![s.to_string()]).unwrap_or_default()
}
pub(crate) fn ran_shell_command(name: &str, args: &Value) -> bool {
    match name { "bash" => args["command"].is_string(), "edit_file" | "write_file" => verify_command(args).is_some(), _ => false }
}
fn combine_permission(a: crate::permissions::PermissionDecision, b: crate::permissions::PermissionDecision) -> crate::permissions::PermissionDecision {
    use crate::permissions::PermissionDecision as D;
    let rank = |d: &D| match d { D::Deny { .. } => 3u8, D::Ask => 2, D::Default => 1, D::Allow => 0 };
    if rank(&b) > rank(&a) { b } else { a }
}
fn eval_path_permission(
    permissions: &crate::permissions::TurnPermissions,
    tool: &str,
    entry: &Value,
) -> crate::permissions::PermissionDecision {
    let norm = with_canonical_path_key(entry);
    let mut dec = permissions.evaluate(tool, &norm);
    if let Some(rel) = file_path_arg(&norm) {
        let raw = Path::new(rel.trim());
        if raw.is_absolute() && !raw.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            if let Ok((canon, _)) = canonical_target(raw.to_path_buf()) {
                let cs = canon.to_string_lossy();
                if cs != rel {
                    dec = combine_permission(dec, permissions.evaluate(tool, &json!({"path": cs})));
                }
            }
        }
    }
    dec
}
fn entry_has_content(entry: &Value) -> bool {
    entry.get("content").is_some_and(|v| !v.is_null())
}

/// Expand a tool call into `(primary_targets, optional_verify_cmd)` where each
/// primary target is `(tool_name, normalized_args, is_secondary_write)`.
fn tool_check_targets<'a>(name: &'a str, args: &'a Value) -> (Vec<(&'a str, Value, bool)>, Option<&'a str>) {
    let mut primary = Vec::new();
    let mut verify = None;
    match name {
        "read_file" => {
            let entries = parse_read_file_entries(args).unwrap_or_else(|_| vec![args.clone()]);
            primary.extend(entries.into_iter().map(|e| ("read_file", with_canonical_path_key(&e).into_owned(), false)));
        }
        "edit_file" => {
            let push_entry = |out: &mut Vec<(&'a str, Value, bool)>, e: &Value| {
                let norm = with_canonical_path_key(e).into_owned();
                out.push(("edit_file", norm.clone(), false));
                if entry_has_content(e) { out.push(("write_file", norm, true)); }
            };
            if let Some(patch_text) = args.get("patch").and_then(Value::as_str) {
                match parse_patch_with_path(patch_text, file_path_arg(args)) {
                    Ok((ops, _)) => {
                        for (p, is_write) in ops.iter().flat_map(|op| op.target_paths_with_write_flag()) {
                            let val = json!({"path": p});
                            primary.push(("edit_file", val.clone(), false));
                            if is_write { primary.push(("write_file", val, true)); }
                        }
                    }
                    Err(_) => push_entry(&mut primary, args),
                }
            } else {
                for e in parse_edit_file_entries(args).unwrap_or_else(|_| vec![args.clone()]) {
                    push_entry(&mut primary, &e);
                }
            }
            verify = verify_command(args);
        }
        "write_file" => {
            primary.push(("write_file", with_canonical_path_key(args).into_owned(), false));
            verify = verify_command(args);
        }
        _ => primary.push((name, args.clone(), false)),
    }
    (primary, verify)
}
pub(crate) fn evaluate_permissions(permissions: &crate::permissions::TurnPermissions, name: &str, args: &Value) -> crate::permissions::PermissionDecision {
    use crate::permissions::PermissionDecision as D;
    let (primary, verify) = tool_check_targets(name, args);
    let mut dec: Option<D> = None;
    for (tool, val, secondary_write) in primary {
        let d = if matches!(tool, "read_file" | "edit_file" | "write_file") {
            eval_path_permission(permissions, tool, &val)
        } else {
            permissions.evaluate(tool, &val)
        };
        if secondary_write && !matches!(d, D::Deny { .. } | D::Ask) { continue; }
        dec = Some(match dec { Some(cur) => combine_permission(cur, d), None => d });
    }
    let mut dec = dec.unwrap_or(D::Default);
    if let Some(v) = verify {
        dec = combine_permission(dec, permissions.evaluate("bash", &json!({"command": v})));
    }
    dec
}
pub(crate) async fn pre_tool_use_checked(hooks: &crate::hooks::Hooks, session_id: &str, name: &str, args: &Value, cwd: &Path, cancel: &Arc<CancelToken>) -> crate::hooks::PreToolResult {
    use crate::hooks::PreToolResult;
    let (primary, verify) = tool_check_targets(name, args);
    for (tool, val, _) in primary {
        let res = hooks.pre_tool_use(session_id, tool, &val, cwd, cancel).await;
        if !matches!(res, PreToolResult::Allow) { return res; }
    }
    match verify {
        Some(v) => hooks.pre_tool_use(session_id, "bash", &json!({"command": v}), cwd, cancel).await,
        None => PreToolResult::Allow,
    }
}

/// Run `hooks.post_tool_use` for the outer call and any inline `verify` shell command.
pub(crate) async fn post_tool_use_checked(
    hooks: &crate::hooks::Hooks,
    session_id: &str,
    name: &str,
    args: &Value,
    cwd: &Path,
    outcome: &ToolOutcome,
    cancel: &Arc<CancelToken>,
) -> Vec<crate::hooks::HookFailure> {
    let mut failures = hooks.post_tool_use(session_id, name, args, cwd, outcome, cancel).await;
    for (cmd, sub) in &outcome.shell_sub_outcomes {
        failures.extend(hooks.post_tool_use(session_id, "bash", &json!({"command": cmd}), cwd, sub, cancel).await);
    }
    failures
}

/// One-line human summary of a call, shown in approval prompts and tool cards.
pub fn summarize_call(name: &str, args: &Value) -> String {
    let with_verify = |base: String| verify_command(args).map_or_else(|| base.clone(), |v| format!("{base} && verify: {v}"));
    let join_or_q = |ps: Vec<String>| if ps.is_empty() { "?".into() } else { ps.join(", ") };
    match name {
        "bash" => args["command"].as_str().unwrap_or("?").to_string(),
        "write_file" => with_verify(file_path_arg(args).unwrap_or("?").to_string()),
        "edit_file" => with_verify(join_or_q(edit_target_paths(args))),
        "read_file" => join_or_q(read_target_paths(args)),
        "list_dir" => args["path"].as_str().unwrap_or("?").to_string(),
        "glob" | "grep" => args["pattern"].as_str().unwrap_or("?").to_string(),
        _ => String::new(),
    }
}

/// Bash tool description carrying the `openmax --spec` / `--check` extension pointer
/// here instead of the system prompt so first-turn reasoning is unaffected.
#[cfg(target_os = "linux")]
pub(crate) const BASH_DESCRIPTION: &str = "Cmd 60..600s; bg ends with call, setsid keeps one. openmax --spec <tools|skills|prompts|hooks|permissions|providers|memory|stdio|mcp|subagent>; openmax --check.";
#[cfg(not(target_os = "linux"))]
pub(crate) const BASH_DESCRIPTION: &str = "Cmd 60..600s; bg ends with call, tmux keeps one. openmax --spec <tools|skills|prompts|hooks|permissions|providers|memory|stdio|mcp|subagent>; openmax --check.";

/// Set when the loaded settings turn `image_input` on: the read_file entry
/// of every tools array built after says it shows images. Off, the array is
/// exactly `tool_schemas()`.
pub static IMAGE_INPUT: AtomicBool = AtomicBool::new(false);
pub(crate) const READ_FILE_DESCRIPTION: &str = "1-based";
pub(crate) const READ_FILE_IMAGE_DESCRIPTION: &str = "1-based. An image file (PNG, JPEG, GIF, WebP) is shown to you as an image.";

/// Keys included in the compact approval card detail preview.
pub(crate) const APPROVAL_DETAIL_KEYS: &[&str] = &[
    "path", "rev", "files", "patch", "command", "verify", "old_string", "new_string", "lines", "edits", "content", "pattern", "glob",
];

/// Tool schemas in the OpenAI `tools` wire format. Kept deliberately small and
/// strict — small local models do much better with fewer, simpler parameters.
pub fn tool_schemas() -> &'static Value {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let s = || json!({"type": "string"});
        let i = || json!({"type": "integer"});
        let b = || json!({"type": "boolean"});
        let arr = |it: Value| json!({"type": "array", "items": it});
        let obj = |p: Value| json!({"type": "object", "properties": p});
        let t = |name: &str, desc: &str, props: Value, req: &[&str]| {
            let mut params = obj(props);
            if !req.is_empty() { params["required"] = json!(req); }
            json!({"type": "function", "function": {"name": name, "description": desc, "parameters": params}})
        };
        let fl_ed_item = obj(json!({"old_string": s(), "new_string": s()}));
        let mut ed_item = fl_ed_item.clone();
        ed_item["required"] = json!(["old_string", "new_string"]);
        let fl_item = obj(json!({"path": s(), "edits": arr(fl_ed_item), "content": s()}));
        let rf_item = obj(json!({"path": s(), "offset": i(), "limit": i(), "ranges": arr(arr(i()))}));
        Value::Array(vec![
            t("list_dir", "Ls", json!({"path": s()}), &["path"]),
            t("read_file", READ_FILE_DESCRIPTION, json!({"path": s(), "offset": i(), "limit": i(), "ranges": arr(arr(i())), "files": arr(rf_item)}), &[]),
            t("write_file", "prefer edit_file", json!({"path": s(), "content": s()}), &["path", "content"]),
            t("edit_file", "Edit; files[], verify.", json!({
                "path": s(), "old_string": s(), "new_string": s(), "edits": arr(ed_item), "files": arr(fl_item),
                "verify": {"type": "string", "description": "shell cmd after edit"},
            }), &[]),
            t("glob", "newest first", json!({"pattern": s()}), &["pattern"]),
            t("grep", "Regex", json!({"pattern": s(), "path": s(), "glob": s(), "context": i(), "files_only": b()}), &["pattern"]),
            t("bash", BASH_DESCRIPTION, json!({"command": s(), "timeout_secs": i()}), &[]),
        ])
    })
}

/// Resolve a model-supplied path, refusing escapes from the project root.
/// Root-absolute paths under `root` resolve to themselves via `Path::join`,
/// while paths outside `root` or trailing-slash non-directories are rejected.
pub(crate) fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    let joined = if rel.is_empty() || rel == "." { root.to_path_buf() } else { root.join(rel) };
    let (canon, names_dir) = canonical_target(joined.clone())?;
    let root_canon = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
    if !canon.starts_with(&root_canon) {
        return Err(format!("path escapes the project root: {rel}"));
    }
    // Reject trailing-separator paths targeting non-directories (canonicalization drops trailing `/`).
    let os_refuses = std::fs::metadata(&joined).is_err_and(|e| e.kind() == std::io::ErrorKind::NotADirectory);
    if os_refuses || (names_dir && !canon.is_dir()) {
        return Err(format!("not a directory: {rel}"));
    }
    Ok(canon)
}
fn scoped_temp_roots() -> Vec<PathBuf> {
    let mut bases = Vec::with_capacity(4);
    for dir in [Some(std::env::temp_dir()), #[cfg(unix)] Some(PathBuf::from("/tmp"))].into_iter().flatten() {
        for b in [dir.clone(), dir.canonicalize().unwrap_or(dir)] {
            if !bases.contains(&b) { bases.push(b); }
        }
    }
    bases.into_iter().flat_map(|b| [b.join("openmax-check"), b.join("openmax-scratch")]).collect()
}

/// Read-only path resolver for `read_file`: admits project-relative paths plus
/// canonical absolute host paths (preserving symlink confinement inside project/temp roots).
fn resolve_read_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    resolve_write_path(root, rel, false, true)
}

/// Path resolver for `write_file`, `edit_file`, and `read_file`: enforces project root +
/// `<temp_dir>/openmax-{check,scratch}` confinement unless `allow_outside_root`, while keeping
/// symlink confinement inside project/temp roots and `..` rejection intact.
fn resolve_write_path(root: &Path, rel: &str, allow_write: bool, allow_outside_root: bool) -> Result<PathBuf, String> {
    let err = match resolve(root, rel) { Ok(canon) => return Ok(canon), Err(e) => e };
    let trimmed = rel.trim();
    let raw = Path::new(trimmed);
    let has_parent = |p: &Path| p.components().any(|c| matches!(c, std::path::Component::ParentDir));
    if !raw.is_absolute() || has_parent(raw) { return Err(err); }
    let (canon, names_dir) = canonical_target(raw.to_path_buf())?;
    if has_parent(&canon) { return Err(err); }
    let allowed = scoped_temp_roots();
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let scoped = !allow_outside_root || raw.starts_with(root) || raw.starts_with(&canon_root) || allowed.iter().any(|d| raw.starts_with(d));
    let allowed_root = if scoped {
        Some(allowed.iter().find(|d| canon.starts_with(d) && canon != **d).ok_or_else(|| err.clone())?)
    } else { None };
    if std::fs::metadata(raw).is_err_and(|e| e.kind() == std::io::ErrorKind::NotADirectory) || (names_dir && !canon.is_dir()) {
        return Err(format!("not a directory: {trimmed}"));
    }
    if let (true, Some(ar), Some(parent)) = (allow_write, allowed_root, canon.parent()) {
        if !parent.exists() { std::fs::create_dir_all(parent).map_err(|e| format!("cannot create directories: {e}"))?; }
        if !parent.canonicalize().map_err(|e| format!("cannot resolve path: {e}"))?.starts_with(ar) { return Err(err); }
    }
    Ok(canon)
}

/// Canonicalize the deepest existing ancestor of `path` (following dangling
/// symlinks so writes cannot escape the root through them) plus any missing
/// tail, and report whether any hop ended in a directory separator.
fn canonical_target(mut path: PathBuf) -> Result<(PathBuf, bool), String> {
    // Bounds a chain or loop of dangling links, as the OS bounds link hops.
    const MAX_LINK_HOPS: usize = 40;
    let mut names_dir = false;
    for _ in 0..MAX_LINK_HOPS {
        // Every hop's final component is the operation's final entry, so a
        // separator on any of them binds the entry the path ends at.
        names_dir |= demands_directory(&path);
        let mut probe: PathBuf = path.components().collect();
        let mut tail = Vec::new();
        while probe.symlink_metadata().is_err() {
            match (probe.file_name(), probe.parent()) {
                (Some(name), Some(parent)) => {
                    tail.push(name.to_os_string());
                    probe = parent.to_path_buf();
                }
                _ => return Err("invalid path".into()),
            }
        }
        let mut canon = match probe.canonicalize() {
            Ok(canon) => canon,
            Err(_) if probe.is_symlink() => {
                let target = std::fs::read_link(&probe).map_err(|e| format!("cannot resolve path: {e}"))?;
                path = probe.parent().map(|dir| dir.join(&target)).unwrap_or(target);
                path.extend(tail.iter().rev());
                continue;
            }
            Err(e) => return Err(format!("cannot resolve path: {e}")),
        };
        canon.extend(tail.iter().rev());
        return Ok((canon, names_dir));
    }
    Err("cannot resolve path: too many levels of symbolic links".into())
}

/// Whether `path` ends in a separator or a `.` component, either of which
/// makes the OS require the entry it names to be a directory.
fn demands_directory(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let bytes = bytes.strip_suffix(b".").unwrap_or(bytes);
    bytes.last().is_some_and(|&b| std::path::is_separator(char::from(b)))
}
fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned()
}
/// The argument `key` read by `native`, or parsed from a string. Models often
/// write a number or a boolean as a string (`"5"`, `"true"`), and reading the
/// JSON type alone dropped it without a word and ran the default instead.
pub(crate) fn arg<T: std::str::FromStr>(args: &Value, key: &str, native: fn(&Value) -> Option<T>) -> Option<T> {
    let value = &args[key];
    native(value).or_else(|| value.as_str()?.trim().to_ascii_lowercase().parse().ok())
}
/// The file a read, write or edit names (`path`, falling back to `file` alias).
/// A blank path names none: resolved, it reached the project root, and the
/// error that followed named nothing.
fn file_path_arg(args: &Value) -> Option<&str> {
    args["path"].as_str().or_else(|| args["file"].as_str()).filter(|p| !p.trim().is_empty())
}
/// Prefix emitted for deduplicated unchanged `read_file` results in a turn.
pub(crate) const UNCHANGED_READ_PREFIX: &str = "[unchanged: ";
const READ_CACHE_NARROW_LINES: usize = 60;
const READ_CACHE_OVERLAP_COLLAPSE_MIN: usize = 20;
const READ_CACHE_OVERLAP_CONTEXT: usize = 3;
const READ_CACHE_DIFF_CONTEXT: usize = 5;
const READ_CACHE_DIFF_COLLAPSE_MIN: usize = 12;
const MAX_READ_CACHE_TEXT_BYTES: usize = 8 * 1024 * 1024;
type PostEditBase = (Vec<String>, Vec<(usize, usize)>);
type PostEditBaseRef<'a> = (&'a [String], &'a [(usize, usize)]);
#[derive(Default)]
struct CachedFile {
    sha256: Option<[u8; 32]>,
    in_context: bool,
    from_edit: bool,
    edited: bool,
    last_access_seq: u64,
    shown_line_intervals: Vec<(usize, usize)>,
    lines: Vec<String>,
    outline_spans: Vec<SymbolSpan>,
    total_lines: usize,
    is_empty: bool,
    hit_eof: bool,
    outlined_unranged: bool,
    outlined_head_end: usize,
    has_outline_symbols: bool,
    byte_capped_starts: Vec<(usize, usize, usize)>,
    seen_requests: Vec<(usize, usize)>,
    post_edit_bases: Vec<PostEditBase>,
}
fn format_line_range(start: usize, end: usize) -> String {
    if start == end { format!("line {start}") } else { format!("lines {start}-{end}") }
}
fn merge_interval(intervals: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start == 0 || end < start { return; }
    intervals.push((start, end));
    intervals.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
    for (a, b) in intervals.drain(..) {
        match merged.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    *intervals = merged;
}
fn intervals_contain(intervals: &[(usize, usize)], line: usize) -> bool {
    intervals.iter().any(|&(a, b)| a <= line && line <= b)
}
fn covering_interval(intervals: &[(usize, usize)], start: usize, end: usize) -> Option<(usize, usize)> {
    intervals.iter().copied().find(|&(a, b)| a <= start && end <= b)
}
fn overlap_lines(intervals: &[(usize, usize)], start: usize, end: usize) -> usize {
    if end < start { return 0; }
    intervals.iter().map(|&(a, b)| { let (lo, hi) = (a.max(start), b.min(end)); usize::from(lo <= hi) * (hi.saturating_sub(lo) + 1) }).sum()
}
fn read_output_trailer(output: &str) -> Option<&str> {
    output.trim_end_matches('\n').rsplit('\n').next().filter(|l| l.starts_with("… "))
}
fn collapse_unchanged_overlap(lines: &[String], shown: &[(usize, usize)], start: usize, end: usize, trailer: Option<&str>) -> Option<String> {
    let span_len = end.saturating_sub(start).saturating_add(1);
    if start == 0 || end < start || end > lines.len() || overlap_lines(shown, start, end).saturating_mul(2) < span_len {
        return None;
    }
    let unseen: Vec<bool> = (start..=end).map(|ln| !intervals_contain(shown, ln)).collect();
    if unseen.iter().all(|&u| !u) { return None; }
    let mut keep = vec![false; span_len];
    for (i, &is_unseen) in unseen.iter().enumerate() {
        if is_unseen { keep[i.saturating_sub(READ_CACHE_OVERLAP_CONTEXT)..=(i + READ_CACHE_OVERLAP_CONTEXT).min(span_len - 1)].fill(true); }
    }
    render_collapsed_window(lines, start, &keep, READ_CACHE_OVERLAP_COLLAPSE_MIN, " unchanged since earlier read", trailer)
}
fn subtract_intervals(intervals: &[(usize, usize)], remove: &[(usize, usize)]) -> Vec<(usize, usize)> {
    remove.iter().fold(intervals.to_vec(), |cur, &(rs, re)| {
        cur.into_iter().flat_map(|(a, b)| {
            if re < a || rs > b { [Some((a, b)), None] } else { [(a < rs).then(|| (a, rs - 1)), (b > re).then(|| (re + 1, b))] }
        }).flatten().collect()
    })
}
fn prune_post_edit_bases(bases: &mut Vec<PostEditBase>, shown: &[(usize, usize)], clear_all: bool) {
    if clear_all { bases.clear(); return; }
    for (_, bs) in bases.iter_mut() { *bs = subtract_intervals(bs, shown); }
    bases.retain(|(bl, bs)| !bl.is_empty() && !bs.is_empty());
}
fn push_post_edit_base(bases: &mut Vec<PostEditBase>, lines: Vec<String>, shown: Vec<(usize, usize)>) {
    if lines.is_empty() || shown.is_empty() { return; }
    prune_post_edit_bases(bases, &shown, false);
    bases.insert(0, (lines, shown));
    bases.truncate(3);
}
fn collapse_post_edit_diff(
    bases: &[PostEditBaseRef<'_>],
    new_lines: &[String],
    start: usize,
    end: usize,
    trailer: Option<&str>,
) -> Option<String> {
    let span_len = end.saturating_sub(start).saturating_add(1);
    if start == 0 || end < start || end > new_lines.len() || bases.is_empty() {
        return None;
    }
    let new_refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
    let deadline = Instant::now() + DIFF_BUDGET;
    let (mut matched_shown, mut claimed, mut changed) = (vec![false; new_lines.len()], vec![false; new_lines.len()], vec![false; new_lines.len()]);
    for &(old_lines, old_shown) in bases {
        if old_lines.is_empty() || old_shown.is_empty() { continue; }
        let old_refs: Vec<&str> = old_lines.iter().map(String::as_str).collect();
        let diff = TextDiff::configure().deadline(deadline).diff_slices(&old_refs, &new_refs);
        if Instant::now() > deadline { return None; }
        let prev = claimed.clone();
        for op in diff.ops() {
            match op.tag() {
                DiffTag::Equal => {
                    for (oi, ni) in op.old_range().zip(op.new_range()) {
                        if !prev[ni] && intervals_contain(old_shown, oi + 1) {
                            claimed[ni] = true;
                            matched_shown[ni] = true;
                        }
                    }
                }
                DiffTag::Insert | DiffTag::Replace => {
                    for ni in op.new_range() {
                        if !prev[ni] { claimed[ni] = true; changed[ni] = true; }
                    }
                }
                DiffTag::Delete => {
                    let at = op.new_range().start;
                    for p in [Some(at), at.checked_sub(1)].into_iter().flatten() {
                        if p < new_lines.len() && !prev[p] { changed[p] = true; }
                    }
                }
            }
        }
    }
    if !changed.iter().any(|&c| c) { return None; }
    let slice_start = start - 1;
    let matched = (slice_start..end).filter(|&idx| matched_shown[idx]).count();
    if matched.saturating_mul(2) < span_len {
        return None;
    }
    let mut keep = vec![false; span_len];
    for (idx, _) in changed.iter().enumerate().filter(|&(_, &c)| c) {
        let w_lo = idx.saturating_sub(READ_CACHE_DIFF_CONTEXT).max(slice_start);
        let w_hi = idx.saturating_add(READ_CACHE_DIFF_CONTEXT).min(new_lines.len().saturating_sub(1)).min(end - 1);
        if w_lo <= w_hi { keep[(w_lo - slice_start)..=(w_hi - slice_start)].fill(true); }
    }
    for (k, slot) in keep.iter_mut().enumerate() { *slot |= !matched_shown[slice_start + k]; }
    render_collapsed_window(new_lines, start, &keep, READ_CACHE_DIFF_COLLAPSE_MIN, " unchanged", trailer)
}
fn render_collapsed_window(lines: &[String], start: usize, keep: &[bool], min_collapse: usize, stub_suffix: &str, trailer: Option<&str>) -> Option<String> {
    let (mut out, mut collapsed_any, mut i) = (String::new(), false, 0usize);
    let push_ln = |out: &mut String, idx: usize| { let ln = start + idx; out.push_str(&numbered_line(ln, &lines[ln - 1], lines[ln - 1].len())); };
    while i < keep.len() {
        if keep[i] { push_ln(&mut out, i); i += 1; continue; }
        let run_start = i;
        while i < keep.len() && !keep[i] { i += 1; }
        if i - run_start > min_collapse {
            out.push_str(&format!("[lines {}-{}{stub_suffix}]\n", start + run_start, start + i - 1));
            collapsed_any = true;
        } else {
            for k in run_start..i { push_ln(&mut out, k); }
        }
    }
    if !collapsed_any { return None; }
    if let Some(t) = trailer { out.push_str(t); out.push('\n'); }
    Some(out)
}
fn lines_mem_bytes(lines: &[String], cap: usize) -> usize {
    cap.saturating_mul(std::mem::size_of::<String>()).saturating_add(lines.iter().map(String::capacity).sum::<usize>())
}
/// Clamp, sort, and merge 1-based inclusive line ranges against `total` lines.
fn normalize_read_ranges(raw: &[(usize, usize)], total: usize) -> Vec<(usize, usize)> {
    let mut intervals = Vec::with_capacity(raw.len());
    for &(s, e) in raw { if s <= total && total > 0 { merge_interval(&mut intervals, s.max(1), e.min(total)); } }
    intervals
}
impl CachedFile {
    fn active_empty(&self) -> Option<bool> { (self.in_context && self.sha256.is_some()).then_some(self.is_empty) }
    fn eof_tail_label(&self, tail_lines: usize) -> Option<String> {
        if !self.hit_eof || self.is_empty || self.total_lines == 0 { return None; }
        let start = eof_clamp_tail_start(self.total_lines, tail_lines);
        if self.total_lines.saturating_sub(start).saturating_add(1) <= READ_CACHE_NARROW_LINES { return None; }
        let (a, b) = covering_interval(&self.shown_line_intervals, start, self.total_lines)?;
        Some(format!("{}, EOF at line {}", format_line_range(a, b), self.total_lines))
    }
    fn covered_range(&self, offset: usize, req_end: usize, limit: usize) -> Option<String> {
        if self.active_empty()? { return Some("empty".into()); }
        let span = if self.hit_eof {
            (offset <= self.total_lines).then(|| covering_interval(&self.shown_line_intervals, offset, req_end.min(self.total_lines))).flatten()
        } else {
            covering_interval(&self.shown_line_intervals, offset, req_end).or_else(|| {
                self.byte_capped_starts.iter().find(|&&(s, e, cap)| s == offset && (limit >= cap || req_end >= e)).map(|&(s, e, _)| (s, e))
            })
        };
        span.map(|(a, b)| format_line_range(a, b))
    }
    fn covered_ranges(&self, raw: &[(usize, usize)]) -> Option<String> {
        if self.active_empty()? { return Some("empty".into()); }
        let spans = normalize_read_ranges(raw, self.total_lines);
        if spans.is_empty() { return None; }
        let mut labels = Vec::with_capacity(spans.len());
        for (s, e) in spans {
            let (a, b) = covering_interval(&self.shown_line_intervals, s, e)?;
            let label = format_line_range(a, b);
            if !labels.contains(&label) { labels.push(label); }
        }
        Some(labels.join(", "))
    }
    fn covered_unranged(&self, default_read_lines: usize) -> Option<String> {
        if self.active_empty()? { return Some("empty".into()); }
        if self.outlined_unranged { return Some(format!("lines 1-{} + outline", self.outlined_head_end)); }
        if self.total_lines > default_read_lines && self.has_outline_symbols && !self.hit_eof { return None; }
        self.covered_range(1, default_read_lines, default_read_lines)
    }
    fn set_lines(&mut self, lines: Vec<String>) {
        if lines.is_empty() { return; }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        (self.outline_spans, self.lines) = (scan_structural_symbols(&refs), lines);
    }
    fn record_shown(&mut self, spans: &[(usize, usize)], byte_capped: bool) {
        for &(s, e) in spans { merge_interval(&mut self.shown_line_intervals, s, e); }
        let full = self.total_lines > 0 && covering_interval(&self.shown_line_intervals, 1, self.total_lines).is_some();
        self.hit_eof |= !byte_capped && full;
        prune_post_edit_bases(&mut self.post_edit_bases, spans, self.hit_eof && full);
    }
    fn update_has_outline(&mut self, outlined: bool, total_lines: usize, default_read_lines: usize, read_bytes: usize) {
        self.has_outline_symbols = outlined
            || (total_lines > default_read_lines && lines_text_bytes(&self.lines) > read_bytes && self.outline_spans.iter().any(|s| s.start > OUTLINE_HEAD_LINES));
    }
    fn take_bases(&mut self, push_current: bool) -> Vec<PostEditBase> {
        let mut bases = std::mem::take(&mut self.post_edit_bases);
        if push_current { push_post_edit_base(&mut bases, std::mem::take(&mut self.lines), std::mem::take(&mut self.shown_line_intervals)); }
        bases
    }
    fn text_bytes(&self) -> usize {
        let base: usize = self.post_edit_bases.iter().map(|(l, iv)| {
            lines_mem_bytes(l, l.capacity()).saturating_add(iv.capacity().saturating_mul(std::mem::size_of::<(usize, usize)>()))
        }).sum();
        lines_mem_bytes(&self.lines, self.lines.capacity()).saturating_add(base)
    }
}
fn lines_text_bytes(lines: &[String]) -> usize { lines.iter().map(|l| l.len().saturating_add(1)).sum() }

/// Tracks completed text-only `read_file` and sparse `grep` results in the active context window.
pub(crate) struct ReadCache {
    root: PathBuf,
    root_canon: PathBuf,
    default_read_lines: usize,
    read_bytes: usize,
    seq: u64,
    entries: HashMap<PathBuf, CachedFile>,
}
fn read_line_limit(args: &Value, default_lines: usize) -> usize {
    arg(args, "limit", Value::as_u64).map_or(default_lines, |l| l.min(MAX_READ_LINES as u64) as usize)
}
fn read_file_key(root: &Path, args: &Value, default_lines: usize) -> Option<(PathBuf, usize, usize)> {
    let canon = resolve_read_path(root, file_path_arg(args)?).ok()?;
    let (offset, limit) = (arg(args, "offset", Value::as_u64).unwrap_or(1).max(1) as usize, read_line_limit(args, default_lines));
    (limit > 0).then_some((canon, offset, limit))
}
fn is_empty_read_output(output: &str) -> bool {
    output == "(empty file)" || output.ends_with("] (empty file)")
}
fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    out
}
/// Content SHA-256 of regular files within `MAX_FILE_BYTES`, opened non-blocking.
fn file_fingerprint(path: &Path) -> Option<[u8; 32]> {
    let (mut file, meta) = open_regular(path).ok()?;
    if meta.len() > MAX_FILE_BYTES { return None; }
    let (mut ctx, mut buf, mut total) = (ring::digest::Context::new(&ring::digest::SHA256), [0u8; 16_384], 0u64);
    loop {
        match std::io::Read::read(&mut file, &mut buf) {
            Ok(0) => return ctx.finish().as_ref().try_into().ok(),
            Ok(n) if total + n as u64 <= MAX_FILE_BYTES => { total += n as u64; ctx.update(&buf[..n]); }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}
pub(crate) fn file_matches_stamp(path: &Path, stamp: [u8; 32]) -> bool {
    file_fingerprint(path) == Some(stamp)
}
fn parse_read_span(output: &str) -> Option<(usize, usize, bool, bool)> {
    if is_empty_read_output(output) { return Some((1, 0, true, false)); }
    let (mut first, mut last, mut byte_capped, mut more_lines) = (None, None, false, false);
    for line in output.lines() {
        if let Some(num) = line.split_once(' ').and_then(|(n, _)| n.parse::<usize>().ok()) {
            first.get_or_insert(num);
            last = Some(num);
        } else if line.starts_with("… output limit reached at line ") {
            byte_capped = true;
        } else if line.starts_with("… ") && line.contains(" more lines (") {
            more_lines = true;
        }
    }
    Some((first?, last?, !byte_capped && !more_lines, byte_capped))
}
/// Cached `read_file` outcome paired with every backing file's `(canonical_path, sha256)` stamp.
pub(crate) type StampedReadHit = (Vec<(PathBuf, [u8; 32])>, ToolOutcome);
fn make_mutation_snapshot(path: PathBuf, text: &str, from_write: bool, prev_stamp: Option<[u8; 32]>) -> Option<ReadSnapshot> {
    if text.len() as u64 > MAX_FILE_BYTES { return None; }
    let all: Vec<&str> = text.lines().collect();
    let total = all.len();
    Some(ReadSnapshot {
        path, stamp: sha256_bytes(text.as_bytes()), lines: bounded_cache_lines(&all, text.len()),
        total_lines: total, hit_eof: true, is_empty: total == 0, from_write, prev_stamp, ..Default::default()
    })
}
fn shift_shown_after_edit(old: &[String], shown: &[(usize, usize)], hit_eof: bool, new: &[String]) -> Option<(Vec<(usize, usize)>, bool)> {
    let n = new.len();
    if n == 0 { return Some((Vec::new(), true)); }
    if hit_eof && !old.is_empty() && covering_interval(shown, 1, old.len()).is_some() { return Some((vec![(1, n)], true)); }
    let (orefs, nrefs): (Vec<&str>, Vec<&str>) = (old.iter().map(String::as_str).collect(), new.iter().map(String::as_str).collect());
    let deadline = Instant::now() + DIFF_BUDGET;
    let diff = TextDiff::configure().deadline(deadline).diff_slices(&orefs, &nrefs);
    if Instant::now() > deadline { return None; }
    let mut out = Vec::new();
    for op in diff.ops() {
        let (or, nr) = (op.old_range(), op.new_range());
        if op.tag() == DiffTag::Equal {
            for &(a, b) in shown {
                let (lo, hi) = (a.saturating_sub(1).max(or.start), b.min(or.end));
                if lo < hi { merge_interval(&mut out, nr.start + (lo - or.start) + 1, nr.start + (hi - or.start)); }
            }
        } else if !nr.is_empty() && shown.iter().any(|&(a, b)| a <= or.end + 1 && b >= or.start) {
            merge_interval(&mut out, nr.start + 1, nr.end);
        }
    }
    let full = covering_interval(&out, 1, n).is_some();
    Some((out, hit_eof && full))
}
impl ReadCache {
    #[cfg(test)]
    pub(crate) fn new(root: &Path) -> Self { Self::with_caps(root, OutputCaps::default()) }
    pub(crate) fn with_caps(root: &Path, caps: OutputCaps) -> Self {
        let (root_canon, default_read_lines, read_bytes) = (crate::state::canonical_root(root), caps.default_read_lines(), caps.read_bytes());
        Self { root: root.to_path_buf(), root_canon, default_read_lines, read_bytes, seq: 0, entries: HashMap::new() }
    }
    fn bump_seq(&mut self) -> u64 { self.seq = self.seq.saturating_add(1); self.seq }
    fn touch(&mut self, canon: &Path) {
        let seq = self.bump_seq();
        if let Some(e) = self.entries.get_mut(canon) { e.last_access_seq = seq; }
    }
    fn stub(&self, canon: &Path, range: &str) -> String {
        let rel = rel_display(&self.root_canon, canon);
        format!("{UNCHANGED_READ_PREFIX}{rel} ({range}) is already in context above; edit directly or pass a different offset/limit]")
    }
    fn batch_stub(&self, canon: &Path, stamp: [u8; 32]) -> String {
        format!("{UNCHANGED_READ_PREFIX}{} rev:{}]", rel_display(&self.root_canon, canon), rev_tag(&stamp))
    }
    #[cfg(test)]
    pub(crate) fn clear(&mut self) { self.entries.clear(); }
    /// Preserve SHA-256 hashes, recency, edited flag, and structural outlines while clearing `in_context` coverage.
    pub(crate) fn mark_epoch_archived(&mut self) {
        for e in self.entries.values_mut() {
            *e = CachedFile {
                sha256: e.sha256, lines: std::mem::take(&mut e.lines), outline_spans: std::mem::take(&mut e.outline_spans),
                total_lines: e.total_lines, is_empty: e.is_empty, has_outline_symbols: e.has_outline_symbols,
                edited: e.edited, last_access_seq: e.last_access_seq, ..Default::default()
            };
        }
    }

    /// Compact summary of read/touched files prioritized by `(edited desc, recency desc, path asc)`, bounded by `max_bytes`.
    pub(crate) fn outlines_summary(&self, max_bytes: usize) -> String {
        if max_bytes == 0 || self.entries.is_empty() { return String::new(); }
        let mut rows: Vec<_> = self.entries.iter().map(|(p, e)| (rel_display(&self.root_canon, p), e)).collect();
        rows.sort_by(|a, b| (b.1.edited, b.1.last_access_seq).cmp(&(a.1.edited, a.1.last_access_seq)).then_with(|| a.0.cmp(&b.0)));
        let mut out = String::new();
        for (rel, entry) in rows {
            let rev = entry.sha256.map_or_else(|| "[edited]".into(), |s| format!("[rev:{}]", rev_tag(&s)));
            let len_tag = if entry.total_lines > 0 { format!(" ({}L)", entry.total_lines) } else { String::new() };
            let syms: Vec<String> = entry.outline_spans.iter().take(4).map(|s| {
                let span = if s.end > s.start { format!("L{}-{}", s.start, s.end) } else { format!("L{}", s.start) };
                format!("{} [{span}]", truncate(&s.header, 48))
            }).collect();
            let mut line = if syms.is_empty() { format!("- {rel} {rev}{len_tag}\n") } else { format!("- {rel} {rev}{len_tag}: {}\n", syms.join(", ")) };
            if out.len() + line.len() > max_bytes {
                let avail = max_bytes.saturating_sub(out.len());
                if avail >= 8 { line.truncate(floor_char_boundary(&line, avail.saturating_sub('…'.len_utf8()))); out.push_str(line.trim_end()); out.push('…'); }
                break;
            }
            out.push_str(&line);
        }
        out
    }
    fn mark_edited(&mut self, canon: &Path) {
        let seq = self.bump_seq();
        let disk = open_regular(canon).ok().filter(|(_, m)| m.len() <= MAX_FILE_BYTES).and_then(|(f, _)| read_all(f).ok());
        let entry = self.entries.entry(canon.to_path_buf()).or_default();
        let bases = entry.take_bases(true);
        let (outline_spans, total_lines, is_empty) = disk.as_deref().map_or_else(
            || (std::mem::take(&mut entry.outline_spans), entry.total_lines, entry.is_empty),
            |t| { let ls: Vec<&str> = t.lines().collect(); (scan_structural_symbols(&ls), ls.len(), ls.is_empty()) },
        );
        *entry = CachedFile { outline_spans, total_lines, is_empty, post_edit_bases: bases, edited: true, last_access_seq: seq, ..Default::default() };
    }
    fn apply_mutation_snapshot(&mut self, snap: ReadSnapshot) {
        let (seq, canon) = (self.bump_seq(), snap.path.canonicalize().unwrap_or(snap.path));
        let entry = self.entries.entry(canon.clone()).or_default();
        let (old_ctx, old_eof, old_empty, old_sha) = (entry.in_context, entry.hit_eof, entry.is_empty, entry.sha256);
        let (mut bases, old_lines, old_shown) = if snap.from_write {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            (std::mem::take(&mut entry.post_edit_bases), std::mem::take(&mut entry.lines), std::mem::take(&mut entry.shown_line_intervals))
        };
        let shifted = if snap.from_write {
            Some((if snap.is_empty { Vec::new() } else { vec![(1, snap.total_lines)] }, true))
        } else {
            let prev_ok = snap.prev_stamp.is_some_and(|p| old_sha == Some(p));
            let can = old_ctx && prev_ok && (!old_lines.is_empty() || old_empty) && (snap.is_empty || !snap.lines.is_empty());
            let res = can.then(|| shift_shown_after_edit(&old_lines, &old_shown, old_eof, &snap.lines)).flatten();
            push_post_edit_base(&mut bases, old_lines, old_shown);
            res
        };
        *entry = CachedFile { edited: true, last_access_seq: seq, total_lines: snap.total_lines, is_empty: snap.is_empty, post_edit_bases: bases, ..Default::default() };
        if let Some((shown, hit_eof)) = shifted {
            (entry.sha256, entry.in_context, entry.from_edit, entry.shown_line_intervals, entry.hit_eof) = (Some(snap.stamp), true, !snap.from_write, shown, hit_eof);
            entry.set_lines(snap.lines);
            entry.update_has_outline(false, snap.total_lines, self.default_read_lines, self.read_bytes);
        } else {
            let refs: Vec<&str> = snap.lines.iter().map(String::as_str).collect();
            entry.outline_spans = scan_structural_symbols(&refs);
        }
        self.enforce_memory_cap(&canon);
    }
    fn enforce_memory_cap(&mut self, keep_path: &Path) {
        let mut total: usize = self.entries.values().map(CachedFile::text_bytes).sum();
        if total <= MAX_READ_CACHE_TEXT_BYTES { return; }
        for (path, entry) in &mut self.entries {
            if path == keep_path || total <= MAX_READ_CACHE_TEXT_BYTES { continue; }
            total = total.saturating_sub(entry.text_bytes());
            (entry.lines, entry.post_edit_bases) = (Vec::new(), Vec::new());
        }
        if total > MAX_READ_CACHE_TEXT_BYTES {
            if let Some(e) = self.entries.get_mut(keep_path) {
                let before = e.text_bytes();
                e.post_edit_bases.clear();
                if total.saturating_sub(before.saturating_sub(e.text_bytes())) > MAX_READ_CACHE_TEXT_BYTES { e.lines = Vec::new(); }
            }
        }
    }
    fn lookup_single_stamped(&self, args: &Value) -> Option<(PathBuf, [u8; 32], ToolOutcome)> {
        let canon = resolve_read_path(&self.root, file_path_arg(args)?).ok()?;
        let entry = self.entries.get(&canon).filter(|e| e.in_context)?;
        let expected_stamp = entry.sha256?;
        let range = if !args["ranges"].is_null() {
            let ranges = parse_read_ranges(args).ok()??;
            if ranges.iter().map(|&(s, e)| e.saturating_sub(s).saturating_add(1)).sum::<usize>() <= READ_CACHE_NARROW_LINES { return None; }
            entry.covered_ranges(&ranges).or_else(|| normalize_read_ranges(&ranges, entry.total_lines).is_empty().then(|| entry.eof_tail_label(EOF_CLAMP_TAIL_LINES)).flatten())?
        } else {
            let (offset_arg, limit_arg) = (arg(args, "offset", Value::as_u64), arg(args, "limit", Value::as_u64));
            if offset_arg.is_none() && limit_arg.is_none() {
                if entry.from_edit && entry.total_lines <= READ_CACHE_NARROW_LINES { return None; }
                entry.covered_unranged(self.default_read_lines)?
            } else {
                let (offset, limit) = (offset_arg.unwrap_or(1).max(1) as usize, read_line_limit(args, self.default_read_lines));
                if limit <= READ_CACHE_NARROW_LINES { return None; }
                entry.covered_range(offset, offset.saturating_add(limit).saturating_sub(1), limit)
                    .or_else(|| (offset > entry.total_lines).then(|| entry.eof_tail_label(limit_arg.filter(|&l| l > 0).map_or(EOF_CLAMP_TAIL_LINES, |_| limit))).flatten())?
            }
        };
        if file_fingerprint(&canon)? != expected_stamp { return None; }
        Some((canon.clone(), expected_stamp, ToolOutcome::ok(self.stub(&canon, &range))))
    }
    #[cfg(test)]
    pub(crate) fn lookup_stamped(&self, name: &str, args: &Value) -> Option<(PathBuf, [u8; 32], ToolOutcome)> {
        if name != "read_file" { return None; }
        if !args["files"].is_null() {
            let entries = parse_read_file_entries(args).ok()?;
            return (entries.len() == 1).then(|| self.lookup_single_stamped(&entries[0])).flatten();
        }
        self.lookup_single_stamped(args)
    }
    /// Cache lookup returning every file's `(canonical_path, expected_sha256)` stamp
    /// alongside the cached outcome, supporting both single-file and batched `files[]` reads.
    pub(crate) fn lookup_stamped_all(&self, name: &str, args: &Value) -> Option<StampedReadHit> {
        if name != "read_file" { return None; }
        let entries = if args["files"].is_null() { vec![args.clone()] } else { parse_read_file_entries(args).ok()? };
        if entries.len() == 1 {
            let (canon, stamp, out) = self.lookup_single_stamped(&entries[0])?;
            return Some((vec![(canon, stamp)], out));
        }
        let (mut stamps, mut parts) = (Vec::with_capacity(entries.len()), Vec::with_capacity(entries.len()));
        for entry in &entries {
            let (canon, stamp, _) = self.lookup_single_stamped(entry)?;
            parts.push(format!("=== {} ===\n{}", file_path_arg(entry).unwrap_or("?"), self.batch_stub(&canon, stamp)));
            stamps.push((canon, stamp));
        }
        Some((stamps, ToolOutcome::ok(parts.join("\n"))))
    }
    pub(crate) fn lookup(&self, name: &str, args: &Value) -> Option<ToolOutcome> {
        self.lookup_stamped_all(name, args).map(|(_, out)| out)
    }
    pub(crate) async fn run(&self, registry: &crate::registry::Registry, name: &str, args: &Value, core: &crate::state::Core, caps: OutputCaps, cancel: &Arc<CancelToken>) -> ToolOutcome {
        if let Some(cached) = self.lookup(name, args) { return cached; }
        let allow_outside_root = core.approval_mode_canonical(&self.root_canon) == crate::config::ApprovalMode::Auto;
        let caps = OutputCaps { allow_outside_root, ..caps };
        if name == "read_file" && !args["files"].is_null() {
            if let Some(entries) = parse_read_file_entries(args).ok().filter(|e| e.len() > 1) {
                let stubs: Vec<Option<String>> = entries.iter().map(|e| self.lookup_single_stamped(e).map(|(c, s, _)| self.batch_stub(&c, s))).collect();
                if stubs.iter().any(Option::is_some) {
                    if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
                    let (root, tc) = (self.root.clone(), cancel.clone());
                    let task = tokio::task::spawn_blocking(move || read_file_batch(&root, &entries, Some(&stubs), caps, &tc));
                    return finish_file_task(task, false, cancel.clone()).await;
                }
            }
        }
        registry.execute(name, args, &core.data_dir, &self.root, caps, cancel.clone()).await
    }
    fn record_read_snapshot(&mut self, snap: ReadSnapshot) {
        if file_matches_stamp(&snap.path, snap.stamp) { self.apply_read_snapshot(snap); } else { self.entries.remove(&snap.path); }
    }
    fn apply_read_snapshot(&mut self, snap: ReadSnapshot) {
        let (seq, canon, stamp) = (self.bump_seq(), snap.path, snap.stamp);
        let (start_line, end_line) = snap.shown_spans.first().copied().unwrap_or((1, 0));
        let limit = snap.req_window.map_or(self.default_read_lines, |(_, l)| l);
        let entry = self.entries.entry(canon.clone()).or_default();
        if entry.sha256 != Some(stamp) {
            let (was_edited, mut bases) = (entry.edited, entry.take_bases(entry.in_context));
            if snap.is_empty { bases.clear(); }
            *entry = CachedFile {
                sha256: Some(stamp), in_context: true, edited: was_edited, last_access_seq: seq,
                total_lines: snap.total_lines, is_empty: snap.is_empty, hit_eof: snap.hit_eof, outlined_unranged: snap.outlined_full,
                outlined_head_end: if snap.outlined_full { end_line } else { 0 }, post_edit_bases: bases, ..Default::default()
            };
            entry.set_lines(snap.lines);
            entry.update_has_outline(snap.outlined_full, snap.total_lines, self.default_read_lines, self.read_bytes);
        } else {
            (entry.in_context, entry.from_edit, entry.last_access_seq) = (true, false, seq);
            if entry.lines.is_empty() { entry.set_lines(snap.lines); }
            entry.total_lines = entry.total_lines.max(snap.total_lines);
            entry.hit_eof |= snap.hit_eof;
            if snap.outlined_full {
                (entry.outlined_unranged, entry.outlined_head_end, entry.has_outline_symbols) = (true, entry.outlined_head_end.max(end_line), true);
            }
        }
        if !snap.is_empty {
            entry.record_shown(&snap.shown_spans, snap.byte_capped);
            if !snap.is_ranged && snap.byte_capped && end_line >= start_line { entry.byte_capped_starts.push((start_line, end_line, limit)); }
        }
        if let Some(req) = snap.req_window.filter(|r| !snap.is_ranged && !snap.outlined_unranged && !entry.seen_requests.contains(r)) {
            entry.seen_requests.push(req);
        }
        self.enforce_memory_cap(&canon);
    }
    fn record_grep_snapshot(&mut self, snap: ReadSnapshot) {
        if !file_matches_stamp(&snap.path, snap.stamp) { return; }
        let seq = self.bump_seq();
        let entry = self.entries.entry(snap.path.clone()).or_default();
        if entry.sha256 != Some(snap.stamp) {
            let was_edited = entry.edited;
            *entry = CachedFile { sha256: Some(snap.stamp), edited: was_edited, last_access_seq: seq, total_lines: snap.total_lines, is_empty: snap.is_empty, hit_eof: snap.hit_eof, ..Default::default() };
            entry.set_lines(snap.lines);
            entry.has_outline_symbols = !entry.outline_spans.is_empty();
        }
        (entry.in_context, entry.last_access_seq) = (true, seq);
        entry.record_shown(&snap.shown_spans, snap.byte_capped);
        self.enforce_memory_cap(&snap.path);
    }
    fn observe_snapshot(&mut self, snap: ReadSnapshot, output: &mut String) -> bool {
        if !file_matches_stamp(&snap.path, snap.stamp) { self.entries.remove(&snap.path); return false; }
        let (rev_hdr, trailer) = (format!("[rev:{}]\n", rev_tag(&snap.stamp)), read_output_trailer(output).map(str::to_string));
        let (start_line, end_line) = snap.shown_spans.first().copied().unwrap_or((1, 0));
        let (offset, limit) = snap.req_window.unwrap_or((1, self.default_read_lines));
        let req_end = offset.saturating_add(limit).saturating_sub(1);
        let is_eof_clamped = output.strip_prefix(&rev_hdr).unwrap_or(output).starts_with("[EOF clamp:");
        let narrow_ranged = snap.is_ranged && snap.shown_spans.iter().map(|&(s, e)| e.saturating_sub(s) + 1).sum::<usize>() <= READ_CACHE_NARROW_LINES;
        let narrow_window = snap.is_explicit_window && limit <= READ_CACHE_NARROW_LINES;
        let mut modified = false;
        let mut stub_hit: Option<String> = None;
        let mut try_collapse = |output: &mut String, shown_same: Option<&[(usize, usize)]>, bases: &[PostEditBaseRef<'_>]| {
            if is_eof_clamped || snap.outlined_unranged || snap.is_empty || snap.lines.is_empty() { return; }
            let collapse_one = |s, e, tr| {
                shown_same.and_then(|sh| collapse_unchanged_overlap(&snap.lines, sh, s, e, tr))
                    .or_else(|| collapse_post_edit_diff(bases, &snap.lines, s, e, tr))
            };
            if snap.is_ranged {
                if narrow_ranged { return; }
                let (mut rebuilt, mut collapsed_any) = (rev_hdr.clone(), false);
                for &(s, e) in &snap.shown_spans {
                    if let Some((a, b)) = shown_same.and_then(|sh| covering_interval(sh, s, e)) {
                        rebuilt.push_str(&format!("{UNCHANGED_READ_PREFIX}{} ({}) already in context above]\n", rel_display(&self.root_canon, &snap.path), format_line_range(a, b)));
                        collapsed_any = true;
                    } else if let Some(view) = collapse_one(s, e, None) {
                        rebuilt.push_str(&format!("--- lines {s}-{e} ---\n{view}"));
                        collapsed_any = true;
                    } else {
                        rebuilt.push_str(&format!("--- lines {s}-{e} ---\n"));
                        for ln in s..=e { rebuilt.push_str(&numbered_line(ln, &snap.lines[ln - 1], snap.lines[ln - 1].len())); }
                    }
                }
                if let Some(t) = trailer.as_deref() { rebuilt.push_str(t); rebuilt.push('\n'); }
                if collapsed_any && rebuilt.len() < output.len() { *output = rebuilt; modified = true; }
            } else if end_line >= start_line && end_line - start_line + 1 > READ_CACHE_NARROW_LINES {
                if let Some(view) = collapse_one(start_line, end_line, trailer.as_deref()) {
                    let with_hdr = format!("{rev_hdr}{view}");
                    if with_hdr.len() < output.len() { *output = with_hdr; modified = true; }
                }
            }
        };
        if let Some(entry) = self.entries.get(&snap.path) {
            if entry.sha256 == Some(snap.stamp) {
                if entry.in_context {
                    let mk_stub = |r: &str| if snap.batch_span.is_some() { self.batch_stub(&snap.path, snap.stamp) } else { self.stub(&snap.path, r) };
                    let pick_stub = |stub: String, force: bool| (force || output.len() > stub.len()).then_some(stub);
                    let bases: Vec<_> = entry.post_edit_bases.iter().map(|(l, s)| (l.as_slice(), s.as_slice())).collect();
                    let edit_small = entry.from_edit && snap.total_lines <= READ_CACHE_NARROW_LINES;
                    let wide_eof = entry.hit_eof && snap.shown_spans.iter().map(|&(s, e)| e.saturating_sub(s) + 1).sum::<usize>() > READ_CACHE_NARROW_LINES;
                    if snap.is_ranged {
                        if !narrow_ranged {
                            if let Some(range) = (!is_eof_clamped || wide_eof).then(|| entry.covered_ranges(&snap.shown_spans)).flatten() {
                                let label = if is_eof_clamped { format!("{range}, EOF at line {}", entry.total_lines) } else { range };
                                stub_hit = pick_stub(mk_stub(&label), snap.is_empty && label == "empty");
                            } else if !is_eof_clamped {
                                try_collapse(output, Some(&entry.shown_line_intervals), &bases);
                            }
                        }
                    } else if snap.outlined_unranged {
                        if let Some(range) = entry.covered_unranged(self.default_read_lines) {
                            stub_hit = pick_stub(mk_stub(&range), false);
                        }
                    } else {
                        if !narrow_window && !edit_small {
                            let hit = if !is_eof_clamped {
                                entry.covered_range(offset, req_end, limit).map(|r| {
                                    let f = entry.seen_requests.contains(&(offset, limit)) || (snap.is_empty && r == "empty");
                                    (r, f)
                                })
                            } else if wide_eof {
                                entry.covered_ranges(&snap.shown_spans).map(|r| (format!("{r}, EOF at line {}", entry.total_lines), false))
                            } else { None };
                            if let Some((label, force)) = hit { stub_hit = pick_stub(mk_stub(&label), force); }
                        }
                        if stub_hit.is_none() { try_collapse(output, Some(&entry.shown_line_intervals), &bases); }
                    }
                }
            } else {
                let mut bases = Vec::with_capacity(entry.post_edit_bases.len() + 1);
                if entry.in_context && !entry.lines.is_empty() && !entry.shown_line_intervals.is_empty() {
                    bases.push((entry.lines.as_slice(), entry.shown_line_intervals.as_slice()));
                }
                bases.extend(entry.post_edit_bases.iter().map(|(l, s)| (l.as_slice(), s.as_slice())));
                if !bases.is_empty() { try_collapse(output, None, &bases); }
            }
        }
        if let Some(stub) = stub_hit {
            self.touch(&snap.path);
            *output = stub;
            return true;
        }
        self.apply_read_snapshot(snap);
        modified
    }
    pub(crate) fn observe(&mut self, name: &str, args: &Value, outcome: &mut ToolOutcome, is_mutating: bool) {
        match name {
            "read_file" if outcome.ok && outcome.output.starts_with(UNCHANGED_READ_PREFIX) => {
                for rel in read_target_paths(args) { if let Ok(c) = resolve_read_path(&self.root, &rel) { self.touch(&c); } }
            }
            "read_file" if outcome.ok => {
                if !args["files"].is_null() && outcome.output.starts_with("=== ") {
                    let mut edits = Vec::new();
                    for snap in std::mem::take(&mut outcome.read_snapshots) {
                        let Some((s, e)) = snap.batch_span.filter(|&(s, e)| s <= e && e <= outcome.output.len()) else { self.record_read_snapshot(snap); continue };
                        let mut body = outcome.output[s..e].to_string();
                        if self.observe_snapshot(snap, &mut body) {
                            if !body.ends_with('\n') { body.push('\n'); }
                            edits.push((s, e, body));
                        }
                    }
                    for (s, e, rep) in edits.into_iter().rev() { outcome.output.replace_range(s..e, &rep); }
                    return;
                }
                if !outcome.images.is_empty() { return; }
                if let Some(snap) = outcome.read_snapshots.pop() { self.observe_snapshot(snap, &mut outcome.output); return; }
                let (Some((canon, offset, limit)), Some(stamp), Some((s, e, eof, capped))) =
                    (read_file_key(&self.root, args, self.default_read_lines), outcome.read_stamp, parse_read_span(&outcome.output))
                else { return };
                let is_empty = is_empty_read_output(&outcome.output);
                let is_explicit_window = arg(args, "offset", Value::as_u64).is_some() || arg(args, "limit", Value::as_u64).is_some();
                self.observe_snapshot(ReadSnapshot {
                    path: canon, stamp, shown_spans: if is_empty { Vec::new() } else { vec![(s, e)] },
                    total_lines: e, hit_eof: eof, byte_capped: capped, is_empty, is_explicit_window,
                    req_window: Some((offset, limit)), ..Default::default()
                }, &mut outcome.output);
            }
            "grep" if outcome.ok => for snap in std::mem::take(&mut outcome.read_snapshots) { self.record_grep_snapshot(snap); },
            "edit_file" if !outcome.ok => {
                for rel in edit_target_paths(args) {
                    if let Some(entry) = resolve_read_path(&self.root, &rel).ok().and_then(|c| self.entries.get_mut(&c)) {
                        entry.post_edit_bases = entry.take_bases(entry.in_context);
                        (entry.in_context, entry.from_edit, entry.sha256) = (false, false, None);
                    }
                }
            }
            "write_file" | "edit_file" if outcome.ok => {
                let mut snaps = std::mem::take(&mut outcome.read_snapshots);
                if snaps.is_empty() && name == "write_file" {
                    if let (Some(rel), Some(c)) = (file_path_arg(args), args["content"].as_str()) {
                        if let Ok(canon) = resolve_read_path(&self.root, rel) {
                            snaps.extend(make_mutation_snapshot(canon, c, true, None));
                        }
                    }
                }
                let mut handled = HashSet::with_capacity(snaps.len());
                for snap in snaps {
                    handled.insert(snap.path.clone());
                    self.apply_mutation_snapshot(snap);
                }
                let paths = edit_target_paths(args);
                if handled.is_empty() && paths.is_empty() { self.entries.clear(); return; }
                for rel in paths {
                    if let Ok(canon) = resolve_read_path(&self.root, &rel) {
                        if !handled.contains(&canon) {
                            if canon.exists() { self.mark_edited(&canon); } else { self.entries.remove(&canon); }
                        }
                    }
                }
            }
            "read_file" | "grep" | "edit_file" | "write_file" | "bash" => {}
            _ if is_mutating => self.entries.clear(),
            _ => {}
        }
    }
}

/// Per-session background process tracking shared across tool calls: whether
/// a result has already explained why background processes end with a call, and
/// live `(pid, start_time)` entries left detached outside a process group.
#[derive(Default)]
pub(crate) struct SessionBackground {
    pub(crate) noted: AtomicBool,
    pub(crate) detached: Mutex<Vec<(u32, u64)>>,
}

/// Run one built-in tool as the only call of a session of its own, which no
/// result has yet told about background processes. A session's calls go
/// through [`execute_in_session`] instead.
pub async fn execute(name: &str, args: &Value, data_dir: &Path, root: &Path, caps: OutputCaps, cancel: Arc<CancelToken>) -> ToolOutcome {
    execute_in_session(name, args, data_dir, root, caps, cancel, &SessionBackground::default()).await
}
/// One more than the OOM-kill count the last bash result saw (only rising, across sessions); 0 before the first bash call.
static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
fn oom_kills() -> Option<u64> { execution::memory_kill_counter().map(|(_, count)| count) }
/// [`execute`] for one call of a session. `background` holds the session's
/// background-note flag and tracked detached processes.
pub(crate) async fn execute_in_session(
    name: &str, args: &Value, data_dir: &Path, root: &Path, caps: OutputCaps, cancel: Arc<CancelToken>, background: &SessionBackground,
) -> ToolOutcome {
    if name == "bash" { return run_bash(data_dir, root, args, caps, cancel, background).await; }
    if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
    // The file tools are synchronous fs/walk work; run them off the async
    // workers so a big grep or read never stalls streaming and the UI.
    // Cancellation may stop waiting for reads. Started mutations must settle
    // before the turn releases ownership of the files they can still change.
    let mutating = is_mutating(name);
    let verify = matches!(name, "write_file" | "edit_file").then(|| verify_command(args).map(str::to_string)).flatten();
    let targets_permissions = verify.is_some() && touches_permissions_toml(root, data_dir, args, caps.allow_outside_root);
    let (name, args_owned, root_owned, task_cancel) = (name.to_string(), args.clone(), root.to_path_buf(), cancel.clone());
    let task = tokio::task::spawn_blocking(move || match name.as_str() {
        "list_dir" => list_dir(&root_owned, &args_owned),
        "read_file" => read_file(&root_owned, &args_owned, caps, &task_cancel),
        "write_file" => write_file_with_policy(&root_owned, &args_owned, caps.allow_outside_root),
        "edit_file" => edit_file_with_policy(&root_owned, &args_owned, caps.allow_outside_root, &task_cancel),
        "glob" => glob_tool(&root_owned, &args_owned),
        "grep" => grep_tool(&root_owned, &args_owned),
        other => ToolOutcome::err(format!("unknown tool: {other}; the available tools are {}", TOOL_NAMES.join(", "))),
    });
    let mut outcome = finish_file_task(task, mutating, cancel.clone()).await;
    if let Some(verify_cmd) = verify.filter(|_| outcome.ok) {
        if targets_permissions {
            outcome.output.push_str("\n[verify skipped: editing .openmax/permissions.toml requires a separate bash call so updated rules apply]");
        } else {
            append_verify_outcome(&mut outcome, data_dir, root, &verify_cmd, args, caps, cancel, background).await;
        }
    }
    outcome
}
fn touches_permissions_toml(root: &Path, data_dir: &Path, args: &Value, allow_outside_root: bool) -> bool {
    let targets = [
        root.canonicalize().ok().map(|r| r.join(".openmax/permissions.toml")),
        data_dir.canonicalize().ok().map(|d| d.join("permissions.toml")),
    ];
    let hit = |p: &Path, t: &Path| {
        p == t.canonicalize().unwrap_or_else(|_| t.to_path_buf())
            || cfg!(unix)
                && std::fs::metadata(p).ok().zip(std::fs::metadata(t).ok()).is_some_and(|(a, b)| same_file(&a, &b))
    };
    edit_target_paths(args).into_iter().any(|rel| {
        resolve_write_path(root, &rel, false, allow_outside_root)
            .is_ok_and(|p| targets.iter().flatten().any(|t| hit(&p, t)))
    })
}
async fn finish_file_task(task: tokio::task::JoinHandle<ToolOutcome>, mutating: bool, cancel: Arc<CancelToken>) -> ToolOutcome {
    let map = |r: Result<ToolOutcome, tokio::task::JoinError>| r.unwrap_or_else(|e| ToolOutcome::err(format!("tool execution failed: {e}")));
    if mutating { return map(task.await); }
    tokio::select! {
        _ = cancel.cancelled() => ToolOutcome::err("tool cancelled by user"),
        result = task => map(result),
    }
}
fn sorted_dir_entries(dir: &Path, max_scan: Option<usize>) -> std::io::Result<(Vec<String>, bool)> {
    let (mut dirs, mut files, mut iter) = (Vec::new(), Vec::new(), std::fs::read_dir(dir)?.flatten());
    for entry in iter.by_ref().take(max_scan.unwrap_or(usize::MAX)) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "node_modules" | ".DS_Store") { continue; }
        let is_dir = entry.file_type().ok().map_or_else(|| entry.path().is_dir(), |ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()));
        if is_dir { dirs.push(format!("{name}/")); } else { files.push(name); }
    }
    dirs.sort();
    files.sort();
    dirs.extend(files);
    Ok((dirs, max_scan.is_some() && iter.next().is_some()))
}
fn list_dir(root: &Path, args: &Value) -> ToolOutcome {
    let rel = args["path"].as_str().unwrap_or(".");
    let dir = match resolve(root, rel) { Ok(p) => p, Err(e) => return ToolOutcome::err(e) };
    let (dirs, _) = match sorted_dir_entries(&dir, None) { Ok(e) => e, Err(e) => return ToolOutcome::err(format!("cannot list {rel}: {e}")) };
    if dirs.is_empty() { return ToolOutcome::ok("(empty directory)".into()); }
    let (total, mut output, mut shown) = (dirs.len(), String::new(), 0usize);
    for entry in dirs.into_iter().take(MAX_DIR_ENTRIES) {
        let sep = usize::from(shown > 0);
        if shown > 0 && output.len() + sep + entry.len() > MAX_LIST_DIR_BYTES { break; }
        if sep > 0 { output.push('\n'); }
        output.push_str(&entry);
        shown += 1;
    }
    if total > shown {
        let more = total - shown;
        output.push_str(&format!("\n… {more} more entries not shown (use glob to find specific files)"));
    }
    ToolOutcome::ok(output)
}
/// The media type of an image file from its first bytes, for the formats
/// image-taking models accept.
pub fn image_mime(head: &[u8]) -> Option<&'static str> {
    match head {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}
/// Width and height from an image's header, for the formats `image_mime`
/// knows; None when the header is cut short or names no size.
pub fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be = |i: usize, n: usize| b.get(i..i + n).map(|s| s.iter().fold(0u32, |a, &x| a << 8 | u32::from(x)));
    let le = |i: usize, n: usize| b.get(i..i + n).map(|s| s.iter().rev().fold(0u32, |a, &x| a << 8 | u32::from(x)));
    let size = match image_mime(b)? {
        "image/png" => (be(16, 4)?, be(20, 4)?),
        "image/gif" => (le(6, 2)?, le(8, 2)?),
        "image/webp" => match b.get(12..16)? {
            b"VP8 " => (le(26, 2)? & 0x3FFF, le(28, 2)? & 0x3FFF),
            b"VP8L" => le(21, 4).map(|v| ((v & 0x3FFF) + 1, (v >> 14 & 0x3FFF) + 1))?,
            b"VP8X" => (le(24, 3)? + 1, le(27, 3)? + 1),
            _ => return None,
        },
        // JPEG: the segments up to the first start of frame, past fill bytes.
        _ => {
            let mut i = 2;
            loop {
                match (*b.get(i)?, *b.get(i + 1)?) {
                    (0xFF, 0xFF) => i += 1,
                    (0xFF, 0xC0..=0xCF) if !matches!(b[i + 1], 0xC4 | 0xC8 | 0xCC) => break (be(i + 7, 2)?, be(i + 5, 2)?),
                    (0xFF, _) => i += 2 + be(i + 2, 2)? as usize,
                    _ => return None,
                }
            }
        }
    };
    Some(size).filter(|&(w, h)| w > 0 && h > 0)
}

/// Per-call image budget (5 MiB raw, 8 images) after downscaling to `MAX_IMAGE_DIM` / `MAX_IMAGE_AREA`
/// (or `BATCH_IMAGE_DIM` / `BATCH_IMAGE_AREA` when a single `read_file.files[]` loads >= 4 images).
const IMAGE_BUDGET: u64 = 5 * 1024 * 1024;
const MAX_IMAGES: usize = 8;
const MAX_IMAGE_DIM: u32 = 1024;
const MAX_IMAGE_AREA: u64 = 786_432;
const BATCH_IMAGE_THRESHOLD: usize = 4;
const BATCH_IMAGE_DIM: u32 = 768;
const BATCH_IMAGE_AREA: u64 = 442_368;
const MAX_SINGLE_IMAGE_BYTES: u64 = 350 * 1024;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;

#[cold]
#[inline(never)]
fn downscale_image(mime: &str, bytes: &[u8], w0: u32, h0: u32, budget: u64, max_dim: u32, max_area: u64) -> Option<(&'static str, Vec<u8>, [u32; 4])> {
    let needs_work = |w: u32, h: u32| {
        w.max(h) > max_dim || u64::from(w) * u64::from(h) > max_area || bytes.len() as u64 > budget
    };
    if !needs_work(w0, h0) || u64::from(w0) * u64::from(h0) > MAX_IMAGE_PIXELS {
        return None;
    }
    let (raw, sw, sh, ch, orient) = match mime {
        "image/jpeg" => {
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().ok()?;
            let info = dec.info()?;
            let (sw, sh) = (u32::from(info.width), u32::from(info.height));
            if sw == 0 || sh == 0 || !needs_work(sw, sh) || u64::from(sw) * u64::from(sh) > MAX_IMAGE_PIXELS { return None; }
            let pix = dec.decode().ok()?;
            let rgb = match info.pixel_format {
                jpeg_decoder::PixelFormat::RGB24 => pix,
                jpeg_decoder::PixelFormat::L8 => pix.iter().flat_map(|&g| [g, g, g]).collect(),
                _ => return None,
            };
            let (mut p, mut t) = (2, &[][..]);
            while let Some(&[0xFF, m, a, b0]) = bytes.get(p..p + 4) {
                let n = usize::from(u16::from_be_bytes([a, b0]));
                match m {
                    0xFF => p += 1,
                    m if matches!(m, 0xD9 | 0xDA) || n < 2 => break,
                    0xE1 if n >= 8 && bytes.get(p + 4..p + 10) == Some(b"Exif\0\0") => { t = &bytes[p + 10..(p + 2 + n).min(bytes.len())]; break; }
                    _ => p += 2 + n,
                }
            }
            let le = t.starts_with(b"II");
            let u = |o, k| -> Option<u32> { (0..k).try_fold(0, |v, i| Some(v << 8 | u32::from(*t.get(o + if le { k - 1 - i } else { i })?))) };
            let ifd = ((le || t.starts_with(b"MM")) && u(2, 2) == Some(42)).then(|| u(4, 4)).flatten().unwrap_or(0) as usize;
            let n = (ifd >= 8 && ifd < t.len()).then(|| u(ifd, 2)).flatten().unwrap_or(0) as usize;
            let orient = (0..n.min(t.len() / 12)).map(|k| ifd + 2 + k * 12).find_map(|e| u(e + 8, 2).filter(|v| u(e, 2) == Some(0x0112) && (1..=8).contains(v))).unwrap_or(1);
            (rgb, sw, sh, 3usize, orient)
        }
        "image/png" => {
            let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut r = dec.read_info().ok()?;
            let info = r.info();
            let (sw, sh) = (info.width, info.height);
            if sw == 0 || sh == 0 || !needs_work(sw, sh) || u64::from(sw) * u64::from(sh) > MAX_IMAGE_PIXELS { return None; }
            let mut buf = vec![0u8; r.output_buffer_size()];
            let frame = r.next_frame(&mut buf).ok()?;
            r.finish().ok()?;
            buf.truncate(frame.buffer_size());
            let (buf, ch) = match frame.color_type {
                png::ColorType::Rgb => (buf, 3),
                png::ColorType::Rgba => (buf, 4),
                png::ColorType::Grayscale => (buf.iter().flat_map(|&g| [g, g, g]).collect(), 3),
                png::ColorType::GrayscaleAlpha => (buf.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(), 4),
                _ => return None,
            };
            (buf, sw, sh, ch, 1)
        }
        _ => return None,
    };
    if raw.len() < sw as usize * sh as usize * ch { return None; }
    let (ew, eh) = if orient >= 5 { (sh, sw) } else { (sw, sh) };
    let scale = (f64::from(max_dim) / f64::from(ew.max(eh)))
        .min((max_area as f64 / (f64::from(ew) * f64::from(eh))).sqrt())
        .min(1.0);
    let nw = ((f64::from(ew) * scale + 1e-9).floor() as u32).clamp(1, max_dim);
    let nh = ((f64::from(eh) * scale + 1e-9).floor() as u32).clamp(1, max_dim);
    let dst = if nw == ew && nh == eh && orient == 1 {
        raw
    } else {
        let mut dst = vec![0u8; nw as usize * nh as usize * ch];
        for oy in 0..nh {
            let ry0 = (u64::from(oy) * u64::from(eh) / u64::from(nh)) as u32;
            let ry1 = ((u64::from(oy + 1) * u64::from(eh) / u64::from(nh)) as u32).max(ry0 + 1).min(eh);
            for ox in 0..nw {
                let rx0 = (u64::from(ox) * u64::from(ew) / u64::from(nw)) as u32;
                let rx1 = ((u64::from(ox + 1) * u64::from(ew) / u64::from(nw)) as u32).max(rx0 + 1).min(ew);
                let (mut s, mut n) = ([0u64; 4], 0u64);
                for ry in ry0..ry1 {
                    for rx in rx0..rx1 {
                        let (sx, sy) = match orient {
                            2 => (sw - 1 - rx, ry), 3 => (sw - 1 - rx, sh - 1 - ry), 4 => (rx, sh - 1 - ry),
                            5 => (ry, rx), 6 => (ry, sh - 1 - rx), 7 => (sw - 1 - ry, sh - 1 - rx), 8 => (sw - 1 - ry, rx),
                            _ => (rx, ry),
                        };
                        let p = (sy as usize * sw as usize + sx as usize) * ch;
                        let w = if ch == 4 { u64::from(raw[p + 3]) } else { 1 };
                        for c in 0..3 { s[c] += u64::from(raw[p + c]) * w; }
                        s[3] += w;
                        n += 1;
                    }
                }
                let o = (oy as usize * nw as usize + ox as usize) * ch;
                if ch == 4 { dst[o + 3] = ((s[3] + n / 2) / n) as u8; }
                for c in 0..3 {
                    if let Some(v) = (s[c] + s[3] / 2).checked_div(s[3]) { dst[o + c] = v as u8; }
                }
            }
        }
        dst
    };
    let pix = &dst[..nw as usize * nh as usize * ch];
    let encode_jpg = || -> Option<Vec<u8>> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 85).encode(pix, nw as u16, nh as u16, jpeg_encoder::ColorType::Rgb).ok()?;
        if out.len() as u64 > budget {
            out.clear();
            jpeg_encoder::Encoder::new(&mut out, 65).encode(pix, nw as u16, nh as u16, jpeg_encoder::ColorType::Rgb).ok()?;
        }
        Some(out)
    };
    let (out_mime, out) = if mime == "image/jpeg" {
        ("image/jpeg", encode_jpg()?)
    } else {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, nw, nh);
        enc.set_color(if ch == 4 { png::ColorType::Rgba } else { png::ColorType::Rgb });
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(pix).ok()?;
        match (ch == 3 && out.len() as u64 > budget).then(encode_jpg).flatten() {
            Some(jpg) if jpg.len() < out.len() => ("image/jpeg", jpg),
            _ => ("image/png", out),
        }
    };
    Some((out_mime, out, [nw, nh, ew, eh]))
}

/// Env var naming the per-call image drop dir for external tools when `image_input` is on.
pub const IMAGE_DIR_ENV: &str = "OPENMAX_IMAGE_DIR";
fn png_has_idat(bytes: &[u8]) -> bool {
    let mut i = 8;
    while let Some(hdr) = bytes.get(i..i + 8) {
        if !hdr[4..8].iter().all(u8::is_ascii_alphabetic) { break; }
        if &hdr[4..8] == b"IDAT" { return true; }
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let Some(next) = i.checked_add(12).and_then(|n| n.checked_add(len)) else { break };
        i = next;
    }
    false
}
fn jpeg_has_sos(bytes: &[u8]) -> bool {
    let mut i = 2;
    while bytes.get(i) == Some(&0xFF) {
        while bytes.get(i + 1) == Some(&0xFF) { i += 1; }
        match bytes.get(i + 1).copied() {
            Some(0xDA) => return true,
            Some(0xD9) | None => break,
            Some(0x00 | 0x01 | 0xD0..=0xD8) => i += 2,
            Some(_) => {
                let Some(&[a, b]) = bytes.get(i + 2..i + 4) else { break };
                let n = usize::from(u16::from_be_bytes([a, b]));
                if n < 2 { break; }
                i += 2 + n;
            }
        }
    }
    false
}

#[cold]
#[inline(never)]
fn validate_image_payload(mime: &str, bytes: &[u8]) -> Result<(), String> {
    let bad = |kind: &str, e: &dyn std::fmt::Display| format!("corrupt or truncated {kind}: {e}");
    match mime {
        "image/png" if png_has_idat(bytes) => {
            let mut r = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().map_err(|e| bad("PNG", &e))?;
            if u64::from(r.info().width) * u64::from(r.info().height) > MAX_IMAGE_PIXELS { return Ok(()); }
            while r.next_interlaced_row().map_err(|e| bad("PNG", &e))?.is_some() {}
            r.finish().map_err(|e| bad("PNG", &e))
        }
        "image/jpeg" if jpeg_has_sos(bytes) => {
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().map_err(|e| bad("JPEG", &e))?;
            if dec.info().is_some_and(|i| u64::from(i.width) * u64::from(i.height) > MAX_IMAGE_PIXELS) { return Ok(()); }
            dec.decode().map(|_| ()).map_err(|e| bad("JPEG", &e))
        }
        _ => Ok(()),
    }
}
pub(crate) fn prepare_images(files: &[(String, PathBuf)], orig: &mut Option<(u32, u32)>) -> (Vec<crate::types::Image>, Vec<String>) {
    prepare_images_with_limits(files, orig, IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA)
}

#[cold]
#[inline(never)]
fn prepare_images_with_limits(
    files: &[(String, PathBuf)],
    orig: &mut Option<(u32, u32)>,
    budget: u64,
    max_dim: u32,
    max_area: u64,
) -> (Vec<crate::types::Image>, Vec<String>) {
    use base64::Engine;
    let (mut images, mut omitted, mut spent) = (Vec::new(), Vec::new(), 0u64);
    let (cap, over) = (MAX_IMAGE_FILE_BYTES, "over the 25 MiB source limit for an image");
    for (name, path) in files {
        let mut len = std::fs::metadata(path).map_or(0, |m| m.len());
        let why = if images.len() == MAX_IMAGES { format!("one call shows at most {MAX_IMAGES} images") }
        else if len > cap { over.into() }
        else {
            let mut bytes = Vec::new();
            match std::fs::File::open(path).and_then(|f| std::io::Read::read_to_end(&mut std::io::Read::take(f, cap + 1), &mut bytes)) {
                Err(e) => format!("unreadable: {e}"),
                Ok(_) if bytes.len() as u64 > cap => over.into(),
                Ok(_) => match (image_mime(&bytes), image_size(&bytes)) {
                    (None, _) => "not a PNG, JPEG, GIF or WebP image".into(),
                    (Some(mime), None) => format!("{mime} whose header gives no size"),
                    (Some(mut mime), Some((mut w, mut h))) => {
                        let (left, mut validated) = (budget.saturating_sub(spent), false);
                        if let Some((out_mime, b, [nw, nh, ow, oh])) = downscale_image(mime, &bytes, w, h, left.min(MAX_SINGLE_IMAGE_BYTES), max_dim, max_area) {
                            validated = true;
                            let resized = (nw, nh) != (ow, oh);
                            if (b.len() as u64 <= left && (resized || b.len() < bytes.len())) || (bytes.len() as u64 > left && b.len() < bytes.len()) {
                                (mime, len, bytes, w, h) = (out_mime, b.len() as u64, b, nw, nh);
                                if resized { *orig = Some((ow, oh)); }
                            }
                        }
                        if !validated {
                            if let Err(err) = validate_image_payload(mime, &bytes) {
                                omitted.push(format!("[image {name} ({len} bytes) not shown: {err}]"));
                                continue;
                            }
                        }
                        if bytes.len() as u64 > left { format!("over the 5 MiB of images one call shows, {left} bytes of it left") }
                        else {
                            spent += bytes.len() as u64;
                            images.push(crate::types::Image {
                                mime: mime.into(),
                                data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                                width: w,
                                height: h,
                                label: (!name.is_empty()).then(|| name.clone()),
                            });
                            continue;
                        }
                    }
                },
            }
        };
        omitted.push(format!("[image {name} ({len} bytes) not shown: {why}]"));
    }
    (images, omitted)
}
pub(crate) fn take_tool_images(dir: &Path) -> (Vec<crate::types::Image>, Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
    entries.sort();
    let (files, links): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(_, p)| p.symlink_metadata().is_ok_and(|m| m.is_file()));
    let (images, mut omitted) = prepare_images(&files, &mut None);
    omitted.extend(links.iter().map(|(name, _)| format!("[image {name} not shown: not a regular file]")));
    let _ = std::fs::remove_dir_all(dir);
    (images, omitted)
}

#[derive(Clone)]
struct SymbolSpan { start: usize, end: usize, depth: usize, header: String }
fn line_indent_cols(line: &str) -> usize {
    line.bytes().take_while(|&b| matches!(b, b' ' | b'\t')).map(|b| if b == b'\t' { 4 } else { 1 }).sum()
}
fn is_symbol_decl(trimmed: &str, indent: usize) -> bool {
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") { return false; }
    const BLOCK_PREFIXES: &[&str] = &[
        "fn ", "pub ", "pub(", "async fn ", "unsafe fn ", "const fn ", "struct ", "enum ", "trait ", "impl ", "impl<",
        "mod ", "def ", "async def ", "class ", "export ", "function ", "async function ", "interface ", "type ",
        "func ", "namespace ", "public ", "private ", "protected ", "abstract ",
    ];
    if BLOCK_PREFIXES.iter().any(|p| trimmed.starts_with(p)) { return indent <= 12; }
    indent == 0 && ["const ", "let ", "var ", "static "].iter().any(|p| trimmed.starts_with(p))
}
fn line_brace_counts(line: &str) -> (usize, usize) {
    let (b, mut i, mut open, mut close) = (line.as_bytes(), 0, 0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => break,
            b'#' if line.trim_start().starts_with('#') => break,
            b'"' | b'\'' | b'`' => {
                let q = b[i];
                if q == b'\'' && b.get(i + 2) != Some(&b'\'') && b.get(i + 1) != Some(&b'\\') { i += 1; continue; }
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' { i += 2; } else if b[i] == q { i += 1; break; } else { i += 1; }
                }
            }
            b'{' => { open += 1; i += 1; }
            b'}' => { close += 1; i += 1; }
            _ => i += 1,
        }
    }
    (open, close)
}
fn py_sig_end(lines: &[&str], idx: usize) -> Option<usize> {
    let t = lines[idx].trim();
    if !(t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class ")) { return None; }
    let mut depth = 0isize;
    for (off, &line) in lines[idx..(idx + 12).min(lines.len())].iter().enumerate() {
        let (b, mut i, mut q, mut end) = (line.as_bytes(), 0, 0u8, line.len());
        while i < b.len() {
            match b[i] {
                b'\\' if q != 0 => i += 1,
                c if q != 0 => q = if c == q { 0 } else { q },
                b'#' => { end = i; break; }
                b'"' | b'\'' => q = b[i],
                b'{' if depth == 0 => return None,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth < 0 { return None; }
        if depth == 0 {
            let code = line[..end].trim_end();
            if code.ends_with(':') { return Some(idx + off); }
            if !code.ends_with('\\') { return None; }
        }
    }
    None
}

/// Fast brace/indent-depth structural symbol scanner emitting 1-based `[Lstart-Lend]` spans.
fn scan_structural_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let n = lines.len();
    if n == 0 { return Vec::new(); }
    let indents: Vec<usize> = lines.iter().map(|l| line_indent_cols(l)).collect();
    let braces: Vec<(usize, usize)> = lines.iter().map(|l| line_brace_counts(l)).collect();
    let (mut out, mut brace_depth) = (Vec::new(), 0usize);
    for idx in 0..n {
        let (trimmed, (op, cl), pre_depth) = (lines[idx].trim(), braces[idx], brace_depth);
        if is_symbol_decl(trimmed, indents[idx]) && pre_depth <= 2 {
            let start = idx + 1;
            let py_end = py_sig_end(lines, idx);
            let end = if let Some(sig_end) = py_end {
                let mut last = sig_end + 1;
                for j in (sig_end + 1)..n {
                    let tj = lines[j].trim();
                    if tj.is_empty() || (indents[j] <= indents[idx] && tj.starts_with('#')) { continue; }
                    if indents[j] <= indents[idx] { break; }
                    last = j + 1;
                }
                last
            } else if let Some(oj) = (idx..(idx + 4).min(n)).take_while(|&j| j == idx || !lines[j - 1].trim_end().ends_with(';')).find(|&j| braces[j].0 > 0) {
                let (mut d, mut found_end) = (0isize, start);
                for (j, &(bo, bc)) in braces.iter().enumerate().skip(oj) {
                    d += bo as isize - bc as isize;
                    found_end = j + 1;
                    if d <= 0 { break; }
                }
                found_end
            } else {
                start
            };
            let depth = if py_end.is_some() { (indents[idx] / 4).min(2) } else { pre_depth.min(2) };
            out.push(SymbolSpan { start, end, depth, header: truncate(trimmed, 140) });
        }
        brace_depth = brace_depth.saturating_add(op).saturating_sub(cl);
    }
    out
}
fn build_outline_section(symbols: &[SymbolSpan], head_lines: usize, total: usize, budget: usize) -> Option<String> {
    let tail_syms: Vec<&SymbolSpan> = symbols.iter().filter(|s| s.start > head_lines).collect();
    if tail_syms.is_empty() { return None; }
    let header = format!("--- outline (lines {}-{total}) ---\n", head_lines + 1);
    let footer = format!("[lines {}..{total} outlined; pass ranges:[[s,e]] or offset/limit for bodies]\n", head_lines + 1);
    let last_line = tail_syms.last().map_or(total, |s| s.end.max(s.start));
    let more_reserve = format!("(+{} more symbols through line {last_line})\n", tail_syms.len()).len();
    let outline_cap = OUTLINE_MAX_BYTES.min(budget.saturating_sub(header.len() + footer.len())).saturating_sub(more_reserve);
    let (mut entries, mut shown) = (String::new(), 0usize);
    for sym in tail_syms.iter().take(OUTLINE_MAX_ENTRIES) {
        let span = if sym.end > sym.start { format!("[L{}-{}]", sym.start, sym.end) } else { format!("[L{}]", sym.start) };
        let entry = format!("{}{span} {}\n", "  ".repeat(sym.depth), sym.header);
        if entries.len() + entry.len() > outline_cap { break; }
        entries.push_str(&entry);
        shown += 1;
    }
    if entries.is_empty() { return None; }
    if shown < tail_syms.len() {
        entries.push_str(&format!("(+{} more symbols through line {last_line})\n", tail_syms.len() - shown));
    }
    Some(format!("{header}{entries}{footer}"))
}

struct StreamedRanges {
    total: usize,
    output: String,
    cut_at: Option<usize>,
    shown_spans: Vec<(usize, usize)>,
}

/// Stream merged 1-based inclusive ranges of a huge file bounded by `max_bytes` and `MAX_READ_LINES`.
fn stream_ranges(file: std::fs::File, raw_ranges: &[(usize, usize)], max_bytes: usize, cancel: &CancelToken) -> std::io::Result<StreamedRanges> {
    #[derive(Default)]
    struct Acc { out: String, buf: String, spans: Vec<(usize, usize)>, s: usize, e: usize }
    impl Acc {
        fn flush(&mut self) {
            if !self.buf.is_empty() && self.s > 0 && self.e >= self.s {
                self.out.push_str(&format!("--- lines {}-{} ---\n{}", self.s, self.e, self.buf));
                self.spans.push((self.s, self.e));
                self.buf.clear();
            }
            (self.s, self.e) = (0, 0);
        }
    }
    let mut merged = Vec::new();
    for &(s, e) in raw_ranges { merge_interval(&mut merged, s.max(1), e.max(1)); }
    let (mut reader, mut kept, mut acc) = (std::io::BufReader::new(Cancellable { file, cancel }), Vec::new(), Acc::default());
    let (mut n, mut r_idx, mut emitted, mut cut_at) = (0usize, 0usize, 0usize, None);
    loop {
        while r_idx < merged.len() && n + 1 > merged[r_idx].1 { acc.flush(); r_idx += 1; }
        let in_range = r_idx < merged.len() && n + 1 >= merged[r_idx].0 && n < merged[r_idx].1;
        let keep = if cut_at.is_none() && emitted < MAX_READ_LINES && in_range { MAX_LINE_CHARS } else { 0 };
        let Some(len) = next_line(&mut reader, &mut kept, keep)? else {
            acc.flush();
            return Ok(StreamedRanges { total: n, output: acc.out, cut_at, shown_spans: acc.spans });
        };
        n += 1;
        if keep == 0 {
            if cut_at.is_none() && in_range { acc.flush(); cut_at = Some(n); }
            continue;
        }
        let formatted = numbered_line(n, decode_clipped_utf8(&kept, len)?, len);
        if acc.out.len() + acc.buf.len() + usize::from(acc.buf.is_empty()) * 24 + formatted.len() > max_bytes {
            acc.flush();
            cut_at = Some(n);
            continue;
        }
        if acc.s == 0 { acc.s = n; }
        acc.e = n;
        acc.buf.push_str(&formatted);
        emitted += 1;
    }
}
fn decode_clipped_utf8(kept: &[u8], len: usize) -> std::io::Result<&str> {
    match std::str::from_utf8(kept) {
        Ok(l) => Ok(l),
        Err(e) if e.error_len().is_none() && len > kept.len() => Ok(std::str::from_utf8(&kept[..e.valid_up_to()]).unwrap_or_default()),
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
    }
}
fn bounded_cache_lines(all_lines: &[&str], text_bytes: usize) -> Vec<String> {
    let est = all_lines.len().saturating_mul(std::mem::size_of::<String>()).saturating_add(text_bytes);
    if est <= MAX_READ_CACHE_TEXT_BYTES { all_lines.iter().map(|s| (*s).to_string()).collect() } else { Vec::new() }
}
fn eof_clamp_tail_start(total: usize, tail_lines: usize) -> usize {
    total.saturating_sub(tail_lines).saturating_add(1).max(1)
}
fn eof_clamp_header(requested: usize, total: usize, shown: Option<(usize, usize)>) -> String {
    match shown {
        Some((s, e)) => format!("[EOF clamp: requested line {requested} > {total} total lines; showing lines {s}-{e}]\n"),
        None => format!("[EOF clamp: requested line {requested} > {total} total lines; 0 lines fit within output limit]\n"),
    }
}
fn push_output_limit_trailer(out: &mut String, cut_at: Option<usize>, total: usize) {
    if let Some(cut) = cut_at {
        out.push_str(&format!("… output limit reached at line {cut} (file has {total} lines; continue with offset={cut})\n"));
    }
}
fn empty_file_text(stamp: Option<[u8; 32]>) -> String {
    stamp.map_or_else(|| "(empty file)".into(), |s| format!("[rev:{}] (empty file)", rev_tag(&s)))
}
fn read_ranges_in_memory(
    path: PathBuf,
    _rel: &str,
    text: &str,
    raw_ranges: &[(usize, usize)],
    max_bytes: usize,
) -> ToolOutcome {
    let all_lines: Vec<&str> = text.lines().collect();
    let total = all_lines.len();
    let stamp = (text.len() as u64 <= MAX_FILE_BYTES).then(|| sha256_bytes(text.as_bytes()));
    let rev_prefix = stamp.map(|s| format!("[rev:{}]\n", rev_tag(&s))).unwrap_or_default();
    if total == 0 {
        let mut outcome = ToolOutcome::ok(empty_file_text(stamp));
        if let Some(stamp) = stamp {
            outcome.read_stamp = Some(stamp);
            outcome.read_snapshots.push(ReadSnapshot {
                path, stamp, hit_eof: true, is_empty: true, is_ranged: true, is_explicit_window: true, ..Default::default()
            });
        }
        return outcome;
    }
    let mut merged = normalize_read_ranges(raw_ranges, total);
    let eof_clamped_req = merged.is_empty().then(|| {
        merged.push((eof_clamp_tail_start(total, EOF_CLAMP_TAIL_LINES), total));
        raw_ranges.iter().map(|&(s, _)| s).min().unwrap_or(1)
    });
    let (mut out, mut cut_at, mut emitted, mut shown_spans) = (String::new(), None::<usize>, 0usize, Vec::with_capacity(merged.len()));
    'spans: for &(s, e) in &merged {
        let (mut span_out, mut span_last, hdr_est) = (String::new(), 0usize, format!("--- lines {s}-{e} ---\n").len());
        for ln in s..=e {
            let line = all_lines[ln - 1];
            let formatted = numbered_line(ln, line, line.len());
            if emitted >= MAX_READ_LINES || out.len() + hdr_est + span_out.len() + formatted.len() > max_bytes {
                cut_at = Some(ln);
                break;
            }
            span_out.push_str(&formatted);
            span_last = ln;
            emitted += 1;
        }
        if span_last >= s {
            out.push_str(&format!("--- lines {s}-{span_last} ---\n{span_out}"));
            shown_spans.push((s, span_last));
        }
        if cut_at.is_some() { break 'spans; }
    }
    push_output_limit_trailer(&mut out, cut_at, total);
    let clamp_prefix = eof_clamped_req.map_or_else(String::new, |req| eof_clamp_header(req, total, shown_spans.first().copied()));
    let mut outcome = ToolOutcome::ok(format!("{rev_prefix}{clamp_prefix}{out}"));
    if let Some(stamp) = stamp {
        let hit_eof = cut_at.is_none() && covering_interval(&shown_spans, 1, total).is_some();
        outcome.read_stamp = Some(stamp);
        outcome.read_snapshots.push(ReadSnapshot {
            path, stamp, lines: bounded_cache_lines(&all_lines, text.len()), shown_spans, total_lines: total,
            hit_eof, byte_capped: cut_at.is_some(), is_ranged: true, is_explicit_window: true, ..Default::default()
        });
    }
    outcome
}

#[derive(Clone, Copy)]
struct ReadImageLimits {
    remaining_slots: usize,
    remaining_bytes: u64,
    max_dim: u32,
    max_area: u64,
}

impl ReadImageLimits {
    const fn single() -> Self {
        Self { remaining_slots: MAX_IMAGES, remaining_bytes: IMAGE_BUDGET, max_dim: MAX_IMAGE_DIM, max_area: MAX_IMAGE_AREA }
    }
}
fn base64_decoded_len(data: &str) -> usize {
    (data.len() / 4 * 3).saturating_sub(data.bytes().rev().take_while(|&b| b == b'=').count())
}
fn entry_is_image(root: &Path, entry: &Value) -> bool {
    let Some(rel) = file_path_arg(entry) else { return false; };
    let Ok(path) = resolve_read_path(root, rel) else { return false; };
    let Ok((mut file, _)) = open_regular(&path) else { return false; };
    let mut head = [0u8; 12];
    std::io::Read::read_exact(&mut file, &mut head).is_ok() && image_mime(&head).is_some()
}
fn enoent_sibling_hint(root: &Path, path: &Path) -> String {
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let temps = scoped_temp_roots();
    let dir = std::iter::once(&root_canon).chain(&temps).find(|r| path.starts_with(r)).and_then(|b| {
        std::iter::successors(path.parent(), |p| p.parent()).take_while(|p| p.starts_with(b)).find(|p| p.is_dir())
    });
    let Some(dir) = dir else { return String::new(); };
    let Ok((entries, trunc)) = sorted_dir_entries(dir, Some(512)) else { return String::new(); };
    if entries.is_empty() { return String::new(); }
    let label = if dir == root_canon { "./".into() }
    else if let Ok(rel_d) = dir.strip_prefix(&root_canon) { format!("{}/", rel_d.display()) }
    else { format!("{}/", dir.display().to_string().trim_end_matches('/')) };
    const MAX_SIBLINGS: usize = 20;
    let more = if entries.len() > MAX_SIBLINGS || trunc {
        format!(", … (+{}{} more)", entries.len().saturating_sub(MAX_SIBLINGS), if trunc { "+" } else { "" })
    } else { String::new() };
    format!("\nNearby entries in {label}: {}{more}", entries[..entries.len().min(MAX_SIBLINGS)].join(", "))
}
fn read_file(root: &Path, args: &Value, caps: OutputCaps, cancel: &CancelToken) -> ToolOutcome {
    let entries = match parse_read_file_entries(args) { Ok(e) => e, Err(e) => return ToolOutcome::err(e) };
    if entries.len() == 1 { return read_single_file(root, &entries[0], caps, caps.read_bytes(), ReadImageLimits::single(), cancel); }
    read_file_batch(root, &entries, None, caps, cancel)
}
fn read_file_batch(root: &Path, entries: &[Value], pre_stubs: Option<&[Option<String>]>, caps: OutputCaps, cancel: &CancelToken) -> ToolOutcome {
    let (batch_cap, single_cap) = (caps.batch_read_bytes(), caps.read_bytes());
    let batch_images = if caps.images && entries.len() >= BATCH_IMAGE_THRESHOLD { entries.iter().filter(|e| entry_is_image(root, e)).count() } else { 0 };
    let (max_dim, max_area) = if batch_images >= BATCH_IMAGE_THRESHOLD { (BATCH_IMAGE_DIM, BATCH_IMAGE_AREA) } else { (MAX_IMAGE_DIM, MAX_IMAGE_AREA) };
    let uncached_total = entries.len() - pre_stubs.map_or(0, |ss| ss.iter().flatten().count());
    let mut uncached_rem = uncached_total;
    let mut stub_reserve: usize = pre_stubs.map_or(0, |ss| ss.iter().flatten().map(|s| s.len() + 24).sum());
    let (mut out, mut any_ok, mut images, mut image_bytes, mut snapshots) = (String::new(), false, Vec::<crate::types::Image>::new(), 0u64, Vec::<ReadSnapshot>::new());
    for (idx, entry) in entries.iter().enumerate() {
        if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
        let rel = file_path_arg(entry).unwrap_or("?");
        let (header, sep) = (format!("=== {rel} ===\n"), if out.is_empty() { "" } else { "\n" });
        if let Some(stub) = pre_stubs.and_then(|s| s.get(idx)).and_then(Option::as_deref) {
            stub_reserve = stub_reserve.saturating_sub(stub.len() + 24);
            out.push_str(&format!("{sep}{header}{stub}\n"));
            any_ok = true;
            continue;
        }
        let avail = batch_cap.saturating_sub(out.len() + sep.len() + stub_reserve);
        if avail <= header.len() + 32 {
            let skipped: Vec<&str> = entries[idx..].iter().map(|e| file_path_arg(e).unwrap_or("?")).collect();
            out.push_str(&format!("{sep}… batch output limit ({batch_cap} bytes) reached; {} remaining file(s) not read: {}\n", skipped.len(), skipped.join(", ")));
            break;
        }
        let max_for_entry = avail.saturating_sub(header.len());
        let per_file_cap = if uncached_total == 1 { single_cap } else { single_cap.min(MAX_BATCH_FILE_READ_BYTES) };
        let share = (avail / uncached_rem.max(1)).saturating_sub(header.len()).max(128.min(max_for_entry)).min(max_for_entry).min(per_file_cap);
        uncached_rem = uncached_rem.saturating_sub(1);
        let limits = ReadImageLimits { remaining_slots: MAX_IMAGES.saturating_sub(images.len()), remaining_bytes: IMAGE_BUDGET.saturating_sub(image_bytes), max_dim, max_area };
        let sub = read_single_file(root, entry, caps, share, limits, cancel);
        out.push_str(&format!("{sep}{header}"));
        if sub.ok {
            any_ok = true;
            let body_start = out.len();
            out.push_str(&sub.output);
            if !out.ends_with('\n') { out.push('\n'); }
            let body_end = out.len();
            for mut s in sub.read_snapshots { s.batch_span = Some((body_start, body_end)); snapshots.push(s); }
            for img in sub.images {
                let raw_len = base64_decoded_len(&img.data) as u64;
                if images.len() < MAX_IMAGES && image_bytes.saturating_add(raw_len) <= IMAGE_BUDGET {
                    image_bytes = image_bytes.saturating_add(raw_len);
                    images.push(img);
                }
            }
        } else {
            out.push_str(&format!("[error: {}]\n", sub.output));
        }
    }
    ToolOutcome { ok: any_ok, output: out, images, read_snapshots: snapshots, ..ToolOutcome::default() }
}
fn read_single_file(root: &Path, args: &Value, caps: OutputCaps, max_bytes: usize, img_limits: ReadImageLimits, cancel: &CancelToken) -> ToolOutcome {
    let inner = || -> Result<ToolOutcome, String> {
        let rel = file_path_arg(args).ok_or("missing required argument: path")?;
        let ranges = parse_read_ranges(args)?;
        let path = resolve_read_path(root, rel)?;
        let (offset, limit) = (arg(args, "offset", Value::as_u64), arg(args, "limit", Value::as_u64));
        let asked_for_window = offset.is_some() || limit.is_some() || ranges.is_some();
        let read_err = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::InvalidData => format!("{rel} is not a UTF-8 text file"),
            _ => format!("cannot read {rel}: {e}"),
        };
        let (file, meta) = open_regular(&path).map_err(|e| match e {
            NotRegular::Directory => format!("{rel} is a directory; use list_dir to see its entries"),
            NotRegular::Io(io) if io.kind() == std::io::ErrorKind::NotFound => format!("{}{}", NotRegular::Io(io).message(rel), enoent_sibling_hint(root, &path)),
            other => other.message(rel),
        })?;
        let (mut orig, mut head) = (None, [0u8; 12]);
        let sniffed = caps.images && meta.len() >= 12 && {
            #[cfg(unix)]
            { std::os::unix::fs::FileExt::read_exact_at(&file, &mut head, 0).is_ok() }
            #[cfg(not(unix))]
            { std::fs::File::open(&path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_ok() }
        };
        if sniffed {
            if let Some(mime) = image_mime(&head) {
                let batch_lim = || ToolOutcome::ok(format!("{rel}: {mime}, {} bytes [not shown: batch image limit]", meta.len()));
                if img_limits.remaining_slots == 0 { return Ok(batch_lim()); }
                let (images, omitted) = prepare_images_with_limits(
                    &[(rel.to_string(), path)], &mut orig, img_limits.remaining_bytes, img_limits.max_dim, img_limits.max_area,
                );
                if let Some(i) = images.first() {
                    let from = orig.map_or_else(String::new, |(w, h)| format!(" (resized from {w}x{h})"));
                    let output = format!("{rel}: {}, {}x{}{from}, {} bytes, shown to you as an image", i.mime, i.width, i.height, base64_decoded_len(&i.data));
                    return Ok(ToolOutcome { ok: true, output, images, ..ToolOutcome::default() });
                }
                let raw = omitted.concat();
                if img_limits.remaining_bytes < IMAGE_BUDGET && raw.contains("over the 5 MiB of images") { return Ok(batch_lim()); }
                if let Some(why) = raw.rsplit_once("not shown: ").and_then(|(_, r)| r.strip_suffix(']')).filter(|r| r.starts_with("corrupt or truncated ")) {
                    return Ok(ToolOutcome::ok(format!("{rel}: {mime}, {} bytes ({why}; not attached as image)", meta.len())));
                }
                return Err(raw);
            }
        }
        let stream_err = |e: std::io::Error| if cancel.is_cancelled() { "tool cancelled by user".into() } else { read_err(e) };
        if let Some(raw_ranges) = ranges {
            if meta.len() <= MAX_FILE_BYTES {
                return Ok(read_ranges_in_memory(path, rel, &read_all(file).map_err(read_err)?, &raw_ranges, max_bytes));
            }
            let finish = |mut sr: StreamedRanges, clamp_req: Option<usize>| {
                if sr.total == 0 { return ToolOutcome::ok("(empty file)".into()); }
                push_output_limit_trailer(&mut sr.output, sr.cut_at, sr.total);
                let hdr = clamp_req.map_or_else(String::new, |req| eof_clamp_header(req, sr.total, sr.shown_spans.first().copied()));
                ToolOutcome::ok(format!("{hdr}{}", sr.output))
            };
            let sr = stream_ranges(file, &raw_ranges, max_bytes, cancel).map_err(stream_err)?;
            if sr.total > 0 && sr.shown_spans.is_empty() && sr.cut_at.is_none() {
                let min_s = raw_ranges.iter().map(|&(s, _)| s).min().unwrap_or(1);
                let start = eof_clamp_tail_start(sr.total, EOF_CLAMP_TAIL_LINES);
                let (file2, _) = open_regular(&path).map_err(|_| format!("range start {min_s} is past the end of {rel} ({} lines); retry with smaller line numbers", sr.total))?;
                return Ok(finish(stream_ranges(file2, &[(start, sr.total)], max_bytes, cancel).map_err(stream_err)?, Some(min_s)));
            }
            return Ok(finish(sr, None));
        }
        let default_lines = caps.default_read_lines();
        let mut window = ReadWindow {
            offset: offset.unwrap_or(1).max(1) as usize, limit: read_line_limit(args, default_lines),
            max_bytes, out: String::new(), cut_at: None,
        };
        let tail_lines = limit.filter(|&l| l > 0).map_or(EOF_CLAMP_TAIL_LINES, |_| window.limit);
        let (total, read_stamp, read_snapshot, outlined_tail, eof_clamp) = if meta.len() <= MAX_FILE_BYTES {
            let text = read_all(file).map_err(read_err)?;
            let stamp = (text.len() as u64 <= MAX_FILE_BYTES).then(|| sha256_bytes(text.as_bytes()));
            let all_lines: Vec<&str> = text.lines().collect();
            let total = all_lines.len();
            let eof_clamped_req = (total > 0 && window.offset > total).then(|| {
                let req = window.offset;
                (window.offset, window.limit) = (eof_clamp_tail_start(total, tail_lines), tail_lines);
                req
            });
            let can_outline = !asked_for_window && total > default_lines && text.len() > max_bytes;
            let symbols = if can_outline { scan_structural_symbols(&all_lines) } else { Vec::new() };
            let use_outline = can_outline && symbols.iter().any(|s| s.start > OUTLINE_HEAD_LINES);
            if use_outline { window.max_bytes = max_bytes.saturating_sub(OUTLINE_MAX_BYTES.min(max_bytes / 3)); }
            let start_idx = window.offset - 1;
            let mut end_bound = start_idx.saturating_add(if use_outline { OUTLINE_HEAD_LINES } else { window.limit });
            let mut shown_end = 0usize;
            let push_range = |win: &mut ReadWindow, shown: &mut usize, from: usize, to: usize| {
                for (i, &line) in all_lines.iter().enumerate().take(to).skip(from) {
                    if win.push(i + 1, line, line.len()) { *shown = i + 1; } else { break; }
                }
            };
            push_range(&mut window, &mut shown_end, start_idx, end_bound);
            let outlined_tail = (use_outline && shown_end >= window.offset)
                .then(|| build_outline_section(&symbols, shown_end, total, max_bytes.saturating_sub(window.out.len())))
                .flatten();
            let outlined = outlined_tail.is_some();
            if use_outline && !outlined {
                let resume = shown_end.max(start_idx);
                (window.max_bytes, window.cut_at, end_bound) = (max_bytes, None, start_idx.saturating_add(window.limit));
                push_range(&mut window, &mut shown_end, resume, end_bound);
            }
            let (byte_capped, shown, full_budget) = (!outlined && window.cut_at.is_some(), (shown_end >= window.offset).then_some((window.offset, shown_end)), max_bytes >= caps.read_bytes());
            let hit_eof = !byte_capped && !outlined && total <= end_bound;
            let snap = stamp.map(|stamp| ReadSnapshot {
                path, stamp, lines: bounded_cache_lines(&all_lines, text.len()),
                shown_spans: shown.into_iter().collect(), total_lines: total, hit_eof,
                byte_capped: byte_capped && full_budget, is_empty: total == 0,
                outlined_unranged: outlined, outlined_full: outlined && full_budget,
                is_explicit_window: offset.is_some() || limit.is_some(),
                req_window: (!outlined).then_some((window.offset, window.limit)), ..Default::default()
            });
            (total, stamp, snap, outlined_tail, eof_clamped_req.map(|req| (req, shown)))
        } else if asked_for_window {
            let total = stream_window(file, &mut window, cancel).map_err(stream_err)?;
            if total > 0 && window.offset > total {
                let (req, start) = (window.offset, eof_clamp_tail_start(total, tail_lines));
                let Ok((file2, _)) = open_regular(&path) else { return Ok(window.finish(rel, total)); };
                window = ReadWindow { offset: start, limit: tail_lines, max_bytes, out: String::new(), cut_at: None };
                let t2 = stream_window(file2, &mut window, cancel).map_err(stream_err)?;
                let shown_end = window.cut_at.map_or(t2.min(start.saturating_add(tail_lines).saturating_sub(1)), |c| c.saturating_sub(1));
                let shown = (shown_end >= start && !window.out.is_empty()).then_some((start, shown_end));
                (t2, None, None, None, (t2 > 0 && window.offset <= t2).then_some((req, shown)))
            } else {
                (total, None, None, None, None)
            }
        } else {
            return Err(format!("file too large ({} bytes); read a range of lines with offset and limit", meta.len()));
        };
        let mut outcome = if let Some(tail) = outlined_tail {
            window.out.push_str(&tail);
            ToolOutcome::ok(window.out)
        } else if total == 0 {
            ToolOutcome::ok(empty_file_text(read_stamp))
        } else {
            window.finish(rel, total)
        };
        if outcome.ok {
            if let Some((req, shown)) = eof_clamp { outcome.output = format!("{}{}", eof_clamp_header(req, total, shown), outcome.output); }
            if total > 0 { if let Some(s) = read_stamp { outcome.output = format!("[rev:{}]\n{}", rev_tag(&s), outcome.output); } }
            outcome.read_stamp = read_stamp;
            if let Some(snap) = read_snapshot { outcome.read_snapshots.push(snap); }
        }
        Ok(outcome)
    };
    inner().unwrap_or_else(ToolOutcome::err)
}

/// Why `open_regular` or `write_regular` found no regular file to read or
/// write.
pub(crate) enum NotRegular {
    Directory,
    /// What stands at the path instead: a named pipe, a socket or a device.
    Special(&'static str),
    Io(std::io::Error),
}

impl NotRegular {
    /// The reason to give the model for `rel`.
    fn message(&self, rel: &str) -> String {
        match self {
            Self::Directory => format!("{rel} is a directory, not a regular file"),
            Self::Special(kind) => format!("{rel} is a {kind}, not a regular file"),
            Self::Io(e) => format!("cannot read {rel}: {e}"),
        }
    }
}

/// Open the regular file at `path` non-blocking for reading with its metadata,
/// rejecting directories, pipes, sockets and devices before and after open so
/// a swapped path cannot block a tool call or shutdown.
pub(crate) fn open_regular(path: &Path) -> Result<(std::fs::File, std::fs::Metadata), NotRegular> {
    if let Some(kind) = std::fs::metadata(path).ok().as_ref().and_then(not_regular) {
        return Err(kind);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(NotRegular::Io)?;
    let meta = file.metadata().map_err(NotRegular::Io)?;
    match not_regular(&meta) {
        None => Ok((file, meta)),
        Some(kind) => Err(kind),
    }
}

/// What a file that is not a regular file is, or None for one that is.
fn not_regular(meta: &std::fs::Metadata) -> Option<NotRegular> {
    let kind = meta.file_type();
    if kind.is_file() { return None; }
    if kind.is_dir() { return Some(NotRegular::Directory); }
    #[cfg(unix)]
    let name = {
        use std::os::unix::fs::FileTypeExt;
        if kind.is_fifo() { "named pipe" }
        else if kind.is_socket() { "socket" }
        else if kind.is_block_device() || kind.is_char_device() { "device" }
        else { "special file" }
    };
    #[cfg(not(unix))]
    let name = "special file";
    Some(NotRegular::Special(name))
}
fn read_all(mut file: std::fs::File) -> std::io::Result<String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text)?;
    Ok(text)
}

/// Atomically replace regular file `path` preserving owner/group/ACL/mode, falling back to `write_in_place`.
fn write_regular(path: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let unchanged = |e: std::io::Error| format!("cannot write {rel}: {e}; {rel} is unchanged");
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return crate::sessions::replace_atomic(path, bytes, 0o666, |_| Ok(()))
                .map_err(|e| format!("cannot write {rel}: {e}; {rel} was not created"));
        }
        Err(e) => return Err(std::fs::metadata(path).ok().as_ref().and_then(not_regular).map_or_else(|| unchanged(e), |k| k.message(rel))),
    };
    let meta = file.metadata().map_err(unchanged)?;
    if let Some(kind) = not_regular(&meta) { return Err(kind.message(rel)); }
    if !has_other_links(&meta) {
        let mut ready = false;
        match crate::sessions::replace_atomic(path, bytes, 0o600, |tmp| { take_identity(tmp, &file, &meta)?; ready = true; Ok(()) }) {
            Ok(()) => return Ok(()),
            Err(_) if !ready => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ResourceBusy) => {}
            Err(e) => return Err(unchanged(e)),
        }
    }
    write_in_place(path, file, &meta, rel, bytes)
}
fn has_other_links(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    { std::os::unix::fs::MetadataExt::nlink(meta) > 1 }
    #[cfg(not(unix))]
    { let _ = meta; false }
}
fn take_identity(tmp: &std::fs::File, target: &std::fs::File, meta: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let fresh = tmp.metadata()?;
        #[cfg(test)]
        CREATED_MODE.with(|c| c.set(Some(fresh.mode())));
        if (fresh.uid(), fresh.gid()) != (meta.uid(), meta.gid()) {
            std::os::unix::fs::fchown(tmp, Some(meta.uid()), Some(meta.gid()))?;
        }
        take_acl(tmp, target)?;
        std::fs::Permissions::from_mode(meta.mode() & 0o1777)
    };
    #[cfg(not(unix))]
    let mode = { let _ = target; meta.permissions() };
    tmp.set_permissions(mode)
}

#[cfg(target_os = "linux")]
fn take_acl(tmp: &std::fs::File, target: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    const ACCESS: &std::ffi::CStr = c"system.posix_acl_access";
    let none = |e: &std::io::Error| matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP));
    match get_xattr(target, ACCESS) {
        Ok(acl) => if unsafe { libc::fsetxattr(tmp.as_raw_fd(), ACCESS.as_ptr(), acl.as_ptr().cast(), acl.len(), 0) } == -1 {
            return Err(std::io::Error::last_os_error());
        },
        Err(e) if none(&e) => if unsafe { libc::fremovexattr(tmp.as_raw_fd(), ACCESS.as_ptr()) } == -1 {
            let e = std::io::Error::last_os_error();
            if !none(&e) { return Err(e); }
        },
        Err(e) => return Err(e),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn get_xattr(file: &std::fs::File, name: &std::ffi::CStr) -> std::io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let size = usize::try_from(unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) }).map_err(|_| std::io::Error::last_os_error())?;
    let mut value = vec![0u8; size];
    let read = usize::try_from(unsafe { libc::fgetxattr(fd, name.as_ptr(), value.as_mut_ptr().cast(), value.len()) }).map_err(|_| std::io::Error::last_os_error())?;
    value.truncate(read);
    Ok(value)
}

#[cfg(target_vendor = "apple")]
fn take_acl(tmp: &std::fs::File, target: &std::fs::File) -> std::io::Result<()> {
    if has_acl(target)? || has_acl(tmp)? { return Err(std::io::Error::other("an access control list cannot be copied")); }
    Ok(())
}

#[cfg(target_vendor = "apple")]
fn has_acl(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut wanted = libc::attrlist { bitmapcount: libc::ATTR_BIT_MAP_COUNT, reserved: 0, commonattr: libc::ATTR_CMN_EXTENDED_SECURITY, volattr: 0, dirattr: 0, fileattr: 0, forkattr: 0 };
    let mut reply = [0u8; 256];
    if unsafe { libc::fgetattrlist(file.as_raw_fd(), (&raw mut wanted).cast(), reply.as_mut_ptr().cast(), reply.len(), 0) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let word = |at: usize| Some(u32::from_ne_bytes(reply.get(at..at + 4)?.try_into().ok()?));
    let count = word(4).and_then(|o| usize::try_from(o as i32).ok()).and_then(|o| word(4 + o + 36));
    match (word(8), count) {
        (Some(0), _) | (Some(_), Some(0 | u32::MAX)) => Ok(false),
        (Some(_), Some(_)) => Ok(true),
        _ => Err(std::io::Error::other("an access control list that does not fit")),
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn take_acl(_: &std::fs::File, _: &std::fs::File) -> std::io::Result<()> { Ok(()) }

#[cfg(all(test, unix))]
thread_local! { static CREATED_MODE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) }; }
fn write_in_place(path: &Path, mut file: std::fs::File, meta: &std::fs::Metadata, rel: &str, bytes: &[u8]) -> Result<(), String> {
    use std::io::{Read, Seek, Write};
    let old = open_regular(path).ok().filter(|(_, seen)| same_file(seen, meta)).and_then(|(mut r, _)| {
        let mut old = Vec::new();
        r.read_to_end(&mut old).ok().map(|_| old)
    });
    let Some(old) = old else {
        return Err(format!("cannot write {rel} in place: its contents could not be read to put back if the write failed; {rel} is unchanged"));
    };
    let overwrite = |file: &mut std::fs::File, bytes: &[u8]| {
        #[expect(clippy::disallowed_methods, reason = "a failed write in place puts back the bytes read above")]
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(bytes)?;
        crate::sessions::sync(file, Path::new(rel))
    };
    let Err(e) = overwrite(&mut file, bytes) else { return Ok(()) };
    Err(match overwrite(&mut file, &old) {
        Ok(()) => format!("cannot write {rel}: {e}; its old contents were written back"),
        Err(again) => format!("cannot write {rel}: {e}, and writing its old contents back failed too ({again}), so it may be partly written"),
    })
}
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; (a.dev(), a.ino()) == (b.dev(), b.ino()) }
    #[cfg(not(unix))]
    { let _ = (a, b); true }
}

struct ReadWindow { offset: usize, limit: usize, max_bytes: usize, out: String, cut_at: Option<usize> }

impl ReadWindow {
    fn wants(&self, n: usize) -> bool { self.cut_at.is_none() && n >= self.offset && n - self.offset < self.limit }
    fn push(&mut self, n: usize, line: &str, len: usize) -> bool {
        let formatted = numbered_line(n, line, len);
        if self.out.len() + formatted.len() > self.max_bytes { self.cut_at = Some(n); return false; }
        self.out.push_str(&formatted);
        true
    }
    fn finish(self, rel: &str, total: usize) -> ToolOutcome {
        let Self { offset, limit, mut out, cut_at, .. } = self;
        if offset > total && total > 0 {
            return ToolOutcome::err(format!("offset {offset} is past the end of {rel} ({total} lines); retry with a smaller offset"));
        }
        let end = (offset - 1).saturating_add(limit);
        if cut_at.is_some() {
            push_output_limit_trailer(&mut out, cut_at, total);
        } else if total > end {
            out.push_str(&format!("… {} more lines (file has {total} lines; continue with offset={})\n", total - end, end + 1));
        } else if offset > 1 && total > 0 {
            out.push_str(&format!("… end of file (showing lines {offset}..{total} of {total})\n"));
        }
        if out.is_empty() { out = "(empty file)".into(); }
        ToolOutcome::ok(out)
    }
}
fn stream_window(file: std::fs::File, window: &mut ReadWindow, cancel: &CancelToken) -> std::io::Result<usize> {
    let (mut reader, mut kept, mut n) = (std::io::BufReader::new(Cancellable { file, cancel }), Vec::new(), 0);
    loop {
        let keep = if window.wants(n + 1) { MAX_LINE_CHARS } else { 0 };
        let Some(len) = next_line(&mut reader, &mut kept, keep)? else { return Ok(n) };
        n += 1;
        if keep == 0 { continue; }
        window.push(n, decode_clipped_utf8(&kept, len)?, len);
    }
}

struct Cancellable<'a> { file: std::fs::File, cancel: &'a CancelToken }
impl std::io::Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() { return Err(std::io::Error::other("tool cancelled by user")); }
        std::io::Read::read(&mut self.file, buf)
    }
}
fn next_line(reader: &mut impl std::io::BufRead, kept: &mut Vec<u8>, keep: usize) -> std::io::Result<Option<usize>> {
    kept.clear();
    let (mut len, mut last) = (0, None);
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() { return Ok((len > 0).then_some(len)); }
        let nl = chunk.iter().position(|&b| b == b'\n');
        let body = &chunk[..nl.unwrap_or(chunk.len())];
        kept.extend_from_slice(&body[..body.len().min(keep.saturating_sub(kept.len()))]);
        len += body.len();
        last = body.last().copied().or(last);
        let used = nl.map_or(chunk.len(), |i| i + 1);
        reader.consume(used);
        if nl.is_some() {
            if last == Some(b'\r') { len -= 1; kept.truncate(len); }
            return Ok(Some(len));
        }
    }
}
fn numbered_line(n: usize, line: &str, len: usize) -> String {
    if len > MAX_LINE_CHARS {
        let end = floor_char_boundary(line, MAX_LINE_CHARS);
        format!("{n} {}… [line clipped; {} more bytes]\n", &line[..end], len - end)
    } else {
        format!("{n} {line}\n")
    }
}
const DIFF_BUDGET: Duration = Duration::from_millis(200);
fn rev_tag(stamp: &[u8; 32]) -> String { format!("{:02x}{:02x}", stamp[0], stamp[1]) }
fn rev_of_bytes(bytes: &[u8]) -> String { rev_tag(&sha256_bytes(bytes)) }
fn normalize_rev_arg(raw: &str) -> String {
    let s = raw.trim().trim_start_matches('[').trim_end_matches(']').trim();
    s.strip_prefix("rev:").unwrap_or(s).trim().to_ascii_lowercase()
}
fn compact_diag(text: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty()).take(max_lines).map(|l| truncate(l, 160)).collect();
    (!lines.is_empty()).then(|| truncate(&lines.join(" | "), 300))
}

/// Tier-0 (<1ms pure Rust) string/comment-aware delimiter balance check for code files.
fn check_delimiter_balance(ext: &str, content: &str) -> Option<String> {
    let (is_py, is_rs, is_go) = (ext == "py", ext == "rs", ext == "go");
    let (is_js, is_jsx, is_cpp) = (matches!(ext, "js" | "mjs" | "ts" | "tsx" | "jsx"), matches!(ext, "tsx" | "jsx"), matches!(ext, "c" | "h" | "cpp" | "cc"));
    let (b, mut i, mut line, mut prev_sig) = (content.as_bytes(), 0usize, 1usize, b'\n');
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let skip_seq = |b: &[u8], i: &mut usize, line: &mut usize, end: &[u8], esc: bool| {
        while *i < b.len() {
            if esc && b[*i] == b'\\' && *i + 1 < b.len() { *line += usize::from(b[*i + 1] == b'\n'); *i += 2; continue; }
            if b[*i..].starts_with(end) { *i += end.len(); return; }
            *line += usize::from(b[*i] == b'\n');
            *i += 1;
        }
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' { (line, prev_sig, i) = (line + 1, b'\n', i + 1); continue; }
        if (is_py && c == b'#') || (!is_py && b[i..].starts_with(b"//")) {
            i = b[i..].iter().position(|&x| x == b'\n').map_or(b.len(), |p| i + p);
            continue;
        }
        if !is_py && b[i..].starts_with(b"/*") {
            let mut d = 1usize;
            i += 2;
            while i < b.len() && d > 0 {
                if is_rs && b[i..].starts_with(b"/*") { d += 1; i += 2; }
                else if b[i..].starts_with(b"*/") { d -= 1; i += 2; }
                else { line += usize::from(b[i] == b'\n'); i += 1; }
            }
            continue;
        }
        if is_rs && c == b'r' && (i == 0 || !b[i - 1].is_ascii_alphanumeric() || matches!(b[i - 1], b'b' | b'c')) {
            let hashes = b[i + 1..].iter().take_while(|&&x| x == b'#').count();
            if b.get(i + 1 + hashes) == Some(&b'"') {
                let mut end = vec![b'"'];
                end.resize(1 + hashes, b'#');
                i += 2 + hashes;
                skip_seq(b, &mut i, &mut line, &end, false);
                prev_sig = b'"';
                continue;
            }
        }
        if is_cpp && b[i..].starts_with(b"R\"") {
            let dlen = b[i + 2..].iter().take(17).take_while(|&&x| x != b'(' && x != b'\n').count();
            if dlen <= 16 && b.get(i + 2 + dlen) == Some(&b'(') {
                let end = [b")", &b[i + 2..i + 2 + dlen], b"\""].concat();
                i += 3 + dlen;
                skip_seq(b, &mut i, &mut line, &end, false);
                prev_sig = b'"';
                continue;
            }
        }
        if is_py && matches!(c, b'"' | b'\'') && b[i..].starts_with(&[c, c, c]) {
            i += 3;
            skip_seq(b, &mut i, &mut line, &[c, c, c], true);
            prev_sig = c;
            continue;
        }
        if (is_go || is_js) && c == b'`' {
            let mut tb = 0usize;
            i += 1;
            while i < b.len() {
                if is_js && b[i] == b'\\' && i + 1 < b.len() { line += usize::from(b[i + 1] == b'\n'); i += 2; }
                else if is_js && b[i..].starts_with(b"${") { tb += 1; i += 2; }
                else if is_js && tb > 0 && matches!(b[i], b'{' | b'}') { tb = if b[i] == b'{' { tb + 1 } else { tb - 1 }; i += 1; }
                else if tb == 0 && b[i] == b'`' { i += 1; break; }
                else { line += usize::from(b[i] == b'\n'); i += 1; }
            }
            prev_sig = b'`';
            continue;
        }
        if is_js && c == b'/' && matches!(prev_sig, b'=' | b'(' | b'[' | b',' | b':' | b';' | b'!' | b'&' | b'|' | b'?' | b'{' | b'}' | b'\n') {
            let (mut j, mut cls) = (i + 1, false);
            while j < b.len() && b[j] != b'\n' {
                if b[j] == b'\\' { j += 2; continue; }
                if b[j] == b'[' { cls = true; } else if b[j] == b']' { cls = false; } else if b[j] == b'/' && !cls { (i, prev_sig) = (j + 1, b'/'); break; }
                j += 1;
            }
            if i > j { continue; }
        }
        if c == b'"' || c == b'\'' {
            if c == b'\'' && is_rs {
                let mut j = i + 1;
                if b.get(j) == Some(&b'\\') { j += 2; while j < b.len() && !matches!(b[j], b'\'' | b'\n') && j - i <= 12 { j += 1; } }
                else if j < b.len() && b[j] != b'\n' { j += content[j..].chars().next().map_or(1, char::len_utf8); }
                i = if b.get(j) == Some(&b'\'') { prev_sig = b'\''; j + 1 } else { i + 1 };
                continue;
            }
            if c == b'\'' && is_cpp && i > 0 && b[i - 1].is_ascii_hexdigit() && b.get(i + 1).is_some_and(u8::is_ascii_hexdigit) { i += 1; continue; }
            i += 1;
            while i < b.len() && b[i] != b'\n' {
                if b[i] == b'\\' { i += 2; } else if b[i] == c { i += 1; break; } else { i += 1; }
            }
            prev_sig = c;
            continue;
        }
        if matches!(c, b'(' | b'[' | b'{') && (!is_jsx || c == b'{') {
            stack.push((c, line));
        } else if matches!(c, b')' | b']' | b'}') && (!is_jsx || c == b'}') {
            let want = match c { b')' => b'(', b']' => b'[', _ => b'{' };
            match stack.pop() {
                Some((o, _)) if o == want => {}
                Some((o, ol)) => return Some(format!("unmatched '{}' at line {line} (expected '{}' for '{}' opened at line {ol})", c as char, match o { b'(' => ')', b'[' => ']', _ => '}' }, o as char)),
                None => return Some(format!("unexpected '{}' at line {line}", c as char)),
            }
        }
        if !c.is_ascii_whitespace() { prev_sig = c; }
        i += 1;
    }
    stack.last().map(|&(o, ol)| format!("unclosed '{}' opened at line {ol}", o as char))
}
fn find_in_path(bin: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(bin)).find(|p| p.is_file())
}
fn run_tier1_syntax_check(program: &Path, args: &[&std::ffi::OsStr]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().ok()?;
    let mut stderr = child.stderr.take()?;
    #[cfg(unix)]
    unsafe {
        use std::os::fd::AsRawFd;
        let fd = stderr.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK); }
    }
    let (deadline, mut buf, mut tmp) = (Instant::now() + Duration::from_millis(400), Vec::new(), [0u8; 1024]);
    let mut drain = |buf: &mut Vec<u8>| {
        while buf.len() < 4096 {
            match stderr.read(&mut tmp) { Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]), _ => break }
        }
    };
    let status = loop {
        drain(&mut buf);
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => { let _ = child.kill(); let _ = child.wait(); return None; }
        }
    };
    drain(&mut buf);
    (!status.success()).then(|| compact_diag(&String::from_utf8_lossy(&buf), 3)).flatten()
}

/// Two-tier non-blocking silent-on-pass post-edit diagnostics (0 bytes when clean).
fn post_edit_diagnostic(path: &Path, content: &str) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "json" => return serde_json::from_str::<serde::de::IgnoredAny>(content).err().and_then(|e| compact_diag(&format!("json: {e}"), 2)),
        "toml" => return toml::from_str::<toml::Value>(content).err().and_then(|e| compact_diag(&format!("toml: {e}"), 3)),
        "rs" | "go" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "cc" | "java" => {
            if let Some(err) = check_delimiter_balance(&ext, content) { return Some(err); }
        }
        _ => {}
    }
    static PY_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    static GOFMT_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    static NODE_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    static BASH_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    let (p, os) = (path.as_os_str(), std::ffi::OsStr::new);
    match ext.as_str() {
        "py" => run_tier1_syntax_check(PY_BIN.get_or_init(|| find_in_path("python3")).as_ref()?, &[os("-S"), os("-c"), os("import sys; compile(open(sys.argv[1],'rb').read(), sys.argv[1], 'exec')"), p]),
        "go" => run_tier1_syntax_check(GOFMT_BIN.get_or_init(|| find_in_path("gofmt")).as_ref()?, &[os("-e"), p]),
        "js" | "mjs" => run_tier1_syntax_check(NODE_BIN.get_or_init(|| find_in_path("node")).as_ref()?, &[os("--check"), p]),
        "sh" | "bash" => run_tier1_syntax_check(BASH_BIN.get_or_init(|| find_in_path("bash")).as_ref()?, &[os("-n"), p]),
        _ => None,
    }
}

/// Format a write/edit diff and summary; keep the upper-bound caveat after
/// `(+N −M)` so session replay still parses the exact badge counts.
fn changed_file(verb: &str, root: &Path, path: &Path, old: &str, new: &str) -> ToolOutcome {
    let (diff, complete, anchor) = diff_strings(&rel_display(root, path), old, new, verb == "edited");
    let rev = rev_of_bytes(new.as_bytes());
    let mut summary = format!("{verb} {} (+{} −{}) [rev:{rev}]{anchor}", diff.path, diff.added, diff.removed);
    if !complete {
        summary.push_str(" · counts are an upper bound");
    }
    if let Some(diag) = post_edit_diagnostic(path, new) {
        summary.push_str(&format!("\n[diag: {diag}]"));
    }
    ToolOutcome { ok: true, output: summary, diff: Some(diff), ..Default::default() }
}
fn edit_anchor(diff: &TextDiff<'_, '_, '_, str>, line_offset: usize) -> String {
    use std::fmt::Write as _;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let (mut ws, new) = (false, diff.new_slices());
    let max = new.len().max(1);
    for op in diff.ops().iter().filter(|o| o.tag() != DiffTag::Equal) {
        let nr = op.new_range();
        let (s, e) = (nr.start.min(max - 1) + 1 + line_offset, nr.end.max(nr.start + 1).min(max) + line_offset);
        match ranges.last_mut().filter(|(_, pe)| s <= *pe + 1) {
            Some(last) => last.1 = last.1.max(e),
            None => ranges.push((s, e)),
        }
        ws |= new[nr].iter().any(|l| l.trim_end_matches(['\r', '\n']).ends_with([' ', '\t']));
    }
    if ranges.is_empty() { return String::new(); }
    let mut out = String::from(" ");
    for (i, &(s, e)) in ranges.iter().take(3).enumerate() {
        let _ = write!(out, "{}L{s}", if i > 0 { ", " } else { "" });
        if e > s { let _ = write!(out, "-{e}"); }
    }
    if ranges.len() > 3 { out.push_str(", ..."); }
    if ws { out.push_str(", trailing ws"); }
    out
}

/// Trim identical line-aligned prefix/suffix (preserving 3 context lines on each
/// side) so large-file edits diff only the changed neighborhood.
fn trim_diff_window<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str, usize) {
    let (ob, nb) = (old.as_bytes(), new.as_bytes());
    let pfx = ob.iter().zip(nb).take_while(|(a, b)| a == b).count();
    if pfx == ob.len() && pfx == nb.len() { return ("", "", 0); }
    let prev_nl = |n: usize| ob[..n].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut s = prev_nl(pfx);
    for _ in 0..3 { s = prev_nl(s.saturating_sub(1)); }
    let (or, nr) = (&ob[s..], &nb[s..]);
    let sfx = or.iter().rev().zip(nr.iter().rev()).take_while(|(a, b)| a == b).count();
    let tail = or.len() - sfx;
    let keep = or[tail..].iter().enumerate().filter(|&(_, &b)| b == b'\n').nth(3).map_or(sfx, |(i, _)| i + 1);
    (&old[s..(s + tail + keep).min(old.len())], &new[s..(s + nr.len() - sfx + keep).min(new.len())], ob[..s].iter().filter(|&&b| b == b'\n').count())
}
fn shift_diff_headers(diff: &str, off: usize) -> String {
    use std::fmt::Write as _;
    let shift = |t: &str| {
        let (a, b) = t[1..].split_once(',').unwrap_or((&t[1..], ""));
        let n = a.parse::<usize>().map_or(0, |n| n + off);
        if b.is_empty() { format!("{}{n}", &t[..1]) } else { format!("{}{n},{b}", &t[..1]) }
    };
    let mut out = String::with_capacity(diff.len() + 32);
    for line in diff.split_inclusive('\n') {
        let mut it = line.strip_prefix("@@ ").into_iter().flat_map(str::split_whitespace);
        if let (Some(a), Some(b), Some("@@")) = (it.next(), it.next(), it.next()) {
            let _ = writeln!(out, "@@ {} {} @@", shift(a), shift(b));
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Unified diff between two versions of a file, whether it finished, and an optional edit anchor.
fn diff_strings(rel: &str, old: &str, new: &str, with_anchor: bool) -> (DiffInfo, bool, String) {
    let deadline = Instant::now() + DIFF_BUDGET;
    let (old_mid, new_mid, skip_lines) = trim_diff_window(old, new);
    let text_diff = TextDiff::configure().deadline(deadline).diff_lines(old_mid, new_mid);
    // Past its deadline the diff stops searching and writes each region left
    // as one deletion and one insertion: a valid edit but not the smallest,
    // so it would list unchanged lines as rewritten and its counts can run
    // high.
    let gave_up = Instant::now() > deadline;
    // Counted per op, not per line, so a cut-off diff of a huge rewrite is
    // not walked line by line after its deadline. A deletion has an empty
    // new range and an insertion an empty old range.
    let (mut added, mut removed) = (0, 0);
    for op in text_diff.ops() {
        if op.tag() != DiffTag::Equal {
            removed += op.old_range().len();
            added += op.new_range().len();
        }
    }
    let anchor = if with_anchor && !gave_up { edit_anchor(&text_diff, skip_lines) } else { String::new() };
    let diff = if gave_up {
        format!(
            "--- a/{rel}\n+++ b/{rel}\n(diff not shown: the change was too large to compare in time, so +{added} −{removed} may overcount)\n"
        )
    } else {
        let raw = text_diff.unified_diff().context_radius(3).header(&format!("a/{rel}"), &format!("b/{rel}")).to_string();
        if skip_lines > 0 && !raw.is_empty() { shift_diff_headers(&raw, skip_lines) } else { raw }
    };
    (DiffInfo { path: rel.to_string(), diff: truncate(&diff, 40_000), added, removed }, !gave_up, anchor)
}
fn read_all_bytes(mut file: std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
fn write_file(root: &Path, args: &Value) -> ToolOutcome {
    write_file_with_policy(root, args, false)
}
fn write_file_with_policy(root: &Path, args: &Value, allow_outside_root: bool) -> ToolOutcome {
    let inner = || -> Result<ToolOutcome, String> {
        let rel = file_path_arg(args).ok_or("missing required argument: path")?;
        let content = args["content"].as_str().ok_or("missing required argument: content")?;
        let path = resolve_write_path(root, rel, true, allow_outside_root)?;
        let old = match open_regular(&path) {
            Ok((file, _)) => read_all(file).unwrap_or_default(),
            Err(NotRegular::Io(_)) => String::new(),
            Err(e) => return Err(e.message(rel)),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create directories: {e}"))?;
        }
        write_regular(&path, rel, content.as_bytes())?;
        let mut outcome = changed_file("wrote", root, &path, &old, content);
        if let Some(snap) = make_mutation_snapshot(path, content, true, None) { outcome.read_snapshots.push(snap); }
        Ok(outcome)
    };
    inner().unwrap_or_else(ToolOutcome::err)
}

/// The part of a line the closest-match hint compares: trimmed, and no more
/// of it than read_file shows. A character diff is quadratic in line length,
/// so scoring a whole minified line takes minutes, and the shown prefix is
/// all of a clipped line the model can have copied.
fn hint_text(line: &str) -> &str {
    let line = line.trim();
    &line[..floor_char_boundary(line, MAX_LINE_CHARS)]
}
fn line_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (hint_text(a), hint_text(b));
    if a.is_empty() && b.is_empty() { return 1.0; }
    let equal: usize = TextDiff::from_chars(a, b).iter_all_changes().filter(|c| c.tag() == ChangeTag::Equal).map(|c| c.value().chars().count()).sum();
    let total = a.chars().count() + b.chars().count();
    if total == 0 { 0.0 } else { 2.0 * equal as f64 / total as f64 }
}
fn byte_counts(text: &str) -> [u16; 256] {
    let mut counts = [0u16; 256];
    for b in text.bytes() {
        counts[usize::from(b)] = counts[usize::from(b)].saturating_add(1);
    }
    counts
}
fn char_len_fast(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().count() }
}

#[cfg(test)]
fn similarity_ceiling(text: &str, key: &str, key_bytes: &[u16; 256]) -> f64 {
    let mut left = *key_bytes;
    let mut shared = 0usize;
    for b in text.bytes() {
        let count = &mut left[usize::from(b)];
        if *count > 0 { *count -= 1; shared += 1; }
    }
    let total = char_len_fast(text) + char_len_fast(key);
    if total == 0 { 1.0 } else { 2.0 * shared as f64 / total as f64 }
}
fn scan_closest_line(
    content: &str,
    needle: &str,
    deadline: Instant,
    cancel: &CancelToken,
) -> (usize, f64, Option<usize>) {
    let (key, key_chars, key_bytes) = (hint_text(needle), char_len_fast(hint_text(needle)), byte_counts(hint_text(needle)));
    let (mut gen_tag, mut cur_left) = ([0u32; 256], [0u16; 256]);
    let (mut best_idx, mut best_score, mut cut_at) = (0usize, 0.0f64, None);
    for (i, line) in content.lines().enumerate() {
        if i > 0 && (cancel.is_cancelled() || ((i == 1 || i & 63 == 0) && Instant::now() > deadline)) {
            cut_at = Some(i);
            break;
        }
        let ht = hint_text(line);
        let ht_chars = char_len_fast(ht);
        let total = ht_chars + key_chars;
        if total > 0 && (2 * ht_chars.min(key_chars)) as f64 <= best_score * total as f64 { continue; }
        let ceil = if total == 0 {
            1.0
        } else {
            let gen = (i as u32).wrapping_add(1);
            if gen == 0 { gen_tag.fill(0); }
            let mut shared = 0usize;
            for b in ht.bytes().map(usize::from) {
                if key_bytes[b] == 0 { continue; }
                if gen_tag[b] != gen { gen_tag[b] = gen; cur_left[b] = key_bytes[b]; }
                if cur_left[b] > 0 { cur_left[b] -= 1; shared += 1; }
            }
            2.0 * shared as f64 / total as f64
        };
        if ceil <= best_score { continue; }
        let score = line_similarity(ht, key);
        if score > best_score { (best_score, best_idx) = (score, i); }
    }
    (best_idx, best_score, cut_at)
}
fn closest_line_hint_until(
    content: &str,
    old_string: &str,
    deadline: Instant,
    cancel: &CancelToken,
) -> String {
    let needle = old_string.lines().next().unwrap_or(old_string);
    let (mut best_idx, mut best_score, cut_at) = scan_closest_line(content, needle, deadline, cancel);
    // When line 1 is blank/short or a weak match, also try the longest non-empty line in `old_string`
    // as a strong line anchor so multi-line misses still pinpoint the right neighborhood.
    if cut_at.is_none()
        && (hint_text(needle).len() < 8 || best_score < 0.55)
        && !cancel.is_cancelled()
        && Instant::now() <= deadline
    {
        if let Some((anchor_off, anchor_line)) = old_string
            .lines()
            .enumerate()
            .skip(1)
            .filter(|(_, l)| hint_text(l).len() >= 8)
            .max_by_key(|(_, l)| hint_text(l).len())
        {
            let (a_idx, a_score, a_cut) = scan_closest_line(content, anchor_line, deadline, cancel);
            if a_cut.is_none() && a_score > best_score && a_score >= 0.55 {
                best_idx = a_idx.saturating_sub(anchor_off);
                best_score = a_score;
            }
        }
    }
    let scope = cut_at.map(|n| format!(" in lines 1-{n}")).unwrap_or_default();
    let tail = "Read the file around that line if needed and retry with the exact text.";
    let mut hint = format!("old_string not found. Closest match{scope} is at line {}:\n", best_idx + 1);
    let old_lines = old_string.lines().count();
    let strong_anchor = cut_at.is_none() && best_score >= 0.55;
    let (win_start, win_len) = if strong_anchor {
        hint.push_str(&format!("nearest match around line {}:\n", best_idx + 1));
        let start = if old_lines <= 1 { best_idx.saturating_sub(2) } else { best_idx };
        (start, old_lines.clamp(5, 8))
    } else {
        (best_idx, old_lines.clamp(1, 8))
    };
    for (shown, (idx, line)) in content.lines().enumerate().skip(win_start).take(win_len).enumerate() {
        let entry = numbered_line(idx + 1, line, line.len());
        if shown > 0 && hint.len() + entry.len() + tail.len() > 1_500 {
            break;
        }
        hint.push_str(&entry);
    }
    hint.push_str(tail);
    hint
}
fn split_line_ending(s: &str) -> (&str, &str) {
    s.strip_suffix("\r\n").map(|b| (b, "\r\n")).or_else(|| s.strip_suffix('\n').map(|b| (b, "\n"))).unwrap_or((s, ""))
}
fn strip_line_ending(s: &str) -> &str {
    split_line_ending(s).0
}

/// Anchor a multiline edit miss on a unique line (line 1 first, then the longest
/// unique line in the block) in O(N + M) time under a shared deadline and cancel token.
fn anchored_hint(content: &str, old: &str, until: Instant, cancel: &CancelToken) -> Option<String> {
    let expected: Vec<&str> = old.split_inclusive('\n').collect();
    if expected.len() < 2 || cancel.is_cancelled() || Instant::now() >= until {
        return None;
    }
    let stopped = |i: usize| i & 1023 == 0 && (cancel.is_cancelled() || Instant::now() >= until);
    let actual: Vec<&str> = content.split_inclusive('\n').collect();
    let first = expected[0];
    let (mut first_ambiguous, mut start) = (false, None);
    if !first.trim().is_empty() {
        let mut hit = None;
        for (idx, &line) in actual.iter().enumerate() {
            if stopped(idx) {
                return None;
            }
            if !line.ends_with(first) {
                continue;
            }
            if hit.is_some() || line.trim() != first.trim() {
                first_ambiguous = true;
                hit = None;
                break;
            }
            hit = Some((idx, line));
        }
        start = hit.and_then(|(idx, line)| (line == first).then_some(idx));
    }
    if start.is_none() {
        let mut cands: Vec<(usize, &str)> = expected
            .iter()
            .copied()
            .enumerate()
            .filter(|&(ei, exp)| !exp.trim().is_empty() && !(ei == 0 && first_ambiguous))
            .collect();
        cands.sort_by_key(|&(ei, exp)| (std::cmp::Reverse(exp.trim().len()), ei));
        let mut exact: HashMap<&str, Option<Option<usize>>> = HashMap::with_capacity(cands.len());
        let mut trimmed: HashMap<&str, Option<Option<usize>>> = HashMap::with_capacity(cands.len());
        for (i, &(_, exp)) in cands.iter().enumerate() {
            if stopped(i) {
                return None;
            }
            exact.insert(strip_line_ending(exp), None);
            trimmed.insert(exp.trim(), None);
        }
        if !exact.is_empty() {
            for (fi, &line) in actual.iter().enumerate() {
                if stopped(fi) {
                    return None;
                }
                let raw = strip_line_ending(line);
                let t = raw.trim();
                if t.is_empty() {
                    continue;
                }
                for (map, key) in [(&mut exact, raw), (&mut trimmed, t)] {
                    if let Some(s) = map.get_mut(key) {
                        *s = Some(s.is_none().then_some(fi));
                    }
                }
            }
            start = [&exact, &trimmed]
                .into_iter()
                .zip([strip_line_ending as fn(&str) -> &str, str::trim])
                .find_map(|(map, key)| {
                    cands
                        .iter()
                        .find_map(|&(ei, exp)| map.get(key(exp)).copied().flatten().flatten()?.checked_sub(ei))
                });
        }
    }
    let start = start?;
    for (k, &exp) in expected.iter().enumerate() {
        if stopped(k) {
            return None;
        }
        let line_no = start + k;
        let Some(&line) = actual.get(line_no) else {
            return Some(format!(
                "old_string not found. The file ends at line {line_no} before the requested block ends.",
            ));
        };
        let is_last = k + 1 == expected.len();
        let matched = if is_last && !exp.ends_with('\n') { line.starts_with(exp) } else { line == exp };
        if matched {
            continue;
        }
        let (a, e) = (strip_line_ending(line), strip_line_ending(exp));
        let ws_note = if a != e && a.trim() == e.trim() {
            fn lead(s: &str) -> &str {
                &s[..s.len() - s.trim_start().len()]
            }
            let (al, el) = (lead(a), lead(e));
            if al != el && ((al.contains('\t') && el.contains(' ')) || (el.contains('\t') && al.contains(' '))) {
                " Leading indentation differs (tabs vs spaces)."
            } else if al != el {
                " Leading indentation differs."
            } else {
                " Trailing whitespace differs."
            }
        } else {
            ""
        };
        let mut hint = format!(
            "old_string not found. First difference at line {}.{ws_note} Current text:\n",
            line_no + 1,
        );
        for (idx, &raw) in actual[line_no..].iter().enumerate().take((expected.len() - k).clamp(3, 12)) {
            let text = strip_line_ending(raw);
            let mut entry = numbered_line(line_no + idx + 1, text, text.len());
            if !raw.ends_with('\n') {
                entry.push_str("[no newline at end of file]\n");
            }
            if idx > 0 && hint.len() + entry.len() > 2_000 {
                break;
            }
            hint.push_str(&entry);
        }
        return Some(hint);
    }
    None
}

/// `text` with every bare LF written as CRLF; existing CRLFs are kept.
fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Normalized lines `(trimmed_body, orig_start, body_end, orig_end, has_nl)`
/// with `\r\n` -> `\n` and trailing horizontal whitespace stripped per line.
fn normalized_lines(text: &str) -> Vec<(&str, usize, usize, usize, bool)> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = offset + chunk.len();
        let (raw, eol) = split_line_ending(chunk);
        lines.push((raw.trim_end_matches([' ', '\t']), offset, offset + raw.len(), end, !eol.is_empty()));
        offset = end;
    }
    lines
}

/// Find the unique original byte span matching `needle` after normalizing CRLF
/// and stripping trailing `' '`/`'\t'` per line; returns `None` on blank needle
/// or 0 / >=2 matches.
fn find_unique_normalized_span_in(hay: &[(&str, usize, usize, usize, bool)], needle: &str) -> Option<(usize, usize)> {
    if needle.is_empty() || needle.trim().is_empty() {
        return None;
    }
    let want = normalized_lines(needle);
    let m = want.len();
    if m == 0 || m > hay.len() {
        return None;
    }
    let last_wants_nl = want[m - 1].4;
    let mut found: Option<(usize, usize)> = None;
    for start in 0..=(hay.len() - m) {
        if (0..m).all(|k| hay[start + k].0 == want[k].0 && (!want[k].4 || hay[start + k].4)) {
            if found.is_some() {
                return None;
            }
            let end = if last_wants_nl { hay[start + m - 1].3 } else { hay[start + m - 1].2 };
            found = Some((hay[start].1, end));
        }
    }
    found
}
fn leading_indent(line: &str) -> &str {
    &line[..line.bytes().take_while(|&b| b == b' ' || b == b'\t').count()]
}
fn common_indent<'a>(lines: impl Iterator<Item = &'a str>) -> &'a str {
    let mut common: Option<&'a str> = None;
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let lead = leading_indent(line);
        common = Some(match common {
            None => lead,
            Some(cur) => &cur[..cur.bytes().zip(lead.bytes()).take_while(|(a, b)| a == b).count()],
        });
    }
    common.unwrap_or("")
}

enum IndentMatch {
    None,
    Unique { start: usize, end: usize, hay_base: String, want_base: String },
    Ambiguous(Vec<usize>),
}

/// Stage 4: Unique match normalizing CRLF, trailing ws, and base indent while keeping every internal character exact.
fn find_unique_rel_span_in(hay: &[(&str, usize, usize, usize, bool)], needle: &str) -> IndentMatch {
    if needle.trim().is_empty() { return IndentMatch::None; }
    let want = normalized_lines(needle);
    let m = want.len();
    if m == 0 || m > hay.len() { return IndentMatch::None; }
    let want_base = common_indent(want.iter().map(|l| l.0));
    fn strip_base<'a>(s: &'a str, base: &str) -> &'a str {
        if s.is_empty() { "" } else { s.strip_prefix(base).unwrap_or(s) }
    }
    let rel_want: Vec<&str> = want.iter().map(|l| strip_base(l.0, want_base)).collect();
    let (anchor_k, anchor_trimmed) = want.iter().enumerate()
        .filter_map(|(k, l)| { let t = l.0.trim_start_matches([' ', '\t']); (!t.is_empty()).then_some((k, t)) })
        .max_by_key(|&(_, t)| t.len())
        .unwrap();
    let (last_wants_nl, mut any_indent_diff) = (want[m - 1].4, false);
    let mut matches: Vec<(usize, usize, usize, &str)> = Vec::new();
    for start in 0..=(hay.len() - m) {
        if hay[start + anchor_k].0.trim_start_matches([' ', '\t']) != anchor_trimmed { continue; }
        if last_wants_nl && !hay[start + m - 1].4 { continue; }
        let hay_base = common_indent(hay[start..start + m].iter().map(|l| l.0));
        if (0..m).all(|k| strip_base(hay[start + k].0, hay_base) == rel_want[k]) {
            any_indent_diff |= hay_base != want_base;
            let end = if last_wants_nl { hay[start + m - 1].3 } else { hay[start + m - 1].2 };
            matches.push((start + 1, hay[start].1, end, hay_base));
        }
    }
    if !any_indent_diff { return IndentMatch::None; }
    match matches.len() {
        0 => IndentMatch::None,
        1 => {
            let (_, start, end, hay_base) = matches.pop().unwrap();
            IndentMatch::Unique { start, end, hay_base: hay_base.to_string(), want_base: want_base.to_string() }
        }
        _ => IndentMatch::Ambiguous(matches.into_iter().map(|(ln, _, _, _)| ln).collect()),
    }
}
fn reindent_replacement(new_string: &str, want_base: &str, hay_base: &str) -> String {
    if want_base == hay_base || new_string.is_empty() { return new_string.to_string(); }
    let all_want = new_string
        .split_inclusive('\n')
        .filter(|c| !strip_line_ending(c).trim().is_empty())
        .all(|c| strip_line_ending(c).starts_with(want_base));
    let strip_base = if all_want { want_base } else { common_indent(new_string.split_inclusive('\n').map(strip_line_ending)) };
    let mut out = String::with_capacity(new_string.len() + hay_base.len() * 4);
    for chunk in new_string.split_inclusive('\n') {
        let (body, eol) = split_line_ending(chunk);
        if !body.trim().is_empty() {
            out.push_str(hay_base);
            out.push_str(body.strip_prefix(strip_base).unwrap_or(body));
        }
        out.push_str(eol);
    }
    out
}
fn match_dominant_line_endings(new_string: &str, crlf: usize, lf: usize) -> String {
    if crlf > 0 && crlf * 2 > lf {
        to_crlf(new_string)
    } else if crlf == 0 && lf > 0 && new_string.contains("\r\n") {
        new_string.replace("\r\n", "\n")
    } else {
        new_string.to_string()
    }
}
fn unescape_common(s: &str) -> Option<String> {
    if !["\\n", "\\t", "\\r", "\\\""].iter().any(|p| s.contains(p)) { return None; }
    let (mut out, mut chars, mut changed) = (String::with_capacity(s.len()), s.chars(), false);
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(e @ ('n' | 't' | 'r' | '"' | '\'' | '\\')) => {
                    out.push(match e { 'n' => '\n', 't' => '\t', 'r' => '\r', _ => e });
                    changed = true;
                }
                Some(o) => { out.push('\\'); out.push(o); }
                None => out.push('\\'),
            }
        } else { out.push(c); }
    }
    changed.then_some(out)
}
fn trim_boundary_blank_lines(old_str: &str, new_str: &str) -> Option<(String, String)> {
    fn strip_lead(s: &str) -> Option<&str> {
        s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')).or_else(|| {
            let nl = s.find('\n')?;
            s[..nl].trim().is_empty().then_some(&s[nl + 1..])
        })
    }
    fn strip_trail(s: &str) -> Option<&str> {
        let w = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n'))?;
        let last = w.rsplit_once('\n').map_or(w, |(_, r)| r);
        last.trim().is_empty().then(|| w.rsplit_once('\n').map_or("", |(l, _)| &w[..l.len() + 1]))
    }
    let (mut o, mut n, mut changed) = (old_str, new_str, false);
    while let Some(no) = strip_lead(o) { o = no; if let Some(nn) = strip_lead(n) { n = nn; } changed = true; }
    while let Some(no) = strip_trail(o) {
        if no.trim().is_empty() { break; }
        o = no; if let Some(nn) = strip_trail(n) { n = nn; } changed = true;
    }
    if changed && !n.is_empty() && !n.ends_with('\n') { o = o.strip_suffix("\r\n").or_else(|| o.strip_suffix('\n')).unwrap_or(o); }
    (changed && !o.trim().is_empty()).then(|| (o.to_string(), n.to_string()))
}

struct EditOp {
    old_string: Option<String>,
    new_string: String,
    lines: Option<(usize, usize)>,
    replace_all: bool,
}
fn parse_lines_arg(v: &Value) -> Result<Option<(usize, usize)>, String> {
    let Some(raw) = v.get("lines").filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    let bad = || "lines must be [start, end] (1-based inclusive; [N, 0] inserts before line N)".to_string();
    let parsed: Value = match raw {
        Value::String(text) => serde_json::from_str(text).map_err(|_| bad())?,
        other => other.clone(),
    };
    let pair = match &parsed {
        Value::Array(a) if a.len() == 2 => parse_usize_value(&a[0]).zip(parse_usize_value(&a[1])),
        Value::Array(a) if a.len() == 1 => parse_usize_value(&a[0]).map(|n| (n, n)),
        Value::Object(_) => {
            let s = parsed.get("start").or_else(|| parsed.get("start_line")).and_then(parse_usize_value);
            let e = parsed.get("end").or_else(|| parsed.get("end_line")).and_then(parse_usize_value);
            s.zip(e)
        }
        _ => None,
    };
    let Some((s, e)) = pair else { return Err(bad()); };
    if s == 0 || (e != 0 && e < s) {
        return Err(bad());
    }
    Ok(Some((s, e)))
}

/// Parse top-level and `edits[]` items as hybrid text (`old_string`) or line-range (`lines`) ops.
fn replacements(args: &Value) -> Result<Vec<EditOp>, String> {
    let missing = "missing required arguments: old_string and new_string";
    let edits = if args["edits"].is_null() { Vec::new() } else {
        parse_json_array(&args["edits"]).ok_or("edits must be a list of {old_string|lines, new_string, replace_all}")?
    };
    fn field<'a>(v: &'a Value, a: &str, b: &str) -> Option<&'a Value> {
        v.get(a).filter(|x| !x.is_null()).or_else(|| v.get(b).filter(|x| !x.is_null()))
    }
    let parse_item = |v: &Value| -> Result<Option<EditOp>, String> {
        let (old_v, new_v, lines) = (field(v, "old_string", "old"), field(v, "new_string", "new"), parse_lines_arg(v)?);
        if old_v.is_none() && new_v.is_none() && lines.is_none() { return Ok(None); }
        let new_str = new_v.and_then(Value::as_str).ok_or(missing)?;
        let old_string = old_v.map(|ov| ov.as_str().ok_or(missing).map(str::to_string)).transpose()?;
        if old_string.is_none() && lines.is_none() { return Err(missing.into()); }
        Ok(Some(EditOp { old_string, new_string: new_str.to_string(), lines, replace_all: arg(v, "replace_all", Value::as_bool).unwrap_or(false) }))
    };
    let mut list = Vec::new();
    match parse_item(args)? {
        Some(op) if !edits.is_empty() && op.lines.is_none() && op.old_string.as_deref() == Some("") && op.new_string.is_empty() => {}
        Some(op) => list.push(op),
        None if edits.is_empty() => return Err(missing.into()),
        None => {}
    }
    for (i, item) in edits.iter().enumerate() {
        let err = || format!("edits[{i}] needs new_string with old_string or lines");
        list.push(parse_item(item).ok().flatten().ok_or_else(err)?);
    }
    Ok(list)
}

struct MoveDest {
    path: PathBuf,
    rel: String,
    old_bytes: Option<Vec<u8>>,
    old_perms: Option<std::fs::Permissions>,
}

#[derive(Default)]
enum PreparedKind {
    #[default]
    Edit,
    Write,
    Delete,
    Move(MoveDest),
}

#[derive(Default)]
struct PreparedEdit {
    path: PathBuf,
    rel: String,
    file_id: Option<(u64, u64)>,
    old_perms: Option<std::fs::Permissions>,
    kind: PreparedKind,
    existed: bool,
    old: String,
    old_bytes: Option<Vec<u8>>,
    new: String,
    normalized_any: bool,
    noops: Vec<usize>,
    total: usize,
}
fn line_byte_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut off = 0usize;
    for chunk in text.split_inclusive('\n') {
        let end = off + chunk.len();
        spans.push((off, end));
        off = end;
    }
    spans
}
fn format_ambig_lines(lines: &[usize], base_line: usize) -> String {
    let nums: Vec<String> = lines.iter().take(8).map(|n| (n + base_line).to_string()).collect();
    let more = if lines.len() > 8 { ", ..." } else { "" };
    format!("{}{more}", nums.join(", "))
}
fn find_exact_or_norm(hay: &str, hay_lines: &[(&str, usize, usize, usize, bool)], old_s: &str) -> Option<(usize, usize)> {
    let mut it = hay.match_indices(old_s);
    if let (Some((at, _)), None) = (it.next(), it.next()) {
        return Some((at, at + old_s.len()));
    }
    find_unique_normalized_span_in(hay_lines, old_s)
}

/// Lenient unique matcher (never called for `replace_all`, never alters internal whitespace).
fn try_lenient_match(
    hay: &str,
    old_s: &str,
    new_s: &str,
    (crlf, lf): (usize, usize),
    mixed_endings: bool,
    base_line: usize,
    label: &str,
) -> Result<Option<(usize, usize, String)>, String> {
    let hay_lines = normalized_lines(hay);
    if let Some((s, e)) = find_unique_normalized_span_in(&hay_lines, old_s) {
        return Ok(Some((s, e, match_dominant_line_endings(new_s, crlf, lf))));
    }
    match find_unique_rel_span_in(&hay_lines, old_s) {
        IndentMatch::Unique { start, end, hay_base, want_base } => {
            return Ok(Some((start, end, match_dominant_line_endings(&reindent_replacement(new_s, &want_base, &hay_base), crlf, lf))));
        }
        IndentMatch::Ambiguous(lines) if !mixed_endings => {
            return Err(format!("{label}old_string matches {} times after indentation normalization (at lines {}); provide a longer unique string with exact indentation", lines.len(), format_ambig_lines(&lines, base_line)));
        }
        _ => {}
    }
    if let Some(u_old) = unescape_common(old_s) {
        let u_new = if !new_s.contains('\n') {
            unescape_common(new_s).unwrap_or_else(|| new_s.to_string())
        } else {
            new_s.to_string()
        };
        if let Some((s, e)) = find_exact_or_norm(hay, &hay_lines, &u_old) { return Ok(Some((s, e, match_dominant_line_endings(&u_new, crlf, lf)))); }
        if let Some((t_old, t_new)) = trim_boundary_blank_lines(&u_old, &u_new) {
            if let Some((s, e)) = find_unique_normalized_span_in(&hay_lines, &t_old) { return Ok(Some((s, e, match_dominant_line_endings(&t_new, crlf, lf)))); }
        }
    }
    if let Some((t_old, t_new)) = trim_boundary_blank_lines(old_s, new_s) {
        if let Some((s, e)) = find_unique_normalized_span_in(&hay_lines, &t_old) { return Ok(Some((s, e, match_dominant_line_endings(&t_new, crlf, lf)))); }
    }
    Ok(None)
}

#[derive(Clone, Debug)]
enum PatchHunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Clone, Debug, Default)]
struct PatchHunk {
    old_start: Option<usize>,
    header_context: Option<String>,
    lines: Vec<PatchHunkLine>,
    end_of_file: bool,
    old_no_trailing_nl: bool,
    new_no_trailing_nl: bool,
}

#[derive(Clone, Debug)]
enum PatchFileOp {
    Add { path: String, content: String },
    Delete(String, Vec<PatchHunk>),
    Update { path: String, move_to: Option<String>, hunks: Vec<PatchHunk> },
}

impl PatchFileOp {
    /// Returns `(path, is_write_or_create)` pairs touched by this patch operation.
    fn target_paths_with_write_flag(&self) -> Vec<(&str, bool)> {
        match self {
            PatchFileOp::Add { path, .. } => vec![(path.as_str(), true)],
            PatchFileOp::Delete(path, _) => vec![(path.as_str(), false)],
            PatchFileOp::Update { path, move_to, .. } => {
                let mut out = vec![(path.as_str(), false)];
                if let Some(dest) = move_to.as_deref() {
                    if dest != path {
                        out.push((dest, true));
                    }
                }
                out
            }
        }
    }
}
fn strip_outer_patch_fence(raw: &str) -> String {
    let norm = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = norm.lines().collect();
    let Some(first) = lines.iter().position(|l| !l.trim().is_empty()) else {
        return norm;
    };
    let Some(last) = lines.iter().rposition(|l| !l.trim().is_empty()) else {
        return norm;
    };
    if first < last && lines[first].trim_start().starts_with("```") && lines[last].trim() == "```" {
        return lines[first + 1..last].join("\n");
    }
    norm
}

#[derive(Default)]
struct ParsedHunkHeader {
    old_start: Option<usize>,
    old_count: Option<usize>,
    new_count: Option<usize>,
    header_context: Option<String>,
}
fn parse_unified_hunk_header(line: &str) -> Option<ParsedHunkHeader> {
    let rest = line.strip_prefix("@@")?;
    let trimmed = rest.trim_start();
    if let Some(after_dash) = trimmed.strip_prefix('-') {
        if let Some((range_part, tail)) = after_dash.split_once("@@") {
            let mut parts = range_part.split_whitespace();
            let old_spec = parts.next()?;
            let new_spec = parts.next()?.strip_prefix('+')?;
            let parse_range = |spec: &str| -> Option<(usize, usize)> {
                if let Some((a, b)) = spec.split_once(',') {
                    Some((a.parse().ok()?, b.parse().ok()?))
                } else {
                    Some((spec.parse().ok()?, 1))
                }
            };
            let (old_start, old_count) = parse_range(old_spec)?;
            let (_new_start, new_count) = parse_range(new_spec)?;
            let ctx = tail.trim();
            let header_context = (!ctx.is_empty()).then(|| ctx.to_string());
            return Some(ParsedHunkHeader {
                old_start: Some(old_start),
                old_count: Some(old_count),
                new_count: Some(new_count),
                header_context,
            });
        }
    }
    let ctx = trimmed.trim();
    let header_context = (!ctx.is_empty()).then(|| ctx.to_string());
    Some(ParsedHunkHeader { header_context, ..Default::default() })
}
fn unquote_diff_path(raw: &str) -> String {
    let mut s = raw.split('\t').next().unwrap_or(raw).trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = &s[1..s.len() - 1];
        return s.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    s.to_string()
}
fn clean_unified_pair(old_raw: &str, new_raw: &str, is_git: bool) -> (String, String) {
    let old_p = unquote_diff_path(old_raw);
    let new_p = unquote_diff_path(new_raw);
    let strip_git_prefixes = is_git
        || (old_p.starts_with("a/") && (new_p.starts_with("b/") || new_p == "/dev/null"))
        || (old_p == "/dev/null" && new_p.starts_with("b/"));
    if strip_git_prefixes {
        (
            old_p.strip_prefix("a/").unwrap_or(&old_p).to_string(),
            new_p.strip_prefix("b/").unwrap_or(&new_p).to_string(),
        )
    } else {
        (old_p, new_p)
    }
}
fn parse_hunk_line(l: &str) -> Option<(PatchHunkLine, u8)> {
    match l.as_bytes().first()? {
        b' ' => Some((PatchHunkLine::Context(l[1..].into()), b' ')),
        b'-' => Some((PatchHunkLine::Remove(l[1..].into()), b'-')),
        b'+' => Some((PatchHunkLine::Add(l[1..].into()), b'+')),
        _ => None,
    }
}
fn mark_no_trailing_nl(h: &mut PatchHunk, last_line_kind: Option<u8>) {
    h.old_no_trailing_nl |= matches!(last_line_kind, Some(b'-' | b' '));
    h.new_no_trailing_nl |= matches!(last_line_kind, Some(b'+' | b' '));
}
fn join_added_lines(added: &[&str], no_trailing_nl: bool) -> String {
    let mut content = added.join("\n");
    if !added.is_empty() && !no_trailing_nl { content.push('\n'); }
    content
}
fn parse_codex_patch(text: &str) -> Result<Vec<PatchFileOp>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    if idx < lines.len() && lines[idx].trim() == "*** Begin Patch" {
        idx += 1;
    }
    let req_path = |s: &str, tag: &str| {
        let p = s.trim().to_string();
        (!p.is_empty()).then_some(p).ok_or_else(|| format!("patch: {tag} is missing a path"))
    };
    let mut ops = Vec::new();
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }
        if trimmed == "*** End Patch" {
            break;
        }
        if let Some(rest) = line.strip_prefix("*** Add File:") {
            let (path, mut added, mut no_trailing_nl) = (req_path(rest, "*** Add File:")?, Vec::new(), false);
            idx += 1;
            while idx < lines.len() {
                let l = lines[idx];
                if l.starts_with("*** ") { break; }
                idx += 1;
                if l == "\\ No newline at end of file" { no_trailing_nl = true; }
                else if let Some(rest) = l.strip_prefix('+') { added.push(rest); }
                else if l.is_empty() && lines.get(idx).is_none_or(|n| n.starts_with("*** ")) { break; }
                else { return Err(format!("patch: expected '+' line in *** Add File: {path}, got {l:?}")); }
            }
            ops.push(PatchFileOp::Add { path, content: join_added_lines(&added, no_trailing_nl) });
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            idx += 1;
            ops.push(PatchFileOp::Delete(req_path(rest, "*** Delete File:")?, Vec::new()));
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            let path = req_path(rest, "*** Update File:")?;
            idx += 1;
            let move_to = match lines.get(idx).and_then(|l| l.strip_prefix("*** Move to:")) {
                Some(dest) => {
                    idx += 1;
                    let d = dest.trim();
                    if d.is_empty() { return Err(format!("patch: *** Move to: for {path} is missing a destination path")); }
                    Some(d.to_string())
                }
                None => None,
            };
            let (mut hunks, mut cur, mut last_line_kind) = (Vec::new(), None::<PatchHunk>, None::<u8>);
            while idx < lines.len() {
                let l = lines[idx];
                if l == "*** End of File" { if let Some(h) = cur.as_mut() { h.end_of_file = true; } }
                else if l.starts_with("*** ") { break; }
                else if l.starts_with("@@") {
                    hunks.extend(cur.take());
                    let hdr = parse_unified_hunk_header(l).unwrap_or_default();
                    (cur, last_line_kind) = (Some(PatchHunk { old_start: hdr.old_start, header_context: hdr.header_context, ..Default::default() }), None);
                } else if l == "\\ No newline at end of file" {
                    if let Some(h) = cur.as_mut() { mark_no_trailing_nl(h, last_line_kind); }
                } else if cur.is_none() && l.trim().is_empty() {
                } else {
                    if cur.is_none() {
                        if !l.starts_with([' ', '-', '+']) { return Err(format!("patch: expected '@@' hunk header in *** Update File: {path}, got {l:?}")); }
                        cur = Some(PatchHunk::default());
                    }
                    let h = cur.as_mut().expect("active hunk");
                    if let Some((pl, k)) = parse_hunk_line(l) { h.lines.push(pl); last_line_kind = Some(k); }
                    else if l.is_empty() {
                        if lines.get(idx + 1).is_some_and(|n| n.starts_with([' ', '-', '+']) || *n == "*** End of File") {
                            h.lines.push(PatchHunkLine::Context(String::new()));
                            last_line_kind = Some(b' ');
                        }
                    } else { return Err(format!("patch: unexpected hunk line in {path}: {l:?}")); }
                }
                idx += 1;
            }
            hunks.extend(cur.take());
            if hunks.is_empty() && move_to.is_none() { return Err(format!("patch: *** Update File: {path} has no hunks")); }
            ops.push(PatchFileOp::Update { path, move_to, hunks });
        } else {
            return Err(format!("patch: unexpected directive {line:?}"));
        }
    }
    if ops.is_empty() { return Err("patch contains no file operations".into()); }
    Ok(ops)
}
fn parse_unified_hunks(lines: &[&str], idx: &mut usize, file_label: &str) -> Result<Vec<PatchHunk>, String> {
    let mut hunks = Vec::new();
    while *idx < lines.len() {
        let l = lines[*idx];
        if l.starts_with("diff --git ") {
            break;
        }
        if l.starts_with("--- ") && lines.get(*idx + 1).is_some_and(|n| n.starts_with("+++ ")) {
            break;
        }
        if l.trim().is_empty() {
            *idx += 1;
            continue;
        }
        if !l.starts_with("@@") {
            return Err(format!("patch: expected '@@' hunk header for {file_label}, got {l:?}"));
        }
        let hdr = parse_unified_hunk_header(l)
            .ok_or_else(|| format!("patch: malformed hunk header {l:?}"))?;
        let has_counts = hdr.old_count.is_some();
        let mut rem_old = hdr.old_count.unwrap_or(0);
        let mut rem_new = hdr.new_count.unwrap_or(0);
        let mut hunk = PatchHunk { old_start: hdr.old_start, header_context: hdr.header_context, ..Default::default() };
        let mut last_line_kind: Option<u8> = None;
        *idx += 1;
        while *idx < lines.len() {
            let hl = lines[*idx];
            let next_file = hl.starts_with("--- ")
                && lines.get(*idx + 1).is_some_and(|n| n.starts_with("+++ "))
                && ((!has_counts || (rem_old == 0 && rem_new == 0))
                    || lines.get(*idx + 1).is_some_and(|n| n.trim() == "+++ /dev/null")
                    || lines.get(*idx + 2).is_some_and(|n| n.starts_with("@@")));
            if hl.starts_with("diff --git ") || hl.starts_with("@@") || next_file { break; }
            if hl == "*** End of File" { hunk.end_of_file = true; }
            else if hl == "\\ No newline at end of file" { mark_no_trailing_nl(&mut hunk, last_line_kind); }
            else if let Some((pl, k)) = parse_hunk_line(hl) {
                hunk.lines.push(pl);
                if k != b'+' { rem_old = rem_old.saturating_sub(1); }
                if k != b'-' { rem_new = rem_new.saturating_sub(1); }
                last_line_kind = Some(k);
            } else if hl.is_empty() {
                let keep_blank = if has_counts { rem_old > 0 && rem_new > 0 } else { lines.get(*idx + 1).is_some_and(|n| n.starts_with([' ', '-', '+'])) };
                if !keep_blank { *idx += 1; break; }
                hunk.lines.push(PatchHunkLine::Context(String::new()));
                (rem_old, rem_new, last_line_kind) = (rem_old.saturating_sub(1), rem_new.saturating_sub(1), Some(b' '));
            } else {
                return Err(format!("patch: unexpected hunk line in {file_label}: {hl:?}"));
            }
            *idx += 1;
        }
        hunks.push(hunk);
    }
    Ok(hunks)
}
fn parse_unified_patch(text: &str) -> Result<Vec<PatchFileOp>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let (mut idx, mut ops) = (0usize, Vec::new());
    while idx < lines.len() {
        let (mut is_git, mut rename_from, mut rename_to) = (false, None::<String>, None::<String>);
        let mut flush_rename = |rf: &mut Option<String>, rt: &mut Option<String>| {
            if let (Some(path), Some(to)) = (rf.take(), rt.take()) {
                ops.push(PatchFileOp::Update { path, move_to: Some(to), hunks: Vec::new() });
            }
        };
        while idx < lines.len() {
            let l = lines[idx];
            if l.starts_with("--- ") { break; }
            if l.starts_with("diff --git ") { flush_rename(&mut rename_from, &mut rename_to); is_git = true; }
            else if let Some(r) = l.strip_prefix("rename from ") { (rename_from, is_git) = (Some(unquote_diff_path(r)), true); }
            else if let Some(r) = l.strip_prefix("rename to ") { (rename_to, is_git) = (Some(unquote_diff_path(r)), true); }
            else if !(l.trim().is_empty()
                || ["index ", "old mode ", "new mode ", "new file mode ", "deleted file mode ", "similarity index ", "dissimilarity index ", "copy from ", "copy to "]
                    .iter().any(|p| l.starts_with(p)))
            {
                return Err(format!("patch: expected unified diff header (`--- a/...` / `+++ b/...`) or `*** Begin Patch`, got {l:?}"));
            }
            idx += 1;
        }
        if idx >= lines.len() { flush_rename(&mut rename_from, &mut rename_to); break; }
        let old_raw = lines[idx].strip_prefix("--- ").expect("checked above");
        idx += 1;
        if idx >= lines.len() || !lines[idx].starts_with("+++ ") {
            return Err("patch: '--- ' header must be followed by '+++ ' header".into());
        }
        let new_raw = lines[idx].strip_prefix("+++ ").expect("checked above");
        idx += 1;
        let (mut old_path, mut new_path) = clean_unified_pair(old_raw, new_raw, is_git);
        if let Some(from) = rename_from.take().filter(|_| old_path != "/dev/null") { old_path = from; }
        if let Some(to) = rename_to.take().filter(|_| new_path != "/dev/null") { new_path = to; }
        let hunks = parse_unified_hunks(&lines, &mut idx, &new_path)?;
        if old_path == "/dev/null" {
            if new_path.is_empty() || new_path == "/dev/null" { return Err("patch: added file is missing a destination path".into()); }
            let added = hunks.iter().flat_map(|h| &h.lines).map(|l| match l {
                PatchHunkLine::Add(s) | PatchHunkLine::Context(s) => Ok(s.as_str()),
                PatchHunkLine::Remove(_) => Err(format!("patch: added file {new_path} cannot contain '-' lines")),
            }).collect::<Result<Vec<_>, _>>()?;
            ops.push(PatchFileOp::Add { path: new_path, content: join_added_lines(&added, hunks.iter().any(|h| h.new_no_trailing_nl)) });
        } else if new_path == "/dev/null" {
            if old_path.is_empty() { return Err("patch: deleted file is missing a path".into()); }
            if hunks.iter().any(|h| h.lines.iter().any(|l| matches!(l, PatchHunkLine::Add(_)))) {
                return Err(format!("patch: deleted file {old_path} cannot contain '+' lines"));
            }
            ops.push(PatchFileOp::Delete(old_path, hunks));
        } else {
            let move_to = (new_path != old_path).then_some(new_path);
            if hunks.is_empty() && move_to.is_none() { return Err(format!("patch: update for {old_path} has no hunks")); }
            ops.push(PatchFileOp::Update { path: old_path, move_to, hunks });
        }
    }
    if ops.is_empty() {
        return Err("patch contains no file operations".into());
    }
    Ok(ops)
}
fn parse_patch_with_path(raw: &str, path_hint: Option<&str>) -> Result<(Vec<PatchFileOp>, bool), String> {
    let cleaned = strip_outer_patch_fence(raw);
    let Some(first) = cleaned.lines().find(|l| !l.trim().is_empty()) else {
        return Err("patch must be a non-empty unified diff or apply_patch string".into());
    };
    let t = first.trim();
    if t == "*** Begin Patch" || ["*** Update File:", "*** Add File:", "*** Delete File:"].iter().any(|p| first.starts_with(p)) {
        return parse_codex_patch(&cleaned).map(|ops| (ops, false));
    }
    if first.starts_with("@@") {
        if let Some(hint) = path_hint.map(str::trim).filter(|p| !p.is_empty()) {
            let lines: Vec<&str> = cleaned.lines().collect();
            let mut idx = 0usize;
            let hunks = parse_unified_hunks(&lines, &mut idx, hint)?;
            if idx < lines.len() {
                return Err(format!("patch: unexpected file header inside headerless patch for {hint}: {:?}", lines[idx]));
            }
            if hunks.is_empty() {
                return Err(format!("patch: update for {hint} has no hunks"));
            }
            return Ok((vec![PatchFileOp::Update { path: hint.to_string(), move_to: None, hunks }], true));
        }
    }
    parse_unified_patch(&cleaned).map(|ops| (ops, false))
}

#[cfg(test)]
fn parse_patch(raw: &str) -> Result<Vec<PatchFileOp>, String> {
    parse_patch_with_path(raw, None).map(|(ops, _)| ops)
}
fn normalize_patch_unicode(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HunkMatchMode {
    Exact,
    TrimEnd,
    TrimBoth,
    UnicodeNorm,
}
fn hunk_lines_match(file_line: &str, needle_line: &str, mode: HunkMatchMode) -> bool {
    match mode {
        HunkMatchMode::Exact => file_line == needle_line,
        HunkMatchMode::TrimEnd => file_line.trim_end() == needle_line.trim_end(),
        HunkMatchMode::TrimBoth => file_line.trim() == needle_line.trim(),
        HunkMatchMode::UnicodeNorm => normalize_patch_unicode(file_line) == normalize_patch_unicode(needle_line),
    }
}
fn find_hunk_line_matches(file_lines: &[&str], needle: &[&str], start_at: usize, mode: HunkMatchMode) -> Vec<usize> {
    if needle.is_empty() || needle.len() > file_lines.len() || start_at + needle.len() > file_lines.len() {
        return Vec::new();
    }
    let last_start = file_lines.len() - needle.len();
    let mut hits = Vec::new();
    for pos in start_at..=last_start {
        if (0..needle.len()).all(|j| hunk_lines_match(file_lines[pos + j], needle[j], mode)) {
            hits.push(pos);
        }
    }
    hits
}
fn disambiguate_hunk_hits(hits: &[usize], old_start_hint: Option<usize>) -> Option<usize> {
    if hits.len() <= 1 { return hits.first().copied(); }
    let hint = old_start_hint?.saturating_sub(1);
    let min = hits.iter().map(|&p| p.abs_diff(hint)).min()?;
    let best: Vec<usize> = hits.iter().copied().filter(|&p| p.abs_diff(hint) == min).collect();
    (best.len() == 1).then(|| best[0])
}
fn apply_patch_hunks(rel: &str, old: &str, hunks: &[PatchHunk], cancel: &CancelToken) -> Result<(String, bool), String> {
    if hunks.is_empty() {
        return Ok((old.to_string(), false));
    }
    let (crlf, lf) = (old.matches("\r\n").count(), old.matches('\n').count());
    let dominant_eol = if crlf > 0 && crlf * 2 > lf { "\r\n" } else { "\n" };
    let mixed_endings = crlf > 0 && crlf < lf;
    let line_spans = line_byte_spans(old);
    let file_lines: Vec<&str> = line_spans
        .iter()
        .map(|&(s, e)| strip_line_ending(&old[s..e]))
        .collect();
    let total_lines = file_lines.len();
    let had_trailing_nl = old.ends_with('\n');
    let mut cursor_line = 0usize;
    let mut after_scope_marker = false;
    let mut planned: Vec<(usize, usize, String, usize)> = Vec::with_capacity(hunks.len());
    let mut normalized_any = false;
    let find_ctx = |from: usize, ctx: &str| {
        (from..total_lines)
            .find(|&i| file_lines[i].trim() == ctx)
            .or_else(|| (from..total_lines).find(|&i| file_lines[i].contains(ctx)))
    };
    for (h_idx, hunk) in hunks.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("tool cancelled by user".into());
        }
        let h_label = if hunks.len() == 1 {
            format!("{rel}: ")
        } else {
            format!("{rel} hunk {} of {}: ", h_idx + 1, hunks.len())
        };
        let (mut old_lines, mut new_lines) = (Vec::new(), Vec::new());
        for l in &hunk.lines {
            match l {
                PatchHunkLine::Context(s) => { old_lines.push(s.as_str()); new_lines.push(s.as_str()); }
                PatchHunkLine::Remove(s) => old_lines.push(s.as_str()),
                PatchHunkLine::Add(s) => new_lines.push(s.as_str()),
            }
        }
        let header_ctx = hunk.header_context.as_deref().map(str::trim).filter(|c| !c.is_empty());
        let missing_ctx = |ctx: &str| format!("{h_label}header context {ctx:?} not found. Nothing was written.");
        if old_lines.is_empty() {
            if new_lines.is_empty() {
                if let Some(ctx) = header_ctx {
                    cursor_line = find_ctx(cursor_line, ctx).ok_or_else(|| missing_ctx(ctx))? + 1;
                    after_scope_marker = true;
                }
                continue;
            }
            after_scope_marker = false;
            let insert_pos = if old.is_empty() { 0 }
            else if hunk.end_of_file { old.len() }
            else if let Some(start) = hunk.old_start {
                if start == 0 { 0 } else if start <= total_lines { cursor_line = start; line_spans[start - 1].1 }
                else { cursor_line = total_lines; old.len() }
            } else if let Some(ctx) = header_ctx {
                let hits = |from: usize| (from..total_lines).filter(|&i| file_lines[i].trim() == ctx || file_lines[i].contains(ctx)).collect::<Vec<_>>();
                let m = hits(cursor_line);
                let chosen = (m.len() == 1).then(|| m[0]).or_else(|| disambiguate_hunk_hits(&hits(0), None));
                let line_idx = chosen.ok_or_else(|| format!("{h_label}could not anchor pure-addition hunk to header context {ctx:?}"))?;
                cursor_line = line_idx + 1;
                line_spans[line_idx].1
            } else { return Err(format!("{h_label}pure-addition hunk has no line anchor or context")); };
            let mut rep = new_lines.join(dominant_eol);
            if insert_pos == old.len() && !old.is_empty() && !old.ends_with('\n') {
                rep = format!("{dominant_eol}{rep}");
            }
            if !hunk.new_no_trailing_nl && (insert_pos < old.len() || old.is_empty() || had_trailing_nl) {
                rep.push_str(dominant_eol);
            }
            planned.push((insert_pos, insert_pos, rep, h_idx));
            continue;
        }
        // Scope Codex `@@ <header_context>` hunks to their enclosing block `[ctx_line..block_end]`.
        let allow_wrap = !std::mem::take(&mut after_scope_marker);
        let scoped_block = match (hunk.old_start, header_ctx) {
            (None, Some(ctx)) => {
                let c = find_ctx(cursor_line, ctx)
                    .or_else(|| allow_wrap.then(|| find_ctx(0, ctx)).flatten())
                    .ok_or_else(|| missing_ctx(ctx))?;
                let ind = leading_indent(file_lines[c]).len();
                let end = ((c + 1)..total_lines)
                    .find(|&i| {
                        let t = file_lines[i].trim();
                        !t.is_empty() && !t.starts_with(['{', '}', ')', ']']) && leading_indent(file_lines[i]).len() <= ind
                    })
                    .unwrap_or(total_lines);
                Some((c, end))
            }
            _ => None,
        };
        let (s0, s_end) = scoped_block.unwrap_or((cursor_line, total_lines));
        let overlaps_planned = |line_pos: usize| -> bool {
            let bs = line_spans[line_pos].0;
            let be = line_spans[line_pos + old_lines.len() - 1].1;
            planned.iter().any(|&(ps, pe, _, _)| bs < pe && ps < be)
        };
        let bare_codex = hunk.old_start.is_none() && header_ctx.is_none();
        let mut matched: Option<(usize, usize, String, usize)> = None;
        for mode in [HunkMatchMode::Exact, HunkMatchMode::TrimEnd, HunkMatchMode::TrimBoth, HunkMatchMode::UnicodeNorm] {
            let find_hits = |hay: &[&str], from: usize| {
                let mut h = find_hunk_line_matches(hay, &old_lines, from, mode);
                h.retain(|&p| !overlaps_planned(p));
                h
            };
            let mut hits = find_hits(&file_lines[..s_end], s0);
            if hits.is_empty() && scoped_block.is_none() && s0 > 0 { hits = find_hits(&file_lines, 0); }
            if hunk.end_of_file && total_lines >= old_lines.len() {
                let eof_pos = total_lines - old_lines.len();
                if hits.contains(&eof_pos) { hits = vec![eof_pos]; }
            }
            if hits.is_empty() { continue; }
            let chosen = disambiguate_hunk_hits(&hits, hunk.old_start).or_else(|| {
                if !bare_codex || mode != HunkMatchMode::Exact {
                    return None;
                }
                if hunk.end_of_file {
                    return hits.iter().rev().copied().find(|&p| file_lines[p + old_lines.len()..].iter().all(|l| l.trim().is_empty()));
                }
                if h_idx == 0 || cursor_line == 0 {
                    return None;
                }
                let fwd: Vec<usize> = hits.iter().copied().filter(|&p| p >= cursor_line).collect();
                (fwd.len() == 1).then(|| fwd[0])
            });
            let Some(m_start) = chosen else {
                let lines_1: Vec<usize> = hits.iter().map(|&p| p + 1).collect();
                return Err(format!(
                    "{h_label}hunk matches {} times (at lines {}); include more surrounding context",
                    hits.len(),
                    format_ambig_lines(&lines_1, 0)
                ));
            };
            let m_end = m_start + old_lines.len();
            if mode != HunkMatchMode::Exact {
                normalized_any = true;
            }
            let (span_s, span_e) = (line_spans[m_start].0, line_spans[m_end - 1].1);
            let mut rep = if new_lines.is_empty() {
                String::new()
            } else {
                let raw_rep = new_lines.join(dominant_eol);
                let (wb, hb) = (common_indent(old_lines.iter().copied()), common_indent(file_lines[m_start..m_end].iter().copied()));
                if matches!(mode, HunkMatchMode::TrimBoth | HunkMatchMode::UnicodeNorm) && wb != hb {
                    match_dominant_line_endings(&reindent_replacement(&raw_rep, wb, hb), crlf, lf)
                } else {
                    raw_rep
                }
            };
            if !rep.is_empty() && !hunk.new_no_trailing_nl && (old[span_s..span_e].ends_with('\n') || (!hunk.old_no_trailing_nl && had_trailing_nl)) {
                rep.push_str(dominant_eol);
            }
            matched = Some((span_s, span_e, rep, m_end));
            break;
        }
        // Fallback to full 9-stage lenient replacer ladder (`try_lenient_match`).
        if matched.is_none() {
            let (old_block, new_block) = (old_lines.join(dominant_eol), new_lines.join(dominant_eol));
            let old_nl = if old.ends_with('\n') || old.contains('\n') { format!("{old_block}{dominant_eol}") } else { old_block.clone() };
            let new_nl = if new_lines.is_empty() { String::new() } else if hunk.new_no_trailing_nl { new_block.clone() } else { format!("{new_block}{dominant_eol}") };
            let try_slice = |off: usize, slice: &str, base: usize| -> Result<Option<(usize, usize, String)>, String> {
                for (o, n) in [(&old_nl, &new_nl), (&old_block, &new_block)] {
                    if let Some((s, e, rep)) = try_lenient_match(slice, o, n, (crlf, lf), mixed_endings, base, &h_label)? {
                        return Ok(Some((off + s, off + e, rep)));
                    }
                }
                Ok(None)
            };
            let (sb, eb) = (line_spans.get(s0).map_or(0, |&(s, _)| s), scoped_block.map_or(old.len(), |(_, e)| line_spans[e - 1].1));
            let mut found = try_slice(sb, &old[sb..eb], s0)?;
            if found.is_none() && scoped_block.is_none() && sb > 0 { found = try_slice(0, old, 0)?; }
            if let Some((s, e, rep)) = found {
                normalized_any = true;
                matched = Some((s, e, rep, line_spans.partition_point(|&(_, le)| le <= e)));
            }
        }
        let Some((span_s, span_e, rep, next_cursor)) = matched else {
            let old_block = old_lines.join("\n");
            let deadline = Instant::now() + DIFF_BUDGET;
            let hint = anchored_hint(old, &old_block, deadline, cancel)
                .unwrap_or_else(|| closest_line_hint_until(old, &old_block, deadline, cancel));
            if cancel.is_cancelled() {
                return Err("tool cancelled by user".into());
            }
            return Err(format!("{h_label}patch hunk did not match. {hint} Nothing was written."));
        };
        cursor_line = next_cursor.min(total_lines);
        planned.push((span_s, span_e, rep, h_idx));
    }
    planned.sort_unstable_by_key(|&(s, e, _, idx)| (s, e, idx));
    if let Some(w) = planned.windows(2).find(|w| w[1].0 < w[0].1) {
        let (a, b) = (w[0].3.min(w[1].3) + 1, w[0].3.max(w[1].3) + 1);
        return Err(format!("patch hunks {a} and {b} overlap in {rel}; merge them into one hunk. Nothing was written."));
    }
    let mut new = String::with_capacity(old.len());
    let mut at = 0usize;
    for (s, e, rep, _) in planned {
        new.push_str(&old[at..s]);
        new.push_str(&rep);
        at = e;
    }
    new.push_str(&old[at..]);
    Ok((new, normalized_any))
}
fn meta_id_perms(meta: &std::fs::Metadata) -> (Option<(u64, u64)>, std::fs::Permissions) {
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let id = None;
    (id, meta.permissions())
}
type RegularFile = (Vec<u8>, Option<(u64, u64)>, std::fs::Permissions);
fn read_regular_file(path: &Path, rel: &str, optional: bool) -> Result<Option<RegularFile>, String> {
    match open_regular(path) {
        Ok((file, meta)) => {
            let (id, perms) = meta_id_perms(&meta);
            let raw = read_all_bytes(file).map_err(|e| NotRegular::Io(e).message(rel))?;
            Ok(Some((raw, id, perms)))
        }
        Err(NotRegular::Io(e)) if optional && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(other) => Err(other.message(rel)),
    }
}
fn prepare_patch_edits(root: &Path, patch_text: &str, path_hint: Option<&str>, allow_outside_root: bool, cancel: &CancelToken) -> Result<Vec<PreparedEdit>, String> {
    let (ops, used_hint) = parse_patch_with_path(patch_text, path_hint)?;
    if !used_hint {
        if let Some(hint) = path_hint {
            let hint_path = resolve_write_path(root, hint, false, allow_outside_root)
                .map_err(|e| format!("path ({hint}): {e}. Nothing was written."))?;
            let matches = ops.len() == 1
                && ops[0].target_paths_with_write_flag().iter().any(|(p, _)| {
                    resolve_write_path(root, p, false, allow_outside_root).is_ok_and(|rp| rp == hint_path)
                });
            if !matches {
                return Err(format!("patch targets differ from path {hint:?}; omit path when patch includes file headers. Nothing was written."));
            }
        }
    }
    let mut prepared = Vec::with_capacity(ops.len());
    let (mut seen_paths, mut seen_ids) = (HashSet::with_capacity(ops.len() * 2), HashMap::<(u64, u64), String>::with_capacity(ops.len()));
    for (idx, op) in ops.into_iter().enumerate() {
        let p_err = |p: &str, e: String| format!("patch[{idx}] ({p}): {e}. Nothing was written.");
        let resolve = |p: &str| resolve_write_path(root, p, false, allow_outside_root).map_err(|e| p_err(p, e));
        let mut move_dest_id: Option<(u64, u64)> = None;
        let edit = match op {
            PatchFileOp::Add { path: rel, content } => {
                let path = resolve(&rel)?;
                let (existed, old, old_bytes, file_id, old_perms) = read_regular_file(&path, &rel, true).map_err(|e| p_err(&rel, e))?
                    .map_or((false, String::new(), None, None, None), |(raw, id, perms)| (true, String::from_utf8_lossy(&raw).into_owned(), Some(raw), id, Some(perms)));
                PreparedEdit { path, rel, file_id, old_perms, kind: PreparedKind::Write, existed, old, old_bytes, new: content, total: 1, ..Default::default() }
            }
            PatchFileOp::Delete(rel, hunks) => {
                let path = resolve(&rel)?;
                let (raw, file_id, perms) = read_regular_file(&path, &rel, false).map_err(|e| p_err(&rel, e))?.expect("required");
                let old = if hunks.is_empty() {
                    String::from_utf8_lossy(&raw).into_owned()
                } else {
                    let utf8 = String::from_utf8(raw.clone()).map_err(|_| p_err(&rel, "file is not valid UTF-8".into()))?;
                    if !apply_patch_hunks(&rel, &utf8, &hunks, cancel)?.0.is_empty() {
                        return Err(p_err(&rel, "deletion hunks do not match the entire file on disk".into()));
                    }
                    utf8
                };
                PreparedEdit { path, rel, file_id, old_perms: Some(perms), kind: PreparedKind::Delete, existed: true, old, old_bytes: Some(raw), total: 1, ..Default::default() }
            }
            PatchFileOp::Update { path: rel, move_to, hunks } => {
                let path = resolve(&rel)?;
                let (raw, file_id, perms) = read_regular_file(&path, &rel, false).map_err(|e| p_err(&rel, e))?.expect("required");
                let old = String::from_utf8(raw.clone()).map_err(|_| p_err(&rel, "file is not valid UTF-8".into()))?;
                let (total, (new, normalized_any)) = (hunks.len().max(1), apply_patch_hunks(&rel, &old, &hunks, cancel)?);
                let kind = match move_to {
                    Some(dest_rel) => {
                        let dest = resolve(&dest_rel)?;
                        if dest == path { PreparedKind::Edit } else {
                            let (old_bytes, old_perms) = read_regular_file(&dest, &dest_rel, true).map_err(|e| p_err(&dest_rel, e))?
                                .map_or((None, None), |(raw, did, dp)| { move_dest_id = did; (Some(raw), Some(dp)) });
                            PreparedKind::Move(MoveDest { path: dest, rel: dest_rel, old_bytes, old_perms })
                        }
                    }
                    None => PreparedKind::Edit,
                };
                PreparedEdit { path, rel, file_id, old_perms: Some(perms), kind, existed: true, old, old_bytes: Some(raw), new, normalized_any, total, ..Default::default() }
            }
        };
        if !seen_paths.insert(edit.path.clone()) {
            return Err(format!("duplicate path in patch: {}; combine hunks for the same file into one section. Nothing was written.", edit.rel));
        }
        let dest_rel = match &edit.kind {
            PreparedKind::Move(m) => {
                if !seen_paths.insert(m.path.clone()) {
                    return Err(format!("duplicate destination path in patch: {}. Nothing was written.", m.rel));
                }
                m.rel.as_str()
            }
            _ => "",
        };
        for (id, r) in [(edit.file_id, edit.rel.as_str()), (move_dest_id, dest_rel)] {
            if let Some(prev) = id.and_then(|i| seen_ids.insert(i, r.to_string())) {
                return Err(format!("duplicate target in patch: {prev} and {r} refer to the same file. Nothing was written."));
            }
        }
        prepared.push(edit);
    }
    Ok(prepared)
}

/// Validate and prepare all replacements (text, `rev`+`lines`, or full-file `content`) for one file without touching disk.
fn prepare_single_edit(root: &Path, args: &Value, allow_outside_root: bool, cancel: &CancelToken) -> Result<PreparedEdit, String> {
    let rel = file_path_arg(args).ok_or("missing required argument: path")?;
    let stale_rev = |g: &str, a: &str| format!("stale rev {g} for {rel}; current is [rev:{a}]. Re-read the target lines and retry.");
    let given_rev = args["rev"].as_str().map(normalize_rev_arg).filter(|s| !s.is_empty());
    if let Some(content_val) = args.get("content").filter(|v| !v.is_null()) {
        let content = content_val.as_str().ok_or("content must be a string")?;
        if ["old_string", "old", "new_string", "new", "edits", "lines"].iter().any(|k| args.get(*k).is_some_and(|v| !v.is_null())) {
            return Err("cannot combine content with edits, old_string, or lines for the same file".into());
        }
        let path = resolve_write_path(root, rel, false, allow_outside_root)?;
        let (existed, old, old_bytes, file_id, old_perms) = match read_regular_file(&path, rel, true)? {
            Some((raw, id, perms)) => {
                let actual = rev_of_bytes(&raw);
                if let Some(g) = given_rev.filter(|g| g != &actual) { return Err(stale_rev(&g, &actual)); }
                (true, String::from_utf8_lossy(&raw).into_owned(), Some(raw), id, Some(perms))
            }
            None => {
                if given_rev.is_some() { return Err(format!("cannot match rev for nonexistent file {rel}")); }
                (false, String::new(), None, None, None)
            }
        };
        return Ok(PreparedEdit { path, rel: rel.to_string(), file_id, old_perms, kind: PreparedKind::Write, existed, old, old_bytes, new: content.to_string(), total: 1, ..Default::default() });
    }
    let mut list = replacements(args)?;
    let total = list.len();
    let label = |i: usize| if total == 1 { String::new() } else { format!("edit {} of {total}: ", i + 1) };
    let mut noops = Vec::new();
    for (i, op) in list.iter().enumerate() {
        if let Some(old_s) = op.old_string.as_deref() {
            if old_s.is_empty() { return Err(format!("{}old_string is empty; give the exact text to replace, or use write_file to create or replace a whole file", label(i))); }
            if old_s == op.new_string { noops.push(i + 1); }
        }
    }
    if noops.len() == total { return Err(format!("{}old_string and new_string are identical", if total == 1 { "" } else { "in every edit, " })); }
    let path = resolve_write_path(root, rel, false, allow_outside_root)?;
    let (file, meta) = open_regular(&path).map_err(|e| e.message(rel))?;
    let (file_id, old_perms) = meta_id_perms(&meta);
    let old = read_all(file).map_err(|e| NotRegular::Io(e).message(rel))?;
    let actual_rev = rev_of_bytes(old.as_bytes());
    let needs_rev = list.iter().any(|op| op.old_string.is_none());
    match given_rev {
        Some(g) if g != actual_rev => return Err(stale_rev(&g, &actual_rev)),
        None if needs_rev => return Err(format!("line-range edit requires rev for {rel}; current is [rev:{actual_rev}]")),
        _ => {}
    }
    let (crlf, lf) = (old.matches("\r\n").count(), old.matches('\n').count());
    let dominant_eol = if crlf > 0 && crlf * 2 > lf { "\r\n" } else { "\n" };
    if crlf > 0 && crlf == lf {
        for op in &mut list {
            if let Some(old_s) = &mut op.old_string {
                *old_s = to_crlf(old_s);
                op.new_string = to_crlf(&op.new_string);
            }
        }
    }
    let line_spans = list.iter().any(|op| op.lines.is_some() || op.old_string.is_none()).then(|| line_byte_spans(&old));
    let total_lines = line_spans.as_ref().map_or(0, Vec::len);
    let (mut spans, mut normalized_any) = (Vec::<(usize, usize, usize)>::new(), false);
    for (i, op) in list.iter_mut().enumerate() {
        if noops.contains(&(i + 1)) { continue; }
        if op.old_string.is_none() {
            let line_spans = line_spans.as_deref().unwrap();
            let (s, e) = op.lines.expect("validated line-range op");
            if e == 0 {
                if op.new_string.is_empty() { noops.push(i + 1); continue; }
                let pos = if s <= total_lines { line_spans[s - 1].0 } else { old.len() };
                let mut rep = match_dominant_line_endings(&op.new_string, crlf, lf);
                if s > total_lines && !old.is_empty() && !old.ends_with('\n') { rep = format!("{dominant_eol}{rep}"); }
                if !rep.ends_with('\n') && (s <= total_lines || old.is_empty() || old.ends_with('\n')) { rep.push_str(dominant_eol); }
                op.new_string = rep;
                spans.push((pos, pos, i));
            } else {
                if e > total_lines { return Err(format!("{}lines [{s}, {e}] out of range ({rel} has {total_lines} lines)", label(i))); }
                let (span_s, span_e) = (line_spans[s - 1].0, line_spans[e - 1].1);
                let mut rep = match_dominant_line_endings(&op.new_string, crlf, lf);
                if !rep.is_empty() && old[span_s..span_e].ends_with('\n') && !rep.ends_with('\n') { rep.push_str(dominant_eol); }
                if rep == old[span_s..span_e] { noops.push(i + 1); continue; }
                op.new_string = rep;
                spans.push((span_s, span_e, i));
            }
            continue;
        }
        let (old_string, new_string, replace_all) = (op.old_string.as_mut().expect("text op"), &mut op.new_string, op.replace_all);
        if old_string == new_string {
            return Err(format!("{}old_string and new_string differ only in line endings; {rel} uses CRLF throughout and edit_file keeps it, so use write_file to change line endings", label(i)));
        }
        let (scope_start, scope_end, base_line) = match op.lines {
            Some((s, e)) => {
                let line_spans = line_spans.as_deref().unwrap();
                if e == 0 || s > total_lines { return Err(format!("{}lines [{s}, {e}] out of range ({rel} has {total_lines} lines)", label(i))); }
                (line_spans[s - 1].0, line_spans[e.min(total_lines) - 1].1, s - 1)
            }
            None => (0, old.len(), 0),
        };
        let hay = &old[scope_start..scope_end];
        let mixed_endings = crlf > 0 && crlf < lf && old_string.contains('\n');
        let mut it = hay.match_indices(old_string.as_str());
        let first = it.next().map(|(at, _)| at);
        let mut count = usize::from(first.is_some()) + it.count();
        let mut matched_span = (count == 1 && !replace_all).then(|| (scope_start + first.unwrap(), scope_start + first.unwrap() + old_string.len()));
        if count == 0 {
            if let Some((s_old, first_line, delim)) = strip_line_number_prefixes(old_string, None) {
                let sc = hay.matches(s_old.as_str()).count();
                if sc == 1 || (replace_all && sc > 0) {
                    let s_new = strip_line_number_prefixes(new_string, Some((first_line, delim))).map_or_else(|| new_string.clone(), |(s, _, _)| s);
                    if s_old != s_new { (*old_string, *new_string, count) = (s_old, s_new, sc); }
                }
            }
        }
        if count == 0 && !replace_all {
            if let Some((s, e, rep)) = try_lenient_match(hay, old_string, new_string, (crlf, lf), mixed_endings, base_line, &label(i))?.filter(|(s, e, r)| r != &hay[*s..*e]) {
                (*new_string, matched_span, normalized_any, count) = (rep, Some((scope_start + s, scope_start + e)), true, 1);
            }
        }
        if count > 1 && !replace_all {
            let (mut at, mut line, mut nums) = (0usize, base_line + 1, Vec::with_capacity(count.min(8)));
            for (pos, _) in hay.match_indices(old_string.as_str()).take(8) {
                line += hay.as_bytes()[at..pos].iter().filter(|&&b| b == b'\n').count();
                at = pos;
                nums.push(line.to_string());
            }
            let more = if count > 8 { ", ..." } else { "" };
            return Err(format!("{}old_string matches {count} times (at lines {}{more}); provide a longer unique string or set replace_all to true", label(i), nums.join(", ")));
        }
        if count == 0 {
            let deadline = Instant::now() + DIFF_BUDGET;
            let anchored = (!mixed_endings).then(|| anchored_hint(&old, old_string, deadline, cancel)).flatten();
            let mut hint = match anchored {
                Some(h) if !cancel.is_cancelled() => h,
                None if !cancel.is_cancelled() => closest_line_hint_until(&old, old_string, deadline, cancel),
                _ => return Err("tool cancelled by user".into()),
            };
            if cancel.is_cancelled() { return Err("tool cancelled by user".into()); }
            if mixed_endings {
                hint.push_str(&format!(" Note: {rel} mixes CRLF and LF line endings, which read_file does not show, so a multi-line old_string must match each line ending exactly; edit one line at a time or rewrite the file with write_file."));
            }
            if total > 1 { hint.push_str(" Each edit matches the file as it was before this call; nothing was written."); }
            return Err(format!("{}{hint}", label(i)));
        }
        if let Some((s, e)) = matched_span {
            spans.push((s, e, i));
        } else {
            spans.extend(hay.match_indices(old_string.as_str()).take(if replace_all { usize::MAX } else { 1 }).map(|(at, _)| (scope_start + at, scope_start + at + old_string.len(), i)));
        }
    }
    if noops.len() == total {
        return Err(format!("{}old_string and new_string are identical", if total == 1 { "" } else { "in every edit, " }));
    }
    spans.sort_unstable_by_key(|&(s, e, idx)| (s, e, idx));
    if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
        let (a, b) = (w[0].2.min(w[1].2) + 1, w[0].2.max(w[1].2) + 1);
        let what = if a == b { format!("matches of edit {a}") } else { format!("edits {a} and {b}") };
        return Err(format!("{what} overlap in {rel}; merge them into one edit. Nothing was written."));
    }
    let (mut new, mut at) = (String::with_capacity(old.len()), 0);
    for (start, end, i) in spans {
        new.push_str(&old[at..start]);
        new.push_str(&list[i].new_string);
        at = end;
    }
    new.push_str(&old[at..]);
    Ok(PreparedEdit {
        path,
        rel: rel.to_string(),
        file_id,
        old_perms: Some(old_perms),
        kind: PreparedKind::Edit,
        existed: true,
        old,
        old_bytes: None,
        new,
        normalized_any,
        noops,
        total,
    })
}
fn ensure_parent_dir_for_write(root: &Path, path: &Path, allow_outside_root: bool) -> Result<Vec<PathBuf>, String> {
    let Some(parent) = path.parent().filter(|p| !p.exists()) else { return Ok(Vec::new()) };
    let missing: Vec<PathBuf> = std::iter::successors(Some(parent), |p| p.parent().filter(|q| q != p)).take_while(|p| !p.exists()).map(Path::to_path_buf).collect();
    std::fs::create_dir_all(parent).map_err(|e| format!("cannot create directories: {e}"))?;
    if !allow_outside_root {
        let parent_canon = parent.canonicalize().map_err(|e| format!("cannot resolve path: {e}"))?;
        let root_canon = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
        if !parent_canon.starts_with(&root_canon) && !scoped_temp_roots().iter().any(|d| parent_canon.starts_with(d)) {
            for dir in &missing { let _ = std::fs::remove_dir(dir); }
            return Err(format!("path escapes the project root: {}", path.display()));
        }
    }
    Ok(missing)
}
fn format_prepared_edit(root: &Path, edit: &PreparedEdit) -> ToolOutcome {
    let mut outcome = match &edit.kind {
        PreparedKind::Edit => changed_file("edited", root, &edit.path, &edit.old, &edit.new),
        PreparedKind::Write => changed_file("wrote", root, &edit.path, &edit.old, &edit.new),
        PreparedKind::Delete => {
            let rel = rel_display(root, &edit.path);
            let (diff, _, _) = diff_strings(&rel, &edit.old, "", false);
            ToolOutcome {
                ok: true,
                output: format!("deleted {rel} (+0 −{})", diff.removed),
                diff: Some(diff),
                ..Default::default()
            }
        }
        PreparedKind::Move(m) => {
            let old_rel = rel_display(root, &edit.path);
            let mut moved = changed_file("moved", root, &m.path, &edit.old, &edit.new);
            if let Some(rest) = moved.output.strip_prefix("moved ") {
                moved.output = format!("moved {old_rel} -> {rest}");
            }
            moved
        }
    };
    if edit.normalized_any {
        const NOTE: &str = " (matched after normalizing whitespace/CRLF)";
        let first_nl = outcome.output.find('\n').unwrap_or(outcome.output.len());
        let pos = outcome.output[..first_nl].find(" · counts are an upper bound").unwrap_or(first_nl);
        outcome.output.insert_str(pos, NOTE);
    }
    if !edit.noops.is_empty() {
        let n: Vec<String> = edit.noops.iter().map(usize::to_string).collect();
        let (s, joined) = (if n.len() == 1 { "" } else { "s" }, n.join(", "));
        outcome.output.push_str(&format!("\nedit{s} {joined} of {} changed nothing (old_string and new_string are identical); the others were applied", edit.total));
    }
    outcome
}
fn set_perms(path: &Path, perms: Option<&std::fs::Permissions>) -> bool {
    perms.is_none_or(|p| std::fs::set_permissions(path, p.clone()).is_ok())
}
fn unprotect(path: &Path) {
    let Some(m) = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()) else { return };
    #[cfg(unix)]
    let p = std::os::unix::fs::PermissionsExt::from_mode(std::os::unix::fs::PermissionsExt::mode(&m.permissions()) | 0o200);
    #[cfg(not(unix))]
    let p = { let mut p = m.permissions(); p.set_readonly(false); p };
    let _ = std::fs::set_permissions(path, p);
}
fn restore_regular(path: &Path, rel: &str, bytes: &[u8], perms: Option<&std::fs::Permissions>) -> bool {
    unprotect(path);
    write_regular(path, rel, bytes).is_ok() && set_perms(path, perms)
}
fn restore_move_dest(m: &MoveDest) -> bool {
    match m.old_bytes.as_deref() {
        Some(b) => restore_regular(&m.path, &m.rel, b, m.old_perms.as_ref()),
        None => {
            #[cfg(not(unix))]
            unprotect(&m.path);
            std::fs::remove_file(&m.path).is_ok()
        }
    }
}
fn apply_prepared_edit(root: &Path, edit: &PreparedEdit, allow_outside_root: bool) -> Result<Vec<PathBuf>, String> {
    let write_to = |path: &Path, rel: &str| -> Result<Vec<PathBuf>, String> {
        let dirs = ensure_parent_dir_for_write(root, path, allow_outside_root)?;
        if let Err(e) = write_regular(path, rel, edit.new.as_bytes()) {
            for dir in &dirs { let _ = std::fs::remove_dir(dir); }
            return Err(e);
        }
        Ok(dirs)
    };
    match &edit.kind {
        PreparedKind::Edit => write_regular(&edit.path, &edit.rel, edit.new.as_bytes()).map(|()| Vec::new()),
        PreparedKind::Write => write_to(&edit.path, &edit.rel),
        PreparedKind::Delete => std::fs::remove_file(&edit.path).map(|()| Vec::new()).map_err(|e| format!("cannot delete {}: {e}", edit.rel)),
        PreparedKind::Move(m) => {
            let dirs = write_to(&m.path, &m.rel)?;
            let step = if !set_perms(&m.path, edit.old_perms.as_ref()) {
                Err(format!("cannot preserve permissions on {}", m.rel))
            } else {
                std::fs::remove_file(&edit.path)
                    .map_err(|e| format!("cannot remove {} after moving to {}: {e}", edit.rel, m.rel))
            };
            if let Err(e) = step {
                let restored = restore_move_dest(m);
                for dir in &dirs { let _ = std::fs::remove_dir(dir); }
                return Err(if restored { e } else { format!("{e}; rollback failed for: {}", m.rel) });
            }
            Ok(dirs)
        }
    }
}
fn commit_prepared_edits(root: &Path, prepared: Vec<PreparedEdit>, allow_outside_root: bool) -> Result<ToolOutcome, String> {
    let snap_for = |e: &PreparedEdit| {
        let prev = || Some(sha256_bytes(e.old_bytes.as_deref().unwrap_or(e.old.as_bytes())));
        match &e.kind {
            PreparedKind::Write => make_mutation_snapshot(e.path.clone(), &e.new, true, None),
            PreparedKind::Edit if !e.normalized_any => make_mutation_snapshot(e.path.clone(), &e.new, false, prev()),
            PreparedKind::Move(m) if !e.normalized_any => make_mutation_snapshot(m.path.clone(), &e.new, false, prev()),
            _ => None,
        }
    };
    if prepared.len() == 1 {
        let edit = &prepared[0];
        apply_prepared_edit(root, edit, allow_outside_root)?;
        let mut out = format_prepared_edit(root, edit);
        out.read_snapshots.extend(snap_for(edit));
        return Ok(out);
    }
    let mut created_dirs: Vec<Vec<PathBuf>> = Vec::with_capacity(prepared.len());
    for (written, edit) in prepared.iter().enumerate() {
        match apply_prepared_edit(root, edit, allow_outside_root) {
            Ok(dirs) => created_dirs.push(dirs),
            Err(e) => return Err(rollback_prepared_edits(&prepared[..written], &created_dirs, e)),
        }
    }
    let (mut lines, mut combined_diff, mut total_added, mut total_removed, mut snaps) = (Vec::with_capacity(prepared.len()), String::new(), 0, 0, Vec::with_capacity(prepared.len()));
    for edit in &prepared {
        let single = format_prepared_edit(root, edit);
        lines.push(single.output);
        snaps.extend(snap_for(edit));
        if let Some(d) = single.diff {
            (total_added, total_removed) = (total_added + d.added, total_removed + d.removed);
            if combined_diff.len() < 40_000 {
                if !combined_diff.is_empty() && !combined_diff.ends_with('\n') { combined_diff.push('\n'); }
                combined_diff.push_str(&d.diff);
            }
        }
    }
    Ok(ToolOutcome {
        ok: true,
        output: lines.join("\n"),
        diff: Some(DiffInfo { path: format!("{} files", prepared.len()), diff: truncate(&combined_diff, 40_000), added: total_added, removed: total_removed }),
        read_snapshots: snaps,
        ..Default::default()
    })
}

/// Replace exact non-overlapping text, create/overwrite files, or apply unified/Codex
/// patches atomically (pre-validating every file before touching disk).
#[cfg(test)]
fn edit_file(root: &Path, args: &Value, cancel: &CancelToken) -> ToolOutcome {
    edit_file_with_policy(root, args, false, cancel)
}
fn edit_file_with_policy(root: &Path, args: &Value, allow_outside_root: bool, cancel: &CancelToken) -> ToolOutcome {
    edit_file_inner(root, args, allow_outside_root, cancel).unwrap_or_else(ToolOutcome::err)
}
fn edit_file_inner(root: &Path, args: &Value, allow_outside_root: bool, cancel: &CancelToken) -> Result<ToolOutcome, String> {
    if let Some(patch_val) = args.get("patch").filter(|v| !v.is_null()) {
        let Some(patch_text) = patch_val.as_str() else {
            return Err("patch must be a string".into());
        };
        if ["files", "edits", "old_string", "old", "new_string", "new", "lines", "content"]
            .iter()
            .any(|k| args.get(*k).is_some_and(|v| !v.is_null()))
        {
            return Err("cannot combine patch with files, edits, old_string, lines, or content".into());
        }
        let prepared = prepare_patch_edits(root, patch_text, file_path_arg(args), allow_outside_root, cancel)?;
        return commit_prepared_edits(root, prepared, allow_outside_root);
    }
    let entries = parse_edit_file_entries(args)?;
    if entries.len() == 1 {
        let edit = prepare_single_edit(root, &entries[0], allow_outside_root, cancel)?;
        return commit_prepared_edits(root, vec![edit], allow_outside_root);
    }
    let mut prepared = Vec::with_capacity(entries.len());
    let mut seen_paths = HashSet::with_capacity(entries.len());
    let mut seen_ids: HashMap<(u64, u64), String> = HashMap::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let edit = prepare_single_edit(root, entry, allow_outside_root, cancel).map_err(|e| {
            let rel = file_path_arg(entry).unwrap_or("?");
            let suffix = if e.to_ascii_lowercase().contains("nothing was written") { "" } else { " Nothing was written." };
            format!("files[{idx}] ({rel}): {e}{suffix}")
        })?;
        if !seen_paths.insert(edit.path.clone()) {
            return Err(format!("duplicate path in files: {}; combine edits for the same file into one entry. Nothing was written.", edit.rel));
        }
        if let Some(id) = edit.file_id {
            if let Some(prev_rel) = seen_ids.insert(id, edit.rel.clone()) {
                return Err(format!("duplicate target in files: {prev_rel} and {} refer to the same file; combine edits for the same file into one entry. Nothing was written.", edit.rel));
            }
        }
        prepared.push(edit);
    }
    commit_prepared_edits(root, prepared, allow_outside_root)
}
fn rollback_prepared_edits(written: &[PreparedEdit], created_dirs: &[Vec<PathBuf>], err: String) -> String {
    let mut failed: Vec<&str> = Vec::new();
    for (p, dirs) in written.iter().zip(created_dirs).rev() {
        let bytes = p.old_bytes.as_deref().unwrap_or(p.old.as_bytes());
        let restored = match &p.kind {
            PreparedKind::Move(m) => {
                let s = restore_regular(&p.path, &p.rel, bytes, p.old_perms.as_ref());
                restore_move_dest(m) && s
            }
            _ if p.existed => restore_regular(&p.path, &p.rel, bytes, p.old_perms.as_ref()),
            _ => std::fs::remove_file(&p.path).is_ok(),
        };
        for dir in dirs { let _ = std::fs::remove_dir(dir); }
        if !restored { failed.push(p.rel.as_str()); }
    }
    if failed.is_empty() { format!("{err}. Earlier files in this batch were restored.") }
    else { format!("{err}; rollback failed for: {}", failed.join(", ")) }
}

/// Strip uniform consecutive line-number prefixes (`12 `, `12: `, `12| `) from
/// non-empty lines, returning `(stripped, first_line, delim)` when valid.
fn strip_line_number_prefixes(text: &str, expected: Option<(usize, &str)>) -> Option<(String, usize, &'static str)> {
    const DELIMS: [&str; 6] = [": ", "| ", " ", "\t", ":", "|"];
    let (mut out, mut first_num, mut prev_num, mut delim) = (String::with_capacity(text.len()), None, None::<usize>, None::<&'static str>);
    for chunk in text.split_inclusive('\n') {
        let (line, end) = split_line_ending(chunk);
        if line.is_empty() { out.push_str(end); continue; }
        let trimmed = line.trim_start_matches(' ');
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=6).contains(&digits) { return None; }
        let (num, rest) = (trimmed[..digits].parse::<usize>().ok()?, &trimmed[digits..]);
        let (d, body) = if let Some(d) = delim {
            (d, rest.strip_prefix(d)?)
        } else if let Some((_, want)) = expected {
            let &d = DELIMS.iter().find(|&&c| c == want)?;
            (d, rest.strip_prefix(d)?)
        } else {
            DELIMS.iter().find_map(|&d| rest.strip_prefix(d).map(|b| (d, b)))?
        };
        if expected.is_some_and(|(wf, _)| first_num.is_none() && num != wf) || prev_num.is_some_and(|p| num != p.saturating_add(1)) {
            return None;
        }
        first_num.get_or_insert(num);
        (prev_num, delim) = (Some(num), Some(d));
        out.push_str(body);
        out.push_str(end);
    }
    let (first, d) = (first_num?, delim?);
    (expected.is_some() || !out.is_empty()).then_some((out, first, d))
}

/// Shared glob/grep walker: searches hidden paths, skips `.git`, and outside a
/// repo scopes `.gitignore` rules to `root_canon` via `ProjectGitignores`.
fn project_walker(root_canon: &Path, walk_root: &Path) -> ignore::WalkBuilder {
    // The markers the walker itself checks, on the canonical ancestors.
    let canon = walk_root.canonicalize().unwrap_or_else(|_| walk_root.to_path_buf());
    let in_repository = canon.ancestors().any(|dir| dir.join(".git").exists() || dir.join(".jj").exists());
    let gitignores = (!in_repository).then(|| ProjectGitignores {
        root: root_canon.to_path_buf(),
        walk_root: walk_root.to_path_buf(),
        canon,
        dirs: Default::default(),
    });
    let mut walker = ignore::WalkBuilder::new(walk_root);
    walker
        .hidden(false)
        .filter_entry(move |e| {
            e.file_name() != std::ffi::OsStr::new(".git") && !gitignores.as_ref().is_some_and(|g| g.drops(e))
        })
        .git_ignore(in_repository)
        .git_exclude(in_repository)
        .git_global(in_repository)
        .max_depth(Some(24));
    walker
}

/// Project-scoped `.gitignore` rules applied outside a git repository.
/// Nearest rule wins, while `.ignore` whitelists already accepted by the walker
/// outrank any `.gitignore` entry.
struct ProjectGitignores {
    /// The project's canonical root; no .gitignore above it applies.
    root: PathBuf,
    /// The walk root as the walker reports its entries.
    walk_root: PathBuf,
    /// The walk root, canonical.
    canon: PathBuf,
    /// Each directory's rules by canonical path, read once per walk: every
    /// entry asks about every directory above it.
    dirs: std::sync::RwLock<HashMap<PathBuf, Arc<DirRules>>>,
}

/// One directory's ignore files, and its parent's.
struct DirRules {
    dir: PathBuf,
    /// Empty above the project's root.
    gitignore: Gitignore,
    has_gitignore: bool,
    /// Read only once a .gitignore drops an entry below it.
    ignore: OnceLock<Gitignore>,
    parent: Option<Arc<DirRules>>,
}

impl ProjectGitignores {
    /// Whether the project's .gitignore files drop `entry`.
    fn drops(&self, entry: &ignore::DirEntry) -> bool {
        // Canonical, like the directories the rules are rooted at, as the
        // walker's own paths already are when it starts from a canonical root.
        let path: std::borrow::Cow<Path> = if self.walk_root == self.canon {
            entry.path().into()
        } else {
            self.canon.join(entry.path().strip_prefix(&self.walk_root).unwrap_or(entry.path())).into()
        };
        let Some(dir) = path.parent() else {
            return false;
        };
        let rules = self.rules(dir);
        if !rules.has_gitignore {
            return false;
        }
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        let chain = || std::iter::successors(Some(&*rules), |d| d.parent.as_deref());
        // A .ignore that whitelists the entry outranks every .gitignore.
        let whitelisted = || {
            let verdict = |d: &DirRules| {
                ignore_verdict(d.ignore.get_or_init(|| read_rules(&d.dir, ".ignore")), &path, is_dir)
            };
            chain().find_map(verdict) == Some(false)
        };
        chain().find_map(|d| (!d.gitignore.is_empty()).then(|| ignore_verdict(&d.gitignore, &path, is_dir)).flatten()) == Some(true)
            && !whitelisted()
    }
    fn rules(&self, dir: &Path) -> Arc<DirRules> {
        if let Some(rules) = self.dirs.read().unwrap().get(dir) { return rules.clone(); }
        let gitignore = if dir.starts_with(&self.root) { read_rules(dir, ".gitignore") } else { Gitignore::empty() };
        let parent = dir.parent().map(|p| self.rules(p));
        let has_gitignore = !gitignore.is_empty() || parent.as_ref().is_some_and(|p| p.has_gitignore);
        let rules = Arc::new(DirRules { dir: dir.to_path_buf(), gitignore, has_gitignore, ignore: OnceLock::new(), parent });
        self.dirs.write().unwrap().entry(dir.to_path_buf()).or_insert(rules).clone()
    }
}
fn read_rules(dir: &Path, name: &str) -> Gitignore { Gitignore::new(dir.join(name)).0 }
fn ignore_verdict(rules: &Gitignore, path: &Path, is_dir: bool) -> Option<bool> {
    let m = rules.matched(path, is_dir);
    (!m.is_none()).then(|| m.is_ignore())
}
fn glob_walk_root(root: &Path, pattern: &str) -> PathBuf {
    let lit = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    let Some(i) = pattern[..lit].rfind('/') else { return root.to_path_buf() };
    let p = Path::new(&pattern[..i]);
    if !p.is_absolute() && p.components().all(|c| matches!(c, std::path::Component::Normal(_))) { root.join(p) } else { root.to_path_buf() }
}
fn touches_git(rel: &Path) -> bool { rel.components().any(|c| c.as_os_str() == std::ffi::OsStr::new(".git")) }
fn link_stays_in_root(entry: &ignore::DirEntry, root_canon: &Path) -> bool {
    !entry.path_is_symlink() || entry.path().canonicalize().is_ok_and(|p| p.starts_with(root_canon))
}
pub(crate) fn normalize_pattern(mut p: &str) -> &str {
    loop {
        let t = p.trim_start_matches('/').trim_start_matches("./");
        if t == p { return t; }
        p = t;
    }
}
fn entry_is_file(entry: &ignore::DirEntry) -> bool {
    entry.file_type().map_or_else(|| entry.path().is_file(), |ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()))
}
fn walk_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).min(6)
}
fn glob_tool(root: &Path, args: &Value) -> ToolOutcome {
    let Some(pattern) = args["pattern"].as_str() else { return ToolOutcome::err("missing required argument: pattern"); };
    let pattern = normalize_pattern(pattern);
    if pattern.is_empty() { return ToolOutcome::err("empty glob pattern; give a pattern like \"**/*.rs\""); }
    let matcher = match globset::GlobBuilder::new(pattern).literal_separator(false).build() {
        Ok(g) => g.compile_matcher(), Err(e) => return ToolOutcome::err(format!("invalid glob: {e}")),
    };
    let root_canon = match root.canonicalize() { Ok(p) => p, Err(e) => return ToolOutcome::err(format!("cannot resolve project root: {e}")) };
    let sub = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty() && *s != ".");
    let base_root = match sub {
        Some(s) => match resolve(root, s) { Ok(p) => p, Err(e) => return ToolOutcome::err(e) },
        None => root.to_path_buf(),
    };
    if base_root.strip_prefix(&root_canon).map(touches_git).unwrap_or(false) { return ToolOutcome::err(".git is excluded from search"); }
    if let Some(p) = sub.filter(|_| !base_root.is_dir()) { return ToolOutcome::err(format!("not a directory: {p}")); }
    let walk_root = glob_walk_root(&base_root, pattern);
    if walk_root != base_root {
        let canon = walk_root.canonicalize().ok();
        if canon.as_ref().is_some_and(|c| !c.starts_with(&root_canon)) { return ToolOutcome::err(format!("path escapes the project root: {pattern}")); }
        if walk_root.strip_prefix(&base_root).map(touches_git).unwrap_or(true) || canon.as_deref().and_then(|c| c.strip_prefix(&root_canon).ok()).is_some_and(touches_git) {
            return ToolOutcome::err(".git is excluded from search");
        }
    }
    let hits = Mutex::new(Vec::new());
    project_walker(&root_canon, &walk_root).threads(walk_threads()).build_parallel().run(|| {
        let (matcher, base_root, root_canon, hits) = (&matcher, &base_root, &root_canon, &hits);
        Box::new(move |entry| {
            use ignore::WalkState::Continue;
            let Ok(entry) = entry else { return Continue };
            if !entry_is_file(&entry) { return Continue; }
            let path = entry.path();
            let rel_path = path.strip_prefix(base_root).unwrap_or(path);
            if !matcher.is_match(rel_path) || !link_stays_in_root(&entry, root_canon) { return Continue; }
            let mtime = entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let shown = if sub.is_some() { rel_display(root_canon, path) } else { rel_path.to_string_lossy().into_owned() };
            hits.lock().unwrap().push((mtime, shown));
            Continue
        })
    });
    let mut hits = hits.into_inner().unwrap();
    if hits.len() > MAX_RESULTS { hits.select_nth_unstable_by_key(MAX_RESULTS, |h| std::cmp::Reverse(h.0)); }
    let keep = hits.len().min(MAX_RESULTS);
    hits[..keep].sort_by_key(|h| std::cmp::Reverse(h.0));
    let total = hits.len();
    let listed: Vec<String> = hits.into_iter().take(MAX_RESULTS).map(|(_, p)| p).collect();
    if listed.is_empty() { return ToolOutcome::ok("no files matched".into()); }
    let mut out = listed.join("\n");
    if total > MAX_RESULTS { out.push_str(&format!("\n… {} more matches not shown", total - MAX_RESULTS)); }
    ToolOutcome::ok(out)
}

struct GrepHit { before: Vec<(usize, String)>, line: String, after: Vec<(usize, String)> }
fn collect_file_hits(text: &str, re: &regex::Regex, context: usize) -> (usize, Vec<(usize, GrepHit)>) {
    let (mut file_found, mut hits) = (0usize, Vec::<(usize, GrepHit)>::new());
    if context == 0 {
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                file_found += 1;
                if hits.len() < MAX_GREP_RESULTS { hits.push((i + 1, GrepHit { before: Vec::new(), line: truncate(line.trim(), 300), after: Vec::new() })); }
            }
        }
        return (file_found, hits);
    }
    let mut ring: std::collections::VecDeque<(usize, &str)> = std::collections::VecDeque::with_capacity(context);
    for (i, line) in text.lines().enumerate() {
        let line_no = i + 1;
        for (hit_ln, hit) in hits.iter_mut().rev() {
            if *hit_ln + context < line_no { break; }
            hit.after.push((line_no, truncate(line.trim(), 300)));
        }
        if re.is_match(line) {
            file_found += 1;
            if hits.len() < MAX_GREP_RESULTS {
                let before = ring.iter().map(|&(ln, l)| (ln, truncate(l.trim(), 300))).collect();
                hits.push((line_no, GrepHit { before, line: truncate(line.trim(), 300), after: Vec::new() }));
            }
        }
        if hits.len() < MAX_GREP_RESULTS {
            if ring.len() == context { ring.pop_front(); }
            ring.push_back((line_no, line));
        }
    }
    (file_found, hits)
}
type GrepByFile = BTreeMap<String, (PathBuf, usize, Vec<(usize, GrepHit)>)>;

/// Auto-expand sparse grep hits (`<= 5` matches across `<= 3` files) to their enclosing
/// structural block (`<= 35` lines/hit), emitting `[rev:xxxx]` and returning `ReadSnapshot`s.
fn render_sparse_block_grep(
    root: &Path,
    file_hits_map: &GrepByFile,
    context: usize,
) -> Option<(String, Vec<ReadSnapshot>)> {
    let (mut out, mut snapshots) = (String::new(), Vec::with_capacity(file_hits_map.len()));
    for (rel, (path, _, file_hits)) in file_hits_map {
        let text = std::fs::read_to_string(path).ok()?;
        let all_lines: Vec<&str> = text.lines().collect();
        let total = all_lines.len();
        if total == 0 { continue; }
        let (stamp, symbols) = (sha256_bytes(text.as_bytes()), scan_structural_symbols(&all_lines));
        let match_set: HashSet<usize> = file_hits.iter().map(|(ln, _)| *ln).collect();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for &(ln, _) in file_hits {
            let (mut s, mut e) = match symbols.iter().filter(|sym| sym.start <= ln && ln <= sym.end).min_by_key(|sym| sym.end - sym.start) {
                Some(sym) if sym.end - sym.start < GREP_BLOCK_MAX_LINES => (sym.start, sym.end),
                Some(sym) if ln - sym.start < GREP_BLOCK_MAX_LINES => (sym.start, (sym.start + GREP_BLOCK_MAX_LINES - 1).min(sym.end)),
                Some(sym) => { let lo = ln.saturating_sub(GREP_BLOCK_MAX_LINES / 2).max(sym.start); (lo, (lo + GREP_BLOCK_MAX_LINES - 1).min(sym.end)) }
                None => (ln.saturating_sub(context).max(1), (ln + context).min(total)),
            };
            if context > 0 {
                (s, e) = (s.min(ln.saturating_sub(context).max(1)), e.max((ln + context).min(total)));
                if e - s + 1 > GREP_BLOCK_MAX_LINES { s = ln.saturating_sub(GREP_BLOCK_MAX_LINES / 2).max(1); e = (s + GREP_BLOCK_MAX_LINES - 1).min(total); }
            }
            merge_interval(&mut spans, s, e);
        }
        let (mut file_buf, mut shown_spans) = (format!("{rel} [rev:{}]:\n", rev_tag(&stamp)), Vec::new());
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if idx > 0 { file_buf.push_str("--\n"); }
            for ln in s..=e {
                let (raw, sep) = (all_lines[ln - 1], if match_set.contains(&ln) { ':' } else { '-' });
                let line = if raw.len() > MAX_LINE_CHARS {
                    let cut = floor_char_boundary(raw, MAX_LINE_CHARS);
                    format!("{ln}{sep} {}… [line clipped; {} more bytes]\n", &raw[..cut], raw.len() - cut)
                } else {
                    format!("{ln}{sep} {raw}\n")
                };
                if out.len() + file_buf.len() + line.len() > MAX_GREP_BYTES { return None; }
                file_buf.push_str(&line);
            }
            shown_spans.push((s, e));
        }
        out.push_str(&file_buf);
        let hit_eof = covering_interval(&shown_spans, 1, total).is_some();
        snapshots.push(ReadSnapshot {
            path: path.canonicalize().unwrap_or_else(|_| root.join(rel)),
            stamp, lines: bounded_cache_lines(&all_lines, text.len()), shown_spans, total_lines: total,
            hit_eof, is_ranged: true, is_explicit_window: true, ..Default::default()
        });
    }
    Some((out, snapshots))
}
fn insert_top_n<V>(map: &mut BTreeMap<String, V>, cap: usize, key: String, val: V) {
    if map.len() < cap { map.insert(key, val); }
    else if map.last_key_value().is_some_and(|(last, _)| &key < last) { map.pop_last(); map.insert(key, val); }
}
fn grep_overflow_rollup(summary: &BTreeMap<String, usize>, shown: &HashSet<&str>, total_files: usize, cap: usize) -> String {
    let unshown_total = total_files.saturating_sub(shown.len());
    let mut unshown: Vec<_> = summary.iter().filter(|(r, _)| !shown.contains(r.as_str())).map(|(r, &n)| (r.as_str(), n)).collect();
    if unshown_total == 0 || unshown.is_empty() || cap < 96 { return String::new(); }
    unshown.sort_by_key(|&(r, n)| (std::cmp::Reverse(n), r));
    let (mut out, pl) = (String::new(), |n| if n == 1 { "" } else { "s" });
    let (unit, rows): (&str, Vec<String>) = if unshown_total <= 30 {
        out.push_str(&format!("--- {unshown_total} more matching file{} ---\n", pl(unshown_total)));
        ("files", unshown.iter().map(|(r, n)| format!("{r} ({n})\n")).collect())
    } else {
        let mut groups = BTreeMap::<String, (usize, usize)>::new();
        for &(rel, n) in &unshown {
            let d = rel.rsplit_once('/').map_or(".", |(d, _)| d);
            let k = format!("{}/", d.match_indices('/').nth(1).map_or(d, |(i, _)| &d[..i]));
            let e = groups.entry(k).or_default();
            (e.0, e.1) = (e.0 + 1, e.1 + n);
        }
        let mut dirs: Vec<_> = groups.into_iter().collect();
        dirs.sort_by(|a, b| (b.1.1, b.1.0, &a.0).cmp(&(a.1.1, a.1.0, &b.0)));
        let idx = if total_files > 500 { format!(" (first {} indexed)", unshown.len()) } else { String::new() };
        out.push_str(&format!("--- {unshown_total} more matching files{idx} by dir ---\n"));
        let rows = dirs.into_iter().map(|(d, (f, h))| format!("{d} ({f} file{}, {h} hit{})\n", pl(f), pl(h))).collect();
        ("dirs", rows)
    };
    let mut n = 0;
    for row in &rows {
        if out.len() + row.len() + 24 > cap { break; }
        out.push_str(row);
        n += 1;
    }
    if n < rows.len() { out.push_str(&format!("(+{} more {unit})\n", rows.len() - n)); }
    else if unshown_total > 30 && out.len() + 48 < cap {
        let mut top = String::from("top files: ");
        for (i, &(r, c)) in unshown.iter().take(10).enumerate() {
            let item = format!("{}{r} ({c})", if i == 0 { "" } else { ", " });
            if out.len() + top.len() + item.len() + 1 > cap { break; }
            top.push_str(&item);
        }
        if top.len() > 11 { out.push_str(&format!("{top}\n")); }
    }
    out
}
fn grep_tool(root: &Path, args: &Value) -> ToolOutcome {
    let Some(pattern) = args["pattern"].as_str() else { return ToolOutcome::err("missing required argument: pattern"); };
    let re = match regex::RegexBuilder::new(pattern).size_limit(1 << 20).build() {
        Ok(r) => r, Err(e) => return ToolOutcome::err(format!("invalid regex: {e}")),
    };
    let simple = !pattern.contains("\\A") && !pattern.contains("\\z") && !pattern.contains("(?");
    let ml_pf = (simple && (pattern.contains('^') || pattern.contains('$')))
        .then(|| regex::RegexBuilder::new(pattern).multi_line(true).crlf(true).size_limit(1 << 20).build().ok())
        .flatten();
    let pf = ml_pf.as_ref().or(simple.then_some(&re));
    let search_root = match resolve(root, args["path"].as_str().unwrap_or(".")) { Ok(p) => p, Err(e) => return ToolOutcome::err(e) };
    let root_canon = match root.canonicalize() { Ok(p) => p, Err(e) => return ToolOutcome::err(format!("cannot resolve project root: {e}")) };
    if search_root.strip_prefix(&root_canon).map(touches_git).unwrap_or(false) { return ToolOutcome::err(".git is excluded from search"); }
    let file_matcher = match args["glob"].as_str() {
        Some(g) => {
            let g = normalize_pattern(g);
            if g.is_empty() { return ToolOutcome::err("empty glob filter; give a pattern like \"*.rs\""); }
            match globset::Glob::new(g) { Ok(m) => Some(m.compile_matcher()), Err(e) => return ToolOutcome::err(format!("invalid glob: {e}")) }
        }
        None => None,
    };
    let context = arg(args, "context", Value::as_u64).unwrap_or(0).min(MAX_GREP_CONTEXT as u64) as usize;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let kept_state = Mutex::new((GrepByFile::new(), BTreeMap::<String, usize>::new()));
    let counts: [AtomicUsize; 5] = Default::default(); // [found, files, too_large, not_text, unreadable]
    project_walker(&root_canon, &search_root).threads(walk_threads()).build_parallel().run(|| {
        let mut buf = Vec::<u8>::with_capacity(65_536);
        let (re, root_canon, fm, ks, c) = (&re, &root_canon, &file_matcher, &kept_state, &counts);
        Box::new(move |entry| {
            use ignore::WalkState::Continue;
            use std::io::Read as _;
            let Ok(entry) = entry else { return Continue };
            if !entry_is_file(&entry) { return Continue; }
            let path = entry.path();
            if fm.as_ref().is_some_and(|m| !path.file_name().is_some_and(|n| m.is_match(n.as_ref() as &Path)) && !m.is_match(path.strip_prefix(root_canon).unwrap_or(path))) {
                return Continue;
            }
            if !link_stays_in_root(&entry, root_canon) { return Continue; }
            let Ok((file, meta)) = std::fs::File::open(path).and_then(|f| Ok((f.metadata()?, f))).map(|(m, f)| (f, m)) else { c[4].fetch_add(1, Relaxed); return Continue; };
            if meta.len() > MAX_FILE_BYTES { c[2].fetch_add(1, Relaxed); return Continue; }
            buf.clear();
            buf.reserve(meta.len() as usize);
            if file.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf).is_err() { c[4].fetch_add(1, Relaxed); return Continue; }
            if buf.len() as u64 > MAX_FILE_BYTES { c[2].fetch_add(1, Relaxed); return Continue; }
            let Ok(text) = std::str::from_utf8(&buf) else { c[3].fetch_add(1, Relaxed); return Continue; };
            if pf.is_some_and(|r| !r.is_match(text)) { return Continue; }
            let (file_found, mut file_hits) = collect_file_hits(text, re, context);
            if file_found > 0 {
                let rel = rel_display(root_canon, path);
                c[0].fetch_add(file_found, Relaxed);
                c[1].fetch_add(1, Relaxed);
                let (kept, summary) = &mut *ks.lock().unwrap();
                insert_top_n(summary, 500, rel.clone(), file_found);
                if !kept.is_empty() {
                    if kept.len() == 1 { if let Some((_, _, ex)) = kept.values_mut().next() { ex.truncate(MAX_GREP_PER_FILE); } }
                    file_hits.truncate(MAX_GREP_PER_FILE);
                }
                insert_top_n(kept, MAX_GREP_RESULTS, rel, (path.to_path_buf(), file_found, file_hits));
            }
            Continue
        })
    });
    let [found, files, too_large, not_text, unreadable] = counts.map(AtomicUsize::into_inner);
    let skipped = skipped_note(too_large, not_text, unreadable);
    let (file_hits_map, summary) = kept_state.into_inner().unwrap();
    if file_hits_map.is_empty() {
        return ToolOutcome::ok(skipped.map_or_else(|| "no matches".into(), |n| format!("no matches\n{n}")));
    }
    let add_skip = |out: &mut String| if let Some(n) = &skipped { out.push_str(n); out.push('\n'); };
    if arg(args, "files_only", Value::as_bool).unwrap_or(false) {
        let (mut out, mut shown) = (String::new(), 0usize);
        for (rel, n) in &summary {
            let line = format!("{rel} ({n})\n");
            if shown > 0 && out.len() + line.len() > MAX_GREP_BYTES { break; }
            out.push_str(&line);
            shown += 1;
        }
        if files > shown { out.push_str(&format!("… {shown} of {files} matching files shown ({found} total matches); narrow with path or glob\n")); }
        add_skip(&mut out);
        return ToolOutcome::ok(out);
    }
    if found <= GREP_SPARSE_MAX_HITS && files <= GREP_SPARSE_MAX_FILES {
        if let Some((mut out, snapshots)) = render_sparse_block_grep(root, &file_hits_map, context) {
            add_skip(&mut out);
            return ToolOutcome { ok: true, output: out, read_snapshots: snapshots, ..ToolOutcome::default() };
        }
    }
    let (effective_context, multi_file) = (if found > MAX_GREP_CONTEXT_CLAMP_HITS { context.min(1) } else { context }, files >= 2);
    let (mut out, mut shown_matches, mut byte_truncated, mut shown_files) = (String::new(), 0usize, false, HashSet::<&str>::new());
    'render: for (file_idx, (rel, (_, file_found, file_hits))) in file_hits_map.iter().enumerate() {
        if shown_matches >= MAX_GREP_RESULTS { break; }
        let rem = MAX_GREP_RESULTS - shown_matches;
        let file_cap = if multi_file { MAX_GREP_PER_FILE.min(rem) } else { rem };
        let budget = MAX_GREP_BYTES - usize::from(files > file_idx + 1) * (MAX_GREP_BYTES / 6).min(1_200);
        let mut lines: BTreeMap<usize, (bool, &str)> = BTreeMap::new();
        for (line_no, hit) in &file_hits[..file_hits.len().min(file_cap)] {
            for (ln, txt) in &hit.before[hit.before.len().saturating_sub(effective_context)..] { lines.entry(*ln).or_insert((false, txt.as_str())); }
            for (ln, txt) in hit.after.iter().take(effective_context) { lines.entry(*ln).or_insert((false, txt.as_str())); }
            lines.insert(*line_no, (true, hit.line.as_str()));
        }
        let (mut header_emitted, mut prev_ln, mut file_shown) = (false, None::<usize>, 0usize);
        for (ln, (is_match, txt)) in lines {
            let hdr = if header_emitted { String::new() } else { format!("{rel}:\n") };
            let sep_line = if effective_context > 0 && prev_ln.is_some_and(|p| ln > p + 1) { "--\n" } else { "" };
            let piece = format!("{hdr}{sep_line}{ln}{} {txt}\n", if is_match { ':' } else { '-' });
            if shown_matches > 0 && out.len() + piece.len() > budget { byte_truncated = true; break 'render; }
            out.push_str(&piece);
            (header_emitted, prev_ln) = (true, Some(ln));
            if is_match { shown_matches += 1; file_shown += 1; shown_files.insert(rel.as_str()); }
        }
        if multi_file && *file_found > file_shown {
            let more = format!("[+{} more in {rel}]\n", *file_found - file_shown);
            if shown_matches > 0 && out.len() + more.len() > budget { byte_truncated = true; break 'render; }
            out.push_str(&more);
        }
    }
    if byte_truncated || found > MAX_GREP_RESULTS {
        let cap = MAX_GREP_BYTES.saturating_sub(out.len()).min(1_500);
        out.push_str(&grep_overflow_rollup(&summary, &shown_files, files, cap));
    }
    let s = if files == 1 { "" } else { "s" };
    if byte_truncated { out.push_str(&format!("… output limit reached after {shown_matches} of {found} matches in {files} file{s}; narrow it with path, glob, or a more specific pattern\n")); }
    else if found > MAX_GREP_RESULTS { out.push_str(&format!("… the first {shown_matches} of {found} matches in {files} file{s}, by path; narrow it with path, glob or a more specific pattern\n")); }
    add_skip(&mut out);
    ToolOutcome::ok(out)
}
fn skipped_note(too_large: usize, not_text: usize, unreadable: usize) -> Option<String> {
    let files = |n: usize| if n == 1 { "1 file".to_string() } else { format!("{n} files") };
    let mut reasons = Vec::new();
    if too_large > 0 { reasons.push(format!("{} over {} MB", files(too_large), MAX_FILE_BYTES as f64 / 1e6)); }
    if not_text > 0 { reasons.push(format!("{} not UTF-8 text", files(not_text))); }
    if unreadable > 0 { reasons.push(format!("{} unreadable", files(unreadable))); }
    (!reasons.is_empty()).then(|| format!("… not searched: {}", reasons.join(", ")))
}
fn kept_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes { text } else { from_a_line_start(&text[ceil_char_boundary(text, text.len() - max_bytes)..]) }
}
fn kept_head(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes { text } else { to_a_line_end(&text[..floor_char_boundary(text, max_bytes)]) }
}
fn from_a_line_start(text: &str) -> &str { match text.find('\n') { Some(nl) if nl < 200 => &text[nl + 1..], _ => text } }
fn to_a_line_end(text: &str) -> &str { match text.rfind('\n') { Some(nl) if text.len() - nl <= 200 => &text[..nl + 1], _ => text } }
fn truncation_notice(log_path: Option<&PathBuf>, head_kept: bool) -> String {
    let cut = if head_kept { "middle" } else { "start" };
    match log_path {
        Some(p) => format!("[{cut} of output truncated; bounded output log saved to {}; tail or grep it with bash]", p.display()),
        None => format!("[{cut} of output truncated]"),
    }
}
fn omission_marker(omitted: u64) -> String { format!("[… {omitted} bytes omitted …]\n") }
fn kept_stream(stream: &execution::CapturedStream, text: &str, share: usize) -> (String, bool) {
    let whole = !stream_was_truncated(stream);
    if whole && text.len() <= share { return (text.to_string(), false); }
    let head_budget = stream.head.len().min(share / HEAD_SHARE_DIVISOR);
    if head_budget == 0 { return (format!("…{}", kept_tail(text, share)), false); }
    let (rendered, head_raw, tail_raw, head_clean, tail_clean);
    let (hb, hs, hm, tb, ts, tm, tail_drop) = if whole {
        rendered = stream.rendered_bytes();
        head_raw = String::from_utf8_lossy(&rendered);
        head_clean = clean_runs(&head_raw, true, true);
        (&rendered[..], &*head_clean.0, &head_clean.1[..], &rendered[..], &*head_clean.0, &head_clean.1[..], 0)
    } else {
        head_raw = String::from_utf8_lossy(&stream.head);
        tail_raw = String::from_utf8_lossy(&stream.tail);
        let tail_trim = from_a_line_start(&tail_raw);
        head_clean = clean_runs(to_a_line_end(&head_raw), true, true);
        tail_clean = clean_runs(tail_trim, true, true);
        (&stream.head[..], &*head_clean.0, &head_clean.1[..], &stream.tail[..], &*tail_clean.0, &tail_clean.1[..], tail_raw.len() - tail_trim.len())
    };
    let head = kept_head(hs, head_budget);
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let tail = kept_tail(ts, share.saturating_sub(head.len() + sep.len() + omission_marker(stream.total_bytes).len()));
    let kept = printed_len(hb, map_clean_to_raw(hm, head.len())) + tb.len() - printed_len(tb, tail_drop + map_clean_to_raw(tm, ts.len() - tail.len()));
    (format!("{head}{sep}{}{tail}", omission_marker(stream.total_bytes.saturating_sub(kept as u64))), true)
}
fn printed_len(printed: &[u8], shown: usize) -> usize {
    let (mut pl, mut sl) = (0, 0);
    for chunk in printed.utf8_chunks() {
        let valid = chunk.valid().len();
        if sl + valid >= shown { return pl + (shown - sl); }
        pl += valid; sl += valid;
        if !chunk.invalid().is_empty() { pl += chunk.invalid().len(); sl += char::REPLACEMENT_CHARACTER.len_utf8(); }
    }
    pl
}
fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') { return Cow::Borrowed(text); }
    let (b, mut out, mut start, mut i) = (text.as_bytes(), String::new(), 0, 0);
    while i < b.len() {
        let end = match (b[i], b.get(i + 1)) {
            (0x1b, Some(&b'[')) => {
                let mut j = i + 2;
                while j < b.len() && (0x30..=0x3F).contains(&b[j]) { j += 1; }
                while j < b.len() && (0x20..=0x2F).contains(&b[j]) { j += 1; }
                (j < b.len() && (0x40..=0x7E).contains(&b[j])).then_some(j + 1)
            }
            (0x1b, Some(&b']')) => {
                let (lim, mut j) = (i.saturating_add(1026).min(b.len()), i + 2);
                while j < lim && !matches!(b[j], b'\n' | 0x07) && !b[j..].starts_with(b"\x1b\\") { j += 1; }
                match b.get(j) { Some(&0x07) if j < lim => Some(j + 1), Some(&0x1b) if j < lim => Some(j + 2), _ => None }
            }
            _ => None,
        };
        if let Some(end) = end { out.push_str(&text[start..i]); (i, start) = (end, end); } else { i += 1; }
    }
    if start == 0 { return Cow::Borrowed(text); }
    out.push_str(&text[start..]);
    Cow::Owned(out)
}
fn map_clean_to_raw(spans: &[[usize; 4]], off: usize) -> usize {
    if spans.is_empty() || off == 0 { return off; }
    let Some(&[c0, c1, r0, r1]) = spans.get(spans.partition_point(|s| s[1] < off)) else { return spans.last().map_or(off, |s| s[3]); };
    if off <= c0 { r0 } else if off >= c1 { r1 } else { r0 + ((off - c0) as u64 * (r1 - r0) as u64 / (c1 - c0) as u64) as usize }
}
const CR_OVERWRITE_MAX_BYTES: usize = 8 * 1024;
fn has_bare_cr(text: &str) -> bool { text.as_bytes().windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n') || text.ends_with('\r') }
fn collapse_cr_line(line: &str) -> Cow<'_, str> {
    let (body, eol) = split_line_ending(line);
    if !body.contains('\r') {
        return Cow::Borrowed(line);
    }
    let mut out = String::new();
    let mut current = "";
    for seg in body.split('\r') {
        if current.len() > CR_OVERWRITE_MAX_BYTES {
            out.push_str(current);
            out.push('\r');
            current = seg;
        } else if !seg.is_empty() {
            current = seg;
        }
    }
    out.push_str(current);
    out.push_str(eol);
    Cow::Owned(out)
}
fn clean_line_piece(line: &str, ansi: bool, cr: bool) -> Cow<'_, str> {
    let s = if ansi { strip_ansi(line) } else { Cow::Borrowed(line) };
    if !cr {
        return s;
    }
    match s {
        Cow::Borrowed(b) => collapse_cr_line(b),
        Cow::Owned(o) => match collapse_cr_line(&o) {
            Cow::Borrowed(_) => Cow::Owned(o),
            Cow::Owned(c) => Cow::Owned(c),
        },
    }
}
fn is_pkg_progress(t: &str) -> bool {
    if t.starts_with("Requirement already satisfied:") {
        return true;
    }
    if let Some(r) = t.strip_prefix("Downloading ") {
        let w = r.split_whitespace().next().unwrap_or("");
        return r.starts_with("http://")
            || r.starts_with("https://")
            || [".whl", ".tar.gz", ".tgz", ".zip", ".tar.bz2", ".tar.xz"].iter().any(|s| w.ends_with(s))
            || (r.contains(" (") && [" B)", " kB)", " MB)", " GB)"].iter().any(|s| r.ends_with(s)));
    }
    if let Some(r) = t.strip_prefix("Using cached ") {
        return r.split_whitespace().next().is_some_and(|w| w.contains(['.', '-', '/']));
    }
    (t.starts_with("Unpacking ") || t.starts_with("Setting up ")) && t.contains(" (") && t.contains(')')
}
fn is_passing_or_progress_line(line: &str) -> bool {
    static KEEP: OnceLock<regex::Regex> = OnceLock::new();
    let trimmed = strip_line_ending(line).trim_end_matches('\r').trim();
    if trimmed.is_empty() || KEEP.get_or_init(|| regex::Regex::new("FAIL|ERROR|Error|Traceback|panic|assert|warning|diff").unwrap()).is_match(trimmed) {
        return false;
    }
    let dots = trimmed.bytes().take_while(|b| matches!(b, b'.' | b's' | b'x')).count();
    if dots >= 15 {
        let rest = trimmed[dots..].trim();
        if rest.is_empty() || (rest.starts_with('[') && rest.ends_with("%]") && rest[1..rest.len() - 2].bytes().all(|b| b.is_ascii_digit() || b == b' ')) {
            return true;
        }
    }
    ["✔ ", "✓ ", "PASS ", "--- PASS:"].iter().any(|p| trimmed.starts_with(p))
        || is_pkg_progress(trimmed)
        || (trimmed.starts_with("test ") && trimmed.ends_with(" ... ok"))
        || (trimmed.contains("::") && (trimmed.starts_with("PASSED ") || trimmed.ends_with(" PASSED") || trimmed.contains(" PASSED ")))
}
fn condense_passing_runs<'a>(text: Cow<'a, str>, prev_spans: Vec<[usize; 4]>, map: bool) -> (Cow<'a, str>, Vec<[usize; 4]>) {
    use std::fmt::Write;
    let (s, mut out, mut spans, mut copied, mut pos, mut run) = (&*text, String::new(), Vec::new(), 0usize, 0usize, Vec::<(usize, usize)>::new());
    let flush = |out: &mut String, spans: &mut Vec<[usize; 4]>, from: usize, to: usize| {
        if from >= to { return; }
        if !map { out.push_str(&s[from..to]); return; }
        let mut off = from;
        for line in s[from..to].split_inclusive('\n') {
            let c0 = out.len();
            out.push_str(line);
            spans.push([c0, out.len(), map_clean_to_raw(&prev_spans, off), map_clean_to_raw(&prev_spans, off + line.len())]);
            off += line.len();
        }
    };
    let push_seg = |out: &mut String, spans: &mut Vec<[usize; 4]>, seg: &str, r0: usize, r1: usize| {
        let c0 = out.len();
        out.push_str(seg);
        if map { spans.push([c0, out.len(), map_clean_to_raw(&prev_spans, r0), map_clean_to_raw(&prev_spans, r1)]); }
    };
    for item in s.split_inclusive('\n').map(Some).chain([None]) {
        if let Some(line) = item {
            if is_passing_or_progress_line(line) { run.push((pos, pos + line.len())); pos += line.len(); continue; }
        }
        if run.len() >= 5 {
            let ((fs, fe), (ls, le)) = (run[0], run[run.len() - 1]);
            flush(&mut out, &mut spans, copied, fs);
            push_seg(&mut out, &mut spans, &s[fs..fe], fs, fe);
            let mut note = String::new();
            let _ = writeln!(note, "[... {} passing/progress lines collapsed ...]", run.len() - 2);
            push_seg(&mut out, &mut spans, &note, fe, ls);
            push_seg(&mut out, &mut spans, &s[ls..le], ls, le);
            copied = le;
        }
        run.clear();
        if let Some(line) = item { pos += line.len(); }
    }
    if copied == 0 { return (text, prev_spans); }
    flush(&mut out, &mut spans, copied, s.len());
    (Cow::Owned(out), spans)
}
fn clean_runs(raw: &str, strip: bool, map: bool) -> (Cow<'_, str>, Vec<[usize; 4]>) {
    use std::fmt::Write;
    fn line_key(s: &str) -> &str { strip_line_ending(s).trim_end_matches('\r') }
    let (ansi, cr) = (strip && raw.contains('\x1b'), strip && has_bare_cr(raw));
    let flush = |out: &mut String, spans: &mut Vec<[usize; 4]>, from: usize, to: usize| {
        if map {
            let mut r0 = from;
            for r in raw[from..to].split_inclusive('\n') {
                let c0 = out.len();
                out.push_str(&clean_line_piece(r, ansi, cr));
                spans.push([c0, out.len(), r0, r0 + r.len()]);
                r0 += r.len();
            }
        } else if cr { for r in raw[from..to].split_inclusive('\n') { out.push_str(&clean_line_piece(r, ansi, true)); } }
        else if ansi { out.push_str(&strip_ansi(&raw[from..to])); }
        else { out.push_str(&raw[from..to]); }
    };
    let (mut out, mut spans, mut copied, mut pos) = (String::new(), Vec::new(), 0usize, 0usize);
    let (mut first_clean, mut run_r0, mut clean_len, mut n, mut nl) = (Cow::Borrowed(""), 0usize, 0usize, 0usize, false);
    for item in raw.split_inclusive('\n').map(Some).chain([None]) {
        let cleaned = item.map(|r| clean_line_piece(r, ansi, cr));
        if cleaned.as_deref().is_some_and(|s| n > 0 && line_key(s) == line_key(&first_clean)) {
            clean_len += cleaned.as_deref().map_or(0, str::len);
            n += 1;
        } else {
            if n >= 4 && 23 + (n - 1).ilog10() as usize + usize::from(nl) < clean_len - first_clean.len() {
                flush(&mut out, &mut spans, copied, run_r0);
                let c0 = out.len();
                out.push_str(&first_clean);
                let _ = write!(out, "[repeated {} more times]{}", n - 1, if nl { "\n" } else { "" });
                if map { spans.push([c0, out.len(), run_r0, pos]); }
                copied = pos;
            }
            if let Some(c) = cleaned { (clean_len, first_clean, run_r0, n) = (c.len(), c, pos, 1); }
        }
        if let Some(r) = item { (nl, pos) = (r.ends_with('\n'), pos + r.len()); }
    }
    let (mid, mid_spans) = if copied == 0 && !(ansi || cr) { (Cow::Borrowed(raw), spans) } else { flush(&mut out, &mut spans, copied, raw.len()); (Cow::Owned(out), spans) };
    condense_passing_runs(mid, mid_spans, map)
}

#[cfg(test)]
fn collapse_repeated_lines(text: &str) -> Cow<'_, str> { clean_runs(text, false, false).0 }
fn clean_output(text: &str) -> Cow<'_, str> { clean_runs(text, true, false).0 }
fn captured_text(stream: &execution::CapturedStream) -> String { clean_output(&String::from_utf8_lossy(&stream.rendered_bytes())).into_owned() }
fn stream_was_truncated(stream: &execution::CapturedStream) -> bool { stream.total_bytes > stream.head.len().saturating_add(stream.tail.len()) as u64 }
const SPILL_SCAN_BYTES: u64 = 512 * 1024;
const MAX_FAILURE_HIGHLIGHTS_BYTES: usize = 1_200;
const MAX_FAIL_HIGHLIGHTS_BYTES: usize = 3 * 1024;
const FAILURE_HIGHLIGHTS_HEADER: &str = "[failure highlights]\n";
fn is_failure_highlight_line(trimmed: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    !trimmed.is_empty() && RE.get_or_init(|| {
        regex::Regex::new("(?i-u)failed|error[:\\[]|--- fail:|assertionerror|traceback|exception:|panic|fatal:|^fail\\b|^error\\b").unwrap()
    }).is_match(trimmed)
}
fn preview_is_error_saturated(preview: &str) -> bool {
    let (mut lines, mut failures) = (0usize, 0usize);
    for l in preview.lines().map(str::trim).filter(|l| !l.is_empty()) { lines += 1; failures += usize::from(is_failure_highlight_line(l)); }
    failures >= 4 && failures * 2 >= lines
}
fn read_spill_text(log_path: &Path) -> Option<String> {
    let (file, mut raw) = (open_regular(log_path).ok()?.0, Vec::new());
    std::io::Read::read_to_end(&mut std::io::Read::take(file, SPILL_SCAN_BYTES), &mut raw).ok()?;
    Some(clean_output(&String::from_utf8_lossy(&raw)).into_owned())
}
fn select_failure_highlights(log_text: &str, final_preview: &str, unshrunk_preview: &str, max_bytes: usize) -> Option<String> {
    if max_bytes <= FAILURE_HIGHLIGHTS_HEADER.len() { return None; }
    let existing: HashSet<&str> = final_preview.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let (mut seen, mut out, mut count) = (HashSet::new(), String::from(FAILURE_HIGHLIGHTS_HEADER), 0usize);
    for trimmed in unshrunk_preview.lines().chain(log_text.lines()).map(str::trim) {
        if !is_failure_highlight_line(trimmed) || existing.contains(trimmed) { continue; }
        let display = truncate(trimmed, 240);
        if existing.contains(display.as_str()) || !seen.insert(display.clone()) { continue; }
        if out.len() + display.len() + 1 > max_bytes {
            if count == 0 {
                let cut = floor_char_boundary(&display, max_bytes.saturating_sub(out.len() + 1));
                if cut > 0 { out.push_str(&display[..cut]); out.push('\n'); count += 1; }
            }
            break;
        }
        out.push_str(&display); out.push('\n'); count += 1;
    }
    (count > 0).then_some(out)
}
fn insert_failure_highlights(body: &mut String, highlights: &str) {
    const OMITTED_END: &str = " bytes omitted …]\n";
    let at = body.find(OMITTED_END).map_or(0, |p| p + OMITTED_END.len());
    body.insert_str(at, highlights);
}
fn parse_collapsed_passing_count(trimmed: &str) -> Option<usize> {
    let inner = trimmed
        .strip_prefix("[... ")?
        .strip_suffix(" passing/progress lines collapsed ...]")?;
    inner.parse::<usize>().ok()
}
fn is_cargo_line(raw: &str, t: &str) -> bool {
    let Some((verb, rest)) = raw.starts_with(' ').then(|| t.split_once(' ')).flatten() else {
        return false;
    };
    let r = rest.trim_start();
    let mut ws = r.split_whitespace();
    let (w0, w1) = (ws.next().unwrap_or(""), ws.next().unwrap_or(""));
    let ver = w1.starts_with('v') && w1.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    let num = !w0.is_empty() && w0.bytes().all(|b| b.is_ascii_digit());
    match verb {
        "Compiling" | "Checking" | "Fresh" => ver,
        "Downloading" => ver || r == "crates ...",
        "Downloaded" => ver || (num && w1.starts_with("crate")),
        "Locking" => num && w1.starts_with("package"),
        "Updating" => ver || r.contains(" index") || r.contains(" repository") || r.contains(" registry"),
        "Building" => ver || r.starts_with('['),
        "Fetching" => ver || r.starts_with("crates"),
        "Finished" => r.contains("target(s) in "),
        _ => false,
    }
}
fn is_distill_boilerplate_line(lines: &[&str], idx: usize) -> Option<usize> {
    let line = lines[idx];
    let t = strip_line_ending(line).trim_end_matches('\r').trim();
    if t.is_empty() {
        return None;
    }
    if let Some(n) = parse_collapsed_passing_count(t) {
        return Some(n);
    }
    static KEEP_RE: OnceLock<regex::Regex> = OnceLock::new();
    if KEEP_RE.get_or_init(|| {
        regex::Regex::new("FAIL|ERROR|Error|error[:\\[]|warning[:\\[]|WARNING|Traceback|Exception|panic|assert|diff|fatal:").unwrap()
    }).is_match(t) {
        return None;
    }
    if let Some(name) = t.strip_prefix("=== RUN").map(str::trim_start).filter(|s| !s.is_empty()) {
        let next = lines.get(idx + 1).map(|n| strip_line_ending(n).trim_end_matches('\r').trim());
        let pass = next.and_then(|n| n.strip_prefix("--- PASS:")?.split_whitespace().next());
        return (pass == Some(name)).then_some(1);
    }
    let apt = ["Get:", "Hit:", "Ign:"].iter().find_map(|p| t.strip_prefix(p)).is_some_and(|r| {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        n > 0 && r.as_bytes().get(n) == Some(&b' ')
    });
    let pip_col = t.strip_prefix("Collecting ").is_some_and(|r| {
        r.contains(" (from ")
            || r.starts_with("http://")
            || r.starts_with("https://")
            || r.split_whitespace().next().is_some_and(|w| w.contains(['=', '<', '>', '~', '[']))
    });
    let matched = is_passing_or_progress_line(line)
        || is_cargo_line(line, t)
        || apt
        || pip_col
        || ["ok  \t", "collecting ... ", "npm http fetch ", "npm info "].iter().any(|p| t.starts_with(p));
    matched.then_some(1)
}

/// At-birth structured distiller for high-volume test runner and compiler output.
/// Collapses consecutive structured tool boilerplate runs with explicit markers
/// (`collapsed` on pass, `omitted` on fail) while preserving errors and Go `=== RUN`
/// headers for non-passing tests.
pub(crate) fn distill_process_text(text: &str, exit_ok: bool) -> Cow<'_, str> {
    if exit_ok && text.len() <= 2_048 {
        return Cow::Borrowed(text);
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut weights = vec![0usize; lines.len()];
    let (mut non_empty, mut boilerplate, mut cur_run, mut max_run) = (0usize, 0usize, 0usize, 0usize);
    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = strip_line_ending(line).trim_end_matches('\r').trim();
        if trimmed.is_empty() {
            cur_run = 0;
            continue;
        }
        if let Some(weight) = is_distill_boilerplate_line(&lines, idx) {
            weights[idx] = weight;
            boilerplate += weight;
            non_empty += weight;
            cur_run += weight;
            max_run = max_run.max(cur_run);
        } else {
            non_empty += 1;
            cur_run = 0;
        }
    }
    let should_distill = if exit_ok {
        boilerplate >= 10 && boilerplate.saturating_mul(2) >= non_empty
    } else {
        boilerplate >= 6
            && boilerplate < non_empty
            && (max_run >= 6 || (max_run >= 4 && boilerplate.saturating_mul(3) >= non_empty))
    };
    if !should_distill {
        return Cow::Borrowed(text);
    }
    use std::fmt::Write;
    let marker = if exit_ok { "collapsed" } else { "omitted" };
    let mut out = String::with_capacity(text.len() / 2);
    let (mut run_count, mut run_raw) = (0usize, None::<&str>);
    let flush_run = |out: &mut String, run_count: &mut usize, run_raw: &mut Option<&str>| {
        if *run_count >= 2 {
            let _ = writeln!(out, "[... {} passing/build lines {marker}]", *run_count);
        } else if let Some(single) = run_raw.take() {
            out.push_str(single);
        }
        *run_count = 0;
        *run_raw = None;
    };
    for (&line, &weight) in lines.iter().zip(&weights) {
        if weight > 0 {
            run_raw = if run_count == 0 { Some(line) } else { None };
            run_count += weight;
        } else {
            flush_run(&mut out, &mut run_count, &mut run_raw);
            out.push_str(line);
        }
    }
    flush_run(&mut out, &mut run_count, &mut run_raw);
    if out.len() < text.len() && !out.trim().is_empty() {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Slice a text stream to fit `share` bytes, keeping head + tail (anchored on the
/// first failure line when `failure_anchor` is true and an early failure would be
/// lost to a tail-only cut).
pub(crate) fn slice_head_tail(text: &str, share: usize, failure_anchor: bool) -> (String, bool) {
    if text.len() <= share {
        return (text.to_string(), false);
    }
    if share < 256 {
        return (kept_tail(text, share).to_string(), false);
    }
    let tail_only = kept_tail(text, share);
    let tail_only_start = text.len().saturating_sub(tail_only.len());
    let anchor_start = failure_anchor.then(|| {
        let mut off = 0;
        text.split_inclusive('\n').find_map(|l| {
            let cur = off;
            off += l.len();
            (cur < tail_only_start && is_failure_highlight_line(l.trim())).then_some(cur)
        })
    }).flatten();
    let (head_slice, head_budget) = match anchor_start {
        Some(pos) => (&text[pos..], share / 3),
        None => (text, share / HEAD_SHARE_DIVISOR),
    };
    let head = kept_head(head_slice, head_budget);
    if head.is_empty() {
        return (tail_only.to_string(), false);
    }
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let head_end = anchor_start.unwrap_or(0) + head.len();
    let probe_marker = omission_marker(text.len() as u64);
    let tail_budget = share.saturating_sub(head.len() + sep.len() + probe_marker.len());
    if tail_budget < 64 {
        return (tail_only.to_string(), false);
    }
    let remaining = &text[head_end..];
    let tail = kept_tail(remaining, tail_budget);
    let omitted = remaining.len().saturating_sub(tail.len()) as u64;
    if omitted == 0 {
        return (format!("{head}{sep}{tail}"), anchor_start.is_none());
    }
    let marker = omission_marker(omitted);
    (format!("{head}{sep}{marker}{tail}"), anchor_start.is_none())
}
fn distill_streams(output: &ProcessOutput, exit_ok: bool) -> (String, String, &'static str, bool, bool) {
    let (rs, re) = (captured_text(&output.stdout), captured_text(&output.stderr));
    let (ds, de) = (distill_process_text(&rs, exit_ok), distill_process_text(&re, exit_ok));
    let (sd, ed) = (matches!(ds, Cow::Owned(_)), matches!(de, Cow::Owned(_)));
    let (so, se) = (ds.into_owned(), de.into_owned());
    let (label, se) = match (se.trim().is_empty(), so.is_empty()) {
        (true, _) => ("", String::new()),
        (false, true) => ("[stderr]\n", se),
        (false, false) => ("\n[stderr]\n", se),
    };
    (so, se, label, sd, ed)
}
pub(crate) fn render_process_output(output: &ProcessOutput, max_bytes: usize) -> (String, bool) {
    render_process_output_for(output, max_bytes, false)
}
fn render_process_output_for(output: &ProcessOutput, max_bytes: usize, full_preview: bool) -> (String, bool) {
    let exit_ok = matches!(&output.termination, Termination::Exited(s) if s.success());
    let (stdout, stderr, label, stdout_distilled, stderr_distilled) = distill_streams(output, exit_ok);
    let needs_notice = output.log_truncated || stream_was_truncated(&output.stdout) || stream_was_truncated(&output.stderr) || stdout.len() + label.len() + stderr.len() > max_bytes;
    let spill_preview = needs_notice && !output.log_truncated && output.log_path.is_some();
    let sc = if max_bytes <= BASH_INLINE_CAP_BYTES { BASH_SPILL_PREVIEW_BYTES } else { max_bytes };
    let lim = sc.min(max_bytes * 2 / 3).max(1);
    let shown = if spill_preview && exit_ok && !full_preview { lim } else { max_bytes };
    let budget = shown.saturating_sub(label.len());
    let render_one = |stream: &execution::CapturedStream, text: &str, distilled: bool, share: usize| {
        if distilled {
            if !stream_was_truncated(stream) && text.len() <= share { (text.to_string(), false) } else { slice_head_tail(text, share, !exit_ok) }
        } else {
            kept_stream(stream, text, share)
        }
    };
    let render_streams = |b: usize| {
        let sn = if stream_was_truncated(&output.stdout) && !stdout_distilled { b } else { stdout.len() };
        let en = if stream_was_truncated(&output.stderr) && !stderr_distilled { b } else { stderr.len() };
        let share = sn.min((b / 2).max(b.saturating_sub(en)));
        let (mut text, mut hk) = render_one(&output.stdout, &stdout, stdout_distilled, share);
        if !label.is_empty() {
            let (kept, ehk) = render_one(&output.stderr, &stderr, stderr_distilled, b.saturating_sub(share));
            text.push_str(label); text.push_str(&kept); hk |= ehk;
        }
        (text, hk)
    };
    let (mut text, mut head_kept) = render_streams(budget);
    let hl_budget = if exit_ok { (shown / 3).min(MAX_FAILURE_HIGHLIGHTS_BYTES) } else { (shown / 2).min(MAX_FAIL_HIGHLIGHTS_BYTES) };
    if (spill_preview || (!exit_ok && needs_notice && output.log_path.is_some())) && hl_budget > FAILURE_HIGHLIGHTS_HEADER.len() && !preview_is_error_saturated(&text) {
        if let Some(log_text) = output.log_path.as_ref().and_then(|p| read_spill_text(p)) {
            if let Some(probe) = select_failure_highlights(&log_text, &text, "", hl_budget) {
                let (mut shrunk, shk) = render_streams(budget.saturating_sub(probe.len()));
                if let Some(hl) = select_failure_highlights(&log_text, &shrunk, &text, hl_budget) {
                    if shrunk.len() + hl.len() <= shown {
                        insert_failure_highlights(&mut shrunk, &hl);
                        (text, head_kept) = (shrunk, shk);
                    } else {
                        let (mut shrunk, shk) = render_streams(budget.saturating_sub(hl_budget));
                        if let Some(fhl) = select_failure_highlights(&log_text, &shrunk, &text, shown.saturating_sub(shrunk.len()).min(hl_budget)) {
                            insert_failure_highlights(&mut shrunk, &fhl);
                            (text, head_kept) = (shrunk, shk);
                        }
                    }
                }
            }
        }
    }
    if needs_notice { text = format!("{}\n{text}", truncation_notice(output.log_path.as_ref(), head_kept)); }
    let truncated = needs_notice || stdout_distilled || stderr_distilled;
    if text.trim().is_empty() { ("(no output)".into(), truncated) } else { (text, truncated) }
}

/// Fixed-path bash lookup (never via PATH, non-login `-c`) so project PATH
/// entries cannot hijack the shell and login profiles cannot clobber PATH.
pub(crate) fn bash_shell() -> &'static str {
    const SH: &[&str] = &["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash", "/run/current-system/sw/bin/bash"];
    SH.iter().copied().find(|p| Path::new(p).exists()).unwrap_or("/bin/sh")
}
/// Pass bash command text via `OPENMAX_COMMAND` + `unset`/`eval` so it stays
/// out of shell argv and child environments. See `docs/execution.md`.
const COMMAND_VAR: &str = "OPENMAX_COMMAND";
const RUN_COMMAND: &str = "eval \"unset OPENMAX_COMMAND; $OPENMAX_COMMAND\"";
/// Best-effort creation of the documented scratch directory before shell commands
/// run so `cd /tmp/openmax-scratch` never fails with ENOENT.
fn ensure_scratch_dir() {
    let _ = std::fs::create_dir_all(std::env::temp_dir().join("openmax-scratch"));
    #[cfg(unix)]
    let _ = std::fs::create_dir_all(Path::new("/tmp/openmax-scratch"));
}
/// Default and maximum seconds a bash call may run.
pub(crate) const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
pub(crate) const BASH_MAX_TIMEOUT_SECS: u64 = 600;
const SHELL_TIMEOUT_GRACE_SECS: u64 = 10;
/// The deadline a bash call runs under, and the request it was held down
/// from when there was one.
struct BashDeadline {
    secs: u64,
    /// Set only when the request exceeded the ceiling.
    requested: Option<u64>,
}
fn parse_coreutils_duration(raw: &str) -> Option<u64> {
    let s = raw.trim().trim_matches(['\'', '"']);
    let (num, mult) = match s.as_bytes().last().copied()? {
        b's' | b'S' => (&s[..s.len() - 1], 1.0),
        b'm' | b'M' => (&s[..s.len() - 1], 60.0),
        b'h' | b'H' => (&s[..s.len() - 1], 3_600.0),
        b'd' | b'D' => (&s[..s.len() - 1], 86_400.0),
        _ => (s, 1.0),
    };
    let f = num.parse::<f64>().ok()?;
    (f.is_finite() && f > 0.0).then(|| (f * mult).ceil().min(u64::MAX as f64) as u64)
}
fn shell_tokens(command: &str) -> Vec<&str> {
    let (b, mut i, mut tokens, mut heredocs) = (command.as_bytes(), 0usize, Vec::new(), Vec::new());
    while i < b.len() {
        match b[i] {
            c if c.is_ascii_whitespace() && c != b'\n' => i += 1,
            b'#' if i == 0 || b[i - 1].is_ascii_whitespace() || b";&|(".contains(&b[i - 1]) => {
                i = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n);
            }
            _ if b.get(i..i + 2) == Some(b"<<") && b.get(i + 2) != Some(&b'<') => {
                let (strip, rest) = command[i + 2..].strip_prefix('-').map_or((false, &command[i + 2..]), |r| (true, r));
                let trimmed = rest.trim_start_matches([' ', '\t']);
                let end = trimmed.find(|c: char| c.is_ascii_whitespace() || ";|&()<>".contains(c)).unwrap_or(trimmed.len());
                let delim: String = trimmed[..end].chars().filter(|&c| !matches!(c, '\'' | '"' | '\\')).collect();
                i = command.len() - trimmed.len() + end;
                if !delim.is_empty() { heredocs.push((delim, strip)); }
            }
            _ if matches!(b.get(i..i + 2), Some(b"&&" | b"||" | b";;")) => {
                tokens.push(&command[i..i + 2]);
                i += 2;
            }
            b'\n' => {
                tokens.push("\n");
                i += 1;
                for (delim, strip) in heredocs.drain(..) {
                    while i < b.len() {
                        let nl = command[i..].find('\n').map_or(b.len(), |n| i + n);
                        let mut l = command[i..nl].trim_end_matches('\r');
                        if strip { l = l.trim_start_matches('\t'); }
                        i = (nl + 1).min(b.len());
                        if l == delim { break; }
                    }
                }
            }
            b';' | b'|' | b'&' | b'(' | b')' => {
                tokens.push(&command[i..i + 1]);
                i += 1;
            }
            _ => {
                let (start, mut q) = (i, 0u8);
                while i < b.len() {
                    match b[i] {
                        b'\\' if q != b'\'' => i += 2,
                        c if q != 0 => { if c == q { q = 0; } i += 1; }
                        b'\'' | b'"' => { q = b[i]; i += 1; }
                        b'>' | b'<' if b.get(i + 1) == Some(&b'&') => i += 2,
                        b'<' if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') => break,
                        c if c.is_ascii_whitespace() || b";|&()".contains(&c) => break,
                        _ => i += 1,
                    }
                }
                if i > start { tokens.push(&command[start..i.min(b.len())]); }
            }
        }
    }
    tokens
}

/// Extract the largest command-position `timeout <N>` / `gtimeout <N>` duration (seconds).
fn extract_shell_timeout_secs(command: &str) -> Option<u64> {
    let tokens = shell_tokens(command);
    let sep = |t: &str| matches!(t, "\n" | ";" | ";;" | "&&" | "||" | "|" | "&" | "(" | ")" | "{" | "}" | "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!");
    let (mut best, mut at_cmd, mut k) = (None::<u64>, true, 0usize);
    while k < tokens.len() {
        let tok = tokens[k];
        if sep(tok) { at_cmd = true; k += 1; continue; }
        if at_cmd {
            if tok.contains('=') && !tok.starts_with(['-', '\'', '"']) { k += 1; continue; }
            let base = tok.rsplit('/').next().unwrap_or(tok);
            if matches!(base, "env" | "command" | "exec" | "time" | "nice" | "nohup" | "sudo" | "stdbuf") {
                k += 1;
                while k < tokens.len() && tokens[k].starts_with('-') && tokens[k] != "--" {
                    let f = tokens[k];
                    k += 1;
                    let arg_flag = match base {
                        "env" => matches!(f, "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string" | "-P" | "-a"),
                        "nice" => matches!(f, "-n" | "--adjustment"),
                        "stdbuf" => matches!(f, "-i" | "--input" | "-o" | "--output" | "-e" | "--error"),
                        "sudo" => matches!(f, "-u" | "-g" | "-C" | "-D" | "-p" | "-r" | "-t" | "-T" | "-h" | "-U"),
                        "exec" => f == "-a",
                        "time" => matches!(f, "-f" | "-o"),
                        _ => false,
                    };
                    if arg_flag && k < tokens.len() && !sep(tokens[k]) { k += 1; }
                }
                if tokens.get(k) == Some(&"--") { k += 1; }
                continue;
            }
            if matches!(base, "timeout" | "gtimeout") {
                let mut j = k + 1;
                while let Some(&a) = tokens.get(j).filter(|&&t| !sep(t)) {
                    if a == "--" { j += 1; break; }
                    if matches!(a, "-k" | "--kill-after" | "-s" | "--signal") { j += 2; }
                    else if a.starts_with('-') { j += 1; }
                    else { break; }
                }
                if let Some(secs) = tokens.get(j).copied().filter(|&t| !sep(t)).and_then(parse_coreutils_duration) {
                    best = Some(best.map_or(secs, |cur| cur.max(secs)));
                }
            }
            at_cmd = false;
        }
        k += 1;
    }
    best
}

/// `timeout`, which models often write, is `timeout_secs` (the schema's name); with both, the longer counts.
/// When omitted, an explicit shell `timeout <N>` bumps the deadline to `(N + 10).min(BASH_MAX_TIMEOUT_SECS)`.
#[cfg(test)]
fn bash_deadline(args: &Value) -> BashDeadline {
    bash_deadline_for(args, args["command"].as_str())
}
fn bash_deadline_for(args: &Value, command: Option<&str>) -> BashDeadline {
    match arg(args, "timeout_secs", Value::as_u64).max(arg(args, "timeout", Value::as_u64)) {
        None => {
            let secs = command
                .and_then(extract_shell_timeout_secs)
                .map_or(BASH_DEFAULT_TIMEOUT_SECS, |n| {
                    BASH_DEFAULT_TIMEOUT_SECS.max(n.saturating_add(SHELL_TIMEOUT_GRACE_SECS).min(BASH_MAX_TIMEOUT_SECS))
                });
            BashDeadline { secs, requested: None }
        }
        Some(asked) if asked > BASH_MAX_TIMEOUT_SECS => {
            BashDeadline { secs: BASH_MAX_TIMEOUT_SECS, requested: Some(asked) }
        }
        Some(asked) => BashDeadline { secs: asked.max(1), requested: None },
    }
}
const SILENT_STALL_THRESHOLD: Duration = Duration::from_secs(30);
impl BashDeadline {
    #[cfg(test)]
    fn timed_out_heading(&self) -> String { self.timed_out_heading_for(None, false) }
    fn timed_out_heading_for(&self, silent_for: Option<Duration>, had_output: bool) -> String {
        let cap_note = self.requested.map_or(String::new(), |a| format!(", the most one call may run (requested {a}s)"));
        let stall_note = if let Some(s) = silent_for.filter(|&d| d > SILENT_STALL_THRESHOLD) {
            format!(" (silent stall: no output for {}s)", s.as_secs())
        } else if had_output && self.secs > SILENT_STALL_THRESHOLD.as_secs() {
            " (active output until timeout)".to_string()
        } else {
            String::new()
        };
        format!("command timed out after {}s{cap_note}{stall_note}; output until the kill:", self.secs)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepWake { Off, KeepExit, TrailingSleep }

/// Decides whether signalling `sleep` early is safe (`&&`, `||`, `set -e`,
/// subshell flags like `-ec`, or `sleep` as a condition turn it off) and
/// whether `sleep` is the trailing command whose exit status ends the shell.
fn sleep_wake_policy(command: &str) -> SleepWake {
    let tokens = shell_tokens(command);
    let sep = |t: &str| ["\n", ";", ";;", "&&", "||", "|", "&", "(", ")", "{", "}", "then", "do", "else"].contains(&t);
    let cond = |t: &str| ["if", "elif", "while", "until", "!"].contains(&t);
    let prefix = |p: &str| sep(p) || cond(p) || p.contains('=') || ["command", "env", "exec", "time"].contains(&p);
    let short_flag = |a: &str, ch: char| a.starts_with('-') && !a.starts_with("--") && a.contains(ch);
    let shell = |t: &str| ["bash", "sh", "dash", "zsh"].contains(&t.rsplit('/').next().unwrap_or(t));
    let next_op = |mut j: usize| {
        while matches!(tokens.get(j).copied(), Some(")" | "}")) || tokens.get(j..j + 2) == Some([";", "}"].as_slice()) {
            j += 1;
        }
        tokens.get(j).copied()
    };
    let only_closers = |j: usize| tokens[j..].iter().all(|&t| [";", "\n", ")", "}"].contains(&t));
    fn unquote(s: &str, q: char) -> Option<&str> { s.strip_prefix(q)?.strip_suffix(q) }
    enum Block { Then, CondDo, PlainDo }
    let (mut blocks, mut group_depth, mut neg_depth): (Vec<Block>, usize, Option<usize>) = (Vec::new(), 0, None);
    let (mut trailing_sleep, mut other_sleep) = (false, false);
    for (k, &tok) in tokens.iter().enumerate() {
        let prev = k.checked_sub(1).map(|p| tokens[p]);
        let cmd_pos = prev.is_none_or(|p| sep(p) || cond(p));
        match tok {
            "(" => group_depth += 1,
            "{" if cmd_pos => group_depth += 1,
            ")" | "}" => {
                group_depth = group_depth.saturating_sub(1);
                if neg_depth.is_some_and(|d| group_depth < d) { neg_depth = None; }
            }
            ";" | "\n" | "&&" | "||" | "&" | "then" | "do" | "else" | "elif" | "fi" | "done"
                if neg_depth == Some(group_depth) => { neg_depth = None; }
            _ => {}
        }
        if cmd_pos {
            match tok {
                "if" | "elif" => blocks.push(Block::Then),
                "while" | "until" => blocks.push(Block::CondDo),
                "for" | "select" => blocks.push(Block::PlainDo),
                "!" if neg_depth.is_none() => neg_depth = Some(group_depth),
                _ => {}
            }
        }
        if prev.is_none_or(sep)
            && ((tok == "then" && matches!(blocks.last(), Some(Block::Then)))
                || (tok == "do" && matches!(blocks.last(), Some(Block::CondDo | Block::PlainDo))))
        {
            blocks.pop();
        }
        let in_cond = blocks.iter().any(|b| matches!(b, Block::Then | Block::CondDo)) || neg_depth.is_some();
        let args = tokens[k + 1..].iter().copied().take_while(|&a| !sep(a));
        let errexit_flag = |o: usize, a: &str| {
            (a == "-o" && tokens.get(k + 2 + o) == Some(&"errexit")) || short_flag(a, 'e')
        };
        if tok == "set" && prev.is_none_or(sep)
            && args.clone().take_while(|&a| a != "--").enumerate().any(|(o, a)| errexit_flag(o, a))
        {
            return SleepWake::Off;
        }
        let mut is_sleep = (tok == "sleep" || tok.ends_with("/sleep")) && prev.is_none_or(prefix);
        if shell(tok) {
            let unsafe_shell = args.clone().take_while(|&a| a != "--").enumerate().any(|(o, a)| {
                errexit_flag(o, a)
                    || (short_flag(a, 'c') && (a != "-c" || {
                        let inner = tokens.get(k + 2 + o).copied().and_then(|s| {
                            unquote(s, '\'').filter(|i| !i.contains('\''))
                                .or_else(|| unquote(s, '"').filter(|i| !i.contains(['"', '$', '`', '\\'])))
                        });
                        match inner.map(|i| (i, sleep_wake_policy(i))) {
                            Some((_, SleepWake::TrailingSleep)) => { is_sleep = true; false }
                            Some((i, SleepWake::KeepExit)) => { other_sleep |= i.contains("sleep"); false }
                            _ => true,
                        }
                    }))
            });
            if unsafe_shell { return SleepWake::Off; }
        }
        if is_sleep {
            let j = k + 1 + args.count();
            if in_cond || prev.is_some_and(cond) || matches!(next_op(j), Some("&&" | "||" | "|")) {
                return SleepWake::Off;
            }
            if only_closers(j) { trailing_sleep = true; } else { other_sleep = true; }
        }
    }
    if trailing_sleep && !other_sleep { SleepWake::TrailingSleep } else { SleepWake::KeepExit }
}

#[cfg(test)]
fn can_wake_sleep(command: &str) -> bool {
    sleep_wake_policy(command) != SleepWake::Off
}

#[allow(clippy::too_many_arguments)]
async fn run_bash_process(
    data_dir: &Path,
    root: &Path,
    command: &str,
    timeout: Duration,
    cap: usize,
    idle_watch: IdleWatch,
    cancel: Arc<CancelToken>,
    background: &SessionBackground,
) -> (Result<ProcessOutput, ProcessError>, bool, Option<u64>) {
    ensure_scratch_dir();
    let request = ProcessRequest {
        program: bash_shell().into(), args: vec!["-c".into(), RUN_COMMAND.into()], cwd: root.to_path_buf(), stdin: StdinMode::Null,
        timeout, idle_watch,
        capture: CaptureSpec {
            head_bytes: cap / HEAD_SHARE_DIVISOR, tail_bytes: cap - cap / HEAD_SHARE_DIVISOR,
            spill_dir: Some(data_dir.join("cmd-logs")), spill_bytes_per_stream: 16 * 1024 * 1024, redraws: true,
        },
        sandbox: None, env_allowlist: None, self_link: true, env: vec![(COMMAND_VAR.into(), command.into())],
    };
    let watched = execution::track_detached(&background.detached, &[]);
    let policy = if watched.is_empty() { SleepWake::Off } else { sleep_wake_policy(command) };
    let wake = if policy == SleepWake::Off { vec![] } else { watched };
    if let Some(n) = oom_kills() { let _ = OOM_KILLS.compare_exchange(0, n + 1, Relaxed, Relaxed); }
    let progress = std::mem::take(&mut *cancel.progress.lock().unwrap());
    let result = execution::run_process_watching(request, cancel, wake, progress).await;
    let memory_stop = result.as_ref().is_ok_and(|p| matches!(p.termination, Termination::Stuck { after_memory_kill: true, .. }));
    if let Ok(output) = &result {
        if !output.detached_pids.is_empty() || output.woke_sleep.is_some() {
            execution::track_detached(&background.detached, &output.detached_pids);
        }
    }
    let oom_delta = oom_kills()
        .map(|n| (OOM_KILLS.fetch_max(n + 1, Relaxed), n + 1))
        .filter(|&(before, now)| !memory_stop && before != 0 && before < now)
        .map(|(before, now)| now - before);
    (result, policy == SleepWake::TrailingSleep, oom_delta)
}
fn process_error_text(err: ProcessError) -> String {
    match err {
        ProcessError::Spawn(e) => format!("failed to spawn shell: {e}"),
        ProcessError::Wait(e) => format!("command failed: {e}"),
        // bash never runs sandboxed (request.sandbox is None above); keep
        // the honest message should that ever change.
        e @ ProcessError::SandboxUnavailable(_) => e.to_string(),
    }
}
fn oom_note_suffix(oom_delta: Option<u64>) -> String {
    oom_delta.map_or_else(String::new, |d| format!("\n[openmax: since the last result, the kernel killed {d} process(es) in this cgroup for running out of memory.]"))
}
fn named_procs(n: &[String]) -> String {
    if n.len() > 8 { format!("{} and {} more", n[..8].join(", "), n.len() - 8) } else { n.join(", ") }
}
/// Distilled, failure-anchored head+tail output renderer for inline `verify` within `max_bytes`.
fn render_verify_output(output: &ProcessOutput, max_bytes: usize, exit_ok: bool) -> (String, bool) {
    let (stdout, stderr, label, sd, ed) = distill_streams(output, exit_ok);
    if !(output.log_truncated || stream_was_truncated(&output.stdout) || stream_was_truncated(&output.stderr) || stdout.len() + label.len() + stderr.len() > max_bytes) {
        let combined = format!("{stdout}{label}{stderr}");
        return if combined.trim().is_empty() { ("(no output)".into(), sd || ed) } else { (combined, sd || ed) };
    }
    let (n_mid, n_start) = (truncation_notice(output.log_path.as_ref(), true), truncation_notice(output.log_path.as_ref(), false));
    let budget = max_bytes.saturating_sub(n_mid.len().max(n_start.len()) + 1 + label.len());
    let sn = if stream_was_truncated(&output.stdout) { budget } else { stdout.len() };
    let en = if stream_was_truncated(&output.stderr) { budget } else { stderr.len() };
    let (mut body, mut hk) = slice_head_tail(&stdout, sn.min((budget / 2).max(budget.saturating_sub(en))), !exit_ok);
    if !label.is_empty() {
        let (ke, ehk) = slice_head_tail(&stderr, budget.saturating_sub(body.len()), !exit_ok);
        body.push_str(label); body.push_str(&ke); hk |= ehk;
    }
    (format!("{}\n{body}", if hk { n_mid } else { n_start }), true)
}

/// Format one inline `verify` `ProcessOutput` into `(ok, status_label, body, truncated)` within `cap`.
fn render_labeled_bash_body(output: &ProcessOutput, deadline: &BashDeadline, cap: usize, background_noted: &AtomicBool, allow_wake_exit: bool) -> (bool, String, String, bool) {
    let (ok, label, note, oom) = match &output.termination {
        Termination::Cancelled => {
            let produced = output.stdout.total_bytes.saturating_add(output.stderr.total_bytes);
            return (false, "cancelled".into(), "command cancelled by user".into(), produced > 0);
        }
        Termination::Exited(status) => {
            let ok = status.success() || (allow_wake_exit && output.woke_sleep.is_some_and(|s| woke_sleep_exit(status, s)));
            let label = if ok { "exit 0".into() } else if let Some(c) = status.code() { format!("exit {c}") } else { describe_exit(status) };
            (ok, label, background_and_wake_note(output, background_noted), (!ok && output.oom_killed).then_some("[env: oom_killed]"))
        }
        Termination::TimedOut => {
            let extra = if let Some(s) = output.silent_before_timeout.filter(|&d| d > SILENT_STALL_THRESHOLD) { format!(" (silent stall: {}s)", s.as_secs()) }
            else if output.had_output && deadline.secs > SILENT_STALL_THRESHOLD.as_secs() { " (active output)".into() }
            else { String::new() };
            (false, format!("timed out after {}s{extra}", deadline.secs), None, None)
        }
        Termination::Stuck { idle, running, after_memory_kill } => {
            let why = if *after_memory_kill { "following OOM kill".into() } else { format!("({})", named_procs(running)) };
            (false, format!("stopped after {}s idle {why}", idle.as_secs()), None, None)
        }
    };
    let reserved = "\n[verify ]\n".len() + label.len() + note.as_ref().map_or(0, |n| n.len() + 1) + oom.map_or(0, |t| t.len() + 1);
    let (mut body, truncated) = render_verify_output(output, cap.saturating_sub(reserved).max(1), ok);
    for s in [note.as_deref(), oom].into_iter().flatten() { body.push('\n'); body.push_str(s); }
    (ok, label, body, truncated)
}

#[allow(clippy::too_many_arguments)]
async fn append_verify_outcome(
    outcome: &mut ToolOutcome, data_dir: &Path, root: &Path, verify_cmd: &str, args: &Value,
    caps: OutputCaps, cancel: Arc<CancelToken>, background: &SessionBackground,
) {
    if cancel.is_cancelled() { outcome.output.push_str("\n[verify cancelled]"); return; }
    let deadline = bash_deadline_for(args, Some(verify_cmd));
    let verify_cap = caps.command_bytes.min(MAX_VERIFY_OUTPUT_BYTES);
    let (result, allow_wake, oom_delta) = run_bash_process(
        data_dir, root, verify_cmd, execution::timeout_secs(deadline.secs),
        caps.command_bytes.max(verify_cap.saturating_mul(2)), caps.idle_watch, cancel, background,
    ).await;
    match result {
        Err(err) => {
            let err_text = process_error_text(err);
            outcome.shell_sub_outcomes.push((verify_cmd.to_string(), ToolOutcome::err(err_text.clone())));
            outcome.output.push_str(&format!("\n[verify error]\n{err_text}"));
        }
        Ok(output) => {
            let (verify_ok, status_label, body, truncated) = render_labeled_bash_body(&output, &deadline, verify_cap, &background.noted, allow_wake);
            let oom_suffix = oom_note_suffix(oom_delta);
            let sub_output = if verify_ok { format!("{body}{oom_suffix}") } else { format!("{status_label}\n{body}{oom_suffix}") };
            let sub = ToolOutcome::from_process(verify_ok, sub_output, &output, truncated);
            (outcome.process_bytes, outcome.process_truncated) = (sub.process_bytes, truncated);
            outcome.shell_sub_outcomes.push((verify_cmd.to_string(), sub));
            outcome.output.push_str(&format!("\n[verify {status_label}]\n{body}{oom_suffix}"));
        }
    }
}
async fn run_bash(data_dir: &Path, root: &Path, args: &Value, caps: OutputCaps, cancel: Arc<CancelToken>, background: &SessionBackground) -> ToolOutcome {
    let Some(command) = args["command"].as_str() else { return ToolOutcome::err("missing required argument: command") };
    let deadline = bash_deadline_for(args, Some(command));
    let cmd_logs = data_dir.join("cmd-logs");
    let full_preview = command.contains(".openmax/cmd-logs") || command.contains("/cmd-logs/") || { let s = cmd_logs.to_string_lossy(); !s.is_empty() && command.contains(s.as_ref()) };
    let cap = if caps.explicit_output_bytes.is_some() || command.contains("openmax --spec") { caps.command_bytes } else { caps.command_bytes.min(BASH_INLINE_CAP_BYTES) };
    let (result, allow_wake, oom_delta) = run_bash_process(
        data_dir, root, command, execution::timeout_secs(deadline.secs), cap, caps.idle_watch, cancel, background,
    ).await;
    match result {
        Err(err) => ToolOutcome::err(format!("{}{}", process_error_text(err), oom_note_suffix(oom_delta))),
        Ok(output) => {
            let mut outcome = render_bash_result_for(&output, deadline, cap, &background.noted, allow_wake, full_preview);
            if !output.oom_killed { outcome.output.push_str(&oom_note_suffix(oom_delta)); }
            outcome
        }
    }
}
#[cfg(test)]
fn render_bash_result(output: &ProcessOutput, deadline: BashDeadline, cap: usize, background_noted: &AtomicBool, allow_wake_exit: bool) -> ToolOutcome {
    render_bash_result_for(output, deadline, cap, background_noted, allow_wake_exit, false)
}
fn render_bash_result_for(output: &ProcessOutput, deadline: BashDeadline, cap: usize, background_noted: &AtomicBool, allow_wake_exit: bool, full_preview: bool) -> ToolOutcome {
    let heading = match &output.termination {
        Termination::Cancelled => return ToolOutcome::from_killed_process("command cancelled by user", output),
        Termination::Exited(status) => return exited_outcome_for(output, status, cap, background_noted, allow_wake_exit, full_preview),
        Termination::TimedOut => deadline.timed_out_heading_for(output.silent_before_timeout, output.had_output),
        Termination::Stuck { idle, running, after_memory_kill } => {
            let reason = if *after_memory_kill {
                format!("command stopped after {}s of inactivity following a kernel memory kill in its cgroup. Retry with less parallelism or a smaller workload.", idle.as_secs())
            } else {
                format!("command stopped: for {}s its processes used no CPU and read or wrote nothing, so it looked stuck.", idle.as_secs())
            };
            format!("{reason} Still running then: {}. Output until the stop:", named_procs(running))
        }
    };
    let (text, truncated) = render_process_output_for(output, cap, full_preview);
    let mut out = format!("{heading}\n{text}");
    if output.oom_killed { out.push_str("\n[env: oom_killed]"); }
    ToolOutcome::from_process(false, out, output, truncated)
}
fn background_and_wake_note(output: &ProcessOutput, background_noted: &AtomicBool) -> Option<String> {
    let bg = output.left_running.as_ref().map(|left| match left.detached.is_empty() {
        false => format!("[openmax: when this command returned, the processes it left in its process group were stopped: {}. Processes they started outside the group are still running: {}.]", named_procs(&left.stopped), named_procs(&left.detached)),
        true if background_noted.swap(true, std::sync::atomic::Ordering::Relaxed) => BACKGROUND_TERMINATED_AGAIN.to_string(),
        true => BACKGROUND_TERMINATED_NOTE.to_string(),
    });
    match (bg, output.woke_sleep.is_some()) {
        (Some(bg), true) => Some(format!("{bg}\n{WAKE_SLEEP_NOTE}")),
        (None, true) => Some(WAKE_SLEEP_NOTE.to_string()),
        (bg, false) => bg,
    }
}

/// Shared exit renderer for bash and external tools, appending the one-time or
/// short background-termination note while reserving its bytes in `cap`.
pub(crate) fn exited_outcome(output: &ProcessOutput, status: &std::process::ExitStatus, cap: usize, background_noted: &AtomicBool, allow_wake_exit: bool) -> ToolOutcome {
    exited_outcome_for(output, status, cap, background_noted, allow_wake_exit, false)
}
fn exited_outcome_for(output: &ProcessOutput, status: &std::process::ExitStatus, cap: usize, background_noted: &AtomicBool, allow_wake_exit: bool, full_preview: bool) -> ToolOutcome {
    let note = background_and_wake_note(output, background_noted);
    let oom_tag = (!status.success() && output.oom_killed).then_some("[env: oom_killed]");
    let reserved = note.as_ref().map_or(0, |n| n.len() + 1) + oom_tag.map_or(0, |t| t.len() + 1);
    let (text, truncated) = render_process_output_for(output, cap.saturating_sub(reserved).max(1), full_preview);
    let ok = status.success() || (allow_wake_exit && output.woke_sleep.is_some_and(|s| woke_sleep_exit(status, s)));
    let mut text = if ok { text } else { format!("{}\n{text}", describe_exit(status)) };
    for s in [note.as_deref(), (!ok).then_some(oom_tag).flatten()].into_iter().flatten() { text.push('\n'); text.push_str(s); }
    ToolOutcome::from_process(ok, text, output, truncated)
}
pub(crate) const WAKE_SLEEP_NOTE: &str = "[openmax: sleep ended early because the tracked background process(es) exited.]";
fn woke_sleep_exit(status: &std::process::ExitStatus, sig: i32) -> bool {
    #[cfg(unix)]
    let by_sig = std::os::unix::process::ExitStatusExt::signal(status) == Some(sig);
    #[cfg(not(unix))]
    let by_sig = false;
    status.code() == Some(128 + sig) || by_sig
}
/// First-time note explaining process-group cleanup on return and how to keep
/// background processes alive (`tmux` everywhere, `setsid` on Linux).
pub(crate) const BACKGROUND_TERMINATED_NOTE: &str = "[openmax: this command left running background processes, and they were terminated when it returned. Every bash or external tool call runs in its own process group and that group is cleaned up on exit, so `&`, `nohup` and `disown` do not survive the call. To keep something running, start it in a named tmux session you can inspect and reattach, or, on Linux only, detach it from the group with `setsid`.]";
/// Short self-contained reminder used on subsequent calls that leave background processes.
#[cfg(target_os = "linux")]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; `setsid` or a named tmux session keeps one running.]";
#[cfg(not(target_os = "linux"))]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; a named tmux session keeps one running.]";
/// Describe a non-success exit status, naming cross-platform Unix signals when killed.
pub(crate) fn describe_exit(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            // Only numbers that are identical on Linux and macOS get a name;
            // platform-divergent ones (e.g. SIGBUS: 7 vs 10) stay numeric
            // rather than risk a wrong label.
            let names = [(1, "HUP"), (2, "INT"), (4, "ILL"), (6, "ABRT"), (8, "FPE"), (9, "KILL"), (11, "SEGV"), (13, "PIPE"), (14, "ALRM"), (15, "TERM"), (24, "XCPU")];
            let name = names.iter().find(|(n, _)| *n == signal).map_or(String::new(), |(_, name)| format!(" (SIG{name})"));
            return format!("killed by signal {signal}{name}");
        }
    }
    format!("exit code {}", status.code().unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_started_file_mutation_settles_before_cancellation_returns() {
        let root = temp_project();
        let path = root.join("finished.txt");
        let written = path.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            std::fs::write(written, "settled").unwrap();
            ToolOutcome::ok("written".into())
        });
        let cancel = Arc::new(CancelToken::default());
        let mut settled = tokio::spawn(finish_file_task(task, true, cancel.clone()));
        started_rx.await.unwrap();
        cancel.cancel();
        let early = tokio::time::timeout(std::time::Duration::from_millis(50), &mut settled).await;
        let waited = early.is_err();
        release_tx.send(()).unwrap();
        let outcome = match early {
            Ok(result) => result.unwrap(),
            Err(_) => settled.await.unwrap(),
        };
        assert!(waited, "cancellation must not detach a started mutation");
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "settled");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The file tools read a path before they write it. A named pipe
    /// swapped in between held a plain write's open waiting for a reader,
    /// in a mutation Esc cannot cancel. The write itself refuses a pipe at
    /// once, with a reader attached or none, and leaves it a pipe.
    #[cfg(unix)]
    #[test]
    fn the_write_refuses_a_pipe_without_waiting_on_it() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
        let root = temp_project();
        let pipe = root.join("pipe");
        // On a failure, let a write still waiting on the pipe through, so its
        // thread ends, and take the project away.
        struct Cleanup(PathBuf, PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&self.1);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone(), pipe.clone());
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let target = pipe.clone();
        std::thread::spawn(move || {
            let alone = write_regular(&target, "pipe", b"x").err();
            let reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&target).unwrap();
            let attached = write_regular(&target, "pipe", b"x").err();
            drop(reader);
            let _ = done_tx.send((alone, attached));
        });
        let (alone, attached) =
            done_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the write must not wait on the pipe");
        let refusal = Some("pipe is a named pipe, not a regular file".to_string());
        assert_eq!(alone, refusal, "no reader attached");
        assert_eq!(attached, refusal, "a reader attached");
        assert!(std::fs::symlink_metadata(&pipe).unwrap().file_type().is_fifo());
    }

    /// A write in place truncates the file it has open, but reads the old
    /// contents it would put back through a second open of the path. A file
    /// renamed over the path in between must not lend its bytes, or a failed
    /// write would fill the first file with the second's contents and call
    /// them its own. The write is refused before anything is truncated.
    #[cfg(unix)]
    #[test]
    fn a_write_in_place_puts_back_only_the_file_it_writes() {
        let root = temp_project();
        let path = root.join("linked.txt");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::hard_link(&path, root.join("alias.txt")).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let meta = file.metadata().unwrap();
        std::fs::write(root.join("other.txt"), "other\n").unwrap();
        std::fs::rename(root.join("other.txt"), &path).unwrap();
        let refused = "cannot write linked.txt in place: its contents could not be read to put back if the write failed; linked.txt is unchanged";
        assert_eq!(write_in_place(&path, file, &meta, "linked.txt", b"new\n"), Err(refused.to_string()));
        assert_eq!(std::fs::read_to_string(root.join("alias.txt")).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "other\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file whose path is near the length limit leaves no room for the
    /// longer path of a temp file beside it, so no temp file can be made to
    /// replace it. It is still written, in place, as it was before writes
    /// went through a temp file.
    #[cfg(unix)]
    #[test]
    fn a_file_with_no_room_for_a_temp_path_beside_it_is_written_in_place() {
        let root = temp_project();
        // The longest path an open takes, NUL excluded. The file's path is
        // two bytes short of it; the temp path beside it is longer than the
        // file's by the id and suffix it adds.
        let limit = libc::PATH_MAX as usize - 1;
        let tail = "/a.txt".len();
        let mut dir = root.clone();
        // A byte short of where the filler after it would be empty: pushing
        // an empty name adds only a separator, and the path would come out
        // a byte short of its length.
        while dir.as_os_str().len() + 1 + 200 + 1 + tail < limit - 2 {
            dir.push("d".repeat(200));
        }
        dir.push("p".repeat(limit - 2 - tail - 1 - dir.as_os_str().len()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        assert_eq!(path.as_os_str().len(), limit - 2);
        std::fs::write(&path, "old\n").unwrap();
        let beside = std::fs::File::create(dir.join(format!("a.txt.{}.tmp", "0".repeat(32)))).unwrap_err();
        assert_eq!(beside.raw_os_error(), Some(libc::ENAMETOOLONG), "the temp path must not fit");
        assert_eq!(write_regular(&path, "a.txt", b"new\n"), Ok(()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.txt")], "nothing left beside it");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A replacement's temp file exists before it has the file's owner,
    /// group and mode, and whoever opens it in that window keeps reading
    /// what is written to it. Created with the default mode, a 0640 file's
    /// new contents would be open to every user for that window.
    #[cfg(unix)]
    #[test]
    fn a_replacement_opens_to_no_one_but_this_user_until_it_has_the_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_project();
        let path = root.join("secret.env");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        CREATED_MODE.with(|created| created.set(None));
        assert_eq!(write_regular(&path, "secret.env", b"new\n"), Ok(()));
        let created = CREATED_MODE.with(|created| created.take()).expect("replaced through a temp file");
        assert_eq!(created & 0o077, 0, "the temp file was created with mode {:o}", created & 0o7777);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An access control list as its Linux extended attribute holds it: a
    /// u32 version, 2, then per entry a u16 tag, a u16 permission set and a
    /// u32 id, all little-endian. The tags: 1 the owner, 2 a named user, 4
    /// the group, 8 a named group, 0x10 the mask, 0x20 everyone else; all
    /// but the named ones take the id u32::MAX.
    #[cfg(target_os = "linux")]
    fn acl_xattr(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        acl
    }

    #[cfg(target_os = "linux")]
    const ACL_ACCESS: &std::ffi::CStr = c"system.posix_acl_access";

    /// Set the extended attribute `name` of the file at `path` to `value`.
    #[cfg(target_os = "linux")]
    fn set_xattr(path: &Path, name: &std::ffi::CStr, value: &[u8]) -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` and `name` end in a NUL, and `value` holds
        // `value.len()` readable bytes.
        let set = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
        if set == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Whether a failed `set_xattr` of a list means the file system keeps
    /// none, so a test of lists has nothing to test there.
    #[cfg(target_os = "linux")]
    fn acls_unsupported(e: &std::io::Error, root: &Path) -> bool {
        let unsupported = e.raw_os_error() == Some(libc::ENOTSUP) || e.raw_os_error() == Some(libc::EOPNOTSUPP);
        if unsupported {
            eprintln!("skipped: the file system under {} keeps no access control lists", root.display());
        }
        unsupported
    }

    /// A temp file starts with its directory's default access control list,
    /// and the mode a replacement gives it lets the list's named entries in:
    /// a 0640 file with no list of its own would come out readable by the
    /// user the default names, while its mode still read 0640. The
    /// replacement takes the file's list instead, and this file has none.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_replacement_takes_no_access_control_list_from_its_directory() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = temp_project();
        let dir = root.join("shared");
        std::fs::create_dir(&dir).unwrap();
        let unnamed = u32::MAX;
        // The owner, user 12345 and the mask allow everything; the group and
        // everyone else read and search.
        let default = acl_xattr(&[(0x01, 7, unnamed), (0x02, 7, 12345), (0x04, 5, unnamed), (0x10, 7, unnamed), (0x20, 5, unnamed)]);
        if let Err(e) = set_xattr(&dir, c"system.posix_acl_default", &default) {
            assert!(acls_unsupported(&e, &root), "cannot set the directory's default list: {e}");
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let path = dir.join("secret.env");
        std::fs::write(&path, "old\n").unwrap();
        // Created in the directory, the file took its default list. Strip
        // it, so the file has no list of its own.
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: the descriptor stays open while `file` lives, and the name
        // ends in a NUL.
        let stripped = unsafe { libc::fremovexattr(file.as_raw_fd(), ACL_ACCESS.as_ptr()) };
        assert!(stripped == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA));
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(write_regular(&path, "shared/secret.env", b"new\n"), Ok(()));
        let meta = std::fs::metadata(&path).unwrap();
        assert_ne!(meta.ino(), inode, "replaced through a temp file");
        let acl = get_xattr(&std::fs::File::open(&path).unwrap(), ACL_ACCESS);
        assert_eq!(acl.map_err(|e| e.raw_os_error()), Err(Some(libc::ENODATA)), "the file took its directory's default list");
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file's own access control list survives its replacement byte for
    /// byte, so the users it lets in, and those it keeps out, stay so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_replacement_keeps_the_files_access_control_list() {
        use std::os::unix::fs::MetadataExt;
        let root = temp_project();
        let path = root.join("shared.txt");
        std::fs::write(&path, "old\n").unwrap();
        let unnamed = u32::MAX;
        // The owner reads and writes, user 12345 and the group read, and
        // everyone else is kept out.
        let acl = acl_xattr(&[(0x01, 6, unnamed), (0x02, 4, 12345), (0x04, 4, unnamed), (0x10, 4, unnamed), (0x20, 0, unnamed)]);
        if let Err(e) = set_xattr(&path, ACL_ACCESS, &acl) {
            assert!(acls_unsupported(&e, &root), "cannot set the file's list: {e}");
            let _ = std::fs::remove_dir_all(root);
            return;
        }
        let before = get_xattr(&std::fs::File::open(&path).unwrap(), ACL_ACCESS).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(write_regular(&path, "shared.txt", b"new\n"), Ok(()));
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode, "replaced through a temp file");
        let after = get_xattr(&std::fs::File::open(&path).unwrap(), ACL_ACCESS);
        assert_eq!(after.map_err(|e| e.raw_os_error()), Ok(before), "the file's list must survive");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A temp file takes the inheritable entries of its directory's access
    /// control list, which a write does not strip on macOS, and an entry
    /// that lets everyone read would leave a 0640 file readable by all. The
    /// file is written in place instead, and keeps the list it had: none.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_replacement_takes_no_access_control_list_from_its_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_project();
        let dir = root.join("shared");
        std::fs::create_dir(&dir).unwrap();
        let chmod = |args: &[&str], path: &Path| {
            let status = std::process::Command::new("/bin/chmod").args(args).arg(path).status().unwrap();
            assert!(status.success(), "chmod {args:?} failed");
        };
        chmod(&["+a", "everyone allow read,file_inherit"], &dir);
        let path = dir.join("secret.env");
        std::fs::write(&path, "old\n").unwrap();
        let listed = |path: &Path| has_acl(&std::fs::File::open(path).unwrap()).map_err(|e| e.to_string());
        assert_eq!(listed(&path), Ok(true), "a new file takes its directory's inheritable entry");
        // Strip it, so the file has no list of its own.
        chmod(&["-N"], &path);
        assert_eq!(listed(&path), Ok(false));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(write_regular(&path, "shared/secret.env", b"new\n"), Ok(()));
        // `ls -le` prints a line for each entry of a file's list after the
        // file's own line, and marks its mode with a + when it has one.
        let shown = std::process::Command::new("/bin/ls").arg("-le").arg(&path).output().unwrap();
        let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
        assert_eq!(shown.lines().count(), 1, "the file took its directory's entry: {shown}");
        assert!(!shown.split_whitespace().next().unwrap_or_default().ends_with('+'), "{shown}");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A rename over a file can be refused when writing it is not: an
    /// access control entry that denies deleting the file refuses the rename
    /// with `EACCES`. On macOS a file with an access control list is written
    /// in place before any rename is tried, since its list cannot be copied
    /// to a temp file there. The file is still written, in place, as it was
    /// before writes went through a temp file, and no temp file is left
    /// beside it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_the_rename_may_not_replace_is_written_in_place() {
        let root = temp_project();
        let path = root.join("guarded.txt");
        std::fs::write(&path, "old\n").unwrap();
        let acl = |flag: &str, entry: Option<&str>| {
            let status = std::process::Command::new("/bin/chmod").arg(flag).args(entry).arg(&path).status().unwrap();
            assert!(status.success(), "chmod {flag} {entry:?} failed");
        };
        acl("+a", Some("everyone deny delete"));
        let probe = root.join("probe.txt");
        std::fs::write(&probe, "probe\n").unwrap();
        let rename = std::fs::rename(&probe, &path);
        let written = write_regular(&path, "guarded.txt", b"new\n");
        let text = std::fs::read_to_string(&path);
        let names: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name()).collect();
        // Deletable again before any assertion, so a failure leaves nothing
        // that cannot be removed.
        acl("-N", None);
        assert_eq!(rename.map_err(|e| e.kind()), Err(std::io::ErrorKind::PermissionDenied), "the rename over it must be refused");
        assert_eq!(written, Ok(()));
        assert_eq!(text.unwrap(), "new\n");
        assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")), "nothing left beside it: {names:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Reading a device takes whatever it hands out for as long as it keeps
    /// coming, and a write to one is not a file edit. With the project at
    /// /dev, each file tool names the device and leaves it alone.
    #[cfg(unix)]
    #[test]
    fn file_tools_name_a_device() {
        let root = Path::new("/dev");
        let refusal = (false, "null is a device, not a regular file");
        let out = read_file(root, &json!({"path": "null"}));
        assert_eq!((out.ok, out.output.as_str()), refusal);
        let out = write_file(root, &json!({"path": "null", "content": "x\n"}));
        assert_eq!((out.ok, out.output.as_str()), refusal);
        let out = edit_file(root, &json!({"path": "null", "old_string": "a", "new_string": "b"}));
        assert_eq!((out.ok, out.output.as_str()), refusal);
    }

    #[test]
    fn edits_require_exact_whitespace_without_overlapping_fallbacks() {
        let root = temp_project();
        for (content, needle) in [
            ("if ready:\n    run()\n", "if ready:\nrun()"),
            ("items:\n  - first\n", "items:\n- first"),
            ("\tfirst\n\tsecond\n", "first\nsecond"),
            // CRLF files read LF needles as CRLF, but that never stacks with
            // indentation fuzzing, and a mixed-ending file stays exact.
            ("\tfirst\r\n\tsecond\r\n", "first\nsecond"),
            ("first\r\nsecond\nthird\r\n", "first\nsecond\nthird"),
            (" a\n a\n a\n a\n", "a\na\na"),
        ] {
            std::fs::write(root.join("exact.txt"), content).unwrap();
            let out = edit_file(&root, &json!({
                "path": "exact.txt", "old_string": needle, "new_string": "changed", "replace_all": true
            }));
            assert!(!out.ok, "non-exact edit unexpectedly succeeded: {content:?}");
            assert_eq!(std::fs::read_to_string(root.join("exact.txt")).unwrap(), content);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// An empty old_string matches between every pair of characters. The
    /// ambiguity error then steers the model to replace_all, which splices
    /// new_string between every character and corrupts the whole file.
    #[test]
    fn an_empty_old_string_is_refused_and_leaves_the_file_untouched() {
        let root = temp_project();
        let original = "abc\r\ndef\n";
        std::fs::write(root.join("keep.txt"), original).unwrap();
        for replace_all in [true, false] {
            let out = edit_file(&root, &json!({
                "path": "keep.txt", "old_string": "", "new_string": "X", "replace_all": replace_all
            }));
            assert!(!out.ok, "an empty old_string must be refused (replace_all={replace_all}): {}", out.output);
            assert!(out.output.contains("old_string is empty"), "{}", out.output);
            assert!(out.output.contains("write_file"), "the refusal names the whole-file tool: {}", out.output);
            assert!(!out.output.contains("replace_all"), "the refusal must not steer to replace_all: {}", out.output);
            assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), original.as_bytes());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// read_file shows lines without their \r, so text copied from it has
    /// bare LF breaks. On a CRLF file that copy must still match, and the
    /// replacement must keep the file's CRLF endings rather than splice LF
    /// lines into it.
    #[test]
    fn an_edit_copied_from_read_file_matches_a_crlf_file_and_keeps_crlf() {
        let root = temp_project();
        std::fs::write(root.join("win.txt"), "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        let read = read_file(&root, &json!({"path": "win.txt"}));
        assert!(read.ok && read.output.starts_with("[rev:"), "{}", read.output);
        let shown: Vec<&str> = strip_rev_header(&read.output)
            .lines()
            .map(|l| l.trim_start().split_once(' ').unwrap().1)
            .collect();
        let old_string = shown[..2].join("\n");
        assert_eq!(old_string, "alpha\nbeta", "read_file hides the \\r: {:?}", read.output);
        let out = edit_file(&root, &json!({
            "path": "win.txt", "old_string": old_string, "new_string": "alpha\nBETA\nbeta two"
        }));
        assert!(out.ok, "a two-line edit copied from read_file must match a CRLF file: {}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("win.txt")).unwrap(),
            "alpha\r\nBETA\r\nbeta two\r\ngamma\r\n"
        );

        // A single-line match whose replacement adds lines keeps CRLF too.
        let out = edit_file(&root, &json!({
            "path": "win.txt", "old_string": "gamma", "new_string": "gamma\ndelta"
        }));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("win.txt")).unwrap(),
            "alpha\r\nBETA\r\nbeta two\r\ngamma\r\ndelta\r\n"
        );

        // Uniqueness is judged on the CRLF form, exactly as before.
        std::fs::write(root.join("dup.txt"), "x\r\ny\r\nx\r\ny\r\n").unwrap();
        let out = edit_file(&root, &json!({"path": "dup.txt", "old_string": "x\ny", "new_string": "z"}));
        assert!(!out.ok && out.output.contains("matches 2 times"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("dup.txt")).unwrap(), "x\r\ny\r\nx\r\ny\r\n");
        let out = edit_file(&root, &json!({
            "path": "dup.txt", "old_string": "x\ny", "new_string": "z\nw", "replace_all": true
        }));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("dup.txt")).unwrap(), "z\r\nw\r\nz\r\nw\r\n");

        // Strings that differ only in line endings become the same edit once
        // read as CRLF, so they are refused like identical strings instead of
        // reporting a line-ending change that was never written.
        std::fs::write(root.join("ends.txt"), "a\r\nb\r\n").unwrap();
        for (old_string, new_string) in [("a\r\nb", "a\nb"), ("a\nb", "a\r\nb")] {
            let out = edit_file(&root, &json!({
                "path": "ends.txt", "old_string": old_string, "new_string": new_string
            }));
            assert!(!out.ok, "a line-ending-only edit must not report success: {}", out.output);
            assert!(out.output.contains("differ only in line endings"), "{}", out.output);
            assert_eq!(std::fs::read(root.join("ends.txt")).unwrap(), b"a\r\nb\r\n");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file mixing CRLF and LF explains mixed line endings when a multi-line
    /// miss cannot be matched uniquely (ambiguous or non-matching), while exact
    /// matches still apply untouched.
    #[test]
    fn a_mixed_ending_file_stays_exact_and_the_miss_says_why() {
        let root = temp_project();
        let original = "one\r\ntwo\nthree\r\none\r\ntwo\n";
        std::fs::write(root.join("mixed.txt"), original).unwrap();
        // Ambiguous after CRLF normalization (2 occurrences, 0 exact) falls through to mixed-endings hint.
        let out = edit_file(&root, &json!({"path": "mixed.txt", "old_string": "one\ntwo", "new_string": "1\n2"}));
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("mixes CRLF and LF line endings"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("mixed.txt")).unwrap(), original);
        // The text that does match exactly still edits, untouched otherwise.
        let out = edit_file(&root, &json!({"path": "mixed.txt", "old_string": "two\nthree", "new_string": "2\n3"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("mixed.txt")).unwrap(), "one\r\n2\n3\r\none\r\ntwo\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_normalized_whitespace_and_crlf_fallback() {
        let root = temp_project();

        // 1. Trailing spaces/tabs mismatch on a unique block succeeds with note.
        std::fs::write(root.join("ws.rs"), "fn alpha() {  \n    let x = 1;\t\n}\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "ws.rs",
            "old_string": "fn alpha() {\n    let x = 1;\n}",
            "new_string": "fn alpha() {\n    let x = 2;\n}"
        }));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("(matched after normalizing whitespace/CRLF)"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("ws.rs")).unwrap(), "fn alpha() {\n    let x = 2;\n}\n");

        // 2. Mixed-ending CRLF-dominant file matches LF old_string uniquely and preserves CRLF.
        std::fs::write(root.join("mixed_crlf.txt"), "one\r\ntwo\nthree\r\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "mixed_crlf.txt",
            "old_string": "one\ntwo",
            "new_string": "1\n2"
        }));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("(matched after normalizing whitespace/CRLF)"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("mixed_crlf.txt")).unwrap(), "1\r\n2\nthree\r\n");

        // 3. LF file with CRLF old_string/new_string normalizes and preserves LF.
        std::fs::write(root.join("lf.txt"), "one\ntwo\nthree\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "lf.txt",
            "old_string": "one\r\ntwo",
            "new_string": "1\r\n2"
        }));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("(matched after normalizing whitespace/CRLF)"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("lf.txt")).unwrap(), "1\n2\nthree\n");

        // 4. Ambiguous (>=2) normalized matches are refused without writing.
        let ambig = "fn dup() {  \n    1\n}\nfn dup() {\t\n    1\n}\n";
        std::fs::write(root.join("ambig.rs"), ambig).unwrap();
        let out = edit_file(&root, &json!({
            "path": "ambig.rs",
            "old_string": "fn dup() {\n    1\n}",
            "new_string": "fn dup() {\n    2\n}"
        }));
        assert!(!out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("ambig.rs")).unwrap(), ambig);

        // 5. Exact match is preferred over normalized fallback (no normalization note).
        std::fs::write(root.join("exact.rs"), "fn f() {}\nfn f() {}  \n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "exact.rs",
            "old_string": "fn f() {}\n",
            "new_string": "fn g() {}\n"
        }));
        assert!(out.ok, "{}", out.output);
        assert!(!out.output.contains("normalizing"), "exact match must take primary path: {}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("exact.rs")).unwrap(), "fn g() {}\nfn f() {}  \n");

        // 6. Inconsistent relative indentation is never normalized away.
        std::fs::write(root.join("lead.rs"), "fn indented() {\n    let x = 1;\n}\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "lead.rs",
            "old_string": "fn indented() {\nlet x = 1;\n}",
            "new_string": "fn changed() {\nlet x = 2;\n}"
        }));
        assert!(!out.ok, "{}", out.output);

        // 7. Whitespace-only old_string never uses normalized fallback.
        std::fs::write(root.join("blank.txt"), "a\n   \nb\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "blank.txt",
            "old_string": "  \t ",
            "new_string": "x"
        }));
        assert!(!out.ok, "{}", out.output);

        // 8. replace_all does not use normalized fallback.
        std::fs::write(root.join("all.txt"), "line  \nother\n").unwrap();
        let out = edit_file(&root, &json!({
            "path": "all.txt",
            "old_string": "line\nother",
            "new_string": "new\nother",
            "replace_all": true
        }));
        assert!(!out.ok, "{}", out.output);

        let _ = std::fs::remove_dir_all(root);
    }

    /// Several replacements in one call land together, each matched against
    /// the file as it was, and the result counts the lines they changed.
    #[test]
    fn one_edit_call_applies_several_replacements_together() {
        let root = temp_project();
        let original = "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n    two();\n}\n\nfn c() {}\n";
        std::fs::write(root.join("lib.rs"), original).unwrap();
        let out = edit_file(&root, &json!({"path": "lib.rs", "edits": [
            {"old_string": "fn c() {}", "new_string": "fn c() {\n    three();\n}"},
            {"old_string": "    one();", "new_string": "    uno();"},
            {"old_string": "two()", "new_string": "dos()", "replace_all": true},
        ]}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("lib.rs")).unwrap(),
            "fn a() {\n    uno();\n}\n\nfn b() {\n    dos();\n    dos();\n}\n\nfn c() {\n    three();\n}\n"
        );
        assert!(
            out.output.starts_with("edited lib.rs (+6 −4) [rev:")
                && out.output.ends_with("] L2, L6-7, L10-12"),
            "{}",
            out.output
        );
        let diff = out.diff.as_ref().expect("edit_file emits DiffInfo for the UI");
        assert_eq!((diff.path.as_str(), diff.added, diff.removed), ("lib.rs", 6, 4));
        assert!(diff.diff.contains("+    uno();") && diff.diff.contains("+    three();"), "{}", diff.diff);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A list is all or nothing: one replacement that cannot apply leaves
    /// the file as it was, and the error names which one and why.
    #[test]
    fn a_failed_replacement_in_a_list_writes_nothing_and_names_itself() {
        let root = temp_project();
        let original = "alpha\nbeta\ngamma\nbeta\n";
        std::fs::write(root.join("list.txt"), original).unwrap();
        for (edits, expected) in [
            (json!([{"old_string": "alpha", "new_string": "A"}, {"old_string": "delta", "new_string": "D"}]),
             "edit 2 of 2: old_string not found"),
            (json!([{"old_string": "alpha", "new_string": "A"}, {"old_string": "beta", "new_string": "B"}]),
             "edit 2 of 2: old_string matches 2 times"),
            (json!([{"old_string": "gamma", "new_string": "G"}, {"old_string": "", "new_string": "x"}]),
             "edit 2 of 2: old_string is empty"),
            (json!([{"old_string": "alpha", "new_string": "alpha"}]), "old_string and new_string are identical"),
            (json!([{"old_string": "alpha"}]), "edits[0] needs new_string with old_string or lines"),
            (json!("not a list"), "edits must be a list"),
        ] {
            let out = edit_file(&root, &json!({"path": "list.txt", "edits": edits}));
            assert!(!out.ok && out.output.starts_with(expected), "{expected:?}: {}", out.output);
            assert_eq!(std::fs::read_to_string(root.join("list.txt")).unwrap(), original);
        }
        // An edit that depends on another's output does not see it, and is
        // told so.
        let out = edit_file(&root, &json!({"path": "list.txt", "edits": [
            {"old_string": "alpha", "new_string": "omega"}, {"old_string": "omega", "new_string": "z"}]}));
        assert!(!out.ok && out.output.contains("as it was before this call"), "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("list.txt")).unwrap(), original);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A replacement that changes nothing does not cost the call: the others
    /// apply and the result names it. Only a call whose every replacement
    /// changes nothing is refused, and it writes nothing.
    #[test]
    fn a_replacement_that_changes_nothing_is_named_and_the_others_apply() {
        let root = temp_project();
        std::fs::write(root.join("n.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let out = edit_file(&root, &json!({"path": "n.txt", "edits": [
            {"old_string": "alpha", "new_string": "A"},
            {"old_string": "beta", "new_string": "beta"},
            {"old_string": "not in the file", "new_string": "not in the file"},
            {"old_string": "gamma", "new_string": "G"}]}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("n.txt")).unwrap(), "A\nbeta\nG\n");
        assert!(
            out.output.starts_with("edited n.txt (+2 −2) [rev:")
                && out.output.ends_with(
                    "] L1, L3\nedits 2, 3 of 4 changed nothing (old_string and new_string are identical); the others were applied"
                ),
            "{}",
            out.output
        );
        // Errors of the others keep their place in the list.
        let out = edit_file(&root, &json!({"path": "n.txt", "edits": [
            {"old_string": "A", "new_string": "A"}, {"old_string": "delta", "new_string": "D"}]}));
        assert!(!out.ok && out.output.starts_with("edit 2 of 2: old_string not found"), "{}", out.output);
        let out = edit_file(&root, &json!({"path": "n.txt", "edits": [
            {"old_string": "A", "new_string": "A"}, {"old_string": "G", "new_string": "G"}]}));
        assert_eq!((out.ok, out.output.as_str()), (false, "in every edit, old_string and new_string are identical"));
        assert_eq!(std::fs::read_to_string(root.join("n.txt")).unwrap(), "A\nbeta\nG\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Replacements that overlap have no single meaning, so the call is
    /// refused before anything is written, including the same text named
    /// twice; two that only touch are fine.
    #[test]
    fn overlapping_replacements_are_refused() {
        let root = temp_project();
        let original = "one two three\n";
        std::fs::write(root.join("o.txt"), original).unwrap();
        for (edits, expected) in [
            (json!([{"old_string": "one two", "new_string": "1 2"}, {"old_string": "two three", "new_string": "2 3"}]),
             "edits 1 and 2 overlap in o.txt"),
            (json!([{"old_string": "three", "new_string": "3"}, {"old_string": "three", "new_string": "III"}]),
             "edits 1 and 2 overlap in o.txt"),
            (json!([{"old_string": "e", "new_string": "E", "replace_all": true}, {"old_string": "hree", "new_string": "HREE"}]),
             "edits 1 and 2 overlap in o.txt"),
        ] {
            let out = edit_file(&root, &json!({"path": "o.txt", "edits": edits}));
            assert!(!out.ok && out.output.starts_with(expected), "{expected:?}: {}", out.output);
            assert_eq!(std::fs::read_to_string(root.join("o.txt")).unwrap(), original);
        }
        let out = edit_file(&root, &json!({"path": "o.txt", "edits": [
            {"old_string": "one ", "new_string": "1_"}, {"old_string": "two", "new_string": "2"}]}));
        assert!(out.ok, "adjacent replacements apply: {}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("o.txt")).unwrap(), "1_2 three\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An edit's result resends none of the file: however much it changes,
    /// the result is the summary line, and the counts are by line.
    #[test]
    fn an_edit_result_is_its_summary_line_alone() {
        let root = temp_project();
        let body: String = (1..=12).map(|n| format!("line {n}\n")).collect();
        std::fs::write(root.join("run.txt"), "head\nmarker\ntail\n").unwrap();
        let out = edit_file(&root, &json!({"path": "run.txt", "old_string": "marker\n", "new_string": body}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.starts_with("edited run.txt (+12 −1) [rev:") && out.output.ends_with("] L2-13"), "{}", out.output);
        assert!(out.diff.as_ref().is_some_and(|d| d.added == 12 && d.removed == 1 && d.diff.contains("+line 1")));

        std::fs::write(root.join("same.txt"), "aaaa\nb\n").unwrap();
        let out = edit_file(&root, &json!({"path": "same.txt", "old_string": "a", "new_string": "x", "replace_all": true}));
        assert!(out.output.starts_with("edited same.txt (+1 −1) [rev:") && out.output.ends_with("] L1"), "{}", out.output);

        let wide = format!("{}\n", "x".repeat(300));
        std::fs::write(root.join("wide.txt"), format!("{wide}keep\nkeep\nkeep\nkeep\nkeep\n").repeat(40)).unwrap();
        let out = edit_file(&root, &json!({"path": "wide.txt", "old_string": "x\n", "new_string": "y\n", "replace_all": true}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.starts_with("edited wide.txt (+40 −40) [rev:") && out.output.ends_with("] L1, L7, L13, ..."), "{}", out.output);

        // Trailing whitespace is reported ONLY when newly added lines introduce it (ignoring untouched lines & clean CRLF).
        std::fs::write(root.join("ws.txt"), "untouched   \nclean\nend\n").unwrap();
        let clean = edit_file(&root, &json!({"path": "ws.txt", "old_string": "clean", "new_string": "updated"}));
        assert!(clean.output.starts_with("edited ws.txt (+1 −1) [rev:") && clean.output.ends_with("] L2"), "{}", clean.output);
        let dirty = edit_file(&root, &json!({"path": "ws.txt", "old_string": "updated", "new_string": "updated  "}));
        assert!(dirty.output.starts_with("edited ws.txt (+1 −1) [rev:") && dirty.output.ends_with("] L2, trailing ws"), "{}", dirty.output);
        let del = edit_file(&root, &json!({"path": "ws.txt", "old_string": "updated  \n", "new_string": ""}));
        assert!(del.output.starts_with("edited ws.txt (+0 −1) [rev:") && del.output.ends_with("] L2"), "{}", del.output);

        // edit_file schema hints multi-file files[], exact edits (required old_string/new_string), and verify; omits dead rev/patch/lines (runtime still accepts them); grep keeps files_only.
        let schemas = tool_schemas().as_array().unwrap();
        let ef = schemas.iter().find(|t| t["function"]["name"] == "edit_file").unwrap();
        let ef_desc = ef["function"]["description"].as_str().unwrap();
        assert!(ef_desc.contains("files[]") && ef_desc.contains("verify"), "{ef_desc}");
        let ef_props = &ef["function"]["parameters"]["properties"];
        for dead in ["rev", "patch"] {
            assert!(ef_props.get(dead).is_none(), "edit_file schema omits low-adoption {dead} (runtime still accepts it): {ef_props}");
        }
        let edits_item = &ef_props["edits"]["items"];
        assert_eq!(edits_item["required"], json!(["old_string", "new_string"]), "{edits_item}");
        assert!(edits_item["properties"].get("lines").is_none(), "edit_file.edits omits lines from schema: {edits_item}");
        let fi_props = &ef_props["files"]["items"]["properties"];
        for k in ["path", "edits", "content"] {
            assert!(fi_props.get(k).is_some(), "edit_file.files.items must type {k}: {fi_props}");
        }
        assert_eq!(fi_props["edits"]["items"]["properties"]["old_string"]["type"].as_str(), Some("string"), "{fi_props}");
        assert_eq!(fi_props["edits"]["items"]["properties"]["new_string"]["type"].as_str(), Some("string"), "{fi_props}");
        assert!(ef_props["verify"]["description"].as_str().is_some_and(|d| d.contains("shell cmd")), "{ef_props}");
        assert!(fi_props.get("rev").is_none(), "edit_file.files.items omits redundant rev from schema (runtime still accepts it): {fi_props}");
        let rf = schemas.iter().find(|t| t["function"]["name"] == "read_file").unwrap();
        assert_eq!(rf["function"]["parameters"]["properties"]["files"]["items"]["properties"]["ranges"]["type"].as_str(), Some("array"));
        let gr = schemas.iter().find(|t| t["function"]["name"] == "grep").unwrap();
        assert!(gr["function"]["parameters"]["properties"].get("files_only").is_some(), "grep schema keeps files_only");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The single form reads and writes as it always has: its summary line
    /// and its errors are unchanged. A
    /// list may follow the top-level pair, and an empty pair beside a list
    /// is ignored, as is a list sent as a JSON string.
    #[test]
    fn the_single_form_is_unchanged_and_combines_with_a_list() {
        let root = temp_project();
        std::fs::write(root.join("s.txt"), "a\nb\nc\n").unwrap();
        let out = edit_file(&root, &json!({"path": "s.txt", "old_string": "b", "new_string": "B"}));
        assert!(out.ok && out.output.starts_with("edited s.txt (+1 −1) [rev:") && out.output.ends_with("] L2"), "{}", out.output);
        let out = edit_file(&root, &json!({"path": "s.txt", "old_string": "zzz", "new_string": "y"}));
        assert!(out.output.starts_with("old_string not found."), "{}", out.output);
        let out = edit_file(&root, &json!({"path": "s.txt"}));
        assert_eq!(out.output, "missing required arguments: old_string and new_string");

        let out = edit_file(&root, &json!({"path": "s.txt", "old_string": "a", "new_string": "A",
            "edits": [{"old_string": "c", "new_string": "C"}]}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("s.txt")).unwrap(), "A\nB\nC\n");
        let out = edit_file(&root, &json!({"path": "s.txt", "old_string": "", "new_string": "",
            "edits": "[{\"old_string\": \"B\", \"new_string\": \"b\"}]"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("s.txt")).unwrap(), "A\nb\nC\n");

        // A list on a CRLF file keeps CRLF.
        std::fs::write(root.join("w.txt"), "a\r\nb\r\nc\r\n").unwrap();
        let out = edit_file(&root, &json!({"path": "w.txt", "edits": [
            {"old_string": "a", "new_string": "A"}, {"old_string": "c", "new_string": "C\nD"}]}));
        assert!(out.ok, "{:?}", out.output);
        assert!(
            out.output.starts_with("edited w.txt (+3 −2) [rev:") && out.output.ends_with("] L1, L3-4") && !out.output.contains('\r'),
            "the summary line alone, with no \\r: {:?}",
            out.output
        );
        assert_eq!(std::fs::read_to_string(root.join("w.txt")).unwrap(), "A\r\nb\r\nC\r\nD\r\n");
        let _ = std::fs::remove_dir_all(root);
    }

    fn strip_rev_header(s: &str) -> &str {
        if s.starts_with("[rev:") {
            s.split_once('\n').map(|(_, rest)| rest).unwrap_or(s)
        } else {
            s
        }
    }

    fn strip_grep_revs(s: &str) -> String {
        let mut out = s
            .lines()
            .map(|l| match l.split_once(" [rev:") {
                Some((head, _)) if l.ends_with("]:") => format!("{head}:"),
                _ => l.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        if s.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    /// read_file in a call nothing cancels.
    fn read_file(root: &Path, args: &Value) -> ToolOutcome {
        super::read_file(root, args, OutputCaps::default(), &CancelToken::default())
    }

    /// edit_file in a call nothing cancels.
    fn edit_file(root: &Path, args: &Value) -> ToolOutcome {
        super::edit_file(root, args, &CancelToken::default())
    }

    /// A bash call in a session of its own, which no result has yet told
    /// about background processes.
    async fn bash_tool(
        data_dir: &Path,
        root: &Path,
        args: &Value,
        caps: OutputCaps,
        cancel: Arc<CancelToken>,
    ) -> ToolOutcome {
        run_bash(data_dir, root, args, caps, cancel, &SessionBackground::default()).await
    }

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmax-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // macOS temp dirs live behind a symlink; the tools compare walked
        // paths against the root, so hand them the physical path.
        let dir = dir.canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn alpha() {}\nfn alpha_two() {}\n").unwrap();
        std::fs::write(dir.join("src/deep/b.rs"), "fn alpha_three() {}\n").unwrap();
        std::fs::write(dir.join("docs/c.md"), "alpha in prose\n").unwrap();
        dir
    }

    #[test]
    fn glob_walk_root_uses_literal_prefix() {
        let root = temp_project();
        assert_eq!(glob_walk_root(&root, "src/**/*.rs"), root.join("src"));
        assert_eq!(glob_walk_root(&root, "src/deep/*.rs"), root.join("src/deep"));
        // No literal directory prefix: the whole project.
        assert_eq!(glob_walk_root(&root, "**/*.rs"), root);
        assert_eq!(glob_walk_root(&root, "README.md"), root);
        // Escaping or absolute prefixes fall back to the full (safe) walk.
        assert_eq!(glob_walk_root(&root, "../elsewhere/*.rs"), root);
        assert_eq!(glob_walk_root(&root, "/etc/*.conf"), root);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn glob_scoped_pattern_finds_nested_files() {
        let root = temp_project();
        let out = glob_tool(&root, &json!({"pattern": "src/**/*.rs"}));
        assert!(out.ok);
        assert!(out.output.contains("src/a.rs"), "{}", out.output);
        assert!(out.output.contains("src/deep/b.rs"), "{}", out.output);
        assert!(!out.output.contains("docs/c.md"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// No glob result says how its paths are ordered, so only the tool's
    /// description tells the model. The order matters: recent edits come
    /// first, and past MAX_RESULTS the listed paths are the most recently
    /// modified ones. The description and the order must agree.
    #[test]
    fn glob_lists_newest_first_as_its_description_says() {
        let root = temp_project();
        std::fs::write(root.join("src/c.rs"), "").unwrap();
        let now = std::time::SystemTime::now();
        // Newest first here is neither path order nor its reverse.
        for (path, age_secs) in [("src/c.rs", 100), ("src/a.rs", 200), ("src/deep/b.rs", 300)] {
            let file = std::fs::File::options().write(true).open(root.join(path)).unwrap();
            file.set_modified(now - std::time::Duration::from_secs(age_secs)).unwrap();
        }
        let out = glob_tool(&root, &json!({"pattern": "**/*.rs"}));
        assert_eq!(out.output, "src/c.rs\nsrc/a.rs\nsrc/deep/b.rs", "glob lists the newest file first");
        let glob = tool_schemas()
            .as_array()
            .expect("schemas are an array")
            .iter()
            .find(|tool| tool["function"]["name"] == "glob")
            .expect("glob is a built-in tool");
        let description = glob["function"]["description"].as_str().unwrap_or_default();
        assert!(description.contains("newest first"), "glob's description must state its order: {description}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Models routinely scope patterns "./like/this" or "/like/this"; both
    /// must mean project-root-relative rather than silently matching nothing.
    #[test]
    fn scoped_pattern_prefixes_are_normalized() {
        let root = temp_project();
        let out = glob_tool(&root, &json!({"pattern": "./src/**/*.rs"}));
        assert!(out.ok && out.output.contains("src/a.rs"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": "/src/*.rs"}));
        assert!(out.ok && out.output.contains("src/a.rs"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "alpha", "glob": "./src/*.rs"}));
        assert!(out.ok && strip_grep_revs(&out.output).contains("src/a.rs:\n1: "), "{}", out.output);
        // Normalization happens before the .git refusal, not instead of it.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "x\n").unwrap();
        let out = glob_tool(&root, &json!({"pattern": "./.git/config"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        // The normalizer's own shape.
        assert_eq!(normalize_pattern("././x"), "x");
        assert_eq!(normalize_pattern(".//x"), "x");
        assert_eq!(normalize_pattern(".git/x"), ".git/x");
        assert_eq!(normalize_pattern("**/*.rs"), "**/*.rs");
        // A pattern that is nothing but scope prefixes cannot match anything;
        // saying "no files matched" would read as a fact about the project.
        for empty in ["", "/", "./", "/./", ".//"] {
            let out = glob_tool(&root, &json!({"pattern": empty}));
            assert!(!out.ok, "{empty:?}: {}", out.output);
            assert!(out.output.contains("empty glob pattern"), "{empty:?}: {}", out.output);
            let out = grep_tool(&root, &json!({"pattern": "alpha", "glob": empty}));
            assert!(!out.ok, "{empty:?}: {}", out.output);
            assert!(out.output.contains("empty glob filter"), "{empty:?}: {}", out.output);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grep_output_is_sorted_and_complete() {
        let root = temp_project();
        let out = grep_tool(&root, &json!({"pattern": "alpha"}));
        assert!(out.ok);
        assert_eq!(
            strip_grep_revs(&out.output),
            "docs/c.md:\n1: alpha in prose\nsrc/a.rs:\n1: fn alpha() {}\n2: fn alpha_two() {}\nsrc/deep/b.rs:\n1: fn alpha_three() {}\n",
            "results must be grouped by file in deterministic (path, line) order"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file grep passes over can hold the match, so a search that skipped
    /// it must say so instead of answering "no matches".
    #[test]
    fn grep_counts_the_files_it_could_not_search() {
        let root = temp_project();
        let filler = "padding line without the word\n";
        let big = filler.repeat(MAX_FILE_BYTES as usize / filler.len() + 1) + "needle\n";
        std::fs::write(root.join("docs/huge.log"), big).unwrap();
        std::fs::write(root.join("docs/latin1.txt"), b"needle caf\xe9\n").unwrap();

        let out = grep_tool(&root, &json!({"pattern": "needle"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            "no matches\n… not searched: 1 file over 1.5 MB, 1 file not UTF-8 text",
            "skipped files are counted by reason"
        );

        // The note follows the hits, and counts every file of a reason.
        std::fs::write(root.join("docs/latin1-2.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(root.join("src/needle.rs"), "// needle\n").unwrap();
        let out = grep_tool(&root, &json!({"pattern": "needle"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            strip_grep_revs(&out.output),
            "src/needle.rs:\n1: // needle\n… not searched: 1 file over 1.5 MB, 2 files not UTF-8 text\n"
        );

        // A search that read every candidate carries no note.
        let out = grep_tool(&root, &json!({"pattern": "needle", "path": "src"}));
        assert_eq!(strip_grep_revs(&out.output), "src/needle.rs:\n1: // needle\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The ignore crate reads .gitignore only inside a git repository by
    /// default, so in a project without one grep and glob walked
    /// node_modules and build output the project had ignored.
    #[test]
    fn grep_and_glob_honor_gitignore_without_a_git_repository() {
        let root = temp_project();
        std::fs::write(root.join(".gitignore"), "node_modules/\nbuild/\n").unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "alpha_vendored\n").unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.js"), "alpha_vendored\n").unwrap();
        std::fs::write(root.join("src/app.js"), "alpha_vendored\n").unwrap();

        let out = glob_tool(&root, &json!({"pattern": "**/*.js"}));
        assert_eq!(out.output, "src/app.js", "ignored directories are not listed");
        let out = grep_tool(&root, &json!({"pattern": "alpha_vendored"}));
        assert_eq!(strip_grep_revs(&out.output), "src/app.js:\n1: alpha_vendored\n", "ignored directories are not searched");

        // A walk that starts below the root still applies the root's rules,
        // and a path named outright is searched even though they ignore it.
        std::fs::create_dir_all(root.join("src/build")).unwrap();
        std::fs::write(root.join("src/build/gen.js"), "alpha_vendored\n").unwrap();
        let out = glob_tool(&root, &json!({"pattern": "src/**/*.js"}));
        assert_eq!(out.output, "src/app.js", "a scoped glob applies the root's .gitignore");
        let out = grep_tool(&root, &json!({"pattern": "alpha_vendored", "path": "src"}));
        assert_eq!(strip_grep_revs(&out.output), "src/app.js:\n1: alpha_vendored\n", "a scoped grep applies the root's .gitignore");
        let out = grep_tool(&root, &json!({"pattern": "alpha_vendored", "path": "build"}));
        assert_eq!(strip_grep_revs(&out.output), "build/out.js:\n1: alpha_vendored\n", "a named path is searched");

        // Inside a repository the rules stop at its root as before: a
        // .gitignore above it, such as a home directory's "*", must not hide
        // the project.
        let outer = outside_dir();
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::write(outer.join(".gitignore"), "*\n").unwrap();
        let project = outer.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "fn alpha() {}\n").unwrap();
        let out = glob_tool(&project, &json!({"pattern": "**/*.rs"}));
        assert_eq!(out.output, "src/lib.rs");
        let out = grep_tool(&project, &json!({"pattern": "alpha"}));
        assert_eq!(strip_grep_revs(&out.output), "src/lib.rs:\n1: fn alpha() {}\n");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outer);
    }

    /// Outside a repository nothing marks where git's rules stop, so a walker
    /// told to read .gitignore there read every one up to the filesystem
    /// root. git applies none of them, and one that ignores `*` (a home
    /// directory whose dotfiles are tracked from elsewhere) hid the whole
    /// project: glob and grep answered as if it were empty.
    #[test]
    fn a_gitignore_above_a_project_without_git_cannot_hide_it() {
        let outer = outside_dir();
        std::fs::write(outer.join(".gitignore"), "*\n").unwrap();
        // A .ignore file applies from any ancestor, as it always has.
        std::fs::write(outer.join(".ignore"), "*.secret\n").unwrap();
        let project = outer.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(project.join("src/key.secret"), "alpha\n").unwrap();

        for pattern in ["**/*", "src/*"] {
            let out = glob_tool(&project, &json!({"pattern": pattern}));
            assert_eq!(out.output, "src/lib.rs", "glob {pattern}");
        }
        for path in [".", "src"] {
            let out = grep_tool(&project, &json!({"pattern": "alpha", "path": path}));
            assert_eq!(strip_grep_revs(&out.output), "src/lib.rs:\n1: fn alpha() {}\n", "grep in {path}");
        }
        let _ = std::fs::remove_dir_all(outer);
    }

    /// The walker passes an entry when no ignore file it read ignores it,
    /// though one may whitelist it, and a nearer file outranks a farther
    /// one. A rule from above a scoped walk pruned such an entry on its own,
    /// so a glob or grep scoped below the root answered "no matches" for a
    /// file the unscoped one found.
    #[test]
    fn a_scoped_walk_ranks_ignore_files_as_a_whole_project_walk_does() {
        let outer = outside_dir();
        // Every .ignore outranks every .gitignore, however near.
        std::fs::write(outer.join(".ignore"), "*.secret\n").unwrap();
        let project = outer.join("project");
        std::fs::create_dir_all(project.join("src/gen")).unwrap();
        std::fs::write(project.join(".gitignore"), "*.gen\n").unwrap();
        // drop.gen stays ignored: nothing nearer than the root's rule names it.
        std::fs::write(project.join("src/.gitignore"), "!keep.gen\n!key.secret\n").unwrap();
        for file in ["keep.gen", "drop.gen", "key.secret"] {
            std::fs::write(project.join("src/gen").join(file), "needle\n").unwrap();
        }

        for pattern in ["**/*.{gen,secret}", "src/**/*.{gen,secret}", "src/gen/*.{gen,secret}"] {
            let out = glob_tool(&project, &json!({"pattern": pattern}));
            assert_eq!(out.output, "src/gen/keep.gen", "glob {pattern}");
        }
        for path in [".", "src", "src/gen"] {
            let out = grep_tool(&project, &json!({"pattern": "needle", "path": path}));
            assert_eq!(strip_grep_revs(&out.output), "src/gen/keep.gen:\n1: needle\n", "grep in {path}");
        }
        let _ = std::fs::remove_dir_all(outer);
    }

    /// A .ignore that whitelists an entry outranks a .gitignore that ignores
    /// it, wherever each file sits. The walker pruned on a .gitignore inside
    /// the walk before a .ignore above the walk root could keep the entry,
    /// so a scoped glob or grep missed a file the unscoped one found, and a
    /// .ignore above the project root lost to the project's own .gitignore.
    #[test]
    fn an_ignore_file_above_the_walk_outranks_a_gitignore_inside_it() {
        let outer = outside_dir();
        std::fs::write(outer.join(".ignore"), "!keep.out\n").unwrap();
        let project = outer.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join(".ignore"), "!keep.gen\n").unwrap();
        std::fs::write(project.join("src/.gitignore"), "*.gen\n*.out\n").unwrap();
        for file in ["keep.gen", "drop.gen", "keep.out", "drop.out"] {
            std::fs::write(project.join("src").join(file), format!("{file}\n")).unwrap();
        }

        for ext in ["gen", "out"] {
            for pattern in [format!("**/*.{ext}"), format!("src/*.{ext}")] {
                let out = glob_tool(&project, &json!({"pattern": pattern}));
                assert_eq!(out.output, format!("src/keep.{ext}"), "glob {pattern}");
            }
            for path in [".", "src"] {
                let out = grep_tool(&project, &json!({"pattern": format!("^(keep|drop)\\.{ext}$"), "path": path}));
                assert_eq!(strip_grep_revs(&out.output), format!("src/keep.{ext}:\n1: keep.{ext}\n"), "grep {ext} in {path}");
            }
        }
        let _ = std::fs::remove_dir_all(outer);
    }

    /// git applies the user's global excludes only inside a repository. A
    /// walker told to read .gitignore outside one applied them there too, so
    /// a project without git lost every file they name (`*.log`, `.env`)
    /// from glob and grep without a word.
    #[cfg(unix)]
    #[test]
    fn global_git_excludes_apply_only_inside_a_repository() {
        const CHILD: &str = "OPENMAX_TEST_GLOBAL_EXCLUDES";
        if std::env::var_os(CHILD).is_none() {
            // The excludes file is found through HOME and XDG_CONFIG_HOME,
            // which every test in this process shares: run this test in a
            // child whose HOME and XDG_CONFIG_HOME lead to one naming *.log.
            let home = outside_dir();
            std::fs::create_dir_all(home.join(".config/git")).unwrap();
            std::fs::write(home.join(".config/git/ignore"), "*.log\n").unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tools::tests::global_git_excludes_apply_only_inside_a_repository"])
                .env(CHILD, "1")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&home);
            let stdout = String::from_utf8_lossy(&child.stdout);
            // "1 passed" rules out a filter that matched nothing and exited 0.
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        let project = outside_dir();
        std::fs::write(project.join("notes.log"), "alpha\n").unwrap();
        let out = glob_tool(&project, &json!({"pattern": "**/*.log"}));
        assert_eq!(out.output, "notes.log", "glob outside a repository");
        let out = grep_tool(&project, &json!({"pattern": "alpha"}));
        assert_eq!(strip_grep_revs(&out.output), "notes.log:\n1: alpha\n", "grep outside a repository");
        // Inside one they apply, as git applies them.
        std::fs::create_dir_all(project.join(".git")).unwrap();
        let out = glob_tool(&project, &json!({"pattern": "**/*.log"}));
        assert_eq!(out.output, "no files matched", "glob inside a repository");
        let out = grep_tool(&project, &json!({"pattern": "alpha"}));
        assert_eq!(out.output, "no matches", "grep inside a repository");
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn grep_caps_results_with_notice() {
        let root = temp_project();
        let mut big = String::new();
        for i in 0..(MAX_GREP_RESULTS + 20) {
            big.push_str(&format!("alpha line {i}\n"));
        }
        std::fs::write(root.join("big.txt"), big).unwrap();
        let out = grep_tool(&root, &json!({"pattern": "alpha", "glob": "*.txt"}));
        assert!(out.ok);
        assert!(
            out.output.ends_with(&format!(
                "… the first {MAX_GREP_RESULTS} of {} matches in 1 file, by path; narrow it with path, glob or a more specific pattern\n",
                MAX_GREP_RESULTS + 20
            )),
            "{}",
            out.output
        );
        let hits = out.output.lines().filter(|l| l.contains("alpha line")).count();
        assert_eq!(hits, MAX_GREP_RESULTS, "{}", out.output);
        assert_eq!(out.output.lines().filter(|&l| l == "big.txt:").count(), 1, "{}", out.output);
        // Exactly as many hits as the cap cuts nothing, so nothing says so.
        std::fs::write(root.join("big.txt"), "alpha\n".repeat(MAX_GREP_RESULTS)).unwrap();
        let out = grep_tool(&root, &json!({"pattern": "alpha", "glob": "*.txt"}));
        assert_eq!(out.output.lines().count(), MAX_GREP_RESULTS + 1, "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A capped search shows the first hits in path and line order, the same
    /// on every run however the threads that search are scheduled.
    #[test]
    fn a_capped_grep_shows_the_same_first_hits_every_run() {
        let root = temp_project();
        for d in 0..8 {
            std::fs::create_dir_all(root.join(format!("d{d}"))).unwrap();
            for f in 0..40 {
                std::fs::write(root.join(format!("d{d}/f{f:02}.txt")), "beta\nnone\nbeta\n".repeat(10)).unwrap();
            }
        }
        let first = grep_tool(&root, &json!({"pattern": "beta"})).output;
        assert!(first.starts_with("d0/f00.txt:\n1: beta\n3: beta\n"), "{first}");
        // Multi-file fairness caps each file at MAX_GREP_PER_FILE (8): 8 hits in f00..f04 (with [+12 more]),
        // then 5 hits in f05 (with [+15 more]) totaling MAX_GREP_RESULTS (45).
        assert!(first.contains("[+12 more in d0/f00.txt]\n"), "{first}");
        let sixth = first.split_once("d0/f05.txt:\n").expect("sixth file header").1;
        assert!(sixth.contains("\n7: beta\n") && !sixth.contains("\n9: beta\n"), "{first}");
        assert!(sixth.contains("[+15 more in d0/f05.txt]\n"), "{first}");
        assert!(
            first.ends_with(&format!(
                "the first {MAX_GREP_RESULTS} of 6400 matches in 320 files, by path; narrow it with path, glob or a more specific pattern\n"
            )),
            "{first}"
        );
        for _ in 0..20 {
            assert_eq!(grep_tool(&root, &json!({"pattern": "beta"})).output, first);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grep_files_only_context_hunks_and_byte_cap() {
        let root = temp_project();
        std::fs::write(
            root.join("ctx.txt"),
            "L1\nL2\nHIT_A\nL4\nHIT_B\nL6\nL7\nL8\nL9\nL10\nHIT_C\nL12\n",
        )
        .unwrap();

        // 1. context=1 deduplicates overlapping ranges (L4 between HIT_A and HIT_B) and separates disjoint hunks with `--`.
        let out = grep_tool(&root, &json!({"pattern": "HIT_", "path": "ctx.txt", "context": 1}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            strip_grep_revs(&out.output),
            "ctx.txt:\n2- L2\n3: HIT_A\n4- L4\n5: HIT_B\n6- L6\n--\n10- L10\n11: HIT_C\n12- L12\n"
        );

        // 2. context is clamped to MAX_GREP_CONTEXT (5): passing 99 does not panic or exceed 5 lines before/after.
        let out_hi = grep_tool(&root, &json!({"pattern": "HIT_C", "path": "ctx.txt", "context": 99}));
        assert!(out_hi.ok, "{}", out_hi.output);
        assert!(out_hi.output.contains("6- L6\n"), "5 lines before line 11: {}", out_hi.output);
        assert!(!out_hi.output.contains("5- HIT_B\n"), "clamped at 5 lines before: {}", out_hi.output);

        // 3. MAX_GREP_BYTES bounds long match bursts cleanly with truncation trailer.
        let wide = format!("MATCH {}\n", "w".repeat(280));
        std::fs::write(root.join("wide.txt"), wide.repeat(60)).unwrap();
        let out = grep_tool(&root, &json!({"pattern": "MATCH", "path": "wide.txt"}));
        assert!(out.ok, "{}", out.output);
        let (body, trailer) = out.output.trim_end_matches('\n').rsplit_once('\n').unwrap();
        assert!(body.len() <= MAX_GREP_BYTES, "body {} > {MAX_GREP_BYTES}", body.len());
        assert!(trailer.contains("output limit reached after"), "{trailer}");
        assert!(trailer.contains("of 60 matches in 1 file"), "{trailer}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn collect_file_hits_streams_without_context_and_captures_overlapping_context() {
        let re = regex::Regex::new("MATCH").unwrap();

        // context == 0 counts every match in the file while retaining only MAX_GREP_RESULTS hits with empty context.
        let mut many = String::new();
        for i in 1..=300 {
            if i % 4 == 0 {
                many.push_str(&format!("  MATCH line {i}  \n"));
            } else {
                many.push_str(&format!("filler {i}\n"));
            }
        }
        let (found0, hits0) = collect_file_hits(&many, &re, 0);
        assert_eq!(found0, 75);
        assert_eq!(hits0.len(), MAX_GREP_RESULTS);
        assert_eq!(hits0[0].0, 4);
        assert_eq!(hits0[0].1.line, "MATCH line 4");
        assert!(hits0[0].1.before.is_empty() && hits0[0].1.after.is_empty());
        assert_eq!(hits0[MAX_GREP_RESULTS - 1].0, MAX_GREP_RESULTS * 4);

        // context > 0 captures start/end boundaries, overlapping matches, and after-context on the 50th kept hit.
        let sample = "MATCH first\nb\nc\nd\nMATCH mid1\nf\nMATCH mid2\nh\ni\nMATCH last\n";
        let (found2, hits2) = collect_file_hits(sample, &re, 2);
        assert_eq!(found2, 4);
        assert_eq!(hits2[0].0, 1);
        assert!(hits2[0].1.before.is_empty());
        assert_eq!(hits2[0].1.after, vec![(2, "b".into()), (3, "c".into())]);
        assert_eq!(hits2[1].0, 5);
        assert_eq!(hits2[1].1.before, vec![(3, "c".into()), (4, "d".into())]);
        assert_eq!(hits2[1].1.after, vec![(6, "f".into()), (7, "MATCH mid2".into())]);
        assert_eq!(hits2[2].0, 7);
        assert_eq!(hits2[2].1.before, vec![(5, "MATCH mid1".into()), (6, "f".into())]);
        assert_eq!(hits2[2].1.after, vec![(8, "h".into()), (9, "i".into())]);
        assert_eq!(hits2[3].0, 10);
        assert_eq!(hits2[3].1.before, vec![(8, "h".into()), (9, "i".into())]);
        assert!(hits2[3].1.after.is_empty());

        let (found_capped, hits_capped) = collect_file_hits(&many, &re, 2);
        assert_eq!(found_capped, 75);
        assert_eq!(hits_capped.len(), MAX_GREP_RESULTS);
        let (last_ln, last_hit) = &hits_capped[MAX_GREP_RESULTS - 1];
        assert_eq!(*last_ln, MAX_GREP_RESULTS * 4);
        assert_eq!(
            last_hit.after,
            vec![(last_ln + 1, format!("filler {}", last_ln + 1)), (last_ln + 2, format!("filler {}", last_ln + 2))]
        );
    }

    /// The extension surface lives in dot-directories. A search that skips
    /// them makes the agent blind to the capabilities it wrote, so hidden
    /// files must be visible to glob and grep while `.git` never is.
    #[test]
    fn glob_and_grep_see_hidden_files_but_never_git() {
        let root = temp_project();
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(root.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
        std::fs::create_dir_all(root.join(".openmax/tools")).unwrap();
        std::fs::write(root.join(".openmax/tools/fetch.toml"), "name = \"fetch_page\"\n").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "fetch_page in git internals\n").unwrap();

        let out = glob_tool(&root, &json!({"pattern": "**/*.yml"}));
        assert!(out.output.contains(".github/workflows/ci.yml"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": "**/*.toml"}));
        assert!(out.output.contains(".openmax/tools/fetch.toml"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": "**/*"}));
        assert!(!out.output.contains(".git/"), "{}", out.output);

        let out = grep_tool(&root, &json!({"pattern": "fetch_page"}));
        assert!(strip_grep_revs(&out.output).contains(".openmax/tools/fetch.toml:\n1: "), "{}", out.output);
        assert!(!out.output.contains(".git/config"), "{}", out.output);

        // Scoping a search at or under .git must not sidestep the walker's
        // filter, which never sees the walk root itself.
        let out = glob_tool(&root, &json!({"pattern": ".git/config"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": ".git/**"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "fetch_page", "path": ".git"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "fetch_page", "path": ".git/hooks"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A symlink inside the project can alias .git without naming it; the
    /// canonical path is the authority for the exclusion.
    #[cfg(unix)]
    #[test]
    fn scoped_symlink_to_git_is_still_excluded() {
        let root = temp_project();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "fetch_page in git internals\n").unwrap();
        std::os::unix::fs::symlink(root.join(".git"), root.join("gitlink")).unwrap();

        let out = grep_tool(&root, &json!({"pattern": "fetch_page", "path": "gitlink"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": "gitlink/*"}));
        assert!(!out.ok && out.output.contains("excluded from search"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    fn outside_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmax-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// A dangling link does not "exist" to `Path::exists`, so its name used to
    /// pass the root check as a not-yet-created file, and the write then
    /// followed it and created the target outside the project. A cloned
    /// repository can ship such a link.
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_cannot_carry_a_write_outside_the_root() {
        let root = temp_project();
        let outside = outside_dir();
        std::os::unix::fs::symlink(outside.join("planted.txt"), root.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing"), root.join("cache")).unwrap();
        // A link to a dangling link is the same escape one hop later.
        std::os::unix::fs::symlink("notes.txt", root.join("relay.txt")).unwrap();
        // A trailing separator or "." on the path, or on a link's target,
        // makes lstat follow the final link: its name must not pass as a
        // file that does not exist yet.
        std::os::unix::fs::symlink("notes.txt/", root.join("trail.txt")).unwrap();

        let paths =
            ["notes.txt", "cache/planted.txt", "relay.txt", "src/../notes.txt", "notes.txt/", "notes.txt/.", "trail.txt"];
        for path in paths {
            let out = write_file(&root, &json!({"path": path, "content": "x\n"}));
            assert!(!out.ok, "{path}: write through a dangling link succeeded: {}", out.output);
            assert!(out.output.contains("path escapes the project root"), "{path}: {}", out.output);
        }
        let out = edit_file(&root, &json!({"path": "notes.txt", "old_string": "a", "new_string": "b"}));
        assert!(!out.ok, "{}", out.output);
        assert!(!outside.join("planted.txt").exists(), "a write landed outside the root");
        assert!(!outside.join("missing").exists(), "a directory was created outside the root");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    /// `is_file` and `read_to_string` follow links, so a link inside the
    /// project to a file outside it used to be read by grep and listed by
    /// glob. A glob prefix that leaves the project through a link must be
    /// refused as the escape it is.
    #[cfg(unix)]
    #[test]
    fn search_tools_do_not_follow_symlinks_out_of_the_root() {
        let root = temp_project();
        let outside = outside_dir();
        std::fs::write(outside.join("secret.txt"), "alpha outside the project\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("vendor")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("docs/leak.txt")).unwrap();

        let out = grep_tool(&root, &json!({"pattern": "outside the project"}));
        assert!(out.ok && out.output == "no matches", "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "outside the project", "path": "docs"}));
        assert!(out.ok && out.output == "no matches", "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "alpha", "path": "vendor"}));
        assert!(!out.ok && out.output.contains("path escapes the project root"), "{}", out.output);

        let out = glob_tool(&root, &json!({"pattern": "**/*.txt"}));
        assert!(!out.output.contains("leak.txt"), "{}", out.output);
        // The refusal names the escape; it is not a .git exclusion.
        for pattern in ["vendor/**", "vendor/*.txt"] {
            let out = glob_tool(&root, &json!({"pattern": pattern}));
            assert!(!out.output.contains("secret.txt"), "{pattern}: {}", out.output);
            assert!(!out.ok && out.output.contains("path escapes the project root"), "{pattern}: {}", out.output);
        }

        let out = list_dir(&root, &json!({"path": "vendor"}));
        assert!(!out.ok && out.output.contains("path escapes the project root"), "{}", out.output);
        let out = read_file(&root, &json!({"path": "docs/leak.txt"}));
        assert!(!out.ok && out.output.contains("path escapes the project root"), "{}", out.output);
        // A trailing separator or "." must not hide the link's final hop.
        for path in ["docs/leak.txt/", "docs/leak.txt/."] {
            let out = read_file(&root, &json!({"path": path}));
            assert!(!out.ok && out.output.contains("path escapes the project root"), "{path}: {}", out.output);
            let out = edit_file(&root, &json!({"path": path, "old_string": "alpha", "new_string": "beta"}));
            assert!(!out.ok && out.output.contains("path escapes the project root"), "{path}: {}", out.output);
            let out = grep_tool(&root, &json!({"pattern": "alpha", "path": path}));
            assert!(!out.ok && out.output.contains("path escapes the project root"), "{path}: {}", out.output);
        }
        assert_eq!(std::fs::read_to_string(outside.join("secret.txt")).unwrap(), "alpha outside the project\n");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    /// Confinement judges where a link lands, not that it is a link: links
    /// that stay in the project work in every file tool, dangling or not.
    #[cfg(unix)]
    #[test]
    fn symlinks_that_stay_in_the_root_keep_working() {
        let root = temp_project();
        std::os::unix::fs::symlink(root.join("src"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink("src/a.rs", root.join("a_link.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("docs/new.md"), root.join("pending.md")).unwrap();

        let out = glob_tool(&root, &json!({"pattern": "alias/**/*.rs"}));
        assert!(out.ok && out.output.contains("alias/deep/b.rs"), "{}", out.output);
        let out = glob_tool(&root, &json!({"pattern": "*.rs"}));
        assert!(out.ok && out.output.contains("a_link.rs"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "alpha_two"}));
        assert!(out.ok && strip_grep_revs(&out.output).contains("a_link.rs:\n2: "), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "alpha_three", "path": "alias"}));
        assert!(out.ok && strip_grep_revs(&out.output).contains("deep/b.rs:\n1: "), "{}", out.output);
        let out = list_dir(&root, &json!({"path": "alias"}));
        assert!(out.ok && out.output.contains("a.rs"), "{}", out.output);
        let out = read_file(&root, &json!({"path": "a_link.rs"}));
        assert!(out.ok && out.output.contains("alpha_two"), "{}", out.output);

        let out = write_file(&root, &json!({"path": "pending.md", "content": "landed\n"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("docs/new.md")).unwrap(), "landed\n");
        let out = write_file(&root, &json!({"path": "alias/fresh.rs", "content": "fn f() {}\n"}));
        assert!(out.ok, "{}", out.output);
        assert!(root.join("src/fresh.rs").exists());
        let out = edit_file(&root, &json!({"path": "a_link.rs", "old_string": "alpha_two", "new_string": "beta"}));
        assert!(out.ok, "{}", out.output);
        assert!(std::fs::read_to_string(root.join("src/a.rs")).unwrap().contains("beta"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A trailing separator or `.`, on the path or on a link's target, makes
    /// the OS require a directory: opening a link to `important.txt/` fails.
    /// Resolution drops the separator to find the entry, so without keeping
    /// that requirement a write through such a link overwrote `important.txt`.
    #[cfg(unix)]
    #[test]
    fn a_trailing_separator_still_requires_a_directory() {
        let root = temp_project();
        std::fs::write(root.join("important.txt"), "original\n").unwrap();
        std::os::unix::fs::symlink("important.txt/", root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("fresh.txt/", root.join("pending.txt")).unwrap();

        for path in ["link.txt", "important.txt/", "important.txt/.", "pending.txt", "fresh.txt/"] {
            let out = write_file(&root, &json!({"path": path, "content": "overwritten\n"}));
            assert!(!out.ok && out.output.contains("not a directory"), "{path}: {}", out.output);
        }
        for path in ["link.txt", "important.txt/"] {
            let out = read_file(&root, &json!({"path": path}));
            assert!(!out.ok && out.output.contains("not a directory"), "{path}: {}", out.output);
            let out = edit_file(&root, &json!({"path": path, "old_string": "original", "new_string": "edited"}));
            assert!(!out.ok && out.output.contains("not a directory"), "{path}: {}", out.output);
        }
        assert_eq!(std::fs::read_to_string(root.join("important.txt")).unwrap(), "original\n");
        assert!(!root.join("fresh.txt").exists(), "a file was created where a directory was named");
        // A directory named with a trailing separator still resolves.
        let out = list_dir(&root, &json!({"path": "src/"}));
        assert!(out.ok && out.output.contains("a.rs"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "alpha_three", "path": "src/deep/."}));
        assert!(out.ok && strip_grep_revs(&out.output).contains("b.rs:\n1: "), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Pins a capture that kept no head, as external tools' captures do:
    /// only its tail can survive. bash captures a head too and keeps both.
    #[test]
    fn command_truncation_keeps_the_tail() {
        let mut text = String::new();
        for i in 0..4000 {
            text.push_str(&format!("line number {i} with some padding text\n"));
        }
        assert!(text.len() > MAX_OUTPUT_BYTES);
        let output = rendered_output(
            stream(text.len() as u64, b"", text.as_bytes()),
            stream(0, b"", b""),
            None,
            false,
        );
        let (kept, _) = render_process_output(&output, MAX_OUTPUT_BYTES);
        assert!(kept.len() < text.len());
        assert!(kept.contains("line number 3999"), "the end of the output must survive");
        assert!(!kept.contains("line number 0 "), "the head is what gets dropped");
        assert!(kept.starts_with("[start of output truncated"), "{}", &kept[..120]);
    }

    fn rendered_output(
        stdout: execution::CapturedStream,
        stderr: execution::CapturedStream,
        log_path: Option<PathBuf>,
        log_truncated: bool,
    ) -> ProcessOutput {
        ProcessOutput {
            // The default status is a successful exit: no process is needed
            // to make one.
            termination: Termination::Exited(std::process::ExitStatus::default()),
            stdout,
            stderr,
            log_path,
            log_truncated,
            // This helper builds outputs for rendering tests; none of them
            // background anything.
            left_running: None,
            woke_sleep: None,
            detached_pids: Vec::new(),
            oom_killed: false,
            silent_before_timeout: None,
            had_output: false,
        }
    }

    fn stream(total_bytes: u64, head: &[u8], tail: &[u8]) -> execution::CapturedStream {
        execution::CapturedStream {
            total_bytes,
            head: head.to_vec(),
            tail: tail.to_vec(),
        }
    }

    #[test]
    fn process_renderer_does_not_duplicate_overlapping_head_and_tail() {
        let output = rendered_output(stream(3, b"ab", b"abc"), stream(0, b"", b""), None, false);
        assert_eq!(render_process_output(&output, 100).0, "abc");
    }

    #[test]
    fn process_renderer_labels_stderr_after_stdout() {
        let output = rendered_output(
            stream(6, b"", b"stdout"),
            stream(6, b"", b"stderr"),
            None,
            false,
        );
        assert_eq!(render_process_output(&output, 100).0, "stdout\n[stderr]\nstderr");
    }

    #[test]
    fn process_renderer_marks_truncated_capture_without_log() {
        let output = rendered_output(stream(100, b"", b"tail"), stream(0, b"", b""), None, false);
        let (text, _) = render_process_output(&output, 100);
        assert!(text.starts_with("[start of output truncated]"), "{text}");
        assert!(text.ends_with("tail"), "{text}");
    }

    #[test]
    fn process_renderer_points_to_bounded_log_when_available() {
        let path = PathBuf::from("/tmp/openmax-command.log");
        let output = rendered_output(
            stream(100, b"", b"tail"),
            stream(0, b"", b""),
            Some(path),
            false,
        );
        let (text, _) = render_process_output(&output, 100);
        assert!(
            text.contains("bounded output log saved to /tmp/openmax-command.log"),
            "{text}"
        );
    }

    /// When both streams overflow, neither is starved: each keeps its own
    /// tail, and each cut is marked where it happened.
    #[test]
    fn process_renderer_splits_the_cap_when_both_streams_overflow() {
        let lines = |tag: &str| (0..100).map(|i| format!("{tag}-{i:03}\n")).collect::<String>();
        let (out, err) = (lines("out"), lines("err"));
        let output = rendered_output(
            stream(out.len() as u64, b"", out.as_bytes()),
            stream(err.len() as u64, b"", err.as_bytes()),
            None,
            false,
        );
        let cap = 200;
        let (text, truncated) = render_process_output(&output, cap);
        assert!(truncated);
        let (notice, body) = text.split_once('\n').unwrap();
        assert_eq!(notice, "[start of output truncated]");
        let (kept_out, kept_err) = body.split_once("\n[stderr]\n").expect(&text);
        assert!(kept_out.starts_with('…') && kept_out.ends_with("out-099\n"), "{text}");
        assert!(kept_err.starts_with('…') && kept_err.ends_with("err-099\n"), "{text}");
        assert!(!body.contains("out-000") && !body.contains("err-000"), "{text}");
        // An even split, give or take the line each cut snaps forward to.
        let line = "out-000\n".len();
        for kept in [kept_out, kept_err] {
            assert!(kept.len() + line >= (cap - "\n[stderr]\n".len()) / 2, "{text}");
        }
        assert!(body.replace('…', "").len() <= cap, "{text}");
    }

    /// The prompt, receipts, and --check rows tell the agent to run a bare
    /// `openmax` through bash, and bash inherits PATH: an older install
    /// earlier on it would answer with claims this build has retracted,
    /// under the same version string. A bare `openmax` must resolve to a
    /// link to the running executable, from the first PATH entry, so no
    /// inherited install can come before it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bare_openmax_in_bash_runs_the_running_binary() {
        // Read from inside the shell instead of moving this process's PATH:
        // tests run in parallel and share one environment.
        let root = temp_project();
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "command -v openmax && printf '%s\\n' \"${PATH%%:*}\""}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        let _ = std::fs::remove_dir_all(&root);
        assert!(out.ok, "{}", out.output);
        let mut lines = out.output.lines().map(|line| PathBuf::from(line.trim()));
        let found = lines.next().unwrap_or_default();
        let first = lines.next().unwrap_or_default();
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(
            std::fs::read_link(&found).ok(),
            Some(exe),
            "`openmax` in bash resolved to {}, not a link to the running executable",
            found.display()
        );
        assert_eq!(
            found.parent(),
            Some(first.as_path()),
            "the link's directory must be first on PATH, ahead of any inherited install"
        );
    }

    /// A command that succeeds reports its size just as a failing one does.
    /// Only a process-backed tool can, so the file tools stay empty.
    #[tokio::test]
    async fn a_successful_command_reports_what_it_produced() {
        let root = temp_project();
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "for i in $(seq 1 2000); do echo \"noise line $i padded out a bit\"; done"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let produced = out.process_bytes.expect("a command reports its own size");
        assert!(produced > out.output.len() as u64, "the result is a bounded rendering");
        assert!(out.process_truncated, "and it says so, without parsing the notice");

        let quiet = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "printf 'hi\\n'"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert_eq!(quiet.process_bytes, Some(3));
        assert!(!quiet.process_truncated, "a short command is distinguishable from a clipped one");

        let read = read_file(&root, &json!({"path": "src/a.rs"}));
        assert!(read.process_bytes.is_none(), "no process ran behind a file read");
        assert!(!read.process_truncated);

        let _ = std::fs::remove_dir_all(root);
    }

    /// A hung command's last output is the diagnostic: which test was
    /// running, what it was waiting on. The tail is captured before the kill,
    /// so the result must carry it instead of reporting only that time ran
    /// out.
    ///
    /// The timeout has to outlast shell startup: on a loaded CI runner a
    /// short one can expire before `echo` ever runs, and then there is
    /// nothing captured for the result to carry. The command marks that it
    /// got past the `echo`, and a run killed before that is tried again with
    /// longer seconds.
    #[tokio::test]
    async fn a_timed_out_command_reports_the_tail_it_captured() {
        let root = temp_project();
        let echoed = root.join("echoed");
        let mut out = None;
        for second in execution::TRIAL_SECONDS {
            let _second = execution::short_seconds(second);
            let run = bash_tool(
                &root.join("data"),
                &root,
                &json!({"command": "echo before-the-timeout; : > echoed; sleep 30", "timeout_secs": 5}),
                OutputCaps::default(),
                Arc::new(CancelToken::default()),
            )
            .await;
            out = Some(run);
            if echoed.exists() {
                break;
            }
        }
        let out = out.unwrap();
        assert!(echoed.exists(), "the command never got past its echo: {}", out.output);

        assert!(!out.ok);
        assert!(out.output.contains("timed out after 5s"), "{}", out.output);
        assert!(
            out.output.contains("before-the-timeout"),
            "the captured tail must survive the kill: {}",
            out.output
        );
        assert_eq!(
            out.process_bytes,
            Some("before-the-timeout\n".len() as u64),
            "the bytes it managed to print still happened"
        );
        assert!(!out.process_truncated, "everything printed made it into the result");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The deadline a call gets is the one the schema promises: the default
    /// when the call names none, its own number up to the ceiling, and the
    /// ceiling past it. The timed-out heading names a request that was held:
    /// when it named only the ceiling, nothing said the request had been cut,
    /// and a retry asked for the same deadline and was held again. The
    /// heading's wiring into a real timeout is covered by the unclamped
    /// timeout test; a clamped one would need a run of the whole ceiling.
    #[test]
    fn a_bash_deadline_defaults_is_held_to_the_ceiling_and_says_so() {
        let unset = bash_deadline(&json!({}));
        assert_eq!((unset.secs, unset.requested), (BASH_DEFAULT_TIMEOUT_SECS, None));
        let zero = bash_deadline(&json!({"timeout_secs": 0}));
        assert_eq!((zero.secs, zero.requested), (1, None), "zero is not a deadline, and not a held request");
        let at = bash_deadline(&json!({"timeout_secs": BASH_MAX_TIMEOUT_SECS}));
        assert_eq!((at.secs, at.requested), (BASH_MAX_TIMEOUT_SECS, None), "the ceiling itself is not held down");
        let asked = BASH_MAX_TIMEOUT_SECS + 300;
        let past = bash_deadline(&json!({"timeout_secs": asked}));
        assert_eq!((past.secs, past.requested), (BASH_MAX_TIMEOUT_SECS, Some(asked)));
        assert_eq!(
            past.timed_out_heading(),
            format!("command timed out after {BASH_MAX_TIMEOUT_SECS}s, the most one call may run (requested {asked}s); output until the kill:")
        );
        assert_eq!(
            bash_deadline(&json!({"timeout_secs": 5})).timed_out_heading(),
            "command timed out after 5s; output until the kill:"
        );
        let schema = tool_schemas().to_string();
        assert!(
            schema.contains(&format!("{BASH_DEFAULT_TIMEOUT_SECS}..{BASH_MAX_TIMEOUT_SECS}")),
            "the schema promises the numbers the clamp enforces: {schema}"
        );
    }

    /// With `stuck_command_secs` set, a command blocked on something that
    /// never comes (here a FIFO no one opens) is stopped once it has sat
    /// quiet that long, well before its timeout, and the result says so,
    /// names what was still running and keeps the output so far. A timed
    /// sleep is a wait the command asked for and runs to its end, and so
    /// does a command that keeps using CPU.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_quiet_command_is_stopped_as_stuck_and_a_sleep_is_not() {
        let root = temp_project();
        let caps = OutputCaps { idle_watch: IdleWatch::AfterIdle(std::time::Duration::from_millis(600)), ..OutputCaps::default() };
        let data = root.join("data");
        let run = |command: &'static str| {
            let (data, root) = (data.clone(), root.clone());
            async move { bash_tool(&data, &root, &json!({"command": command, "timeout_secs": 60}), caps, Arc::new(CancelToken::default())).await }
        };

        let started = std::time::Instant::now();
        let out = run("echo before-the-hang; mkfifo never; cat never").await;
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "a stuck command waited out its timeout");
        assert!(!out.ok);
        assert!(out.output.starts_with("command stopped: for "), "{}", out.output);
        assert!(out.output.contains("looked stuck") && out.output.contains("cat ("), "{}", out.output);
        assert!(out.output.contains("before-the-hang"), "the output so far must survive the stop: {}", out.output);

        let out = run("sleep 2; echo slept").await;
        assert!(out.ok && out.output.contains("slept"), "a timed sleep is not stuck: {}", out.output);
        if std::process::Command::new("python3").arg("-V").output().is_ok() {
            let out = run("python3 -c 'import select; select.select([], [], [], 2)' && python3 -c 'import threading; threading.Event().wait(2)' && echo waited").await;
            assert!(out.ok && out.output.contains("waited"), "select and an event wait with a timeout are not stuck: {}", out.output);
        }

        let out = run("end=$((SECONDS + 2)); while [ $SECONDS -lt $end ]; do :; done; echo spun").await;
        assert!(out.ok && out.output.contains("spun"), "a command using CPU is not stuck: {}", out.output);
    }

    /// The default watches after a memory kill or conservative silence window, 0 is off, and a short spell is held to
    /// the floor so a pause between a build's steps never reads as a hang.
    #[test]
    fn stuck_command_secs_defaults_to_memory_kills_and_has_a_floor() {
        let after = |secs: Option<u64>| {
            let settings = crate::config::Settings { stuck_command_secs: secs, ..Default::default() };
            OutputCaps::from_settings(&settings, None).idle_watch
        };
        assert_eq!(after(None), IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(DEFAULT_STUCK_IDLE_SECS)));
        assert_eq!(after(Some(0)), IdleWatch::Off);
        assert_eq!(after(Some(5)), IdleWatch::AfterIdle(std::time::Duration::from_secs(MIN_STUCK_SECS)));
        assert_eq!(after(Some(60)), IdleWatch::AfterIdle(std::time::Duration::from_secs(60)));
    }

    /// `timeout` is the same wait as `timeout_secs`, in seconds and under the
    /// same ceiling, and a call that names both waits the longer of the two.
    #[test]
    fn a_wait_named_timeout_is_read_as_timeout_secs() {
        let deadline = |args: Value| {
            let d = bash_deadline(&args);
            (d.secs, d.requested)
        };
        assert_eq!(deadline(json!({"timeout": 300})), (300, None));
        assert_eq!(deadline(json!({"timeout": "300"})), (300, None), "a quoted number reads as timeout_secs does");
        assert_eq!(deadline(json!({"timeout": 0})), (1, None));
        let asked = BASH_MAX_TIMEOUT_SECS + 300;
        assert_eq!(deadline(json!({"timeout": asked})), (BASH_MAX_TIMEOUT_SECS, Some(asked)));
        assert_eq!(deadline(json!({"timeout_secs": 30, "timeout": 300})), (300, None));
        assert_eq!(deadline(json!({"timeout_secs": 300, "timeout": 30})), (300, None));
        assert_eq!(deadline(json!({"timeout": "soon"})), (BASH_DEFAULT_TIMEOUT_SECS, None));
    }

    /// A segfault or an OOM kill has no exit code; reporting "exit code -1"
    /// pointed diagnosis at a code nothing returned. The signal is the fact.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_killed_command_names_the_signal() {
        let root = temp_project();
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "echo about-to-die; kill -SEGV $$"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(!out.ok);
        assert!(
            out.output.starts_with("killed by signal 11 (SIGSEGV)"),
            "{}",
            out.output
        );
        assert!(out.output.contains("about-to-die"), "output before the kill survives: {}", out.output);
        assert!(!out.output.contains("exit code"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The command text sat in the shell's argument list (`bash -c <text>`),
    /// so a `pkill -f` pattern taken from the command matched the shell
    /// running it: `pkill -f 'node server'; node server.js &` killed itself
    /// before the restart, and `ps | grep` listed the shell as the process it
    /// was looking for. Linux's pkill matches its own ancestors; macOS's
    /// leaves them out unless asked with `-a`, which this asks so both hosts
    /// prove the same thing. `$0` and the positional parameters stay what
    /// `-c` gave them, and nothing the command starts inherits the text.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pkill_pattern_from_the_command_spares_its_own_shell() {
        let root = temp_project();
        let marker = format!("openmax-pkill-{}", uuid::Uuid::new_v4().simple());
        let pkill = if cfg!(target_os = "macos") { "pkill -a" } else { "pkill" };
        let cmd = format!(
            "ps -o args= -p $$; printf '[%s|%s|%s]\\n' \"$0\" \"$#\" \"$(env | grep -c OPENMAX_COMMAND)\"; \
             {pkill} -f {marker}; echo survived"
        );
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("survived"), "{}", out.output);
        assert!(!out.output.contains(&marker), "the shell's argv holds the command: {}", out.output);
        assert!(out.output.contains(&format!("[{}|0|0]", bash_shell())), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Bash exports every assignment when it starts with `allexport` on, as
    /// an exported `SHELLOPTS` or a `BASH_ENV` file can arrange, so a script
    /// that kept the command text in a shell variable on its way to `eval`
    /// would export it to every process the command started, and `env` would
    /// print the whole command into the result. Only the `eval` that runs
    /// the text reads it, so under `allexport` too no process the command
    /// starts inherits it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_text_reaches_no_child_under_allexport() {
        let marker = format!("openmax-allexport-{}", uuid::Uuid::new_v4().simple());
        let command = format!(": {marker}; env | grep -c {marker}; printf '[%s|%s]' \"$0\" \"$#\"");
        let request = ProcessRequest {
            program: bash_shell().into(),
            args: vec!["-c".into(), RUN_COMMAND.into()],
            cwd: std::env::temp_dir(),
            stdin: StdinMode::Null,
            timeout: Duration::from_secs(30),
            idle_watch: IdleWatch::Off,
            capture: CaptureSpec { head_bytes: 4096, tail_bytes: 0, spill_dir: None, spill_bytes_per_stream: 0, redraws: false },
            sandbox: None,
            env_allowlist: None,
            self_link: false,
            env: vec![(COMMAND_VAR.into(), command.into()), ("SHELLOPTS".into(), "allexport".into())],
        };
        let output = execution::run_process(request, Arc::new(CancelToken::default())).await.unwrap();
        let shown = String::from_utf8_lossy(&output.stdout.head);
        assert_eq!(shown, format!("0\n[{}|0]", bash_shell()), "a process the command started holds its text");
    }

    /// A backgrounded process does not outlive the call that started it: the
    /// process group is cleaned up on exit while the exit status stays the
    /// shell's zero. A caller that started a server was handed success and no
    /// server, with nothing in the result connecting the two, so it retried and
    /// then reported success against a port nothing was listening on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_terminated_background_process_is_reported() {
        let root = temp_project();
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "sleep 30 & echo started"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        // The command succeeded. That is precisely why the note has to exist:
        // success is what the caller would otherwise act on.
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("started"), "{}", out.output);
        assert!(
            out.output.contains("were terminated when it returned"),
            "a killed background process must be reported: {}",
            out.output
        );
        // The escape it names has to exist on this platform; `setsid` is
        // util-linux and absent on macOS, so tmux is the one always offered.
        assert!(out.output.contains("tmux"), "{}", out.output);

        // The note is reserved out of the cap, not added on top of it: a small
        // `max_output_bytes` must still bound the whole result.
        let tight = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "for i in $(seq 1 500); do echo padding-line-$i; done; sleep 30 &"}),
            OutputCaps { command_bytes: 1_000, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() },
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(
            tight.output.contains("were terminated when it returned"),
            "{}",
            tight.output
        );
        // `render_process_output` adds its own truncation notice outside
        // max_bytes by design, so the cap was never an exact total; what this
        // pins is that OUR note is carved out of the budget rather than added
        // on top of it. Without the reservation this lands near 1_600.
        assert!(
            tight.output.len() <= 1_300,
            "note must be reserved from the cap, not appended past it: {} bytes",
            tight.output.len()
        );

        // A command that leaves nothing behind says nothing, or the note
        // becomes noise on every call and stops being read.
        let plain = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "echo plain"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(plain.ok, "{}", plain.output);
        assert!(
            !plain.output.contains("were terminated when it returned"),
            "no background children, no note: {}",
            plain.output
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Linux builds point at `setsid` in the two places an agent reads first,
    /// and other builds keep tmux, the answer that also holds on macOS.
    #[test]
    fn the_background_keeper_named_fits_the_build() {
        let (keeper, other) = if cfg!(target_os = "linux") { ("setsid keeps one", "tmux keeps one") } else { ("tmux keeps one", "setsid") };
        assert!(BASH_DESCRIPTION.contains(keeper) && !BASH_DESCRIPTION.contains(other), "{BASH_DESCRIPTION}");
        let first = if cfg!(target_os = "linux") { "`setsid`" } else { "a named tmux session" };
        assert!(BACKGROUND_TERMINATED_AGAIN.contains(&format!("returned; {first}")), "{BACKGROUND_TERMINATED_AGAIN}");
    }

    /// The note is carved out of the cap by its own length: output that
    /// fills exactly what the note leaves stays whole and the result is the
    /// cap, one byte more is cut, and the one-line note of a session's later
    /// results hands the output back the room the full one took.
    #[test]
    fn the_background_note_is_reserved_from_the_cap_by_its_own_length() {
        let cap = 1_000;
        let result = |len: usize, noted: bool| {
            let body = "x".repeat(len);
            let mut output =
                rendered_output(stream(len as u64, b"", body.as_bytes()), stream(0, b"", b""), None, false);
            output.left_running = Some(execution::LeftRunning::default());
            let Termination::Exited(status) = &output.termination else { unreachable!() };
            exited_outcome(&output, status, cap, &AtomicBool::new(noted), false)
        };
        for (note, noted) in [(BACKGROUND_TERMINATED_NOTE, false), (BACKGROUND_TERMINATED_AGAIN, true)] {
            let fits = cap - note.len() - 1;
            let whole = result(fits, noted);
            assert_eq!(whole.output, format!("{}\n{note}", "x".repeat(fits)));
            assert!(!whole.process_truncated);
            assert!(result(fits + 1, noted).process_truncated, "{note}");
        }
    }

    /// git asks for missing credentials on the terminal, and a bash call has
    /// none to offer, so that prompt can only fail. With terminal prompts
    /// off, git fails at once and names the cause, where a prompt it could
    /// open drew over the TUI and then waited out the call's timeout. A
    /// credential helper or askpass program still answers first.
    #[cfg(unix)]
    #[tokio::test]
    async fn git_in_bash_refuses_a_credential_prompt_at_once() {
        let root = temp_project();
        let seen = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "printf '[%s]' \"$GIT_TERMINAL_PROMPT\""}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert_eq!(seen.output, "[0]", "bash must run with git terminal prompts off");

        match std::process::Command::new("git").arg("--version").output() {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping the git half: git is not installed");
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
            Err(e) => panic!("cannot run git: {e}"),
        }
        // No helper, no askpass, no user or system config: the prompt is
        // git's only way to a username. C locale, because the reason is
        // matched as text.
        let command = "printf 'protocol=https\\nhost=example.invalid\\n\\n' | \
            env -u GIT_ASKPASS -u SSH_ASKPASS LC_ALL=C GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
            git -c credential.helper= -c core.askPass= credential fill";
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": command, "timeout_secs": 30}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        let _ = std::fs::remove_dir_all(&root);
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("terminal prompts disabled"), "{}", out.output);
    }

    /// Commands ran under zsh wherever it was installed, so on every Mac a
    /// model's bash met 1-indexed arrays and unmatched globs as errors, and as
    /// a login shell that re-sourced profiles on every call. `${arr[1]}` naming
    /// the second element with `login_shell` off holds for non-login bash only.
    /// A host with no bash at all runs the `/bin/sh` fallback, so there the
    /// test proves a portable command still runs instead of passing blind.
    #[tokio::test]
    async fn the_bash_tool_runs_bash_as_a_non_login_shell() {
        let root = temp_project();
        let (command, expected) = if bash_shell() == "/bin/sh" {
            ("echo portable", "portable")
        } else {
            ("arr=(zero one); echo \"${arr[1]}\"; if shopt -q login_shell; then echo login; fi", "one")
        };
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": command}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output.trim(), expected, "{} as a non-login shell: {}", bash_shell(), out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A progress bar redraws its line with `\r`, and every frame it drew
    /// reached the model although a terminal shows only the last: thousands
    /// of frames filled the cap, cut the result, and pushed out the lines
    /// around them. Only the final text of a redrawn line is kept, before the
    /// cap is counted, so the whole result fits; `\r\n` is still a line
    /// ending, and stderr redraws the same way.
    #[tokio::test]
    async fn a_redrawn_line_keeps_only_its_final_text() {
        let root = temp_project();
        let frames = 5_000;
        let cmd = format!(
            "echo resolving; for i in $(seq 1 {frames}); do printf '\\rfetched %d of {frames}' $i; done; \
             printf '\\ndone\\r\\nwindows\\r\\n'; printf 'warm 10%%\\rwarm 99%%\\r' >&2"
        );
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let (stdout, stderr) = (format!("resolving\nfetched {frames} of {frames}\ndone\r\nwindows\r\n"), "warm 99%");
        assert_eq!(out.output, format!("{stdout}\n[stderr]\n{stderr}"));
        assert!(!out.process_truncated);
        assert_eq!(out.process_bytes, Some((stdout.len() + stderr.len()) as u64));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A line longer than the 8 KiB a redraw may replace reaches the model
    /// whole, however the capture's reads of at most 8 KiB cut it, and keeps
    /// the `\r` that ended it, so the frame drawn after it does not read as
    /// more of the same line. The redraws after that frame still collapse.
    #[tokio::test]
    async fn a_line_past_the_redraw_limit_reaches_the_model_whole() {
        let root = temp_project();
        let cmd = "head -c 9500 /dev/zero | tr '\\0' L; printf '\\rmid\\rnext\\nshort\\rlast\\n'";
        let caps = OutputCaps::from_settings(&crate::config::Settings { max_output_bytes: Some(10_240), ..Default::default() }, Some(128_000));
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            caps,
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert!(!out.process_truncated);
        assert_eq!(out.output, format!("{}\rnext\nlast\n", "L".repeat(9_500)));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A compiler prints the error that broke the build first, then the
    /// errors that follow from it, then a summary. Keeping only the tail of a
    /// long build showed the consequences and the summary but not the cause,
    /// so the next step fixed a symptom or spent a call reading the log.
    #[tokio::test]
    async fn a_long_failing_build_keeps_its_first_error_and_its_summary() {
        let root = temp_project();
        let caps = OutputCaps::default();
        let cmd = "echo 'error[E0560]: FIRST-ERROR struct has no field named host' >&2; \
                   for i in $(seq 1 3000); do \
                   echo \"error[E0308]: mismatched types, consequence $i\" >&2; done; \
                   echo 'error: could not compile due to 3001 previous errors' >&2; exit 101";
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            caps,
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(!out.ok);
        let produced = out.process_bytes.unwrap();
        assert!(produced > 3 * caps.command_bytes as u64, "the build must overflow: {produced}");
        assert!(out.output.starts_with("exit code 101"), "{}", &out.output[..60]);
        let start: String = out.output.chars().take(400).collect();
        assert!(out.output.contains("FIRST-ERROR"), "the first error survives: {start}");
        assert!(out.output.contains("due to 3001 previous errors"), "the summary must survive");
        assert!(out.output.contains("bounded output log saved to"), "{start}");

        // The cut names exactly the bytes it dropped, and the text around it
        // stays within the cap. The tail keeps the larger share, because test
        // runners print their summary last.
        let (_, body) = out.output.split_once("[stderr]\n").expect(&start);
        let (head, rest) = body.split_once("[… ").expect("the cut is marked");
        let (omitted, tail) = rest.split_once(" bytes omitted …]\n").expect("the cut is counted");
        let omitted: u64 = omitted.parse().unwrap();
        assert_eq!(head.len() as u64 + omitted + tail.len() as u64, produced);
        let edges = (head.lines().last(), tail.lines().next());
        assert!(head.ends_with('\n') && tail.starts_with("error["), "cut mid-line: {edges:?}");
        assert!(body.len() <= caps.command_bytes, "{} bytes over the cap", body.len());
        assert!(tail.len() > 2 * head.len(), "head {} tail {}", head.len(), tail.len());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Compiler and test warnings go to stderr by the thousand while the
    /// result the command ran for is on stdout. Cutting the tail of the
    /// joined text let stderr alone fill the cap and evict every byte of
    /// stdout, so the caller saw warnings and never the result.
    #[tokio::test]
    async fn a_stderr_flood_does_not_evict_stdout() {
        let root = temp_project();
        let cap = 1_000;
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "echo RESULT; for i in $(seq 1 3000); do echo warn-$i >&2; done"}),
            OutputCaps { command_bytes: cap, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() },
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let stderr_bytes = out.process_bytes.unwrap() - "RESULT\n".len() as u64;
        assert!(stderr_bytes > cap as u64, "stderr alone must overflow the cap: {stderr_bytes}");
        assert!(out.output.contains("RESULT"), "stdout must survive a stderr flood: {}", out.output);
        assert!(out.output.contains("\n[stderr]\n"), "{}", out.output);
        assert!(out.output.ends_with("warn-3000\n"), "stderr keeps its tail: {}", out.output);
        assert!(out.output.contains("[stderr]\nwarn-1\n"), "and its head: {}", out.output);
        // The notice sits outside the cap, as it always has; the text it
        // heads, cut marker included, stays within it.
        let (notice, body) = out.output.split_once('\n').unwrap();
        assert!(notice.contains("bounded output log saved to"), "{notice}");
        assert!(body.len() <= cap, "both streams share one cap: {} bytes", body.len());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two streams that each fit the capture but not the cap together are cut
    /// from text held whole, so the kept head and tail must not overlap and
    /// the count between them must still be exact.
    #[tokio::test]
    async fn streams_over_their_shares_keep_their_own_heads_and_tails() {
        let root = temp_project();
        let cap = 2_000;
        let cmd = "for i in $(seq 1000 1149); do echo out-$i; echo err-$i >&2; done";
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            OutputCaps { command_bytes: cap, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() },
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let per_stream = "out-1000\n".len() as u64 * 150;
        assert_eq!(out.process_bytes, Some(2 * per_stream));
        let (notice, body) = out.output.split_once('\n').unwrap();
        assert!(notice.starts_with("[middle of output truncated"), "{notice}");
        assert!(body.len() <= cap, "{} bytes over a {cap} cap", body.len());
        let (kept_out, kept_err) = body.split_once("\n[stderr]\n").expect(body);
        for (tag, kept) in [("out", kept_out), ("err", kept_err)] {
            assert!(kept.starts_with(&format!("{tag}-1000\n")), "{kept}");
            assert!(kept.ends_with(&format!("{tag}-1149\n")), "{kept}");
            let (head, rest) = kept.split_once("[… ").expect(kept);
            let (omitted, tail) = rest.split_once(" bytes omitted …]\n").expect(kept);
            let omitted: u64 = omitted.parse().unwrap();
            assert_eq!(head.len() as u64 + omitted + tail.len() as u64, per_stream, "{kept}");
            let last_head = head.lines().last().unwrap();
            let first_tail = tail.lines().next().unwrap();
            assert!(last_head < first_tail, "head and tail overlap: {last_head} {first_tail}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Output that is not UTF-8 is shown with each bad byte decoded to a
    /// three-byte U+FFFD. Counting the cut from that decoding understated the
    /// bytes it dropped, so the count is taken from what the command printed,
    /// both for a stream held whole and for one the capture cut.
    #[tokio::test]
    async fn the_cut_counts_the_bytes_printed_when_output_is_not_utf8() {
        let root = temp_project();
        let cap = 2_000;
        let cmd = "for i in $(seq 1000 1149); do printf 'out-\\xff\\xfe-%s\\n' $i; done; \
                   for i in $(seq 1000 1999); do printf 'err-\\xff\\xfe-%s\\n' $i >&2; done";
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": cmd}),
            OutputCaps { command_bytes: cap, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() },
            Arc::new(CancelToken::default()),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let line = b"out-\xff\xfe-1000\n".len() as u64;
        let (out_bytes, err_bytes) = (150 * line, 1000 * line);
        assert_eq!(out.process_bytes, Some(out_bytes + err_bytes));
        assert!(out_bytes <= cap as u64 && err_bytes > cap as u64, "one whole, one cut");
        let (_, body) = out.output.split_once('\n').unwrap();
        assert!(body.len() <= cap, "{} bytes over a {cap} cap", body.len());
        let (kept_out, kept_err) = body.split_once("\n[stderr]\n").expect(body);
        // Each 0xff and 0xfe is one byte printed and three bytes shown.
        let printed = |kept: &str| (kept.len() - 2 * kept.matches('\u{FFFD}').count()) as u64;
        for (kept, produced) in [(kept_out, out_bytes), (kept_err, err_bytes)] {
            let (head, rest) = kept.split_once("[… ").expect(kept);
            let (omitted, tail) = rest.split_once(" bytes omitted …]\n").expect(kept);
            let omitted: u64 = omitted.parse().unwrap();
            assert_eq!(printed(head) + omitted + printed(tail), produced, "{kept}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A root-absolute path names itself. Stripping its leading `/` joined it
    /// to the root a second time, so under root `/app` the path `/app/x`
    /// became `/app/app/x` while the call still reported success: bytes landed
    /// where the model never named them, and reading back the path it did name
    /// said the file was missing.
    #[test]
    fn a_root_absolute_path_resolves_to_itself() {
        let root = std::env::temp_dir().join(format!("openmax-abs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();

        let abs = root.join("eigen.py");
        let abs_str = abs.to_str().unwrap().to_string();

        let wrote = write_file(&root, &json!({"path": abs_str, "content": "print(1)\n"}));
        assert!(wrote.ok, "{}", wrote.output);
        assert!(abs.exists(), "write must land at the path the model named: {abs_str}");
        // The re-rooted twin is what the old code produced; it must not exist.
        let re_rooted = root.join(abs_str.trim_start_matches('/'));
        assert!(!re_rooted.exists(), "path was re-rooted to {}", re_rooted.display());

        let read = read_file(&root, &json!({"path": abs_str}));
        assert!(read.ok, "{}", read.output);
        assert!(read.output.contains("print(1)"), "{}", read.output);

        // Canonical absolute host paths outside the root are readable (subject to permissions),
        // while writes/edits and `..` traversals outside the root remain strictly refused.
        let outside = read_file(&root, &json!({"path": "/etc/hosts"}));
        assert!(outside.ok && outside.output.starts_with("[rev:"), "canonical host-path read must succeed: {}", outside.output);
        let outside_w = write_file(&root, &json!({"path": "/etc/hosts", "content": "x\n"}));
        assert!(!outside_w.ok && outside_w.output.contains("escapes the project root"), "{}", outside_w.output);
        let outside_e = edit_file(&root, &json!({"path": "/etc/hosts", "old_string": "localhost", "new_string": "x"}));
        assert!(!outside_e.ok && outside_e.output.contains("escapes the project root"), "{}", outside_e.output);
        let traversal = read_file(&root, &json!({"path": "/etc/../etc/hosts"}));
        assert!(!traversal.ok && traversal.output.contains("escapes the project root"), "{}", traversal.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_stops_at_byte_cap() {
        let root = std::env::temp_dir().join(format!("openmax-read-bytes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let long_line = "x".repeat(400);
        let mut content = String::new();
        for _ in 0..100 {
            content.push_str(&long_line);
            content.push('\n');
        }
        std::fs::write(root.join("big.txt"), &content).unwrap();
        let out = read_file(&root, &json!({"path": "big.txt"}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("output limit reached at line"), "{}", out.output);
        assert!(out.output.contains("continue with offset="), "{}", out.output);
        assert!(out.output.len() <= OutputCaps::default().read_bytes() + 200, "{}", out.output.len());

        // The continuation must resume at the first omitted line: an
        // off-by-one silently skips one line per capped read.
        let hint: usize = out.output.split("continue with offset=").nth(1).unwrap()
            .chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap();
        let shown = out.output.lines().filter(|l| l.contains("xxxx")).count();
        assert_eq!(hint, shown + 1, "hint must name the first omitted line: {}", out.output);
        let next = read_file(&root, &json!({"path": "big.txt", "offset": hint}));
        assert!(next.ok, "{}", next.output);
        assert!(
            strip_rev_header(&next.output).trim_start().starts_with(&format!("{hint} ")),
            "continuation starts at the omitted line: {}",
            next.output
        );

        // When the cap lands on the final line, the hint must still name a
        // readable line rather than pointing past EOF.
        let mut exact = String::new();
        for _ in 0..hint {
            exact.push_str(&long_line);
            exact.push('\n');
        }
        std::fs::write(root.join("exact.txt"), &exact).unwrap();
        let out = read_file(&root, &json!({"path": "exact.txt"}));
        let hint2: usize = out.output.split("continue with offset=").nth(1)
            .expect("a file one line past the cap still gets a continuation")
            .chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap();
        assert_eq!(hint2, hint, "the final line is the first omitted one: {}", out.output);
        let last = read_file(&root, &json!({"path": "exact.txt", "offset": hint2}));
        assert!(last.ok, "the hint must be followable: {}", last.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A clipped line must say so. The silent version sends the model into
    /// edit_file with an old_string that can never match: the read shows a
    /// 500-byte prefix, the edit fails, and the closest-match hint points at
    /// the very line the model just read.
    #[test]
    fn read_file_marks_clipped_long_lines() {
        let root = std::env::temp_dir().join(format!("openmax-read-clip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let long = format!("prefix {}suffix-END", "x".repeat(600));
        std::fs::write(root.join("long.txt"), format!("{long}\nshort\n")).unwrap();
        let out = read_file(&root, &json!({"path": "long.txt"}));
        assert!(out.ok && out.output.starts_with("[rev:"), "{}", out.output);
        let first = strip_rev_header(&out.output).lines().next().unwrap();
        assert!(first.starts_with("1 prefix x") && first.contains("[line clipped;"), "{first}");
        assert!(first.contains("more bytes]"), "{first}");
        assert!(!first.contains("suffix-END"), "the tail is dropped, not hidden: {first}");
        assert!(out.output.contains("\n2 short\n"), "ordinary lines stay unmarked: {}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An offset past the end clamps to the file's tail window with a clear
    /// `[EOF clamp: ...]` header instead of wasting an error turn or reading
    /// like an empty file.
    #[test]
    fn read_file_offset_past_eof_clamps_to_tail_not_empty_file() {
        let root = std::env::temp_dir().join(format!("openmax-read-eof-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("small.txt"), "one\ntwo\nthree\n").unwrap();
        let out = read_file(&root, &json!({"path": "small.txt", "offset": 50}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("[EOF clamp: requested line 50 > 3 total lines; showing lines 1-3]\n"), "{}", out.output);
        assert!(out.output.contains("1 one\n2 two\n3 three\n"), "{}", out.output);
        // The last line is still reachable, and a truly empty file keeps its
        // own message.
        let out = read_file(&root, &json!({"path": "small.txt", "offset": 3}));
        assert!(out.ok && out.output.contains("three"), "{}", out.output);
        std::fs::write(root.join("empty.txt"), "").unwrap();
        let out = read_file(&root, &json!({"path": "empty.txt", "offset": 5}));
        assert!(out.ok && out.output.contains("(empty file)"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The window's end, `offset - 1 + limit`, overflowed on an empty file
    /// for an offset near the top of the integer range: a debug build
    /// panicked, so the call failed as a crashed tool, and a release build
    /// wrapped. The end saturates, so such an offset clamps cleanly on
    /// non-empty files and reads as empty on empty files, in either JSON form.
    #[test]
    fn read_file_offset_at_the_integer_limit_does_not_overflow() {
        let root = std::env::temp_dir().join(format!("openmax-read-max-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("small.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        for offset in [json!(u64::MAX), json!(u64::MAX.to_string()), json!(u64::MAX - 1)] {
            let out = read_file(&root, &json!({"path": "small.txt", "offset": offset}));
            assert!(out.ok && out.output.contains("[EOF clamp:") && out.output.contains("> 3 total lines; showing lines 1-3]"), "{offset}: {}", out.output);
            let out = read_file(&root, &json!({"path": "empty.txt", "offset": offset}));
            assert!(out.ok && out.output == "[rev:e3b0] (empty file)", "{offset}: {}", out.output);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file over the size cap was refused before offset and limit were
    /// read, while the refusal told the model to retry with offset and
    /// limit: a retry that could never work. A window of it streams, and
    /// shows exactly what the same lines show in a file read whole.
    #[test]
    fn read_file_reads_a_window_of_a_file_too_large_to_load_whole() {
        let root = temp_project();
        let mut lines: Vec<String> = Vec::new();
        let mut bytes = 0;
        while bytes <= MAX_FILE_BYTES as usize {
            let line = format!("row {} of a large log\n", lines.len() + 1);
            bytes += line.len();
            lines.push(line);
        }
        let total = lines.len();
        let offset = total / 2;
        // In the window: a long line whose clip point falls inside a
        // three-byte character, and a CRLF line.
        lines[offset] = format!("{}\n", "€".repeat(400));
        lines[offset + 1] = "carriage return\r\n".into();
        std::fs::write(root.join("big.log"), lines.concat()).unwrap();
        assert!(std::fs::metadata(root.join("big.log")).unwrap().len() > MAX_FILE_BYTES);

        let out = read_file(&root, &json!({"path": "big.log", "offset": offset, "limit": 4}));
        assert!(out.ok, "a window of a large file must be readable: {}", out.output);
        let shown: Vec<&str> = out.output.lines().collect();
        assert_eq!(shown.len(), 5, "{}", out.output);
        assert_eq!(
            shown[4],
            format!("… {} more lines (file has {total} lines; continue with offset={})", total - (offset + 3), offset + 4)
        );
        // The same lines in a file small enough to read whole render the same,
        // plus the partial-slice EOF trailer naming the exact total line count.
        std::fs::write(root.join("small.log"), lines[..offset + 3].concat()).unwrap();
        let small = read_file(&root, &json!({"path": "small.log", "offset": offset, "limit": 4}));
        assert!(small.ok && small.output.starts_with("[rev:"), "{}", small.output);
        let small_lines: Vec<&str> = strip_rev_header(&small.output).lines().collect();
        assert_eq!(shown[..4], small_lines[..4], "{}", out.output);
        assert_eq!(
            small_lines[4],
            format!("… end of file (showing lines {offset}..{} of {})", offset + 3, offset + 3)
        );
        assert!(shown[1].contains("[line clipped; 702 more bytes]"), "{}", shown[1]);
        assert!(shown[2].ends_with(" carriage return"), "{:?}", shown[2]);

        // The final line is reachable (with EOF total-line-count trailer), and an offset past it clamps to the tail.
        let out = read_file(&root, &json!({"path": "big.log", "offset": total}));
        assert_eq!(
            out.output,
            format!("{total} row {total} of a large log\n… end of file (showing lines {total}..{total} of {total})\n")
        );
        let out = read_file(&root, &json!({"path": "big.log", "offset": total + 1}));
        let tail_start = total - EOF_CLAMP_TAIL_LINES + 1;
        assert!(
            out.ok
                && out.output.starts_with(&format!(
                    "[EOF clamp: requested line {} > {total} total lines; showing lines {tail_start}-{total}]\n",
                    total + 1
                ))
                && out.output.contains(&format!("{total} row {total} of a large log\n")),
            "{}",
            out.output
        );
        // A whole-file read is still refused, and the refusal names only the
        // window above: grep skips a file this large, so pointing the model
        // at it cost a turn on a search that never looked inside.
        let len = std::fs::metadata(root.join("big.log")).unwrap().len();
        let out = read_file(&root, &json!({"path": "big.log"}));
        let advice = format!("file too large ({len} bytes); read a range of lines with offset and limit");
        assert_eq!((out.ok, out.output.as_str()), (false, advice.as_str()));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The caller stops waiting for a read once the call is cancelled, but a
    /// window of a large file went on reading to the end of the file to count
    /// its lines, however large the file.
    #[test]
    fn a_cancelled_read_of_a_large_file_stops_reading() {
        let root = temp_project();
        let line = "row of a large log\n";
        std::fs::write(root.join("big.log"), line.repeat(MAX_FILE_BYTES as usize / line.len() + 1)).unwrap();
        let cancel = CancelToken::default();
        cancel.cancel();
        let out = super::read_file(&root, &json!({"path": "big.log", "offset": 1, "limit": 1}), OutputCaps::default(), &cancel);
        assert_eq!((out.ok, out.output.as_str()), (false, "tool cancelled by user"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A streamed window must number and split lines exactly as a file read
    /// whole does, wherever the reader's buffer boundaries fall.
    #[test]
    fn streamed_lines_split_like_str_lines() {
        for text in ["", "a", "a\n", "a\n\n", "a\r\nb", "a\r", "a\r\r\nb\n", "\r\n", "a\rb\n", "héllo\r\nwörld\n"] {
            for capacity in [1, 2, 3, 64] {
                let mut reader = std::io::BufReader::with_capacity(capacity, text.as_bytes());
                let mut kept = Vec::new();
                let mut lines = Vec::new();
                while let Some(len) = next_line(&mut reader, &mut kept, usize::MAX).unwrap() {
                    assert_eq!(len, kept.len(), "{text:?} at capacity {capacity}");
                    lines.push(String::from_utf8(kept.clone()).unwrap());
                }
                assert_eq!(lines, text.lines().collect::<Vec<_>>(), "{text:?} at capacity {capacity}");
            }
        }
        // A long line keeps only its prefix but reports its whole length.
        let mut reader = std::io::BufReader::with_capacity(2, "abcdef\r\nxy".as_bytes());
        let mut kept = Vec::new();
        assert_eq!(next_line(&mut reader, &mut kept, 2).unwrap(), Some(6));
        assert_eq!(kept, b"ab");
        assert_eq!(next_line(&mut reader, &mut kept, 0).unwrap(), Some(2));
        assert!(kept.is_empty());
        assert_eq!(next_line(&mut reader, &mut kept, 2).unwrap(), None);
    }

    /// A PNG header of the given size, padded to `len` bytes.
    pub(crate) fn png(width: u32, height: u32, len: usize) -> Vec<u8> {
        let mut b = [&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..], b"IHDR", &width.to_be_bytes(), &height.to_be_bytes()].concat();
        b.resize(len.max(b.len()), 7);
        b
    }

    /// With `image_input` on, read_file returns an image file as an image
    /// beside one line of text, or says why it is not shown; off, and for
    /// text files, nothing changes.
    #[test]
    fn read_file_shows_an_image_only_with_image_input() {
        use base64::Engine;
        let root = temp_project();
        let png = png(640, 480, 48);
        std::fs::write(root.join("board.png"), &png).unwrap();
        std::fs::write(root.join("huge.png"), self::png(9, 9, 5 * 1024 * 1024 + 1)).unwrap();
        std::fs::write(root.join("cut.png"), &png[..12]).unwrap();
        let on = OutputCaps { images: true, ..OutputCaps::default() };
        let read = |path: &str, caps| super::read_file(&root, &json!({"path": path}), caps, &CancelToken::default());
        let off = read("board.png", OutputCaps::default());
        assert_eq!((off.ok, off.output.as_str(), off.images.len()), (false, "board.png is not a UTF-8 text file", 0));
        let shown = read("board.png", on);
        assert!(shown.ok, "{}", shown.output);
        assert_eq!(shown.output, "board.png: image/png, 640x480, 48 bytes, shown to you as an image");
        assert_eq!(shown.images.len(), 1);
        assert_eq!((shown.images[0].mime.as_str(), shown.images[0].width, shown.images[0].height), ("image/png", 640, 480));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&shown.images[0].data).unwrap(), png);
        let huge = read("huge.png", on);
        assert_eq!((huge.ok, huge.images.len()), (false, 0));
        assert_eq!(huge.output, "[image huge.png (5242881 bytes) not shown: over the 5 MiB of images one call shows, 5242880 bytes of it left]");
        let cut = read("cut.png", on);
        assert_eq!((cut.ok, cut.output.as_str()), (false, "[image cut.png (12 bytes) not shown: image/png whose header gives no size]"));
        let text = read("src/a.rs", on);
        assert_eq!((text.output, text.images.len()), (read("src/a.rs", OutputCaps::default()).output, 0));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The header gives the size of each format a model takes, and nothing
    /// for a header cut short or a file that is not an image.
    #[test]
    fn image_size_reads_each_formats_header() {
        let gif = [&b"GIF89a"[..], &300u16.to_le_bytes(), &200u16.to_le_bytes()].concat();
        // A JPEG: start of image, an APP0 segment, a fill byte, then a baseline frame.
        let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xFF, 0xC0, 0, 17, 8][..], &768u16.to_be_bytes(), &1024u16.to_be_bytes()].concat();
        let webp = |chunk: &[u8], rest: &[u8]| [&b"RIFF\0\0\0\0WEBP"[..], chunk, &[0; 4], rest].concat();
        let vp8 = webp(b"VP8 ", &[0, 0, 0, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00]);
        // VP8L: the signature byte, then 14 bits of width less one and 14 of height less one.
        let lossless = webp(b"VP8L", &[&[0x2F][..], &(319u32 | 239 << 14).to_le_bytes()].concat());
        let extended = webp(b"VP8X", &[0, 0, 0, 0, 0x7F, 0x07, 0, 0x37, 0x04, 0]);
        for (case, bytes, size) in [
            ("png", png(640, 480, 0), Some((640, 480))),
            ("gif", gif.clone(), Some((300, 200))),
            ("jpeg", jpeg.clone(), Some((1024, 768))),
            ("webp lossy", vp8, Some((320, 240))),
            ("webp lossless", lossless, Some((320, 240))),
            ("webp extended", extended, Some((1920, 1080))),
            ("png cut short", png(640, 480, 0)[..20].to_vec(), None),
            ("jpeg with no frame", jpeg[..8].to_vec(), None),
            ("gif of no size", [&b"GIF89a"[..], &[0; 4]].concat(), None),
            ("text", b"hello, world".to_vec(), None),
        ] {
            assert_eq!(image_size(&bytes), size, "{case}");
        }
    }

    /// One call's images share 5 MiB of raw bytes and eight places, taken in
    /// the order given; each one left out, and each file that is not an
    /// image, gets a line with its size and the reason.
    #[test]
    fn a_calls_images_share_one_budget_and_each_omitted_one_is_named() {
        let root = temp_project();
        let file = |name: &str, bytes: Vec<u8>| { std::fs::write(root.join(name), bytes).unwrap(); (name.to_string(), root.join(name)) };
        let mib = 1024 * 1024;
        let files = vec![
            file("a.png", png(10, 10, 2 * mib)),
            file("b.png", png(10, 10, 2 * mib)),
            file("c.png", png(10, 10, 2 * mib)),
            file("d.txt", b"not an image".to_vec()),
            file("e.png", png(10, 10, mib - 100)),
        ];
        let (images, omitted) = prepare_images(&files, &mut None);
        assert_eq!(images.len(), 3, "a, b and e fit; c would pass 5 MiB");
        assert_eq!(omitted, [
            format!("[image c.png ({} bytes) not shown: over the 5 MiB of images one call shows, {mib} bytes of it left]", 2 * mib),
            "[image d.txt (12 bytes) not shown: not a PNG, JPEG, GIF or WebP image]".to_string(),
        ]);
        let many: Vec<_> = (0..10).map(|i| file(&format!("{i}.png"), png(10 + i, 10, 100))).collect();
        let (images, omitted) = prepare_images(&many, &mut None);
        assert_eq!(images.iter().map(|i| i.width).collect::<Vec<_>>(), (10..18).collect::<Vec<_>>(), "the first eight in order");
        assert_eq!(omitted, ["[image 8.png (100 bytes) not shown: one call shows at most 8 images]", "[image 9.png (100 bytes) not shown: one call shows at most 8 images]"]);
        let _ = std::fs::remove_dir_all(root);
    }

    fn synthetic_rgb(w: u32, h: u32) -> (u32, u32, Vec<u8>) {
        let mut buf = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                buf.extend_from_slice(&[
                    ((x * 5 + y * 3) % 256) as u8,
                    ((x * 3 + y * 7 + (x ^ y) % 19) % 256) as u8,
                    ((x + y * 11 + (x & y) % 23) % 256) as u8,
                ]);
            }
        }
        (w, h, buf)
    }

    fn encode_png_bytes(w: u32, h: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(data).unwrap();
        out
    }

    fn encode_png_rgb(img: &(u32, u32, Vec<u8>)) -> Vec<u8> {
        encode_png_bytes(img.0, img.1, png::ColorType::Rgb, &img.2)
    }

    fn encode_jpeg_rgb(img: &(u32, u32, Vec<u8>), quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality)
            .encode(&img.2, img.0 as u16, img.1 as u16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    /// Images within MAX_IMAGE_DIM pass through byte-for-byte untouched without
    /// re-encoding, and read_file reports their dimensions without a resize note.
    #[test]
    fn small_png_and_jpeg_pass_through_byte_for_byte() {
        use base64::Engine;
        let root = temp_project();
        let small = synthetic_rgb(400, 300);
        let small_png = encode_png_rgb(&small);
        let small_jpg = encode_jpeg_rgb(&small, 90);
        std::fs::write(root.join("small.png"), &small_png).unwrap();
        std::fs::write(root.join("small.jpg"), &small_jpg).unwrap();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        for (name, mime, raw) in [
            ("small.png", "image/png", &small_png),
            ("small.jpg", "image/jpeg", &small_jpg),
        ] {
            let out = super::read_file(&root, &json!({"path": name}), on, &CancelToken::default());
            assert!(out.ok, "{name}: {}", out.output);
            assert_eq!(out.images.len(), 1);
            assert_eq!((out.images[0].mime.as_str(), out.images[0].width, out.images[0].height), (mime, 400, 300));
            let decoded = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
            assert_eq!(decoded, *raw, "{name} should pass through byte-identical");
            assert_eq!(
                out.output,
                format!("{name}: {mime}, 400x300, {} bytes, shown to you as an image", raw.len())
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Oversized PNG and JPEG images downscale proportionally under MAX_IMAGE_DIM
    /// and MAX_IMAGE_AREA, shrink in bytes, and report both resized and original
    /// dimensions in read_file output.
    #[test]
    fn large_png_and_jpeg_downscale_to_max_dim_and_report_original_size() {
        use base64::Engine;
        let root = temp_project();
        let large = synthetic_rgb(3200, 2400);
        let large_png = encode_png_rgb(&large);
        let large_jpg = encode_jpeg_rgb(&large, 85);
        std::fs::write(root.join("large.png"), &large_png).unwrap();
        std::fs::write(root.join("large.jpg"), &large_jpg).unwrap();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        for (name, orig_bytes) in [
            ("large.png", &large_png),
            ("large.jpg", &large_jpg),
        ] {
            let out = super::read_file(&root, &json!({"path": name}), on, &CancelToken::default());
            assert!(out.ok, "{name}: {}", out.output);
            assert_eq!(out.images.len(), 1);
            let out_mime = out.images[0].mime.as_str();
            assert_eq!((out.images[0].width, out.images[0].height), (1024, 768));
            assert!(u64::from(out.images[0].width) * u64::from(out.images[0].height) <= MAX_IMAGE_AREA);
            let decoded = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
            assert_eq!(image_mime(&decoded), Some(out_mime));
            assert_eq!(image_size(&decoded), Some((1024, 768)));
            assert!(decoded.len() < orig_bytes.len(), "{name}: {} not < {}", decoded.len(), orig_bytes.len());
            assert!(decoded.len() as u64 <= MAX_SINGLE_IMAGE_BYTES, "{name}: {} > {MAX_SINGLE_IMAGE_BYTES}", decoded.len());
            assert_eq!(
                out.output,
                format!(
                    "{name}: {out_mime}, 1024x768 (resized from 3200x2400), {} bytes, shown to you as an image",
                    decoded.len()
                )
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Portrait images respect MAX_IMAGE_DIM and MAX_IMAGE_AREA, EXIF orientation 6
    /// rotates upright while downscaling, RGBA PNGs keep transparency, and
    /// oversized source files above 5 MiB succeed when their downscaled bytes fit.
    #[test]
    fn portrait_alpha_and_over_five_mib_source_images_downscale_cleanly() {
        use base64::Engine;
        let root = temp_project();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        let portrait = synthetic_rgb(1200, 1600);
        let portrait_jpg = encode_jpeg_rgb(&portrait, 85);
        std::fs::write(root.join("portrait.jpg"), &portrait_jpg).unwrap();
        let out = super::read_file(&root, &json!({"path": "portrait.jpg"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (768, 1024));
        assert!(out.output.contains("768x1024 (resized from 1200x1600)"), "{}", out.output);

        // EXIF orientation 6 (Rotate90 CW): a raw 1600x1200 image whose top-left
        // quadrant is red becomes 768x1024 upright with red in the top-right.
        let mut rot_buf = Vec::with_capacity(1600 * 1200 * 3);
        for y in 0..1200u32 {
            for x in 0..1600u32 {
                rot_buf.extend_from_slice(if x < 800 && y < 600 { &[240, 10, 10] } else { &[20, 20, 20] });
            }
        }
        let plain_jpg = encode_jpeg_rgb(&(1600, 1200, rot_buf), 85);
        let exif: &[u8] = &[
            b'E', b'x', b'i', b'f', 0, 0,
            b'I', b'I', 42, 0, 8, 0, 0, 0,
            1, 0,
            0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0,
            0, 0, 0, 0,
        ];
        let seg_len = (exif.len() + 2) as u16;
        let rot_jpg = [&plain_jpg[..2], &[0xFF, 0xE1], &seg_len.to_be_bytes(), exif, &plain_jpg[2..]].concat();
        std::fs::write(root.join("rotated.jpg"), &rot_jpg).unwrap();
        let out = super::read_file(&root, &json!({"path": "rotated.jpg"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (768, 1024));
        assert!(out.output.contains("768x1024 (resized from 1200x1600)"), "{}", out.output);
        let rot_decoded = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
        let mut jdec = jpeg_decoder::Decoder::new(rot_decoded.as_slice());
        let rot_px = jdec.decode().unwrap();
        let rw = usize::from(jdec.info().unwrap().width);
        let px = |x: usize, y: usize| &rot_px[(y * rw + x) * 3..(y * rw + x) * 3 + 3];
        assert!(px(600, 100)[0] > 200 && px(600, 100)[1] < 40, "top-right should be red: {:?}", px(600, 100));
        assert!(px(100, 100)[0] < 60, "top-left should stay dark: {:?}", px(100, 100));

        // RGBA PNG with opaque red left, semi-transparent green middle, fully transparent right.
        let mut rgba = Vec::with_capacity(1600 * 1200 * 4);
        for _y in 0..1200u32 {
            for x in 0..1600u32 {
                let p = if x < 533 { [220, 20, 20, 255] } else if x < 1066 { [20, 200, 40, 128] } else { [0, 0, 0, 0] };
                rgba.extend_from_slice(&p);
            }
        }
        let alpha_png = encode_png_bytes(1600, 1200, png::ColorType::Rgba, &rgba);
        std::fs::write(root.join("alpha.png"), &alpha_png).unwrap();
        let out = super::read_file(&root, &json!({"path": "alpha.png"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].mime.as_str(), out.images[0].width, out.images[0].height), ("image/png", 1024, 768));
        let decoded = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
        let mut pdec = png::Decoder::new(std::io::Cursor::new(decoded)).read_info().unwrap();
        let mut pbuf = vec![0u8; pdec.output_buffer_size()];
        let pinfo = pdec.next_frame(&mut pbuf).unwrap();
        assert_eq!(pinfo.color_type, png::ColorType::Rgba);
        let pw = pinfo.width as usize;
        let apx = |x: usize, y: usize| &pbuf[(y * pw + x) * 4..(y * pw + x) * 4 + 4];
        assert_eq!(apx(100, 400), &[220, 20, 20, 255], "opaque region preserved");
        assert_eq!(apx(512, 400), &[20, 200, 40, 128], "semi-transparent region preserved");
        assert_eq!(apx(900, 400)[3], 0, "fully transparent region preserved");

        let mut raw_buf = Vec::with_capacity(2400 * 1800 * 3);
        for y in 0..1800u32 {
            for x in 0..2400u32 {
                let h = x.wrapping_mul(2654435761) ^ y.wrapping_mul(2246822519);
                raw_buf.extend_from_slice(&[(h >> 16) as u8, (h >> 8) as u8, h as u8]);
            }
        }
        let over_five_mib = encode_jpeg_rgb(&(2400, 1800, raw_buf), 100);
        assert!(over_five_mib.len() as u64 > IMAGE_BUDGET, "fixture must exceed 5 MiB wire budget");
        std::fs::write(root.join("raw.jpg"), &over_five_mib).unwrap();
        let out = super::read_file(&root, &json!({"path": "raw.jpg"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (1024, 768));
        let sent = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
        assert!((sent.len() as u64) < IMAGE_BUDGET);
        assert!(out.output.contains("1024x768 (resized from 2400x1800)"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Square images under MAX_IMAGE_DIM still downscale to MAX_IMAGE_AREA,
    /// wide banners cap their longest edge at MAX_IMAGE_DIM, and sub-1024px
    /// opaque PNGs over `MAX_SINGLE_IMAGE_BYTES` re-encode as compact JPEG.
    #[test]
    fn image_area_cap_and_sub_dim_over_budget_png_reencode() {
        use base64::Engine;
        let root = temp_project();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        // 1000x1000 is under MAX_IMAGE_DIM (1024) but over MAX_IMAGE_AREA (786,432).
        let sq = synthetic_rgb(1000, 1000);
        let sq_png = encode_png_rgb(&sq);
        let sq_jpg = encode_jpeg_rgb(&sq, 85);
        std::fs::write(root.join("sq.png"), &sq_png).unwrap();
        std::fs::write(root.join("sq.jpg"), &sq_jpg).unwrap();
        for (name, orig_bytes) in [("sq.png", &sq_png), ("sq.jpg", &sq_jpg)] {
            let out = super::read_file(&root, &json!({"path": name}), on, &CancelToken::default());
            assert!(out.ok, "{name}: {}", out.output);
            assert_eq!((out.images[0].width, out.images[0].height), (886, 886));
            assert!(u64::from(out.images[0].width) * u64::from(out.images[0].height) <= MAX_IMAGE_AREA);
            let decoded = base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap();
            assert!(decoded.len() < orig_bytes.len(), "{name}: {} not < {}", decoded.len(), orig_bytes.len());
            assert!(decoded.len() as u64 <= MAX_SINGLE_IMAGE_BYTES, "{name}: {} > {MAX_SINGLE_IMAGE_BYTES}", decoded.len());
            assert!(out.output.contains("886x886 (resized from 1000x1000)"), "{}", out.output);
        }

        // Wide banner 3200x600 stays capped by MAX_IMAGE_DIM (1024x192 = 196,608 px).
        let banner = synthetic_rgb(3200, 600);
        std::fs::write(root.join("banner.png"), encode_png_rgb(&banner)).unwrap();
        let out = super::read_file(&root, &json!({"path": "banner.png"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (1024, 192));
        assert!(out.output.contains("1024x192 (resized from 3200x600)"), "{}", out.output);

        // Sub-1024px, sub-786k px noisy opaque PNG over `MAX_SINGLE_IMAGE_BYTES` (350 KiB)
        // re-encodes as compact JPEG at the original 900x700 dimensions.
        let mut noisy_buf = Vec::with_capacity(900 * 700 * 3);
        for y in 0..700u32 {
            for x in 0..900u32 {
                let h = x.wrapping_mul(2654435761) ^ y.wrapping_mul(2246822519);
                let r = ((x * 240 / 900) + ((h >> 16) & 15)) as u8;
                let g = ((y * 240 / 700) + ((h >> 8) & 15)) as u8;
                let b = (((x + y) * 120 / 1600) + (h & 15)) as u8;
                noisy_buf.extend_from_slice(&[r, g, b]);
            }
        }
        let noisy_png = encode_png_bytes(900, 700, png::ColorType::Rgb, &noisy_buf);
        assert!(
            noisy_png.len() as u64 > MAX_SINGLE_IMAGE_BYTES,
            "fixture PNG ({}) must exceed MAX_SINGLE_IMAGE_BYTES ({MAX_SINGLE_IMAGE_BYTES})",
            noisy_png.len()
        );
        std::fs::write(root.join("b_noisy.png"), &noisy_png).unwrap();
        let mut orig = None;
        let files = vec![("b_noisy.png".to_string(), root.join("b_noisy.png"))];
        let (images, omitted) = prepare_images(&files, &mut orig);
        assert!(omitted.is_empty(), "re-encoded PNG should fit budget: {omitted:?}");
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].mime.as_str(), images[0].width, images[0].height), ("image/jpeg", 900, 700));
        assert_eq!(orig, None, "re-encoding at identical dimensions must not mark resized");
        let sent = base64::engine::general_purpose::STANDARD.decode(&images[0].data).unwrap();
        assert_eq!(image_mime(&sent), Some("image/jpeg"));
        assert!(
            sent.len() as u64 <= MAX_SINGLE_IMAGE_BYTES,
            "sent {} > MAX_SINGLE_IMAGE_BYTES {MAX_SINGLE_IMAGE_BYTES}",
            sent.len()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Corrupt or un-decodable oversized images never panic: they fall back to
    /// original bytes if within the 5 MiB call budget, are refused if over it,
    /// and files past the 25 MiB source limit are refused before reading.
    #[test]
    fn corrupt_oversized_images_fall_back_safely_and_source_cap_holds() {
        use base64::Engine;
        use std::io::Write;
        let root = temp_project();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        let bad_png = png(3200, 2400, 128);
        std::fs::write(root.join("bad.png"), &bad_png).unwrap();
        let out = super::read_file(&root, &json!({"path": "bad.png"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (3200, 2400));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap(), bad_png);
        assert_eq!(out.output, "bad.png: image/png, 3200x2400, 128 bytes, shown to you as an image");

        let bad_jpg = [
            &[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xFF, 0xC0, 0, 17, 8][..],
            &2400u16.to_be_bytes(),
            &3200u16.to_be_bytes(),
            &[0u8; 32],
        ]
        .concat();
        std::fs::write(root.join("bad.jpg"), &bad_jpg).unwrap();
        let out = super::read_file(&root, &json!({"path": "bad.jpg"}), on, &CancelToken::default());
        assert!(out.ok, "{}", out.output);
        assert_eq!((out.images[0].width, out.images[0].height), (3200, 2400));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap(), bad_jpg);
        assert!(!out.output.contains("resized from"), "{}", out.output);

        let bad_huge = png(3200, 2400, 5 * 1024 * 1024 + 1);
        std::fs::write(root.join("bad_huge.png"), &bad_huge).unwrap();
        let out = super::read_file(&root, &json!({"path": "bad_huge.png"}), on, &CancelToken::default());
        assert_eq!((out.ok, out.images.len()), (false, 0));
        assert!(out.output.contains("over the 5 MiB of images one call shows"), "{}", out.output);

        // Images past MAX_IMAGE_PIXELS skip decoding so compressed pixel bombs
        // never exhaust memory.
        let bomb_png = png(10_000, 10_000, 128);
        std::fs::write(root.join("bomb.png"), &bomb_png).unwrap();
        let out = super::read_file(&root, &json!({"path": "bomb.png"}), on, &CancelToken::default());
        assert!(out.ok && !out.output.contains("resized from"), "{}", out.output);

        let too_big_path = root.join("too_big.png");
        {
            let mut f = std::fs::File::create(&too_big_path).unwrap();
            f.write_all(&png(3200, 2400, 32)).unwrap();
            f.set_len(MAX_IMAGE_FILE_BYTES + 1).unwrap();
        }
        let out = super::read_file(&root, &json!({"path": "too_big.png"}), on, &CancelToken::default());
        assert_eq!((out.ok, out.images.len()), (false, 0));
        assert!(out.output.contains("over the 25 MiB source limit for an image"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Real PNG payloads (with `IDAT`) and real JPEG payloads (with `SOS`) are
    /// full-decoded before base64 attachment so corrupt/truncated image files
    /// return a concise `ToolOutcome::ok` text note with zero attached images
    /// instead of triggering provider HTTP 400 refusals, while `IDAT`-less PNG
    /// and `SOS`-less JPEG header stubs still pass through unchanged.
    #[test]
    fn pre_validates_corrupt_or_truncated_png_and_jpeg_before_attachment() {
        use base64::Engine;
        let root = temp_project();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        // (a) Valid real PNG and JPEG attach cleanly.
        let sample = synthetic_rgb(120, 90);
        let valid_png = encode_png_rgb(&sample);
        let valid_jpg = encode_jpeg_rgb(&sample, 85);
        std::fs::write(root.join("ok.png"), &valid_png).unwrap();
        std::fs::write(root.join("ok.jpg"), &valid_jpg).unwrap();
        for (name, mime, expected) in [("ok.png", "image/png", &valid_png), ("ok.jpg", "image/jpeg", &valid_jpg)] {
            let out = super::read_file(&root, &json!({"path": name}), on, &CancelToken::default());
            assert!(out.ok, "{name}: {}", out.output);
            assert_eq!(out.images.len(), 1, "{name} should attach cleanly");
            assert_eq!(out.images[0].mime, mime);
            assert_eq!(base64::engine::general_purpose::STANDARD.decode(&out.images[0].data).unwrap(), *expected);
        }

        // (b1) Truncated PNG containing an IDAT chunk with cut body.
        let idat_pos = valid_png.windows(4).position(|w| w == b"IDAT").expect("real PNG has IDAT");
        let trunc_png = &valid_png[..idat_pos + 16];
        std::fs::write(root.join("trunc.png"), trunc_png).unwrap();
        let out = super::read_file(&root, &json!({"path": "trunc.png"}), on, &CancelToken::default());
        assert!(out.ok, "truncated PNG should return ToolOutcome::ok text note: {}", out.output);
        assert!(out.images.is_empty(), "truncated PNG must not attach broken bytes");
        assert!(
            out.output.starts_with(&format!("trunc.png: image/png, {} bytes (corrupt or truncated PNG:", trunc_png.len()))
                && out.output.ends_with("; not attached as image)"),
            "{}",
            out.output
        );

        // (b2) PNG with corrupt zlib bytes inside IDAT.
        let mut bad_zlib = valid_png.clone();
        bad_zlib[idat_pos + 8] ^= 0xFF;
        bad_zlib[idat_pos + 10] ^= 0xAA;
        std::fs::write(root.join("bad_zlib.png"), &bad_zlib).unwrap();
        let out = super::read_file(&root, &json!({"path": "bad_zlib.png"}), on, &CancelToken::default());
        assert!(out.ok && out.images.is_empty(), "{}", out.output);
        assert!(out.output.contains("corrupt or truncated PNG") && out.output.contains("not attached as image"), "{}", out.output);

        // (b3) PNG missing trailing IEND chunk (truncated after complete IDAT).
        let no_iend = &valid_png[..valid_png.len() - 12];
        std::fs::write(root.join("no_iend.png"), no_iend).unwrap();
        let out = super::read_file(&root, &json!({"path": "no_iend.png"}), on, &CancelToken::default());
        assert!(out.ok && out.images.is_empty(), "missing IEND must be caught: {}", out.output);
        assert!(out.output.contains("corrupt or truncated PNG"), "{}", out.output);

        // (b4) Oversized PNG (> MAX_IMAGE_DIM) truncated mid-IDAT must NOT fall back to attaching broken bytes.
        let large_png = encode_png_rgb(&synthetic_rgb(1200, 900));
        let large_idat = large_png.windows(4).position(|w| w == b"IDAT").unwrap();
        std::fs::write(root.join("large_trunc.png"), &large_png[..large_idat + 64]).unwrap();
        let out = super::read_file(&root, &json!({"path": "large_trunc.png"}), on, &CancelToken::default());
        assert!(out.ok && out.images.is_empty(), "oversized truncated PNG must not attach: {}", out.output);
        assert!(out.output.contains("corrupt or truncated PNG"), "{}", out.output);

        // (c1) Truncated JPEG containing Start-of-Scan (0xFF 0xDA) marker.
        let sos_pos = valid_jpg.windows(2).position(|w| w == [0xFF, 0xDA]).expect("real JPEG has SOS");
        let trunc_jpg = &valid_jpg[..sos_pos + 24];
        std::fs::write(root.join("trunc.jpg"), trunc_jpg).unwrap();
        let out = super::read_file(&root, &json!({"path": "trunc.jpg"}), on, &CancelToken::default());
        assert!(out.ok, "truncated JPEG should return ToolOutcome::ok text note: {}", out.output);
        assert!(out.images.is_empty(), "truncated JPEG must not attach broken bytes");
        assert!(
            out.output.starts_with(&format!("trunc.jpg: image/jpeg, {} bytes (corrupt or truncated JPEG:", trunc_jpg.len()))
                && out.output.ends_with("; not attached as image)"),
            "{}",
            out.output
        );

        // (c2) JPEG missing trailing EOI (0xFF 0xD9).
        let no_eoi = &valid_jpg[..valid_jpg.len() - 2];
        std::fs::write(root.join("no_eoi.jpg"), no_eoi).unwrap();
        let out = super::read_file(&root, &json!({"path": "no_eoi.jpg"}), on, &CancelToken::default());
        assert!(out.ok && out.images.is_empty(), "missing EOI must be caught: {}", out.output);
        assert!(out.output.contains("corrupt or truncated JPEG"), "{}", out.output);

        // (d) Synthetic IHDR-only PNG stub (zero IDAT chunks, matching refused_image.rs) still attaches unchanged.
        let stub = png(9, 9, 24);
        std::fs::write(root.join("stub.png"), &stub).unwrap();
        let out = super::read_file(&root, &json!({"path": "stub.png"}), on, &CancelToken::default());
        assert!(out.ok && out.images.len() == 1, "IHDR-only stub must pass through: {}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// read_file discarded the read error and called every failure "not a
    /// UTF-8 text file", so a directory or a call with no path sent the
    /// model looking for an encoding problem.
    #[test]
    fn file_tools_name_a_directory_and_a_missing_path() {
        let root = temp_project();
        let out = read_file(&root, &json!({"path": "src"}));
        assert!(!out.ok, "{}", out.output);
        assert_eq!(out.output, "src is a directory; use list_dir to see its entries");
        let out = read_file(&root, &json!({"path": "."}));
        assert!(!out.ok && out.output.starts_with(". is a directory"), "{}", out.output);
        let out = write_file(&root, &json!({"path": "src", "content": "x\n"}));
        assert_eq!((out.ok, out.output.as_str()), (false, "src is a directory, not a regular file"));
        let out = edit_file(&root, &json!({"path": "src", "old_string": "a", "new_string": "b"}));
        assert_eq!((out.ok, out.output.as_str()), (false, "src is a directory, not a regular file"));
        assert!(root.join("src/a.rs").is_file(), "the directory is left as it was");

        let out = read_file(&root, &json!({}));
        assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"));
        let out = write_file(&root, &json!({"content": "x\n"}));
        assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"));
        let out = edit_file(&root, &json!({"old_string": "a", "new_string": "b"}));
        assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"));
        // A blank path names no file either; resolved, it reached the
        // project root and produced an error about a nameless directory.
        for blank in ["", "  "] {
            let out = read_file(&root, &json!({"path": blank}));
            assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"), "{blank:?}");
            let out = write_file(&root, &json!({"path": blank, "content": "x\n"}));
            assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"), "{blank:?}");
            let out = edit_file(&root, &json!({"path": blank, "old_string": "a", "new_string": "b"}));
            assert_eq!((out.ok, out.output.as_str()), (false, "missing required argument: path"), "{blank:?}");
        }

        // A file that is not UTF-8 keeps its own message.
        std::fs::write(root.join("latin1.txt"), b"caf\xe9\n").unwrap();
        let out = read_file(&root, &json!({"path": "latin1.txt"}));
        assert_eq!((out.ok, out.output.as_str()), (false, "latin1.txt is not a UTF-8 text file"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Models often write a number or a boolean as a string. Those
    /// arguments were read as JSON numbers and booleans only, so `"5"` and
    /// `"true"` were dropped without a word and the defaults ran instead.
    #[tokio::test]
    async fn numeric_and_boolean_arguments_written_as_strings_are_honored() {
        let root = temp_project();
        std::fs::write(root.join("three.txt"), "one\ntwo\nthree\n").unwrap();
        let out = read_file(&root, &json!({"path": "three.txt", "offset": "2", "limit": " 1 "}));
        assert!(out.ok, "{}", out.output);
        assert!(strip_rev_header(&out.output).starts_with("2 two\n"), "offset as a string: {}", out.output);
        assert!(!out.output.contains("three\n"), "limit as a string: {}", out.output);

        std::fs::write(root.join("twice.txt"), "x\nx\n").unwrap();
        let out = edit_file(&root, &json!({"path": "twice.txt", "old_string": "x", "new_string": "y", "replace_all": "false"}));
        assert!(!out.ok && out.output.contains("matches 2 times"), "{}", out.output);
        let out = edit_file(&root, &json!({"path": "twice.txt", "old_string": "x", "new_string": "y", "replace_all": "true"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("twice.txt")).unwrap(), "y\ny\n");

        let short = execution::short_seconds(execution::TRIAL_SECONDS[0]);
        let out = bash_tool(
            &root.join("data"),
            &root,
            &json!({"command": "sleep 30", "timeout_secs": "2"}),
            OutputCaps::default(),
            Arc::new(CancelToken::default()),
        )
        .await;
        drop(short);
        assert!(!out.ok && out.output.contains("timed out after 2s"), "{}", out.output);

        // The helper's own shape: anything else still falls back.
        assert_eq!(arg(&json!({"n": 7}), "n", Value::as_u64), Some(7));
        assert_eq!(arg(&json!({"n": "True"}), "n", Value::as_bool), Some(true));
        for unusable in [json!({"n": "-1"}), json!({"n": "five"}), json!({"n": null}), json!({})] {
            assert_eq!(arg(&unusable, "n", Value::as_u64), None, "{unusable}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn list_dir_caps_entries() {
        let root = std::env::temp_dir().join(format!("openmax-listdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for i in 0..MAX_DIR_ENTRIES + 50 {
            std::fs::write(root.join(format!("file{i:03}.txt")), "x").unwrap();
        }
        let out = list_dir(&root, &json!({"path": "."}));
        assert!(out.ok, "{}", out.output);
        let lines: Vec<&str> = out.output.lines().collect();
        assert_eq!(lines.len(), MAX_DIR_ENTRIES + 1, "{}", out.output);
        assert!(out.output.contains("more entries not shown"), "{}", out.output);
        assert!(out.output.contains("use glob to find specific files"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn list_dir_caps_output_bytes_with_remaining_count() {
        let root = temp_project();
        let dir = root.join("wide");
        std::fs::create_dir_all(&dir).unwrap();
        let pad = "a".repeat(120);
        for i in 0..120 {
            std::fs::write(dir.join(format!("entry_{i:03}_{pad}.txt")), "x").unwrap();
        }
        let out = list_dir(&root, &json!({"path": "wide"}));
        assert!(out.ok, "{}", out.output);
        let (body, trailer) = out.output.rsplit_once('\n').expect("truncation trailer");
        assert!(body.len() <= MAX_LIST_DIR_BYTES, "body {} > {MAX_LIST_DIR_BYTES}", body.len());
        let shown = body.lines().count();
        assert!(shown > 0 && shown < 120, "shown={shown}");
        assert_eq!(
            trailer,
            format!("… {} more entries not shown (use glob to find specific files)", 120 - shown)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_exact_edit_preserves_surrounding_indentation() {
        let root = std::env::temp_dir().join(format!("openmax-edit-fuzzy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("src.rs"), "fn outer() {\n    fn inner() {\n        old_value\n    }\n}\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "src.rs",
                "old_string": "    fn inner() {\n        old_value\n    }",
                "new_string": "    fn inner() {\n        new_value\n    }"
            }),
        );
        assert!(out.ok, "{}", out.output);
        let content = std::fs::read_to_string(root.join("src.rs")).unwrap();
        assert!(content.contains("        new_value\n"), "indent must be preserved: {content:?}");
        assert!(!content.contains("old_value"), "{}", content);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_exact_edit_rejects_ambiguous_matches() {
        let root = std::env::temp_dir().join(format!("openmax-edit-ambig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(
            root.join("dup.rs"),
            "    fn foo() {\n        a\n    }\nfn bar() {}\n    fn foo() {\n        a\n    }\n",
        )
        .unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "dup.rs",
                "old_string": "    fn foo() {\n        a\n    }",
                "new_string": "    fn foo() {\n        b\n    }"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("matches 2 times"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_closest_match_hint_in_error() {
        let root = std::env::temp_dir().join(format!("openmax-edit-hint-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("hint.rs"), "fn almost_match() {}\nfn unrelated() {}\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "hint.rs",
                "old_string": "fn almost_matched() {}",
                "new_string": "fn almost_matched() { /* x */ }"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Closest match is at line 1"), "{}", out.output);
        assert!(out.output.contains("almost_match"), "{}", out.output);
        assert!(out.output.contains("Read the file around that line"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Edit misses report duplicate match line numbers, anchor on unique
    /// mid-block lines with expanded snippets and whitespace clues, and emit a
    /// bounded multi-line snippet for closest-line fallbacks.
    #[test]
    fn edit_file_actionable_diagnostics_for_duplicates_anchors_and_closest_match() {
        let root = temp_project();

        // 1. Duplicate match line numbers (exact list up to 8, ellipsis past 8).
        std::fs::write(root.join("dup2.rs"), "header\ntarget()\nmid\nother\ntarget()\n").unwrap();
        let out = edit_file(&root, &json!({"path": "dup2.rs", "old_string": "target()", "new_string": "fixed()"}));
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("matches 2 times (at lines 2, 5)"), "{}", out.output);

        let ten = "dup()\n".repeat(10);
        std::fs::write(root.join("dup10.rs"), &ten).unwrap();
        let out = edit_file(&root, &json!({"path": "dup10.rs", "old_string": "dup()", "new_string": "x()"}));
        assert!(!out.ok, "{}", out.output);
        assert!(
            out.output.contains("matches 10 times (at lines 1, 2, 3, 4, 5, 6, 7, 8, ...)"),
            "{}",
            out.output
        );
        assert!(!out.output.contains(", 9"), "{}", out.output);

        // 2. Mid-block unique anchor aligns backwards and expands snippet past 3 lines.
        let mid_src = concat!(
            "fn common() {\n",
            "    let a = 1;\n",
            "}\n",
            "fn common() {\n",
            "    let b = 2;\n",
            "    let unique_anchor_value = compute_something();\n",
            "    let c = 3;\n",
            "    let d = 4;\n",
            "    let e = 5;\n",
            "}\n",
        );
        std::fs::write(root.join("mid.rs"), mid_src).unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "mid.rs",
                "old_string": "fn common() {\n    let b = 999;\n    let unique_anchor_value = compute_something();\n    let c = 3;\n    let d = 4;\n    let e = 5;\n}",
                "new_string": "fn common() {}"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.starts_with("old_string not found. First difference at line 5."), "{}", out.output);
        assert!(out.output.contains("5     let b = 2;\n"), "{}", out.output);
        assert!(out.output.contains("9     let e = 5;\n"), "{}", out.output);

        // 3. Trim-equal anchor and whitespace clues (tabs vs spaces, indent, trailing).
        std::fs::write(root.join("tabs.rs"), "\tlet alpha = 1;\n\tlet unique_tab_anchor = 2;\n\tlet extra = 3;\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "tabs.rs",
                "old_string": "    let alpha = 1;\n\tlet unique_tab_anchor = 2;\n\tlet extra = 99;",
                "new_string": "    let alpha = 9;"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.starts_with("old_string not found. First difference at line 1."), "{}", out.output);
        assert!(out.output.contains("tabs vs spaces"), "{}", out.output);
        assert!(out.output.contains("1 \tlet alpha = 1;\n"), "{}", out.output);

        std::fs::write(root.join("indent.rs"), "    let beta = 1;\n    let unique_indent_anchor = 2;\n    let extra = 3;\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "indent.rs",
                "old_string": "  let beta = 1;\n    let unique_indent_anchor = 2;\n    let extra = 99;",
                "new_string": "  let beta = 9;"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Leading indentation differs."), "{}", out.output);

        std::fs::write(root.join("trail.rs"), "fn trail() {  \n    let unique_trail_anchor = 3;\n    let extra = 1;\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "trail.rs",
                "old_string": "fn trail() {\n    let unique_trail_anchor = 3;\n    let extra = 2;",
                "new_string": "fn trail() {}"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Trailing whitespace differs."), "{}", out.output);

        // 4. Closest-line fallback emits multi-line numbered snippet up to MAX_LINE_CHARS and <= 1500 bytes.
        let wide_line = format!("let prefix_match = \"{}\";", "a".repeat(180));
        std::fs::write(
            root.join("close.rs"),
            format!("{wide_line}\nlet second_line = 2;\nlet third_line = 3;\nlet fourth_line = 4;\n"),
        )
        .unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "close.rs",
                "old_string": format!("let prefix_matched = \"{}\";\nwrong2\nwrong3\nwrong4", "a".repeat(180)),
                "new_string": "x"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Closest match is at line 1:"), "{}", out.output);
        assert!(out.output.contains(&wide_line), "must not truncate at 120 chars: {}", out.output);
        assert!(out.output.contains("2 let second_line = 2;\n"), "{}", out.output);
        assert!(out.output.contains("4 let fourth_line = 4;\n"), "{}", out.output);
        assert!(out.output.len() <= 1_500, "snippet must stay <= 1500 bytes: {}", out.output.len());

        let long_block = format!("{}\n", "z".repeat(600)).repeat(6);
        std::fs::write(root.join("bounded.rs"), &long_block).unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "bounded.rs",
                "old_string": "zzz_missing\n2\n3\n4\n5\n6",
                "new_string": "x"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Closest match is at line 1:"), "{}", out.output);
        assert!(out.output.len() <= 1_500, "bounded snippet exceeded 1500 bytes: {}", out.output.len());

        // 5. Anchor earlier in the file than its index in old_string never underflows.
        std::fs::write(root.join("early.rs"), "let unique_top_anchor = 1;\n").unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "early.rs",
                "old_string": "let missing_before_1 = 0;\nlet missing_before_2 = 0;\nlet unique_top_anchor = 1;",
                "new_string": "x"
            }),
        );
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Closest match is at line 1:"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Anchored miss diagnostics run in O(N + M) time on large stale blocks and
    /// stop immediately on cancellation or an expired shared deadline.
    #[test]
    fn anchored_edit_hint_scales_linearly_and_honors_cancel_and_deadline() {
        let big_file: String = (0..5_000).map(|i| format!("let file_line_{i} = {i};\n")).collect();
        let big_stale: String = (0..500).map(|i| format!("let stale_line_{i} = {i};\n")).collect();
        let active = CancelToken::default();

        let t0 = Instant::now();
        let none = anchored_hint(&big_file, &big_stale, Instant::now() + Duration::from_secs(5), &active);
        assert!(none.is_none());
        assert!(t0.elapsed() < Duration::from_millis(250), "5000x500 stale scan took {:?}", t0.elapsed());

        let mut with_tail_anchor = big_stale.clone();
        with_tail_anchor.push_str("let file_line_4999 = 4999;\n");
        let t1 = Instant::now();
        let hit = anchored_hint(&big_file, &with_tail_anchor, Instant::now() + Duration::from_secs(5), &active);
        assert!(t1.elapsed() < Duration::from_millis(250), "5000x501 anchored scan took {:?}", t1.elapsed());
        let hit = hit.expect("unique trailing anchor should align block");
        assert!(hit.starts_with("old_string not found. First difference at line 4500."), "{hit}");

        let expired = Instant::now() - Duration::from_millis(1);
        assert!(anchored_hint(&big_file, &with_tail_anchor, expired, &active).is_none());

        let cancelled = CancelToken::default();
        cancelled.cancel();
        assert!(
            anchored_hint(&big_file, &with_tail_anchor, Instant::now() + Duration::from_secs(5), &cancelled)
                .is_none()
        );
        let root = temp_project();
        std::fs::write(root.join("big.rs"), &big_file).unwrap();
        let out = super::edit_file(
            &root,
            &json!({"path": "big.rs", "old_string": with_tail_anchor, "new_string": "x"}),
            &cancelled,
        );
        assert!(!out.ok && out.output == "tool cancelled by user", "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A character diff is quadratic in line length, so scoring a whole
    /// megabyte line on an edit miss runs for minutes inside a call that
    /// cancellation waits for. Each line is scored on a bounded prefix,
    /// which is also all of a clipped line the model could have copied.
    #[test]
    fn the_closest_match_hint_scores_a_bounded_prefix_of_long_lines() {
        let root = temp_project();
        let table = format!("pub const TABLE: &[u32] = &[{}];", "1234, ".repeat(200_000));
        std::fs::write(root.join("table.rs"), format!("fn main() {{}}\n{table}\n")).unwrap();
        // The start of the long line as read_file shows it, followed by a
        // line the file does not have.
        let copied = &table[..400];
        let out = edit_file(&root, &json!({
            "path": "table.rs", "old_string": format!("{copied}\n// missing"), "new_string": "x"
        }));
        assert!(!out.ok, "{}", out.output);
        assert!(
            out.output.contains("Closest match is at line 2"),
            "a line that starts with the copied text is its closest match however long it runs: {}",
            out.output
        );

        // A miss against a file that is one megabyte line returns, and still
        // names the line.
        let blob = "var mixing=0;".repeat(80_000);
        assert!(hint_text(&blob).len() <= MAX_LINE_CHARS, "the diff sees a bounded prefix");
        std::fs::write(root.join("blob.js"), &blob).unwrap();
        let out = edit_file(&root, &json!({
            "path": "blob.js", "old_string": "function missing() {}", "new_string": "x"
        }));
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("Closest match is at line 1"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Past its deadline the scan stops at the next line once it has compared
    /// one, and the hint names the lines it compared so a partial best is not
    /// read as the file's best.
    #[test]
    fn a_closest_match_scan_past_its_deadline_names_the_lines_it_compared() {
        let content = "fn alpha() {}\nfn beta() {}\nfn almost_match() {}\n";
        let needle = "fn almost_matched() {}";
        let none = CancelToken::default();
        let hint = closest_line_hint_until(content, needle, Instant::now() + Duration::from_secs(60), &none);
        assert!(hint.contains("Closest match is at line 3"), "{hint}");
        let expired = Instant::now() - Duration::from_millis(1);
        let hint = closest_line_hint_until(content, needle, expired, &none);
        assert!(hint.contains("Closest match in lines 1-1 is at line 1"), "{hint}");
        assert!(hint.contains("Read the file around that line"), "{hint}");
    }

    /// A line that shares no byte with the copied text is ruled out by its
    /// ceiling without a diff, so the deadline cannot wait for a diff: a scan
    /// in which no line shares a byte (a copied blank first line, non-ASCII
    /// text against an ASCII file) would walk the whole file past it.
    #[test]
    fn a_closest_match_scan_stops_at_its_deadline_when_no_line_shares_a_byte() {
        let content: String = (0..1_000).map(|i| format!("fn f{i}() {{}}\n")).collect();
        let expired = Instant::now() - Duration::from_millis(1);
        let none = CancelToken::default();
        for needle in ["   \nfn missing() {}", "日本語"] {
            let hint = closest_line_hint_until(&content, needle, expired, &none);
            assert!(hint.contains("Closest match in lines 1-1 is at line 1"), "{needle:?}: {hint}");
        }
    }

    /// The scan skips a line's diff when its ceiling cannot beat the best
    /// score; that is only sound while the ceiling never undercuts the score.
    #[test]
    fn the_similarity_ceiling_never_undercuts_the_score() {
        let long = format!("let table = [{}];", "7, ".repeat(400));
        for (line, needle) in [
            ("fn alpha() {}", "fn almost_matched() {}"),
            ("", ""),
            ("   ", "x"),
            ("é è ë", "è é"),
            ("naïve café", "naive cafe"),
            ("    let x = 1;", "let x = 2;"),
            (long.as_str(), "let table = [7, 7, 8];"),
        ] {
            let key = hint_text(needle);
            let ceiling = similarity_ceiling(hint_text(line), key, &byte_counts(key));
            let score = line_similarity(line, needle);
            assert!(ceiling >= score, "{line:?} vs {needle:?}: ceiling {ceiling} under score {score}");
        }
    }

    /// A full rewrite shares no lines with the file it replaces, so the line
    /// diff for the UI is quadratic in the file's length and a mutating
    /// call cannot be cancelled while it runs. A diff cut off at its deadline
    /// can count unchanged lines as rewritten, so the model is told its
    /// counts are an upper bound rather than the size of the edit, in a
    /// summary whose counts a replayed session can still read.
    #[test]
    fn a_full_rewrite_of_a_large_file_reports_a_bounded_diff() {
        let root = temp_project();
        std::fs::write(root.join("small.txt"), "one\ntwo\nthree\n").unwrap();
        let out = write_file(&root, &json!({"path": "small.txt", "content": "one\nTWO\nthree\n"}));
        assert!(
            out.output.starts_with("wrote small.txt (+1 −1) [rev:") && out.output.ends_with(']'),
            "a finished diff reports exact counts: {}",
            out.output
        );
        let diff = out.diff.expect("a write reports its diff");
        assert_eq!((diff.added, diff.removed), (1, 1), "{}", diff.diff);
        assert!(diff.diff.starts_with("--- a/small.txt\n+++ b/small.txt\n"), "{}", diff.diff);
        assert!(diff.diff.contains("-two\n+TWO\n"), "an ordinary edit keeps its full diff: {}", diff.diff);

        let lines = 40_000;
        let old: String = (0..lines).map(|i| format!("old line {i}\n")).collect();
        let new: String = (0..lines).map(|i| format!("new line {i}\n")).collect();
        std::fs::write(root.join("big.txt"), old).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(write_file(&dir, &json!({"path": "big.txt", "content": new})));
        });
        // A guard far above the bounded diff's cost, so a regression fails
        // here instead of hanging the suite.
        let out = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the diff for a full rewrite must stop at its deadline");
        assert!(out.ok, "{}", out.output);
        // The "(+N −M)" group stays intact ahead of the caveat: session
        // replay reads the counts back from it to badge the edit card.
        assert!(
            out.output.starts_with(&format!("wrote big.txt (+{lines} −{lines}) [rev:"))
                && out.output.ends_with("] · counts are an upper bound"),
            "a diff cut off at its deadline reports its counts as an upper bound: {}",
            out.output
        );
        let diff = out.diff.expect("a write reports its diff");
        assert_eq!((diff.added, diff.removed), (lines, lines), "{}", out.output);
        assert!(diff.diff.contains("diff not shown"), "{}", diff.diff);
        assert!(diff.diff.len() < 300, "the fallback is a summary, not a listing: {}", diff.diff);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn readonly_execute_returns_immediately_when_cancelled() {
        use std::sync::Arc;

        use crate::state::CancelToken;

        let cancel = Arc::new(CancelToken::default());
        cancel.cancel();
        let root = temp_project();
        let out = execute("glob", &json!({"pattern": "**/*.rs"}), &root.join("data"), &root, OutputCaps::default(), cancel).await;
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("cancelled"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// docs/configuration.md with each run of whitespace read as one space,
    /// so a sentence the test looks for may wrap anywhere.
    fn configuration_doc() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
        std::fs::read_to_string(path).unwrap().split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The command cap for a `max_output_bytes` setting and a window.
    fn cap_for(max_output_bytes: Option<usize>, window: Option<usize>) -> usize {
        OutputCaps::from_settings(&crate::config::Settings { max_output_bytes, ..Default::default() }, window).command_bytes
    }

    /// `max_output_bytes` sets the cap a command's result is held to, and
    /// docs/configuration.md gives its default and its floor: unset, the cap
    /// is that default, and a setting under the floor is held to it, with or
    /// without a known window.
    #[test]
    fn the_output_cap_follows_its_setting_down_to_the_documented_floor() {
        let (default, floor) = (cap_for(None, None), cap_for(Some(0), None));
        let documented = format!("`max_output_bytes` (default {default} with no known window, floor {floor})");
        let docs = configuration_doc();
        assert!(docs.contains(&documented), "docs/configuration.md does not say {documented}");
        for window in [None, Some(16_384), Some(1_000_000)] {
            assert_eq!(cap_for(Some(floor + 1), window), floor + 1, "a setting over the floor is the cap");
            assert_eq!(cap_for(Some(floor - 1), window), floor, "a setting under the floor is held to it");
        }
    }

    /// Unset, the cap follows the window: three eighths of a byte per window
    /// token, never under the cap with no window nor over the large-window
    /// ceiling, and docs/configuration.md states both bounds and the slope.
    /// Each regime is checked against that formula: a window too small to
    /// lift the cap off its floor, one between the bounds, and two at the
    /// ceiling.
    #[test]
    fn the_output_cap_follows_the_window_between_its_bounds() {
        let (floor, ceiling) = (cap_for(None, None), cap_for(None, Some(usize::MAX)));
        let formula = |tokens: usize| (tokens * 3 / 8).clamp(floor, ceiling);
        assert!(floor < ceiling, "{floor} {ceiling}");
        for (window, regime) in [(16_384, "floor"), (24_000, "between"), (27_307, "ceiling"), (1_000_000, "ceiling")] {
            let cap = cap_for(None, Some(window));
            assert_eq!(cap, formula(window), "a {window}-token window");
            let expected = match regime {
                "floor" => floor,
                "ceiling" => ceiling,
                _ => window * 3 / 8,
            };
            assert_eq!(cap, expected, "a {window}-token window sits at the {regime}");
        }
        assert!(floor < cap_for(None, Some(24_000)) && cap_for(None, Some(24_000)) < ceiling);
        let docs = configuration_doc();
        let documented = format!("three eighths of a byte per token of `context_tokens`, between {floor} and {ceiling}");
        assert!(docs.contains(&documented), "docs/configuration.md does not say {documented}");
    }

    /// A result up to the monotonic 6 KiB bash inline cap is sent whole; past it,
    /// exit-0 spills with a 4 KiB preview (no 10 KB -> 2.5 KB cliff), while an
    /// explicit `max_output_bytes` setting lifts the inline cap cleanly.
    #[tokio::test]
    async fn a_result_is_whole_up_to_6k_and_spills_monotonically_at_4k_preview() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(131_072));
        let explicit = OutputCaps::from_settings(
            &crate::config::Settings { max_output_bytes: Some(10 * 1024), ..Default::default() },
            Some(131_072),
        );
        let fit = json!({"command": format!("head -c {BASH_INLINE_CAP_BYTES} /dev/zero | tr '\\0' a")});
        let whole = bash_tool(&data, &root, &fit, caps, Arc::new(CancelToken::default())).await;
        assert_eq!((whole.ok, whole.output.len(), whole.process_truncated), (true, BASH_INLINE_CAP_BYTES, false));

        let size = 9_500;
        let fill = json!({"command": format!("head -c {size} /dev/zero | tr '\\0' a")});
        let whole_explicit = bash_tool(&data, &root, &fill, explicit, Arc::new(CancelToken::default())).await;
        assert_eq!((whole_explicit.ok, whole_explicit.output.len(), whole_explicit.process_truncated), (true, size, false));

        let cut = bash_tool(&data, &root, &fill, caps, Arc::new(CancelToken::default())).await;
        let (notice, body) = cut.output.split_once('\n').unwrap();
        assert!(cut.process_truncated && notice.contains("bounded output log saved to "), "{notice}");
        assert!(body.len() <= BASH_SPILL_PREVIEW_BYTES && body.len() > 3_500, "monotonic 4 KiB exit-0 preview: got {}", body.len());

        let flood = json!({"command": format!("head -c {} /dev/zero | tr '\\0' a", explicit.command_bytes * 2)});
        let out = bash_tool(&data, &root, &flood, explicit, Arc::new(CancelToken::default())).await;
        let body = out.output.split_once('\n').unwrap().1;
        assert!(out.process_truncated, "{}", out.output.len());
        assert!(
            body.len() <= explicit.command_bytes * 2 / 3 && body.len() > BASH_SPILL_PREVIEW_BYTES,
            "explicit higher max_output_bytes uses 2/3 spill preview instead of 4 KiB clamp: got {}",
            body.len()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `OutputCaps` scales `read_file` headroom by context window: `(16_384, 500L)`
    /// on unknown / <128k windows and `(32_768, 800L)` on >=128k windows, while
    /// honoring any smaller explicit `max_output_bytes`.
    #[tokio::test]
    async fn read_file_scales_headroom_for_large_windows_and_honors_smaller_setting() {
        assert_eq!(MAX_READ_BYTES, 16_384);
        assert_eq!(MAX_BATCH_READ_BYTES, 32_768);
        assert_eq!(MAX_BATCH_FILE_READ_BYTES, 12 * 1024);
        assert_eq!(MAX_LARGE_WINDOW_READ_BYTES, 32_768);
        assert_eq!(DEFAULT_READ_LINES, 500);
        assert_eq!(LARGE_WINDOW_READ_LINES, 800);
        assert_eq!(MAX_READ_LINES, 1_500);
        assert_eq!(MAX_GREP_BYTES, 8 * 1024);
        assert_eq!(MAX_GREP_PER_FILE, 8);
        assert_eq!(MAX_GREP_RESULTS, 45);
        let root = temp_project();
        let unknown = OutputCaps::from_settings(&crate::config::Settings::default(), None);
        let small32k = OutputCaps::from_settings(&crate::config::Settings::default(), Some(32_768));
        let edge_below = OutputCaps::from_settings(&crate::config::Settings::default(), Some(127_999));
        let large128k = OutputCaps::from_settings(&crate::config::Settings::default(), Some(128_000));
        let large1m = OutputCaps::from_settings(&crate::config::Settings::default(), Some(1_000_000));
        assert_eq!((OutputCaps::default().read_bytes(), OutputCaps::default().default_read_lines()), (16_384, 500));
        assert_eq!((unknown.read_bytes(), unknown.default_read_lines()), (16_384, 500));
        assert_eq!((small32k.read_bytes(), small32k.default_read_lines()), (16_384, 500));
        assert_eq!((edge_below.read_bytes(), edge_below.default_read_lines()), (16_384, 500));
        assert_eq!((large128k.read_bytes(), large128k.default_read_lines()), (32_768, 800));
        assert_eq!((large1m.read_bytes(), large1m.default_read_lines()), (32_768, 800));
        let set = |bytes, window| OutputCaps::from_settings(&crate::config::Settings { max_output_bytes: Some(bytes), ..Default::default() }, window);
        assert_eq!(set(1_000, None).read_bytes(), 1_000);
        assert_eq!(set(12_000, None).read_bytes(), 12_000);
        assert_eq!(set(usize::MAX, None).read_bytes(), MAX_READ_BYTES);
        assert_eq!(set(12_000, Some(1_000_000)).read_bytes(), 12_000);
        assert_eq!(set(20_000, Some(1_000_000)).read_bytes(), 20_000);
        assert_eq!(set(usize::MAX, Some(1_000_000)).read_bytes(), MAX_LARGE_WINDOW_READ_BYTES);

        // ~20 KB file (320 lines * 60B): capped at 16 KiB on 32k window, returned whole on 128k window.
        let line = format!("{}\n", "r".repeat(59));
        std::fs::write(root.join("docs/mid.txt"), line.repeat(320)).unwrap();
        let (args, data) = (json!({"path": "docs/mid.txt"}), root.join("data"));
        let read = |caps| execute("read_file", &args, &data, &root, caps, Arc::new(CancelToken::default()));
        let on_small = read(small32k).await;
        assert!(on_small.ok && on_small.output.len() <= MAX_READ_BYTES + 200, "{}", on_small.output.len());
        assert!(on_small.output.contains("output limit reached at line"), "{}", on_small.output.lines().last().unwrap_or_default());
        let on_large = read(large128k).await;
        assert!(on_large.ok && on_large.output.len() > MAX_READ_BYTES && !on_large.output.contains("output limit reached"), "{}", on_large.output.len());
        // ~42 KB file (700 lines * 60B): capped at 32 KiB even on 1M window.
        std::fs::write(root.join("docs/big.txt"), line.repeat(700)).unwrap();
        let on_big = execute("read_file", &json!({"path": "docs/big.txt"}), &data, &root, large1m, Arc::new(CancelToken::default())).await;
        assert!(on_big.ok && on_big.output.len() <= MAX_LARGE_WINDOW_READ_BYTES + 200, "{}", on_big.output.len());
        assert!(on_big.output.contains("output limit reached at line"), "{}", on_big.output.lines().last().unwrap_or_default());
        let tight = read(set(1_000, Some(1_000_000))).await;
        assert!(tight.ok && tight.output.len() <= 1_200, "{}", tight.output.len());
        assert!(tight.output.contains("output limit reached at line"), "{}", tight.output.lines().last().unwrap_or_default());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Default bash uses the monotonic 8 KiB inline cap (5 KiB exit-0 spill preview,
    /// up to 8 KiB on non-zero exit), while `OutputCaps::read_bytes()` scales to 16,384 / 32,768.
    #[tokio::test]
    async fn bash_spills_monotonically_at_8k_with_5k_preview_while_read_bytes_scales() {
        assert_eq!(MAX_OUTPUT_BYTES, 8 * 1024);
        assert_eq!(MAX_WINDOW_OUTPUT_BYTES, 10 * 1024);
        assert_eq!(BASH_INLINE_CAP_BYTES, 8 * 1024);
        assert_eq!(BASH_SPILL_PREVIEW_BYTES, 5 * 1024);
        assert_eq!(MAX_VERIFY_OUTPUT_BYTES, 4 * 1024);
        assert_eq!(HEAD_SHARE_DIVISOR, 4);
        let default_caps = OutputCaps::from_settings(&crate::config::Settings::default(), None);
        let large_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(1_000_000));
        assert_eq!((default_caps.command_bytes, default_caps.read_bytes(), default_caps.default_read_lines()), (8 * 1024, 16_384, 500));
        assert_eq!((large_caps.command_bytes, large_caps.read_bytes(), large_caps.default_read_lines()), (10 * 1024, 32_768, 800));

        let root = temp_project();
        let data = root.join("data");
        let run = |bytes: usize, caps: OutputCaps| {
            let (data, root) = (data.clone(), root.clone());
            async move {
                let cmd = json!({"command": format!("head -c {bytes} /dev/zero | tr '\\0' a")});
                bash_tool(&data, &root, &cmd, caps, Arc::new(CancelToken::default())).await
            }
        };
        for caps in [default_caps, large_caps] {
            let fit = run(BASH_INLINE_CAP_BYTES, caps).await;
            assert_eq!((fit.ok, fit.output.len(), fit.process_truncated), (true, BASH_INLINE_CAP_BYTES, false));
            let spill = run(BASH_INLINE_CAP_BYTES + 1, caps).await;
            let (notice, body) = spill.output.split_once('\n').unwrap();
            assert!(spill.ok && spill.process_truncated && notice.contains("bounded output log saved to "), "{}", spill.output);
            assert!(body.len() <= BASH_SPILL_PREVIEW_BYTES && body.len() > 4_500, "got {}", body.len());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_defaults_to_500_or_600_lines_and_clamps_explicit_limit_to_1500() {
        let root = temp_project();
        let text900: String = (1..=900).map(|i| format!("l{i}\n")).collect();
        std::fs::write(root.join("docs/f900.txt"), &text900).unwrap();
        let text1700: String = (1..=1700).map(|i| format!("r{i}\n")).collect();
        std::fs::write(root.join("docs/f1700.txt"), &text1700).unwrap();

        // Standard window: omitting limit returns DEFAULT_READ_LINES (500) with total-line trailer.
        let def = read_file(&root, &json!({"path": "docs/f900.txt"}));
        assert!(def.ok, "{}", def.output);
        assert!(def.output.contains("500 l500\n"), "{}", def.output);
        assert!(!def.output.contains("501 l501\n"));
        assert!(
            def.output.ends_with("… 400 more lines (file has 900 lines; continue with offset=501)\n"),
            "{}",
            def.output.lines().last().unwrap_or_default()
        );

        // Large window (>=128k): omitting limit returns LARGE_WINDOW_READ_LINES (800).
        let large_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(128_000));
        let large_def = super::read_file(&root, &json!({"path": "docs/f900.txt"}), large_caps, &CancelToken::default());
        assert!(large_def.ok, "{}", large_def.output);
        assert!(large_def.output.contains("800 l800\n"), "{}", large_def.output);
        assert!(!large_def.output.contains("801 l801\n"));
        assert!(
            large_def.output.ends_with("… 100 more lines (file has 900 lines; continue with offset=801)\n"),
            "{}",
            large_def.output.lines().last().unwrap_or_default()
        );

        // Explicit limit: 900 reads all 900 lines cleanly (within byte cap).
        let all900 = read_file(&root, &json!({"path": "docs/f900.txt", "limit": 900}));
        assert!(all900.ok, "{}", all900.output);
        assert!(all900.output.contains("900 l900\n"));
        assert!(!all900.output.contains("more lines"));

        // Explicit limit above MAX_READ_LINES (1,500) clamps to 1,500 lines.
        let capped = read_file(&root, &json!({"path": "docs/f1700.txt", "limit": 2_000}));
        assert!(capped.ok, "{}", capped.output);
        assert!(capped.output.contains("1500 r1500\n"));
        assert!(!capped.output.contains("1501 r1501\n"));
        assert!(
            capped.output.ends_with("… 200 more lines (file has 1700 lines; continue with offset=1501)\n"),
            "{}",
            capped.output.lines().last().unwrap_or_default()
        );

        // ReadCache matches omitted limit against DEFAULT_READ_LINES (500) on standard windows
        // and LARGE_WINDOW_READ_LINES (800) on large windows.
        let mut cache = ReadCache::new(&root);
        let mut first = def;
        cache.observe("read_file", &json!({"path": "docs/f900.txt"}), &mut first, false);
        assert!(cache.lookup("read_file", &json!({"path": "docs/f900.txt"})).is_some());
        assert!(cache.lookup("read_file", &json!({"path": "docs/f900.txt", "offset": 1, "limit": 500})).is_some());
        assert!(cache.lookup("read_file", &json!({"path": "docs/f900.txt", "offset": 1, "limit": 700})).is_none());

        let mut large_cache = ReadCache::with_caps(&root, large_caps);
        let mut partial = super::read_file(&root, &json!({"path": "docs/f900.txt", "offset": 1, "limit": 500}), large_caps, &CancelToken::default());
        large_cache.observe("read_file", &json!({"path": "docs/f900.txt", "offset": 1, "limit": 500}), &mut partial, false);
        assert!(large_cache.lookup("read_file", &json!({"path": "docs/f900.txt"})).is_none(), "omitted limit (800) must miss a 500-line cached slice");
        let mut wide = large_def;
        large_cache.observe("read_file", &json!({"path": "docs/f900.txt"}), &mut wide, false);
        assert!(large_cache.lookup("read_file", &json!({"path": "docs/f900.txt"})).is_some());
        assert!(large_cache.lookup("read_file", &json!({"path": "docs/f900.txt", "offset": 1, "limit": 800})).is_some());
        assert!(large_cache.lookup("read_file", &json!({"path": "docs/f900.txt", "offset": 1, "limit": 850})).is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    /// A cancelled command's output is not spent back into the context, but
    /// its result still records whether there was any, so a `post_tool_use`
    /// hook can tell a quiet command from a silenced one.
    #[test]
    fn a_cancelled_command_records_whether_it_printed() {
        let cancelled = |printed: &[u8]| {
            let output = rendered_output(stream(printed.len() as u64, b"", printed), stream(0, b"", b""), None, false);
            ToolOutcome::from_killed_process("command cancelled by user", &output)
        };
        let silenced = cancelled(b"partial output\n");
        assert_eq!((silenced.ok, silenced.output.as_str()), (false, "command cancelled by user"));
        assert_eq!(silenced.process_bytes, Some(15));
        assert!(silenced.process_truncated, "what it printed was dropped");
        let quiet = cancelled(b"");
        assert_eq!(quiet.process_bytes, Some(0));
        assert!(!quiet.process_truncated, "a command that printed nothing lost nothing");
    }

    /// Approval prompts and tool cards show a call by its one-line summary,
    /// and a search is summarized by its pattern.
    #[test]
    fn a_search_call_is_summarized_by_its_pattern() {
        assert_eq!(summarize_call("grep", &json!({"pattern": "TODO", "path": "src"})), "TODO");
        assert_eq!(summarize_call("glob", &json!({"pattern": "**/*.rs"})), "**/*.rs");
        assert_eq!(summarize_call("glob", &json!({})), "?", "a call without its pattern still shows something");
    }

    /// list_dir leaves out the three names it skips (version control
    /// internals, installed dependencies, Finder metadata) and nothing else:
    /// other dot entries are project files the agent may need.
    #[test]
    fn list_dir_hides_only_the_names_it_skips() {
        let root = temp_project();
        let dir = root.join("listed");
        for sub in [".git", "node_modules", ".github"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        for file in [".DS_Store", ".env.example", "README.md"] {
            std::fs::write(dir.join(file), "x").unwrap();
        }
        let out = list_dir(&root, &json!({"path": "listed"}));
        assert_eq!((out.ok, out.output.as_str()), (true, ".github/\n.env.example\nREADME.md"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A directory of exactly MAX_DIR_ENTRIES entries is listed whole: the
    /// notice is for entries left out, and there are none.
    #[test]
    fn list_dir_at_its_cap_lists_every_entry_without_a_notice() {
        let root = temp_project();
        let dir = root.join("full");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..MAX_DIR_ENTRIES {
            std::fs::write(dir.join(format!("file{i:03}.txt")), "x").unwrap();
        }
        let out = list_dir(&root, &json!({"path": "full"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output.lines().count(), MAX_DIR_ENTRIES, "{}", out.output);
        assert!(!out.output.contains("more entries"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// MAX_FILE_BYTES is the largest file read_file reads whole and grep
    /// searches: a file of exactly that size is read without a window and
    /// searched, and one byte more is refused a whole read and skipped by
    /// grep.
    #[test]
    fn a_file_at_the_size_cap_is_read_and_searched_whole() {
        let root = temp_project();
        let filler = format!("{}\n", "x".repeat(99));
        let mut text = format!("needle{}\n", "x".repeat(93));
        text.push_str(&filler.repeat(MAX_FILE_BYTES as usize / filler.len() - 1));
        assert_eq!(text.len() as u64, MAX_FILE_BYTES);
        std::fs::write(root.join("docs/cap.log"), &text).unwrap();
        let out = read_file(&root, &json!({"path": "docs/cap.log"}));
        assert!(out.ok && strip_rev_header(&out.output).starts_with("1 needle"), "{}", out.output.lines().take(2).collect::<Vec<_>>().join(" | "));
        let out = grep_tool(&root, &json!({"pattern": "needle", "path": "docs"}));
        assert_eq!(strip_grep_revs(&out.output), format!("docs/cap.log:\n1: needle{}\n", "x".repeat(93)));

        text.push('\n');
        std::fs::write(root.join("docs/cap.log"), &text).unwrap();
        let out = read_file(&root, &json!({"path": "docs/cap.log"}));
        assert!(!out.ok && out.output.starts_with("file too large"), "{}", out.output);
        let out = grep_tool(&root, &json!({"pattern": "needle", "path": "docs"}));
        assert_eq!(out.output, "no matches\n… not searched: 1 file over 1.5 MB");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A line exactly as long as the width read_file shows is shown whole: a
    /// clip marker on it would send the model after bytes that do not exist.
    #[test]
    fn a_line_as_long_as_the_clip_width_is_shown_whole() {
        let root = temp_project();
        let exact = "y".repeat(MAX_LINE_CHARS);
        std::fs::write(root.join("docs/exact.txt"), format!("{exact}\n")).unwrap();
        let out = read_file(&root, &json!({"path": "docs/exact.txt"}));
        assert!(out.ok && out.output.starts_with("[rev:") && strip_rev_header(&out.output) == format!("1 {exact}\n"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The byte cap stops a read at the first line that would pass it, so
    /// lines that fill the default read byte cap exactly are all shown.
    #[test]
    fn a_read_that_fills_the_byte_cap_exactly_shows_every_line() {
        let root = temp_project();
        let cap = OutputCaps::default().read_bytes();
        // A line shows as its number, a space, the line and a newline: 99
        // lines of one length, then a 100th sized to fill the cap exactly.
        let line = "z".repeat(cap / 100 - 4);
        let used: usize = (1..100).map(|n| format!("{n} {line}\n").len()).sum();
        let last = "z".repeat(cap - used - "100 \n".len());
        std::fs::write(root.join("docs/full.txt"), format!("{line}\n").repeat(99) + &last + "\n").unwrap();
        let out = read_file(&root, &json!({"path": "docs/full.txt"}));
        assert!(out.ok && out.output.starts_with("[rev:"), "{}", out.output);
        let body = strip_rev_header(&out.output);
        assert_eq!(body.lines().last(), Some(format!("100 {last}").as_str()), "the last line is shown");
        assert_eq!(body.len(), cap, "and nothing follows it");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A line's number is not padded to a column. Every later request
    /// re-sends a read whole, and five-column padding cost about two tokens a
    /// line in each of them (13.7 to 16.3% of the tokens of recorded reads)
    /// while telling the model nothing the number and its one space do not:
    /// the text still starts right after the first space.
    #[test]
    fn read_file_numbers_lines_without_padding() {
        let root = temp_project();
        let text: String = (1..=12).map(|n| format!("  line {n}\n")).collect();
        std::fs::write(root.join("docs/twelve.txt"), &text).unwrap();
        let out = read_file(&root, &json!({"path": "docs/twelve.txt"}));
        assert!(out.ok && out.output.starts_with("[rev:"), "{}", out.output);
        let body = strip_rev_header(&out.output);
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!((out.ok, lines[0], lines[9], lines[11]), (true, "1   line 1", "10   line 10", "12   line 12"));
        assert_eq!(body.len(), text.len() + 9 * 2 + 3 * 3, "each line adds its digits and one space");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_dedups_unchanged_text_skips_images_and_respects_invalidation_and_clear() {
        let root = temp_project();
        let file = root.join("docs/cached.txt");
        std::fs::write(&file, "line one\nline two\n").unwrap();
        let args = json!({"path": "docs/cached.txt"});
        let mut cache = ReadCache::new(&root);

        // First read misses lookup and populates cache on observe.
        assert!(cache.lookup("read_file", &args).is_none());
        let mut first = read_file(&root, &args);
        assert!(first.ok);
        cache.observe("read_file", &args, &mut first, false);
        assert_eq!(strip_rev_header(&first.output), "1 line one\n2 line two\n");

        // Second identical read hits with compact stub.
        let hit = cache.lookup("read_file", &args).expect("unchanged read must hit cache");
        assert!(hit.ok);
        assert_eq!(
            hit.output,
            "[unchanged: docs/cached.txt (lines 1-2) is already in context above; edit directly or pass a different offset/limit]"
        );

        // External write changing length/mtime misses lookup automatically.
        std::fs::write(&file, "line one\nline two\nline three\n").unwrap();
        assert!(cache.lookup("read_file", &args).is_none(), "modified file must miss");
        let mut refreshed = read_file(&root, &args);
        cache.observe("read_file", &args, &mut refreshed, false);
        assert!(cache.lookup("read_file", &args).is_some());

        // Compaction cut (`clear`) resets cache so next read returns full content.
        cache.clear();
        assert!(cache.lookup("read_file", &args).is_none(), "clear must drop all cached reads");

        // Image reads are never cached or deduplicated.
        let mut img_out = ToolOutcome {
            ok: true,
            output: "docs/cached.txt: image/png, 1x1, 10 bytes, shown to you as an image".into(),
            images: vec![crate::types::Image { mime: "image/png".into(), data: "AA==".into(), width: 1, height: 1, label: None }],
            ..ToolOutcome::default()
        };
        cache.observe("read_file", &args, &mut img_out, false);
        assert!(cache.lookup("read_file", &args).is_none(), "image reads must never be cached");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_covers_subranges_eof_byte_caps_and_misses_extensions() {
        let root = temp_project();
        let long_path = root.join("docs/long.txt");
        let long_text: String = (1..=300).map(|i| format!("row {i}\n")).collect();
        std::fs::write(&long_path, &long_text).unwrap();
        let mid_path = root.join("docs/mid120.txt");
        let mid_text: String = (1..=120).map(|i| format!("m {i}\n")).collect();
        std::fs::write(&mid_path, &mid_text).unwrap();
        let wide_path = root.join("docs/wide.txt");
        let wide_text: String = (1..=200).map(|i| format!("w{i:03} {}\n", "x".repeat(250))).collect();
        std::fs::write(&wide_path, &wide_text).unwrap();
        let empty_path = root.join("docs/empty.txt");
        std::fs::write(&empty_path, "").unwrap();

        let mut cache = ReadCache::new(&root);

        // 1. Partial read 1..100 of 300-line file: exact repeat + wide (>60L) subrange hit; narrow (<=60L) targeted read & extension miss.
        let r_1_100 = json!({"path": "docs/long.txt", "offset": 1, "limit": 100});
        let mut out = read_file(&root, &r_1_100);
        assert!(out.ok && out.output.contains("200 more lines"), "{}", out.output);
        cache.observe("read_file", &r_1_100, &mut out, false);
        assert!(cache.lookup("read_file", &r_1_100).is_some(), "exact repeat hits");
        assert!(cache.lookup("read_file", &json!({"path": "docs/long.txt", "offset": 20, "limit": 50})).is_none(), "narrow <=60L targeted read stays verbatim");
        let sub = cache.lookup("read_file", &json!({"path": "docs/long.txt", "offset": 20, "limit": 70}));
        assert!(sub.as_ref().is_some_and(|o| o.output.contains("docs/long.txt (lines 1-100)")), "wide subrange 20..89 hits: {:?}", sub.map(|o| o.output));
        assert!(cache.lookup("read_file", &json!({"path": "docs/long.txt", "offset": 50, "limit": 101})).is_none(), "extension 50..150 must miss");

        // 2. Wider read 1..200 now covers 50..120 strictly.
        let r_1_200 = json!({"path": "docs/long.txt", "offset": 1, "limit": 200});
        let mut out200 = read_file(&root, &r_1_200);
        cache.observe("read_file", &r_1_200, &mut out200, false);
        let sub2 = cache.lookup("read_file", &json!({"path": "docs/long.txt", "offset": 50, "limit": 71}));
        assert!(sub2.as_ref().is_some_and(|o| o.output.contains("docs/long.txt (lines 1-200)")), "1..200 covers 50..120");
        // Concurrent batch observe deduplicates wide (>60L) overlapping subrange against the earlier span.
        let mut batch_sub = read_file(&root, &json!({"path": "docs/long.txt", "offset": 60, "limit": 70}));
        cache.observe("read_file", &json!({"path": "docs/long.txt", "offset": 60, "limit": 70}), &mut batch_sub, false);
        assert!(batch_sub.output.starts_with(UNCHANGED_READ_PREFIX), "batch overlapping wide read must stub: {}", batch_sub.output);

        // 3. EOF coverage: 1..500 on 120-line file covers wide 30..120 (and 80..500), while narrow <=60L stays verbatim & past-EOF misses.
        let r_mid = json!({"path": "docs/mid120.txt", "offset": 1, "limit": 500});
        let mut out_mid = read_file(&root, &r_mid);
        assert!(out_mid.ok && !out_mid.output.contains("more lines"));
        cache.observe("read_file", &r_mid, &mut out_mid, false);
        assert!(cache.lookup("read_file", &json!({"path": "docs/mid120.txt", "offset": 80, "limit": 41})).is_none(), "narrow <=60L targeted read stays verbatim");
        assert!(cache.lookup("read_file", &json!({"path": "docs/mid120.txt", "offset": 30, "limit": 91})).is_some(), "EOF covers wide 30..120");
        assert!(cache.lookup("read_file", &json!({"path": "docs/mid120.txt", "offset": 80, "limit": 500})).is_some(), "EOF covers 80..500");
        assert!(cache.lookup("read_file", &json!({"path": "docs/mid120.txt", "offset": 121, "limit": 10})).is_none(), "past-EOF must miss");

        // 4. Empty file hits repeat reads.
        let r_empty = json!({"path": "docs/empty.txt"});
        let mut out_empty = read_file(&root, &r_empty);
        assert_eq!(out_empty.output, "[rev:e3b0] (empty file)");
        cache.observe("read_file", &r_empty, &mut out_empty, false);
        assert!(cache.lookup("read_file", &r_empty).is_some_and(|o| o.output.contains("(empty)")));

        // 5. Byte-capped read: exact repeat hits; narrow <=60L stays verbatim; shifted offset that can reach further misses.
        let r_wide = json!({"path": "docs/wide.txt"});
        let mut out_wide = read_file(&root, &r_wide);
        assert!(out_wide.ok && out_wide.output.contains("output limit reached at line"), "{}", out_wide.output);
        cache.observe("read_file", &r_wide, &mut out_wide, false);
        assert!(cache.lookup("read_file", &r_wide).is_some(), "exact repeat of byte-capped read hits");
        assert!(cache.lookup("read_file", &json!({"path": "docs/wide.txt", "offset": 5, "limit": 10})).is_none(), "narrow <=60L targeted read stays verbatim");
        assert!(cache.lookup("read_file", &json!({"path": "docs/wide.txt", "offset": 20, "limit": 100})).is_none(), "shifted offset past byte cap must miss");

        // 6. Exact edit updates in-place (wide re-read hits, narrow <=60L misses), while external modification invalidates only that path.
        let mut edit_out = edit_file(&root, &json!({"path": "docs/long.txt", "old_string": "row 1\n", "new_string": "ROW 1\n"}));
        assert!(edit_out.ok);
        cache.observe("edit_file", &json!({"path": "docs/long.txt"}), &mut edit_out, true);
        assert!(cache.lookup("read_file", &r_1_200).is_some(), "in-place edit keeps wide re-read cached");
        assert!(cache.lookup("read_file", &json!({"path": "docs/long.txt", "offset": 1, "limit": 20})).is_none(), "narrow read after edit stays verbatim");
        let ext_long = std::fs::read_to_string(root.join("docs/long.txt")).unwrap().replace("ROW 1\n", "EXT 1\n");
        std::fs::write(root.join("docs/long.txt"), ext_long).unwrap();
        assert!(cache.lookup("read_file", &r_1_200).is_none(), "externally modified file invalidated");
        assert!(cache.lookup("read_file", &json!({"path": "docs/mid120.txt", "offset": 30, "limit": 91})).is_some(), "unedited file stays cached");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_invalidates_on_same_size_same_mtime_external_edit() {
        let root = temp_project();
        let file = root.join("docs/same.txt");
        std::fs::write(&file, "alpha\n").unwrap();
        let orig_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        let args = json!({"path": "docs/same.txt"});
        let mut cache = ReadCache::new(&root);

        let mut first = read_file(&root, &args);
        assert!(first.ok);
        cache.observe("read_file", &args, &mut first, false);
        assert!(cache.lookup("read_file", &args).is_some());

        // Non-inspect bash (e.g. `echo hi`, `pytest`) preserves warm ReadCache entries.
        let mut bash_ok = ToolOutcome::ok("hi\n".into());
        cache.observe("bash", &json!({"command": "echo hi"}), &mut bash_ok, true);
        assert!(cache.lookup("read_file", &args).is_some(), "ReadCache must stay warm across non-modifying bash");

        // Overwrite with equal-length bytes and restore the exact prior mtime.
        std::fs::write(&file, "omega\n").unwrap();
        std::fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(orig_mtime).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(meta.len(), 6);
        assert_eq!(meta.modified().unwrap(), orig_mtime);
        cache.observe("bash", &json!({"command": "printf 'omega\\n' > docs/same.txt"}), &mut bash_ok, true);

        assert!(
            cache.lookup("read_file", &args).is_none(),
            "same-size, same-mtime external edit must invalidate ReadCache"
        );
        let mut refreshed = read_file(&root, &args);
        assert_eq!(strip_rev_header(&refreshed.output), "1 omega\n");
        cache.observe("read_file", &args, &mut refreshed, false);
        assert!(cache.lookup("read_file", &args).is_some(), "refreshed read should re-cache");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_does_not_poison_on_concurrent_modification_before_observe() {
        let root = temp_project();
        let file = root.join("docs/racy.txt");
        let args = json!({"path": "docs/racy.txt"});
        let mut cache = ReadCache::new(&root);

        // 1. Read v1, then a background writer changes the file to v2 before observe runs.
        std::fs::write(&file, "version 1\n").unwrap();
        let mut stale = read_file(&root, &args);
        assert_eq!(strip_rev_header(&stale.output), "1 version 1\n");
        std::fs::write(&file, "version 2\n").unwrap();
        cache.observe("read_file", &args, &mut stale, false);
        assert!(
            cache.lookup("read_file", &args).is_none(),
            "stale read observed after concurrent write must not cache under the new file"
        );

        // 2. Two batch reads spanning a concurrent edit: r1 read v2, writer changed to v3, r2 read v3.
        let mut r1 = read_file(&root, &args);
        assert_eq!(strip_rev_header(&r1.output), "1 version 2\n");
        std::fs::write(&file, "version 3\n").unwrap();
        let mut r2 = read_file(&root, &args);
        assert_eq!(strip_rev_header(&r2.output), "1 version 3\n");
        cache.observe("read_file", &args, &mut r1, false);
        cache.observe("read_file", &args, &mut r2, false);
        assert_eq!(strip_rev_header(&r2.output), "1 version 3\n", "newer read must not be collapsed into a stale stub");
        let (canon, stamp, _) = cache.lookup_stamped("read_file", &args).expect("v3 read should be cached");
        assert!(file_matches_stamp(&canon, stamp));

        // 3. Queued batch lookup re-check detects external edit before returning the cached stub.
        std::fs::write(&file, "version 4\n").unwrap();
        assert!(!file_matches_stamp(&canon, stamp), "pre-dispatch stamp recheck must miss after external edit");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn spill_preview_surfaces_middle_failure_highlights_within_preview_budget() {
        let root = temp_project();
        let log_path = root.join("cmd.log");
        let mut head = String::new();
        for i in 1..=80 {
            head.push_str(&format!("collecting test_head_{i:03} ... ok\n"));
        }
        let mut middle = String::new();
        for i in 1..=250 {
            middle.push_str(&format!("running test_mid_{i:03} ... passed\n"));
        }
        middle.push_str("  FAILED test_foo\n");
        middle.push_str("  FAILED test_foo\n");
        middle.push_str("  AssertionError: expected 42\n");
        middle.push_str("\x1b[31merror[E0308]: mismatched types\x1b[0m\n");
        for i in 251..=500 {
            middle.push_str(&format!("running test_mid_{i:03} ... passed\n"));
        }
        let mut tail = String::new();
        for i in 1..=80 {
            tail.push_str(&format!("cleanup step_{i:03} ... done\n"));
        }
        let full = format!("{head}{middle}{tail}");
        std::fs::write(&log_path, &full).unwrap();

        let output = rendered_output(
            stream(full.len() as u64, head.as_bytes(), tail.as_bytes()),
            stream(0, b"", b""),
            Some(log_path.clone()),
            false,
        );
        let max_bytes = BASH_INLINE_CAP_BYTES;
        let preview_cap = BASH_SPILL_PREVIEW_BYTES;
        let (rendered, truncated) = render_process_output(&output, max_bytes);
        assert!(truncated);
        let (notice, body) = rendered.split_once('\n').unwrap();
        assert!(notice.contains("bounded output log saved to"), "{notice}");
        assert!(body.len() <= preview_cap, "body {} > preview_cap {preview_cap}", body.len());
        assert!(body.contains("[failure highlights]\n"), "{body}");
        assert_eq!(body.matches("FAILED test_foo").count(), 1, "duplicate failure line must be deduplicated: {body}");
        assert!(body.contains("AssertionError: expected 42"), "{body}");
        assert!(body.contains("error[E0308]: mismatched types"), "{body}");
        assert!(!body.contains('\x1b'), "ANSI must be stripped from highlights: {body:?}");
        // Highlights sit between head and tail.
        let head_pos = body.find("collecting test_head_001").unwrap();
        let hl_pos = body.find("[failure highlights]").unwrap();
        let tail_pos = body.find("cleanup step_080").unwrap();
        assert!(head_pos < hl_pos && hl_pos < tail_pos, "{body}");

        // Clean log with zero failure markers emits no `[failure highlights]` section.
        let clean_log = root.join("clean.log");
        let clean = format!("{head}{}", "all good\n".repeat(400));
        std::fs::write(&clean_log, &clean).unwrap();
        let clean_out = rendered_output(
            stream(clean.len() as u64, head.as_bytes(), tail.as_bytes()),
            stream(0, b"", b""),
            Some(clean_log),
            false,
        );
        let (clean_rendered, _) = render_process_output(&clean_out, max_bytes);
        let (_, clean_body) = clean_rendered.split_once('\n').unwrap();
        assert!(clean_body.len() <= preview_cap);
        assert!(!clean_body.contains("[failure highlights]"), "{clean_body}");

        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression test (Greptile P2): when adding `[failure highlights]` shrinks
    /// the head+tail preview, error lines that sat inside the unshrunk head or
    /// tail and fall out after shrinking must be preserved in `[failure highlights]`
    /// rather than disappearing from both the preview and the highlights.
    #[test]
    fn spill_preview_preserves_head_and_tail_errors_dropped_when_shrinking_for_highlights() {
        let root = temp_project();
        let log_path = root.join("shrink.log");

        // Unshrunk preview_cap = 2,000 -> head share ~500 bytes, tail share ~1,460 bytes.
        // Place `error: head_failure_at_400` right around byte 380..425 so it is
        // visible in the unshrunk 500-byte head, then dropped when the head shrinks
        // to ~330 bytes to make room for ~600 bytes of highlights.
        let mut head = String::new();
        for i in 1..=12 {
            head.push_str(&format!("setup_step_{i:02}: initializing module ok\n")); // ~31 bytes * 12 = 372 bytes
        }
        head.push_str("error: head_failure_at_400_must_survive\n");
        for i in 13..=60 {
            head.push_str(&format!("setup_step_{i:02}: initializing module ok\n"));
        }

        let mut middle = String::new();
        for i in 1..=200 {
            middle.push_str(&format!("running test_mid_{i:03} ... passed\n"));
        }
        // ~520 bytes of middle failures so probe fills most of hl_budget (666 bytes),
        // shrinking the head below byte 372 and dropping `head_failure_at_400_must_survive`
        // as well as the early part of the unshrunk tail.
        for i in 1..=8 {
            middle.push_str(&format!("FAILED test_middle_case_{i:02}: expected status 200 got 500\n"));
        }
        for i in 201..=400 {
            middle.push_str(&format!("running test_mid_{i:03} ... passed\n"));
        }

        // Place `error: tail_failure_near_cut_must_survive` ~1,250 bytes from the end
        // (inside the ~1,460-byte unshrunk tail, dropped once the tail shrinks to ~1,000 bytes).
        let mut tail = String::new();
        for i in 1..=20 {
            tail.push_str(&format!("teardown_early_{i:02}: draining pool ok\n"));
        }
        tail.push_str("error: tail_failure_near_cut_must_survive\n");
        for i in 1..=35 {
            tail.push_str(&format!("teardown_final_{i:02}: cleaning state ok\n")); // ~34 bytes * 35 = 1190 bytes
        }

        let full = format!("{head}{middle}{tail}");
        std::fs::write(&log_path, &full).unwrap();

        let captured = stream(full.len() as u64, head.as_bytes(), tail.as_bytes());
        let max_bytes = 3_000;
        let preview_cap = max_bytes * 2 / 3;
        let hl_budget = (preview_cap / 3).min(MAX_FAILURE_HIGHLIGHTS_BYTES);

        // Sanity-check fixture geometry: both errors are in the unshrunk preview,
        // and BOTH disappear from the raw head+tail once hl_budget is reserved.
        let unshrunk = kept_stream(&captured, &captured_text(&captured), preview_cap).0;
        assert!(unshrunk.contains("error: head_failure_at_400_must_survive"), "fixture head error must start in unshrunk preview");
        assert!(unshrunk.contains("error: tail_failure_near_cut_must_survive"), "fixture tail error must start in unshrunk preview");
        let raw_shrunk = kept_stream(&captured, &captured_text(&captured), preview_cap - hl_budget).0;
        assert!(!raw_shrunk.contains("error: head_failure_at_400_must_survive"), "fixture head error must drop when shrinking");
        assert!(!raw_shrunk.contains("error: tail_failure_near_cut_must_survive"), "fixture tail error must drop when shrinking");

        let output = rendered_output(captured, stream(0, b"", b""), Some(log_path), false);
        let (rendered, truncated) = render_process_output(&output, max_bytes);
        assert!(truncated);
        let (_, body) = rendered.split_once('\n').unwrap();
        assert!(body.len() <= preview_cap, "body {} > preview_cap {preview_cap}", body.len());
        assert!(body.contains("[failure highlights]\n"), "{body}");
        assert!(
            body.contains("error: head_failure_at_400_must_survive"),
            "head error dropped by shrinking must survive in highlights:\n{body}"
        );
        assert!(
            body.contains("error: tail_failure_near_cut_must_survive"),
            "tail error dropped by shrinking must survive in highlights:\n{body}"
        );
        assert!(
            body.contains("FAILED test_middle_case_01"),
            "middle failure must also appear in highlights:\n{body}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// A window of a file too large to load whole decodes only the lines it
    /// shows, and one of those that is not UTF-8 refuses the read, as it does
    /// in a file read whole: here a short line that stops partway into a
    /// character. Only a line clipped to the prefix read_file shows may end
    /// inside one, and that is no error.
    #[test]
    fn a_large_files_window_refuses_a_line_that_is_not_utf8() {
        let root = temp_project();
        let line = b"row of a large log\n";
        let rows = MAX_FILE_BYTES as usize / line.len() + 1;
        let mut bytes = line.repeat(rows);
        let at = rows / 2 * line.len();
        bytes.splice(at..at, b"broken \xe2\x82\n".iter().copied());
        std::fs::write(root.join("big.log"), &bytes).unwrap();
        let out = read_file(&root, &json!({"path": "big.log", "offset": rows / 2 + 1, "limit": 1}));
        assert_eq!((out.ok, out.output.as_str()), (false, "big.log is not a UTF-8 text file"));
        let out = read_file(&root, &json!({"path": "big.log", "offset": 1, "limit": 2}));
        assert!(out.ok, "the lines a window shows are all it decodes: {}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Without a unique anchor, the hint compares both lengths and names
    /// the most similar line. Of lines equally close it names the first.
    #[test]
    fn an_edit_miss_names_the_most_similar_line() {
        let root = temp_project();
        for (content, old_string, line) in [
            ("h\nhello world!\n", "hello, world", 2),
            ("foo()\nbaz()\nfoo()\nqux()\n", "foo()\nbar()", 1),
            ("ba\nba\n", "ab", 1),
        ] {
            std::fs::write(root.join("docs/hint.txt"), content).unwrap();
            let out = edit_file(&root, &json!({"path": "docs/hint.txt", "old_string": old_string, "new_string": "x"}));
            assert!(!out.ok, "{}", out.output);
            let named = format!("Closest match is at line {line}:");
            assert!(out.output.contains(&named), "{content:?} for {old_string:?}: {}", out.output);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file with no line break has no line ending to keep, so lines an
    /// edit adds to it end in LF.
    #[test]
    fn an_edit_to_a_file_without_line_breaks_adds_lf_lines() {
        let root = temp_project();
        std::fs::write(root.join("docs/one.txt"), "alpha").unwrap();
        let out = edit_file(&root, &json!({"path": "docs/one.txt", "old_string": "alpha", "new_string": "alpha\nbeta"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(root.join("docs/one.txt")).unwrap(), "alpha\nbeta");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The note that line endings may explain a multi-line miss is for a
    /// file that mixes CRLF and LF. A file that uses one of them throughout
    /// already reads the copied text with that ending, so there the note
    /// would blame endings for a miss they did not cause.
    #[test]
    fn only_a_mixed_ending_file_blames_line_endings_for_a_miss() {
        let root = temp_project();
        for content in ["one\ntwo\n", "one\r\ntwo\r\n"] {
            std::fs::write(root.join("docs/plain.txt"), content).unwrap();
            let out = edit_file(&root, &json!({"path": "docs/plain.txt", "old_string": "one\nthree", "new_string": "1\n3"}));
            assert!(!out.ok && out.output.starts_with("old_string not found."), "{content:?}: {}", out.output);
            assert!(!out.output.contains("line endings"), "{content:?}: {}", out.output);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A glob of exactly MAX_RESULTS matches lists them all with no notice,
    /// and a match past the cap is counted as left out.
    #[test]
    fn glob_at_its_cap_lists_every_match_and_counts_any_past_it() {
        let root = temp_project();
        std::fs::create_dir_all(root.join("many")).unwrap();
        for i in 0..MAX_RESULTS {
            std::fs::write(root.join(format!("many/f{i:03}.txt")), "x").unwrap();
        }
        let out = glob_tool(&root, &json!({"pattern": "many/*.txt"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output.lines().count(), MAX_RESULTS, "{}", out.output);
        assert!(!out.output.contains("more matches"), "{}", out.output);
        std::fs::write(root.join("many/extra.txt"), "x").unwrap();
        let out = glob_tool(&root, &json!({"pattern": "many/*.txt"}));
        assert_eq!(out.output.lines().count(), MAX_RESULTS + 1, "{}", out.output);
        assert!(out.output.ends_with("\n… 1 more matches not shown"), "{}", out.output);
        let _ = std::fs::remove_dir_all(root);
    }

    /// grep names every reason it passed over files, each with its count,
    /// files it could not read at all among them; a search that skipped
    /// nothing carries no note.
    #[test]
    fn grep_counts_every_reason_it_skipped_files() {
        assert_eq!(
            skipped_note(1, 2, 3).as_deref(),
            Some("… not searched: 1 file over 1.5 MB, 2 files not UTF-8 text, 3 files unreadable")
        );
        assert_eq!(skipped_note(0, 0, 1).as_deref(), Some("… not searched: 1 file unreadable"));
        assert_eq!(skipped_note(0, 0, 0), None);
    }

    /// grep's glob limits the search to the files it matches, by name or by
    /// path: a match in any other file is left out.
    #[test]
    fn grep_searches_only_the_files_its_glob_matches() {
        let root = temp_project();
        let out = grep_tool(&root, &json!({"pattern": "alpha", "glob": "*.rs"}));
        assert!(out.ok, "{}", out.output);
        let stripped = strip_grep_revs(&out.output);
        let hits: Vec<&str> = stripped.lines().collect();
        assert_eq!(hits, ["src/a.rs:", "1: fn alpha() {}", "2: fn alpha_two() {}", "src/deep/b.rs:", "1: fn alpha_three() {}"]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A cut that lands inside a character moves to the nearest character
    /// boundary inside the budget: a kept head ends before that character
    /// and a kept tail starts after it, so neither runs past its budget.
    #[test]
    fn a_cut_inside_a_character_keeps_within_its_budget() {
        let text = "ééééé";
        assert_eq!(kept_head(text, 5), "éé");
        assert_eq!(kept_tail(text, 5), "éé");
    }

    /// The kept tail of a long output starts at a line when a line break is
    /// close by, dropping at most the 200 bytes through it; a break 200
    /// bytes in keeps the partial line rather than drop more.
    #[test]
    fn a_kept_tail_drops_at_most_two_hundred_bytes_to_start_a_line() {
        let near = format!("{}\nrest", "x".repeat(199));
        assert_eq!(from_a_line_start(&near), "rest");
        let far = format!("{}\nrest", "x".repeat(200));
        assert_eq!(from_a_line_start(&far), far);
    }

    /// The kept head of a long output ends at a line when its last line
    /// break is within 200 bytes of its end, the break among them, and drops
    /// what follows the break; a break further back keeps the partial line
    /// rather than drop more.
    #[test]
    fn a_kept_head_ends_at_a_line_break_within_two_hundred_bytes_of_its_end() {
        let near = format!("head\n{}", "x".repeat(199));
        assert_eq!(to_a_line_end(&near), "head\n");
        let far = format!("head\n{}", "x".repeat(200));
        assert_eq!(to_a_line_end(&far), far);
    }

    /// A kept head with no line break in it is followed by one the output
    /// adds, and the tail's budget leaves room for it, so the stream still
    /// fits its share of the cap.
    #[test]
    fn a_head_without_a_line_break_keeps_the_output_inside_the_cap() {
        let (head, tail) = ("h".repeat(2_000), "t".repeat(8_000));
        let output = rendered_output(stream(100_000, head.as_bytes(), tail.as_bytes()), stream(0, b"", b""), None, false);
        let cap = 4_000;
        let (text, truncated) = render_process_output(&output, cap);
        assert!(truncated);
        let (notice, body) = text.split_once('\n').unwrap();
        assert_eq!(notice, "[middle of output truncated]");
        assert!(body.starts_with(&format!("{}\n[… ", &head[..cap / HEAD_SHARE_DIVISOR])), "{body}");
        assert!(body.len() <= cap, "{} bytes past a cap of {cap}", body.len() - cap);
    }

    /// Output and errors that fit the cap together are shown whole, with no
    /// notice that anything was cut.
    #[test]
    fn stdout_and_stderr_that_fit_the_cap_together_are_shown_whole() {
        let (out, err) = ("o".repeat(500), "e".repeat(100));
        let output = rendered_output(stream(500, b"", out.as_bytes()), stream(100, b"", err.as_bytes()), None, false);
        let (text, truncated) = render_process_output(&output, 1_000);
        assert!(!truncated);
        assert_eq!(text, format!("{out}\n[stderr]\n{err}"));
    }

    /// The notice says the middle of a cut output was dropped when the text
    /// starts as the output did, which holds when either stream kept its
    /// head: here the output kept its head, and a short error stream beside
    /// it was shown whole.
    #[test]
    fn the_notice_says_the_middle_was_cut_when_either_stream_kept_its_head() {
        let (head, tail) = ("h\n".repeat(1_000), "t\n".repeat(4_000));
        let output = rendered_output(stream(100_000, head.as_bytes(), tail.as_bytes()), stream(8, b"", b"warning\n"), None, false);
        let (text, truncated) = render_process_output(&output, 4_000);
        assert!(truncated);
        assert_eq!(text.lines().next(), Some("[middle of output truncated]"), "{text}");
        assert!(text.ends_with("\n[stderr]\nwarning\n"), "{text}");
    }

    /// The preview stands in for a result only while a log holds the rest:
    /// with an incomplete or missing log, the result keeps all the cap allows.
    #[test]
    fn a_result_without_a_complete_log_keeps_what_the_cap_allows() {
        let before: String = (0..1_000).map(|i| format!("t{i:04}\n")).collect();
        let after: String = (0..500).map(|i| format!("u{i:04}\n")).collect();
        let tail = format!("{before}final error details\n{after}");
        let render = |log: Option<PathBuf>, log_truncated| {
            let output = rendered_output(stream(100_000, b"", tail.as_bytes()), stream(0, b"", b""), log, log_truncated);
            render_process_output(&output, 4_000).0
        };
        let without = render(None, false);
        let complete = render(Some("/logs/cmd.log".into()), false);
        let incomplete = render(Some("/logs/cmd.log".into()), true);
        assert!(without.len() > 3_900 && complete.len() < 2_900);
        assert!(!complete.contains("final error details"));
        assert_eq!(incomplete.split_once('\n').unwrap().1, without.split_once('\n').unwrap().1);
        assert!(incomplete.contains("final error details"));
    }

    /// Ingestion-time bash output hygiene strips ANSI CSI/OSC sequences, collapses
    /// runs of >= 4 identical lines, preserves runs of 1-3 lines verbatim, and
    /// avoids false truncation when cleaned output fits the cap.
    #[test]
    fn bash_output_hygiene_strips_ansi_and_collapses_repeated_lines() {
        // Fast paths avoid allocation.
        assert!(matches!(strip_ansi("plain utf-8 café\n"), Cow::Borrowed(_)));
        assert!(matches!(collapse_repeated_lines("a\na\na\n}\n}\n}\n\n\n\n"), Cow::Borrowed(_)));

        // CSI SGR, 24-bit color, cursor clear, private modes, OSC BEL and ST, UTF-8, unterminated safety.
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m \x1b[38;2;1;2;3mred\x1b[0m"), "error red");
        assert_eq!(strip_ansi("\x1b[2K\x1b[1G\x1b[?25lprogress"), "progress");
        assert_eq!(strip_ansi("\x1b]0;build title\x07café\x1b[32m🎉\x1b[0m"), "café🎉");
        assert_eq!(strip_ansi("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"), "link");
        assert_eq!(strip_ansi("keep\x1b[12"), "keep\x1b[12");
        assert_eq!(strip_ansi("before\x1b]0;unterminated\nafter"), "before\x1b]0;unterminated\nafter");
        assert_eq!(strip_ansi("lone\x1b"), "lone\x1b");

        // Repeated line collapsing: 1-3 verbatim, short repeats that would grow stay verbatim,
        // and >= 4 runs that strictly shrink collapse with exact count and newline handling.
        assert_eq!(collapse_repeated_lines("x\nx\nx\n"), "x\nx\nx\n");
        let short_four = "x\n".repeat(4);
        assert!(matches!(collapse_repeated_lines(&short_four), Cow::Borrowed(s) if s == short_four));
        assert_eq!(collapse_repeated_lines(&"x\n".repeat(20)), "x\n[repeated 19 more times]\n");
        let short_out = rendered_output(stream(short_four.len() as u64, b"", short_four.as_bytes()), stream(0, b"", b""), None, false);
        assert_eq!(render_process_output(&short_out, 12), (short_four, false));
        assert_eq!(
            collapse_repeated_lines("polling...\npolling...\npolling...\npolling...\n"),
            "polling...\n[repeated 3 more times]\n"
        );
        assert_eq!(
            collapse_repeated_lines("status ok\nstatus ok\nstatus ok\nstatus ok\nstatus ok"),
            "status ok\n[repeated 4 more times]"
        );
        assert_eq!(
            collapse_repeated_lines("waiting...\r\nwaiting...\nwaiting...\r\nwaiting...\n"),
            "waiting...\r\n[repeated 3 more times]\n"
        );
        assert_eq!(
            clean_output(
                "\x1b[31mwarning line\x1b[0m\n\x1b[32mwarning line\x1b[0m\n\x1b[33mwarning line\x1b[0m\n\x1b[34mwarning line\x1b[0m\n"
            ),
            "warning line\n[repeated 3 more times]\n"
        );

        // Raw output past max_bytes only due to ANSI + repeats fits without truncation.
        let noisy = "\x1b[32mcompiling target\x1b[0m\n".repeat(60);
        assert!(noisy.len() > 500);
        let output = rendered_output(
            stream(noisy.len() as u64, b"", noisy.as_bytes()),
            stream(0, b"", b""),
            None,
            false,
        );
        let (text, truncated) = render_process_output(&output, 500);
        assert!(!truncated, "cleaned output should fit without truncation: {text}");
        assert_eq!(text, "compiling target\n[repeated 59 more times]\n");

        // Truncated capture cleans both kept head and tail and reports exact raw omitted bytes.
        let head = "\x1b[33mstep A\x1b[0m\n".repeat(12);
        let tail = "\x1b[31mstep B\x1b[0m\n".repeat(12);
        let cut = rendered_output(stream(100_000, head.as_bytes(), tail.as_bytes()), stream(0, b"", b""), None, false);
        let (rendered, truncated) = render_process_output(&cut, 2_000);
        assert!(truncated);
        assert!(!rendered.contains('\x1b'), "ANSI leaked in truncated output: {rendered:?}");
        assert!(rendered.contains("step A\n[repeated 11 more times]\n"), "{rendered}");
        assert!(rendered.contains("step B\n[repeated 10 more times]\n"), "{rendered}");
        assert!(
            rendered.contains("[… 99632 bytes omitted …]\n"),
            "omitted bytes must account for full raw head (192) + trimmed raw tail (176): {rendered}"
        );

        // Whole stream cut to a small share with ANSI codes also counts exact raw omitted bytes.
        let ansi_lines: String = (0..20).map(|i| format!("\x1b[32mline-{i:03}\x1b[0m\n")).collect();
        let raw_line_len = "\x1b[32mline-000\x1b[0m\n".len();
        let whole_ansi = rendered_output(
            stream(ansi_lines.len() as u64, ansi_lines.as_bytes(), ansi_lines.as_bytes()),
            stream(0, b"", b""),
            None,
            false,
        );
        let (cut_whole, truncated) = render_process_output(&whole_ansi, 100);
        assert!(truncated);
        let (_, body) = cut_whole.split_once('\n').unwrap();
        let (kept_h, rest) = body.split_once("[… ").expect(body);
        let (omitted_s, kept_t) = rest.split_once(" bytes omitted …]\n").expect(body);
        let kept_lines = kept_h.lines().count() + kept_t.lines().count();
        assert_eq!(
            omitted_s.parse::<usize>().unwrap(),
            (20 - kept_lines) * raw_line_len,
            "whole ANSI cut must report exact raw omitted bytes: {body}"
        );
    }

    /// Hygiene cleans the rendered bash output returned to the model while the
    /// raw spill log saved on disk retains every original ANSI and repeated byte.
    #[tokio::test]
    async fn bash_hygiene_preserves_raw_spill_log_on_disk() {
        let root = temp_project();
        let caps = OutputCaps { command_bytes: 2_000, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() };
        let cmd = "for i in $(seq 1 200); do printf '\\033[32mpolling status\\033[0m\\n'; done";
        let out = bash_tool(&root.join("data"), &root, &json!({"command": cmd}), caps, Arc::new(CancelToken::default())).await;
        assert!(out.ok, "{}", out.output);
        assert!(!out.output.contains('\x1b'), "ANSI should be stripped: {:?}", out.output);
        assert!(out.output.contains("polling status\n[repeated "), "{}", out.output);
        let log = out
            .output
            .split("bounded output log saved to ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .expect(&out.output);
        let raw = std::fs::read_to_string(log).unwrap();
        assert_eq!(raw, "\x1b[32mpolling status\x1b[0m\n".repeat(200));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A command whose output the result cuts names a log that holds all of
    /// it, so the model can read what the result left out: a cut a few
    /// kilobytes past the cap, and one of over a megabyte, inside the 16 MiB
    /// docs/configuration.md says each stream's log keeps.
    #[tokio::test]
    async fn output_the_result_cuts_is_kept_whole_in_the_log_it_names() {
        let root = temp_project();
        let line = "0123456789abcdefghijklmnopqrstuvwxyz\n";
        for size in [MAX_OUTPUT_BYTES + 2_000, 1_100_000] {
            let command = format!("yes {} | head -c {size}", line.trim_end());
            let out = bash_tool(
                &root.join("data"),
                &root,
                &json!({"command": command}),
                OutputCaps::default(),
                Arc::new(CancelToken::default()),
            )
            .await;
            assert!(out.ok, "{}", out.output);
            let log = out.output.split("bounded output log saved to ").nth(1).and_then(|rest| rest.split(';').next());
            let log = log.unwrap_or_else(|| panic!("a {size}-byte output names no log: {}", out.output.lines().next().unwrap_or_default()));
            let kept = std::fs::read(log).unwrap();
            let printed = line.repeat(size / line.len() + 1);
            assert!(kept == printed.as_bytes()[..size], "the log of a {size}-byte output holds {} bytes", kept.len());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A result over the cap went out at the cap's size and rode every later
    /// request, though the next call narrows a flood rather than reading it.
    /// It is a preview a quarter of the cap now, its start and end around a
    /// counted cut, and the log it names holds every byte. A result that
    /// fits the cap still goes whole.
    #[tokio::test]
    async fn a_result_over_the_cap_is_a_quarter_cap_preview_of_its_log() {
        let root = temp_project();
        let caps = OutputCaps { command_bytes: 4_000, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() };
        let data = root.join("data");
        let fill = json!({"command": "head -c 4000 /dev/zero | tr '\\0' a"});
        let fits = bash_tool(&data, &root, &fill, caps, Arc::new(CancelToken::default())).await;
        assert_eq!((fits.output.len(), fits.process_truncated), (4_000, false), "{}", fits.output);
        let flood = json!({"command": "seq 1 3000"});
        let out = bash_tool(&data, &root, &flood, caps, Arc::new(CancelToken::default())).await;
        let (notice, body) = out.output.split_once('\n').unwrap();
        let log = notice.split("bounded output log saved to ").nth(1).and_then(|rest| rest.split(';').next());
        let printed: String = (1..=3000).map(|i| format!("{i}\n")).collect();
        assert_eq!(std::fs::read_to_string(log.expect(notice)).unwrap(), printed, "the log holds every byte");
        assert!(body.len() <= 4_000 * 2 / 3, "a {}-byte preview of a 4000-byte cap", body.len());
        assert!(body.starts_with("1\n2\n") && body.ends_with("2999\n3000\n"), "{body}");
        let (head, rest) = body.split_once("[… ").expect(body);
        let (omitted, tail) = rest.split_once(" bytes omitted …]\n").expect(body);
        assert_eq!(head.len() + omitted.parse::<usize>().unwrap() + tail.len(), printed.len());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A write replaces a plain file through a temp file beside it, so a
    /// failure partway leaves the old file whole: nothing about this one (no
    /// other links, no access control list, owned by this user) calls for a
    /// write in place instead.
    #[cfg(unix)]
    #[test]
    fn a_plain_file_is_replaced_through_a_temp_file() {
        use std::os::unix::fs::MetadataExt;
        let root = temp_project();
        let path = root.join("docs/plain.txt");
        std::fs::write(&path, "old\n").unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(write_regular(&path, "docs/plain.txt", b"new\n"), Ok(()));
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode, "written in place");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A directory flagged append-only takes a new file but refuses the
    /// rename over an old one and the removal of the temp file, so the file
    /// is written in place and the temp file, holding the new contents, is
    /// left beside it. `uappnd` is a flag the directory's owner sets, so
    /// this needs no privilege.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_in_an_append_only_directory_is_written_in_place() {
        let root = temp_project();
        let dir = root.join("journal");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("log.txt");
        std::fs::write(&path, "old\n").unwrap();
        let chflags = |flag: &str| {
            let status = std::process::Command::new("/usr/bin/chflags").arg(flag).arg(&dir).status().unwrap();
            assert!(status.success(), "chflags {flag} failed");
        };
        chflags("uappnd");
        let written = write_regular(&path, "journal/log.txt", b"new\n");
        let names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        // Clear before any assertion, so a failure leaves nothing that cannot
        // be removed.
        chflags("nouappnd");
        assert_eq!(written, Ok(()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        let left: Vec<&String> = names.iter().filter(|name| name.ends_with(".tmp")).collect();
        assert_eq!(left.len(), 1, "one temp file stays beside it: {names:?}");
        assert_eq!(std::fs::read_to_string(dir.join(left[0])).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A signal kill is named only where Linux and macOS give the signal the
    /// same number, checked against this platform's own numbering; SIGBUS,
    /// which they number differently, stays a bare number.
    #[cfg(unix)]
    #[test]
    fn a_signal_is_named_only_where_its_number_means_the_same_everywhere() {
        use std::os::unix::process::ExitStatusExt;
        for (signal, name) in [
            (libc::SIGHUP, "SIGHUP"),
            (libc::SIGINT, "SIGINT"),
            (libc::SIGILL, "SIGILL"),
            (libc::SIGABRT, "SIGABRT"),
            (libc::SIGFPE, "SIGFPE"),
            (libc::SIGKILL, "SIGKILL"),
            (libc::SIGSEGV, "SIGSEGV"),
            (libc::SIGPIPE, "SIGPIPE"),
            (libc::SIGALRM, "SIGALRM"),
            (libc::SIGTERM, "SIGTERM"),
            (libc::SIGXCPU, "SIGXCPU"),
        ] {
            let status = std::process::ExitStatus::from_raw(signal);
            assert_eq!(describe_exit(&status), format!("killed by signal {signal} ({name})"));
        }
        let status = std::process::ExitStatus::from_raw(libc::SIGBUS);
        assert_eq!(describe_exit(&status), format!("killed by signal {}", libc::SIGBUS));
    }

    #[test]
    fn edit_file_strips_copied_line_number_prefixes_when_exact_match_misses() {
        let root = temp_project();
        let file = root.join("sample.rs");
        std::fs::write(&file, "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n").unwrap();
        // Model copies `read_file` numbered lines into both old_string and new_string.
        let out = edit_file(
            &root,
            &json!({
                "path": "sample.rs",
                "old_string": "1 fn main() {\n2     let x = 1;\n3     println!(\"{x}\");",
                "new_string": "1 fn main() {\n2     let x = 2;\n3     println!(\"{x}\");"
            }),
        );
        assert!(out.ok, "{}", out.output);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {\n    let x = 2;\n    println!(\"{x}\");\n}\n");
        // Also works with `grep`-style `N: ` prefixes when new_string has no prefixes.
        let out2 = edit_file(
            &root,
            &json!({
                "path": "sample.rs",
                "old_string": "2:     let x = 2;",
                "new_string": "    let x = 3;"
            }),
        );
        assert!(out2.ok, "{}", out2.output);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {\n    let x = 3;\n    println!(\"{x}\");\n}\n");
        // Empty stripped old_string is rejected even under replace_all.
        let empty = edit_file(
            &root,
            &json!({
                "path": "sample.rs",
                "old_string": "1 ",
                "new_string": "X",
                "replace_all": true
            }),
        );
        assert!(!empty.ok, "{}", empty.output);
        // Unnumbered replacement starting with a real number preserves that number.
        let report = root.join("report.txt");
        std::fs::write(&report, "old\n").unwrap();
        let out3 = edit_file(
            &root,
            &json!({
                "path": "report.txt",
                "old_string": "1: old",
                "new_string": "2026 report"
            }),
        );
        assert!(out3.ok, "{}", out3.output);
        assert_eq!(std::fs::read_to_string(&report).unwrap(), "2026 report\n");
        // Numbered empty replacement clears the line rather than writing the prefix.
        let out4 = edit_file(
            &root,
            &json!({
                "path": "report.txt",
                "old_string": "1: 2026 report",
                "new_string": "1: "
            }),
        );
        assert!(out4.ok, "{}", out4.output);
        assert_eq!(std::fs::read_to_string(&report).unwrap(), "\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn can_wake_sleep_guards_chained_and_errexit_commands() {
        for safe in [
            "sleep 30",
            "sleep 60; tail -5 /app/run.log",
            "sleep 60; tail -5 /app/run.log; pgrep -f job >/dev/null && echo RUN || echo DONE",
            "cd /app && sleep 90; tail -5 run.log",
            "cd /app && sleep 90\ntail -5 run.log",
            "for i in $(seq 1 28); do sleep 20; [ -f done ] && break; done; ls -la",
            "(sleep 30); tail log",
            "{ sleep 30; }; tail log",
            "sleep 30 >/dev/null 2>&1; echo ok",
            "echo \"sleep 5 && fail\"; sleep 30; tail log",
            "set -o pipefail; sleep 30; tail log",
            "set +e; sleep 30; tail log",
            "set -- -e; sleep 30",
            "bash -c 'sleep 30; echo ok'",
            "bash -x -c 'sleep 30; echo ok'",
            "bash -c 'sleep 30; echo ok' && echo after",
        ] {
            assert!(can_wake_sleep(safe), "expected safe to wake: {safe}");
        }
        for unsafe_cmd in [
            "sleep 2 && pytest",
            "sleep 60 && tail -5 /app/run.log",
            "cd /app && ./stop.sh && sleep 1 && ./start.sh",
            "sleep 30 >/dev/null 2>&1 && echo ok",
            "sleep 60 || echo failed",
            "set -e; sleep 60; tail -5 /app/run.log",
            "set -euo pipefail\nsleep 60\ntail -5 /app/run.log",
            "set -o errexit; sleep 60",
            "if sleep 60; then echo ok; fi",
            "! sleep 60",
            "FOO=1 sleep 5 && echo ok",
            "(sleep 30) && tail log",
            "{ sleep 30; } && tail log",
            "bash -c 'sleep 30 && echo ok'",
            "bash -ec 'sleep 30; echo ready'",
            "bash -ce 'sleep 30; echo ready'",
            "bash -xc 'sleep 30; echo ready'",
            "sh -e -c 'sleep 30; echo ready'",
            "/bin/bash -o errexit -c 'sleep 30; echo ready'",
            "bash -c \"$CMD\"",
            "bash -c 'set '\"$FLAG\"'; sleep 30'",
            "bash -c 'sleep 30' && echo ready",
            "if true && sleep 30; then echo ready; else echo failed; fi",
            "if true; sleep 30; then echo ready; fi",
            "if true; then echo a; elif false || sleep 30; then echo b; fi",
            "while true && sleep 30; do echo a; done",
            "if for x in 1; do true; done && sleep 30; then echo a; fi",
            "! (true; sleep 30)",
            "sleep 30 | cat",
            "if true && bash -c 'sleep 30'; then echo ready; fi",
        ] {
            assert!(!can_wake_sleep(unsafe_cmd), "expected unsafe to wake: {unsafe_cmd}");
        }
        for trailing in [
            "sleep 30",
            "cd /app && sleep 30",
            "echo prep; sleep 30;",
            "(sleep 30)",
            "bash -c 'sleep 30'",
        ] {
            assert_eq!(sleep_wake_policy(trailing), SleepWake::TrailingSleep, "{trailing}");
        }
        for keep_exit in [
            "sleep 30; echo done",
            "sleep 30; set -o pipefail; yes | head -n 1",
            "sleep 30; sh -c 'kill -PIPE $$'",
            "sleep 30; sh -c 'kill -PIPE $$' && sleep 1",
            "for i in 1 2; do sleep 30; done",
            "while ! grep -q done run.log; do sleep 5; done",
            "if true; then sleep 30; fi",
        ] {
            assert_eq!(sleep_wake_policy(keep_exit), SleepWake::KeepExit, "{keep_exit}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn bash_wakes_sleep_early_with_note_and_skips_and_chains() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::default();

        let standalone = async {
            let mut bg = tokio::process::Command::new("/bin/sh").args(["-c", "sleep 0.3"]).kill_on_drop(true).spawn().unwrap();
            let state = SessionBackground::default();
            state.detached.lock().unwrap().push((bg.id().unwrap(), execution::start_time(bg.id().unwrap()).unwrap()));
            let t0 = Instant::now();
            let args = json!({"command": "sleep 30"});
            let (out, waited) = tokio::join!(
                execute_in_session("bash", &args, &data, &root, caps, Arc::new(CancelToken::default()), &state),
                bg.wait(),
            );
            waited.unwrap();
            assert!(t0.elapsed() < Duration::from_secs(3), "standalone sleep did not wake early");
            assert!(out.ok, "woken standalone sleep must succeed: {}", out.output);
            assert!(out.output.contains(WAKE_SLEEP_NOTE), "{}", out.output);
            assert!(!out.output.contains("exit code"), "{}", out.output);
            assert!(state.detached.lock().unwrap().is_empty(), "exited detached entry must be pruned");
        };

        let semi = async {
            let mut bg = tokio::process::Command::new("/bin/sh").args(["-c", "sleep 0.3"]).kill_on_drop(true).spawn().unwrap();
            let state = SessionBackground::default();
            state.detached.lock().unwrap().push((bg.id().unwrap(), execution::start_time(bg.id().unwrap()).unwrap()));
            let t0 = Instant::now();
            let args = json!({"command": "sleep 30; echo got-tail"});
            let (out, waited) = tokio::join!(
                execute_in_session("bash", &args, &data, &root, caps, Arc::new(CancelToken::default()), &state),
                bg.wait(),
            );
            waited.unwrap();
            assert!(t0.elapsed() < Duration::from_secs(3), "chained `;` sleep did not wake early");
            assert!(out.ok, "{}", out.output);
            assert!(out.output.contains("got-tail"), "{}", out.output);
            assert!(out.output.contains(WAKE_SLEEP_NOTE), "{}", out.output);
        };

        let and_chain = async {
            let mut bg = tokio::process::Command::new("/bin/sh").args(["-c", "sleep 0.1"]).kill_on_drop(true).spawn().unwrap();
            let state = SessionBackground::default();
            state.detached.lock().unwrap().push((bg.id().unwrap(), execution::start_time(bg.id().unwrap()).unwrap()));
            let args = json!({"command": "sleep 0.35 && echo kept-and"});
            let (out, waited) = tokio::join!(
                execute_in_session("bash", &args, &data, &root, caps, Arc::new(CancelToken::default()), &state),
                bg.wait(),
            );
            waited.unwrap();
            assert!(out.ok, "{}", out.output);
            assert!(out.output.contains("kept-and"), "{}", out.output);
            assert!(!out.output.contains(WAKE_SLEEP_NOTE), "{}", out.output);
        };

        let later_sigpipe = async {
            let mut bg = tokio::process::Command::new("/bin/sh").args(["-c", "sleep 0.3"]).kill_on_drop(true).spawn().unwrap();
            let state = SessionBackground::default();
            state.detached.lock().unwrap().push((bg.id().unwrap(), execution::start_time(bg.id().unwrap()).unwrap()));
            let t0 = Instant::now();
            let pipe_args = json!({"command": "sleep 30; set -o pipefail; yes | head -n 1"});
            let (out, waited) = tokio::join!(
                execute_in_session("bash", &pipe_args, &data, &root, caps, Arc::new(CancelToken::default()), &state),
                bg.wait(),
            );
            waited.unwrap();
            assert!(t0.elapsed() < Duration::from_secs(3), "sleep before failing pipeline did not wake early");
            assert!(!out.ok, "later SIGPIPE failure must not be hidden as success: {}", out.output);
            assert!(out.output.contains("exit code 141"), "{}", out.output);
            assert!(out.output.contains(WAKE_SLEEP_NOTE), "{}", out.output);
        };

        tokio::join!(standalone, semi, and_chain, later_sigpipe);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_setsid_detached_process_wakes_subsequent_sleep() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::default();
        for (label, cmd, expect_note) in [
            ("with lingering subshell", "cd . && setsid sh -c 'sleep 0.6' </dev/null >/dev/null 2>&1 &", true),
            ("direct setsid launch", "setsid sh -c 'sleep 0.6' </dev/null >/dev/null 2>&1 &", false),
        ] {
            let state = SessionBackground::default();
            let launch = execute_in_session(
                "bash", &json!({"command": cmd}), &data, &root, caps, Arc::new(CancelToken::default()), &state,
            ).await;
            assert!(launch.ok, "{label}: {}", launch.output);
            if expect_note {
                assert!(launch.output.contains("outside the group are still running"), "{label}: {}", launch.output);
            }
            assert!(!state.detached.lock().unwrap().is_empty(), "{label}: detached pid must be recorded");

            let t0 = Instant::now();
            let poll = execute_in_session(
                "bash", &json!({"command": "sleep 30; echo poll-done"}), &data, &root, caps, Arc::new(CancelToken::default()), &state,
            ).await;
            let elapsed = t0.elapsed();
            assert!(elapsed < Duration::from_secs(3), "{label}: sleep 30 did not wake after setsid job exited: {elapsed:?}");
            assert!(poll.ok, "{label}: {}", poll.output);
            assert!(poll.output.contains("poll-done"), "{label}: {}", poll.output);
            assert!(poll.output.contains(WAKE_SLEEP_NOTE), "{label}: {}", poll.output);
            assert!(state.detached.lock().unwrap().is_empty(), "{label}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn compound_edit_and_write_verify_runs_after_success_and_skips_on_failure() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // 1. write_file with passing verify writes file and appends [verify exit 0].
        let w_ok = execute(
            "write_file",
            &json!({"path": "verify_ok.txt", "content": "hello\n", "verify": "cat verify_ok.txt"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(w_ok.ok, "{}", w_ok.output);
        assert_eq!(std::fs::read_to_string(root.join("verify_ok.txt")).unwrap(), "hello\n");
        assert!(w_ok.output.contains("wrote verify_ok.txt") && w_ok.output.contains("\n[verify exit 0]\nhello"), "{}", w_ok.output);

        // 2. write_file with failing verify still writes file, appends [verify exit N], and caps cleanly.
        let tight = OutputCaps { command_bytes: 1_000, ..caps };
        let w_fail = execute(
            "write_file",
            &json!({"path": "verify_fail.txt", "content": "v2\n", "verify": "printf 'boom\\n'; exit 7"}),
            &data,
            &root,
            tight,
            cancel.clone(),
        )
        .await;
        assert!(w_fail.ok, "file write succeeded: {}", w_fail.output);
        assert_eq!(std::fs::read_to_string(root.join("verify_fail.txt")).unwrap(), "v2\n");
        assert!(w_fail.output.contains("\n[verify exit 7]\nboom"), "{}", w_fail.output);

        // 3. edit_file with passing verify runs after edit lands.
        let e_ok = execute(
            "edit_file",
            &json!({"path": "verify_ok.txt", "edits": [{"old_string": "hello", "new_string": "world"}], "verify": "cat verify_ok.txt"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(e_ok.ok, "{}", e_ok.output);
        assert!(e_ok.output.contains("\n[verify exit 0]\nworld"), "{}", e_ok.output);

        // 4. Failed edit_file MUST skip verify completely (never spawns).
        let e_fail = execute(
            "edit_file",
            &json!({"path": "verify_ok.txt", "edits": [{"old_string": "nonexistent", "new_string": "x"}], "verify": "touch should_not_exist"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(!e_fail.ok, "{}", e_fail.output);
        assert!(!e_fail.output.contains("[verify"), "{}", e_fail.output);
        assert!(!root.join("should_not_exist").exists(), "verify must not run after failed edit");

        // 5. Editing .openmax/permissions.toml skips inline verify so narrowed rules apply first.
        let perm_edit = execute(
            "write_file",
            &json!({"path": ".openmax/permissions.toml", "content": "", "verify": "touch perm_bypass"}),
            &data,
            &root,
            caps,
            cancel,
        )
        .await;
        assert!(perm_edit.ok, "{}", perm_edit.output);
        assert!(perm_edit.output.contains("[verify skipped:"), "{}", perm_edit.output);
        assert!(!root.join("perm_bypass").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn edit_file_files_array_is_atomic_across_multiple_files() {
        let root = temp_project();
        let data = root.join("data");
        std::fs::write(root.join("f1.txt"), "one\n").unwrap();
        std::fs::write(root.join("f2.txt"), "two\n").unwrap();
        std::fs::write(root.join("f3.txt"), "three\n").unwrap();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // 1. Pre-validation failure on files[1] leaves f1.txt completely untouched on disk.
        let failed = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "f1.txt", "edits": [{"old_string": "one", "new_string": "ONE"}]},
                    {"path": "f2.txt", "edits": [{"old_string": "missing", "new_string": "TWO"}]},
                    {"path": "f3.txt", "old_string": "three", "new_string": "THREE"}
                ],
                "verify": "touch never_runs"
            }),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(!failed.ok, "{}", failed.output);
        assert!(failed.output.contains("files[1] (f2.txt):") && failed.output.contains("Nothing was written"), "{}", failed.output);
        assert_eq!(std::fs::read_to_string(root.join("f1.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(root.join("f2.txt")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(root.join("f3.txt")).unwrap(), "three\n");
        assert!(!root.join("never_runs").exists());

        // 2. Duplicate canonical paths in files are rejected before writing anything.
        let dup = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "f1.txt", "old_string": "one", "new_string": "A"},
                    {"path": "./f1.txt", "old_string": "one", "new_string": "B"}
                ]
            }),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(!dup.ok && dup.output.contains("duplicate path"), "{}", dup.output);
        assert_eq!(std::fs::read_to_string(root.join("f1.txt")).unwrap(), "one\n");

        // 3. Valid 3-file atomic edit + verify updates all 3 files and runs verify once.
        let ok = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "f1.txt", "edits": [{"old_string": "one", "new_string": "ONE"}]},
                    {"path": "f2.txt", "old_string": "two", "new_string": "TWO"},
                    {"path": "f3.txt", "edits": [{"old_string": "three", "new_string": "THREE"}]}
                ],
                "verify": "cat f1.txt f2.txt f3.txt"
            }),
            &data,
            &root,
            caps,
            cancel,
        )
        .await;
        assert!(ok.ok, "{}", ok.output);
        assert_eq!(std::fs::read_to_string(root.join("f1.txt")).unwrap(), "ONE\n");
        assert_eq!(std::fs::read_to_string(root.join("f2.txt")).unwrap(), "TWO\n");
        assert_eq!(std::fs::read_to_string(root.join("f3.txt")).unwrap(), "THREE\n");
        assert!(ok.output.contains("edited f1.txt") && ok.output.contains("edited f2.txt") && ok.output.contains("edited f3.txt"), "{}", ok.output);
        assert!(ok.output.contains("\n[verify exit 0]\nONE\nTWO\nTHREE"), "{}", ok.output);
        let diff = ok.diff.expect("combined diff");
        assert_eq!((diff.added, diff.removed), (3, 3));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bash_commands_array_is_removed_from_live_execution_and_schema() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        assert_eq!(BASH_DEFAULT_TIMEOUT_SECS, 60);
        // Live bash rejects legacy commands[] cleanly with missing required argument: command.
        let rejected = execute(
            "bash",
            &json!({"commands": ["echo one", "echo two"]}),
            &data,
            &root,
            caps,
            cancel,
        )
        .await;
        assert!(!rejected.ok && rejected.output.contains("missing required argument: command"), "{}", rejected.output);
        // Schema omits dead commands field while parse_bash_commands retains replay compatibility.
        let bash_schema = tool_schemas()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "bash")
            .unwrap()
            .clone();
        assert!(bash_schema["function"]["parameters"]["properties"].get("commands").is_none());
        assert_eq!(
            parse_bash_commands(&json!({"commands": ["echo one", "echo two"]})).unwrap(),
            vec!["echo one", "echo two"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn compound_actions_enforce_permissions_and_hooks_for_every_subaction() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        let root = temp_project();
        let data = root.join("data");
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        let perm_path = root.join(".openmax/permissions.toml");
        let rules = concat!(
            "[[rules]]\neffect = \"allow\"\ntool = \"edit_file\"\narg_regex = '^src/'\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = '^secrets/'\n",
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = '^cargo test$'\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = 'rm -rf'\n",
        );
        std::fs::write(&perm_path, rules).unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto));

        // 1. edit_file Allow + verify bash Deny => Deny.
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "rm -rf /"})),
            PermissionDecision::Deny { .. }
        ));
        // 2. edit_file Allow + verify bash Default => Default (must prompt in Ask mode!).
        assert_eq!(
            evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "echo hi"})),
            PermissionDecision::Default
        );
        // 3. edit_file Allow + verify bash Allow => Allow.
        assert_eq!(
            evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "cargo test"})),
            PermissionDecision::Allow
        );
        // 4. edit_file files with one Allow and one Deny => Deny.
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"files": [{"path": "src/a.rs"}, {"path": "secrets/key.txt"}]})
            ),
            PermissionDecision::Deny { .. }
        ));
        // 5. bash single command enforces allow/deny/default directly.
        assert!(matches!(
            evaluate_permissions(&perms, "bash", &json!({"command": "rm -rf /tmp"})),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            evaluate_permissions(&perms, "bash", &json!({"command": "echo hi"})),
            PermissionDecision::Default
        );
        assert_eq!(
            evaluate_permissions(&perms, "bash", &json!({"command": "cargo test"})),
            PermissionDecision::Allow
        );

        // 6. Blocking pre_tool_use hook on bash blocks edit_file verify AND direct bash commands.
        let hook_script = root.join(".openmax/hooks/block_bad.sh");
        std::fs::write(&hook_script, "#!/bin/sh\ngrep -q 'FORBIDDEN' && { echo 'blocked by hook' >&2; exit 2; }\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            root.join(".openmax/hooks/block_bad.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \".openmax/hooks/block_bad.sh\"\n",
        )
        .unwrap();
        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let cancel = Arc::new(CancelToken::default());
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "edit_file", &json!({"path": "src/a.rs", "verify": "echo FORBIDDEN"}), &root, &cancel).await,
            crate::hooks::PreToolResult::Block { .. }
        ));
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "bash", &json!({"command": "echo FORBIDDEN"}), &root, &cancel).await,
            crate::hooks::PreToolResult::Block { .. }
        ));
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "bash", &json!({"command": "echo fine"}), &root, &cancel).await,
            crate::hooks::PreToolResult::Allow
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_collapses_unchanged_partial_overlaps_and_post_edit_diffs() {
        let root = temp_project();
        let path = root.join("docs/big.txt");
        let text: String = (1..=250).map(|i| format!("line content number {i:03}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let mut cache = ReadCache::new(&root);

        // 1. Read lines 1..120, then overlapping 1..200 (120/200 = 60% overlap, > 60 lines).
        let r1 = json!({"path": "docs/big.txt", "offset": 1, "limit": 120});
        let mut out1 = read_file(&root, &r1);
        cache.observe("read_file", &r1, &mut out1, false);
        assert!(out1.output.contains("1 line content number 001\n"));

        let r2 = json!({"path": "docs/big.txt", "offset": 1, "limit": 200});
        let mut out2 = read_file(&root, &r2);
        cache.observe("read_file", &r2, &mut out2, false);
        assert!(
            out2.output.contains("[lines 1-117 unchanged since earlier read]\n"),
            "unchanged overlap >20 lines must collapse with 3-line boundary context: {}",
            out2.output
        );
        assert!(out2.output.contains("118 line content number 118\n"), "3 lines boundary context kept");
        assert!(out2.output.contains("121 line content number 121\n") && out2.output.contains("200 line content number 200\n"));
        assert!(!out2.output.contains("50 line content number 050\n"), "collapsed stretch omitted");
        // Merged interval [1..200] now serves subrange 50..150 as a full cache hit.
        assert!(cache.lookup("read_file", &json!({"path": "docs/big.txt", "offset": 50, "limit": 100})).is_some());

        // 2. Narrow <=60-line overlapping read ALWAYS returns verbatim lines.
        let r_narrow = json!({"path": "docs/big.txt", "offset": 170, "limit": 50});
        let mut out_narrow = read_file(&root, &r_narrow);
        cache.observe("read_file", &r_narrow, &mut out_narrow, false);
        assert!(
            !out_narrow.output.contains("unchanged since earlier read") && out_narrow.output.contains("170 line content number 170\n"),
            "narrow <=60-line read must stay verbatim: {}",
            out_narrow.output
        );

        // 3. In-place edit keeps wide re-read cached while narrow reads stay verbatim; external formatter/edit returns +/-5 hunk.
        let mut edit_out = edit_file(
            &root,
            &json!({"path": "docs/big.txt", "old_string": "line content number 100\n", "new_string": "EDITED LINE 100\n"}),
        );
        assert!(edit_out.ok);
        cache.observe("edit_file", &json!({"path": "docs/big.txt"}), &mut edit_out, true);
        assert!(cache.lookup("read_file", &r2).is_some(), "in-place edit keeps wide re-read cached");

        // External modification (e.g. formatter) invalidates SHA-256 while preserving post-edit base for compact +/-5 diff.
        let formatted = std::fs::read_to_string(&path).unwrap().replace("EDITED LINE 100\n", "FORMATTED LINE 100\n");
        std::fs::write(&path, formatted).unwrap();
        assert!(cache.lookup("read_file", &r2).is_none(), "post-external-edit lookup misses");

        // Narrow targeted check after external edit stays verbatim and preserves post_edit_base.
        let r_post_narrow = json!({"path": "docs/big.txt", "offset": 95, "limit": 15});
        let mut out_post_narrow = read_file(&root, &r_post_narrow);
        cache.observe("read_file", &r_post_narrow, &mut out_post_narrow, false);
        assert!(
            !out_post_narrow.output.contains("unchanged") && out_post_narrow.output.contains("100 FORMATTED LINE 100\n"),
            "narrow post-edit read must be verbatim: {}",
            out_post_narrow.output
        );

        // Wide post-edit re-read (1..200) returns only changed hunk +/-5 lines (plus the 95..109 narrow window) with unchanged stretches collapsed.
        let mut out_diff = read_file(&root, &r2);
        cache.observe("read_file", &r2, &mut out_diff, false);
        assert!(out_diff.output.contains("[lines 1-94 unchanged]\n"), "{}", out_diff.output);
        assert!(out_diff.output.contains("95 line content number 095\n"), "{}", out_diff.output);
        assert!(out_diff.output.contains("100 FORMATTED LINE 100\n"), "{}", out_diff.output);
        assert!(out_diff.output.contains("105 line content number 105\n"), "{}", out_diff.output);
        assert!(out_diff.output.contains("[lines 110-200 unchanged]\n"), "{}", out_diff.output);
        assert!(!out_diff.output.contains("50 line content number 050\n"), "{}", out_diff.output);

        // 4. Heavy rewrite (< 50% matching) falls back to verbatim output.
        let heavy: String = (1..=250).map(|i| format!("rewritten line {i:03}\n")).collect();
        std::fs::write(&path, &heavy).unwrap();
        let mut out_heavy = read_file(&root, &r2);
        cache.observe("read_file", &r2, &mut out_heavy, false);
        assert!(!out_heavy.output.contains("unchanged]"), "heavy rewrite must return verbatim: {}", out_heavy.output);
        assert!(out_heavy.output.contains("1 rewritten line 001\n") && out_heavy.output.contains("200 rewritten line 200\n"));

        // 5. Compaction clear drops intervals and post_edit_base cleanly.
        cache.clear();
        assert!(cache.lookup("read_file", &r2).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scoped_temp_check_and_scratch_allow_read_write_edit_and_block_escapes() {
        let root = temp_project();
        let nonce = uuid::Uuid::new_v4();
        let check_dir = std::env::temp_dir().join("openmax-check").join(format!("test-{nonce}"));
        let scratch_dir = std::env::temp_dir().join("openmax-scratch").join(format!("test-{nonce}"));
        let other_dir = std::env::temp_dir().join(format!("openmax-other-{nonce}"));
        std::fs::create_dir_all(&check_dir).unwrap();
        std::fs::create_dir_all(&scratch_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();

        let check_txt = check_dir.join("report.txt");
        let check_png = check_dir.join("frame_from_bmp.png");
        let scratch_txt = scratch_dir.join("notes.txt");
        let scratch_nested = scratch_dir.join("nested/deep/script.py");
        let check_nested = check_dir.join("sub/probe.txt");
        let other_txt = other_dir.join("secret.txt");
        std::fs::write(&check_txt, "check ok\n").unwrap();
        std::fs::write(&check_png, encode_png_rgb(&synthetic_rgb(16, 16))).unwrap();
        std::fs::write(&scratch_txt, "scratch ok\n").unwrap();
        std::fs::write(&other_txt, "secret\n").unwrap();

        // 1. read_file succeeds for text & PNG under openmax-check and text under openmax-scratch.
        let caps_img = OutputCaps { images: true, ..OutputCaps::default() };
        let r_txt = super::read_file(&root, &json!({"path": check_txt.to_string_lossy()}), caps_img, &CancelToken::default());
        assert!(r_txt.ok && strip_rev_header(&r_txt.output) == "1 check ok\n", "{}", r_txt.output);
        let r_img = super::read_file(&root, &json!({"path": check_png.to_string_lossy()}), caps_img, &CancelToken::default());
        assert!(r_img.ok && r_img.images.len() == 1 && r_img.output.contains("shown to you as an image"), "{}", r_img.output);
        let r_scr = read_file(&root, &json!({"path": scratch_txt.to_string_lossy()}));
        assert!(r_scr.ok && strip_rev_header(&r_scr.output) == "1 scratch ok\n", "{}", r_scr.output);

        // 2. write_file auto-creates missing nested subdirectories inside openmax-scratch/ and openmax-check/,
        //    and edit_file modifies existing files inside both roots (also invalidating ReadCache).
        let w_scr = write_file(&root, &json!({"path": scratch_nested.to_string_lossy(), "content": "x = 1\n"}));
        assert!(w_scr.ok, "{}", w_scr.output);
        assert_eq!(std::fs::read_to_string(&scratch_nested).unwrap(), "x = 1\n");

        let w_chk = write_file(&root, &json!({"path": check_nested.to_string_lossy(), "content": "status = pending\n"}));
        assert!(w_chk.ok, "{}", w_chk.output);
        assert_eq!(std::fs::read_to_string(&check_nested).unwrap(), "status = pending\n");

        let mut cache = ReadCache::new(&root);
        let scr_args = json!({"path": scratch_nested.to_string_lossy()});
        let mut r1 = read_file(&root, &scr_args);
        assert!(r1.ok);
        cache.observe("read_file", &scr_args, &mut r1, false);
        assert!(cache.lookup("read_file", &scr_args).is_some());

        let mut e_scr = edit_file(&root, &json!({"path": scratch_nested.to_string_lossy(), "old_string": "x = 1", "new_string": "x = 2"}));
        assert!(e_scr.ok, "{}", e_scr.output);
        assert_eq!(std::fs::read_to_string(&scratch_nested).unwrap(), "x = 2\n");
        cache.observe("edit_file", &scr_args, &mut e_scr, true);
        assert!(cache.lookup("read_file", &scr_args).is_none(), "scratch edit must invalidate ReadCache");

        let e_chk = edit_file(&root, &json!({"path": check_nested.to_string_lossy(), "old_string": "pending", "new_string": "done"}));
        assert!(e_chk.ok, "{}", e_chk.output);
        assert_eq!(std::fs::read_to_string(&check_nested).unwrap(), "status = done\n");

        // 3. Direct canonical host paths (/tmp/other, /etc/hosts) are read-only via read_file (never write/edit),
        //    while `..` traversals remain strictly rejected for read/write/edit.
        let traversal = scratch_dir.join("..").join("..").join(format!("openmax-other-{nonce}")).join("secret.txt");
        let r_trav = read_file(&root, &json!({"path": traversal.to_string_lossy()}));
        assert!(!r_trav.ok && r_trav.output.contains("path escapes the project root"), "read traversal: {}", r_trav.output);
        for target in [&other_txt, Path::new("/etc/hosts")] {
            let p = target.to_string_lossy();
            let r = read_file(&root, &json!({"path": p}));
            assert!(r.ok && r.output.starts_with("[rev:"), "canonical host read {p}: {}", r.output);
        }
        for target in [&other_txt, Path::new("/etc/hosts"), &traversal] {
            let p = target.to_string_lossy();
            let w = write_file(&root, &json!({"path": p, "content": "hacked\n"}));
            assert!(!w.ok && w.output.contains("path escapes the project root"), "write {p}: {}", w.output);
            let e = edit_file(&root, &json!({"path": p, "old_string": "secret", "new_string": "no"}));
            assert!(!e.ok && e.output.contains("path escapes the project root"), "edit {p}: {}", e.output);
        }

        // 4. Existing and dangling symlinks inside openmax-check/openmax-scratch pointing outside are strictly rejected.
        #[cfg(unix)]
        {
            let escape_link = check_dir.join("escape.txt");
            std::os::unix::fs::symlink(&other_txt, &escape_link).unwrap();
            let dangling_dir_link = scratch_dir.join("escape_dir");
            std::os::unix::fs::symlink(&other_dir, &dangling_dir_link).unwrap();
            let via_dir_link = dangling_dir_link.join("new_evil.txt");
            let dangling_file_link = scratch_dir.join("dangling_out.txt");
            std::os::unix::fs::symlink(other_dir.join("never_create.txt"), &dangling_file_link).unwrap();

            for target in [&escape_link, &via_dir_link, &dangling_file_link] {
                let p = target.to_string_lossy();
                let r = read_file(&root, &json!({"path": p}));
                assert!(!r.ok && r.output.contains("path escapes the project root"), "read {p}: {}", r.output);
                let w = write_file(&root, &json!({"path": p, "content": "hacked\n"}));
                assert!(!w.ok && w.output.contains("path escapes the project root"), "write {p}: {}", w.output);
                let e = edit_file(&root, &json!({"path": p, "old_string": "secret", "new_string": "no"}));
                assert!(!e.ok && e.output.contains("path escapes the project root"), "edit {p}: {}", e.output);
            }
            assert!(!other_dir.join("new_evil.txt").exists());
            assert!(!other_dir.join("never_create.txt").exists());
            assert_eq!(std::fs::read_to_string(&other_txt).unwrap(), "secret\n");
        }

        let _ = std::fs::remove_dir_all(&check_dir);
        let _ = std::fs::remove_dir_all(&scratch_dir);
        let _ = std::fs::remove_dir_all(&other_dir);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn render_process_output_strips_cr_progress_spam_preserving_crlf_and_long_lines() {
        let raw = "Downloading 10% [==]\rDownloading 50% [=====]\rDownloading 100% [==========]\n\
                   \x1b[2K\rBuilding 1/10\x1b[2K\rBuilding 10/10\n\
                   windows\r\n\
                   warm 10%\rwarm 99%\r";
        let out = rendered_output(stream(raw.len() as u64, b"", raw.as_bytes()), stream(0, b"", b""), None, false);
        let (rendered, truncated) = render_process_output(&out, 4_000);
        assert!(!truncated);
        assert_eq!(rendered, "Downloading 100% [==========]\nBuilding 10/10\nwindows\r\nwarm 99%");

        // Segments past CR_OVERWRITE_MAX_BYTES preserve their `\r`.
        let long = format!("{}\rmid\rnext\n", "L".repeat(9_000));
        let long_out = rendered_output(stream(long.len() as u64, b"", long.as_bytes()), stream(0, b"", b""), None, false);
        let (rendered_long, _) = render_process_output(&long_out, 12_000);
        assert_eq!(rendered_long, format!("{}\rnext\n", "L".repeat(9_000)));
    }

    #[cfg(unix)]
    #[test]
    fn edit_file_multi_file_rejects_hard_links_to_same_inode() {
        let root = temp_project();
        let a = root.join("src/link_a.txt");
        let b = root.join("src/link_b.txt");
        std::fs::write(&a, "alpha = 1\nbeta = 2\n").unwrap();
        std::fs::hard_link(&a, &b).unwrap();

        let out = edit_file(
            &root,
            &json!({
                "files": [
                    {"path": "src/link_a.txt", "edits": [{"old_string": "alpha = 1", "new_string": "alpha = 10"}]},
                    {"path": "src/link_b.txt", "edits": [{"old_string": "beta = 2", "new_string": "beta = 20"}]}
                ]
            }),
        );
        assert!(!out.ok, "hard-linked duplicate targets must fail: {}", out.output);
        assert!(
            out.output.contains("refer to the same file") && out.output.contains("Nothing was written"),
            "{}",
            out.output
        );
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "alpha = 1\nbeta = 2\n",
            "neither hard link may be modified when duplicate inode is rejected"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn post_tool_use_checked_fires_bash_hooks_for_verify_and_commands() {
        let root = temp_project();
        let data = root.join(".data");
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(root.join("src/v.txt"), "v1\n").unwrap();

        let log = root.join(".data/bash_post.jsonl");
        let script = root.join(".openmax/hooks/log_bash.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat >> '{}'\nprintf '\\n' >> '{}'\n", log.display(), log.display()),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            root.join(".openmax/hooks/log_bash.toml"),
            "event = \"post_tool_use\"\ntool = \"bash\"\ncommand = \".openmax/hooks/log_bash.sh\"\n",
        )
        .unwrap();

        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();

        // 1. edit_file with passing inline verify fires bash post_tool_use with tool_ok=true.
        let args_ok = json!({
            "path": "src/v.txt",
            "edits": [{"old_string": "v1", "new_string": "v2"}],
            "verify": "echo ok_verify"
        });
        let out_ok = execute_in_session("edit_file", &args_ok, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
        assert!(out_ok.ok, "{}", out_ok.output);
        let failures = post_tool_use_checked(&hooks, "s1", "edit_file", &args_ok, &root, &out_ok, &cancel).await;
        assert!(failures.is_empty(), "{failures:?}");

        // 2. edit_file succeeding with failing inline verify fires bash post_tool_use with tool_ok=false.
        let args_fail = json!({
            "path": "src/v.txt",
            "edits": [{"old_string": "v2", "new_string": "v3"}],
            "verify": "echo fail_verify; exit 2"
        });
        let out_fail = execute_in_session("edit_file", &args_fail, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
        assert!(out_fail.ok, "edit itself succeeded: {}", out_fail.output);
        let failures = post_tool_use_checked(&hooks, "s1", "edit_file", &args_fail, &root, &out_fail, &cancel).await;
        assert!(failures.is_empty(), "{failures:?}");

        // 3. Failed edit_file skips verify and must NOT fire bash post_tool_use.
        let args_noedit = json!({
            "path": "src/v.txt",
            "edits": [{"old_string": "MISSING", "new_string": "v4"}],
            "verify": "echo skipped_verify"
        });
        let out_noedit = execute_in_session("edit_file", &args_noedit, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
        assert!(!out_noedit.ok);
        let _ = post_tool_use_checked(&hooks, "s1", "edit_file", &args_noedit, &root, &out_noedit, &cancel).await;

        // 4. Direct bash command fires post_tool_use with its own tool_ok.
        let args_cmd = json!({"command": "echo two; exit 3"});
        let out_cmd = execute_in_session("bash", &args_cmd, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
        assert!(!out_cmd.ok);
        let failures = post_tool_use_checked(&hooks, "s1", "bash", &args_cmd, &root, &out_cmd, &cancel).await;
        assert!(failures.is_empty(), "{failures:?}");

        let payloads: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(payloads.len(), 3, "expected 3 bash post events, got: {payloads:?}");
        assert_eq!(payloads[0]["tool"], "bash");
        assert_eq!(payloads[0]["args"]["command"], "echo ok_verify");
        assert_eq!(payloads[0]["tool_ok"], true);
        assert!(payloads[0]["output"].as_str().unwrap().contains("ok_verify"));

        assert_eq!(payloads[1]["tool"], "bash");
        assert_eq!(payloads[1]["args"]["command"], "echo fail_verify; exit 2");
        assert_eq!(payloads[1]["tool_ok"], false);
        assert!(payloads[1]["output"].as_str().unwrap().contains("exit 2"));

        assert_eq!(payloads[2]["args"]["command"], "echo two; exit 3");
        assert_eq!(payloads[2]["tool_ok"], false);
        assert!(payloads[2]["output"].as_str().unwrap().contains("two"), "{:?}", payloads[2]);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_counts_line_vector_storage_and_bounds_blank_line_files() {
        let root = temp_project();
        let mut cache = ReadCache::new(&root);

        // 1. Five 100k blank-line files (~100 KB on disk, ~2.4 MB of Vec<String> each = ~12 MB > 8 MiB).
        let blank_100k = "\n".repeat(100_000);
        for i in 0..5 {
            let rel = format!("docs/blanks_{i}.txt");
            std::fs::write(root.join(&rel), &blank_100k).unwrap();
            let args = json!({"path": rel, "offset": 1, "limit": 100});
            let mut out = read_file(&root, &args);
            assert!(out.ok);
            cache.observe("read_file", &args, &mut out, false);
            let total: usize = cache.entries.values().map(CachedFile::text_bytes).sum();
            assert!(
                total <= MAX_READ_CACHE_TEXT_BYTES,
                "retained memory {total} exceeded cap {MAX_READ_CACHE_TEXT_BYTES} after file {i}"
            );
        }

        // 2. Single 500k blank-line file (~500 KB on disk, ~12 MB of Vec<String> alone > 8 MiB).
        let blank_500k = "\n".repeat(500_000);
        std::fs::write(root.join("docs/huge_blanks.txt"), &blank_500k).unwrap();
        let huge_args = json!({"path": "docs/huge_blanks.txt", "offset": 1, "limit": 100});
        let mut out_huge = read_file(&root, &huge_args);
        assert!(out_huge.ok);
        cache.observe("read_file", &huge_args, &mut out_huge, false);
        let total_after: usize = cache.entries.values().map(CachedFile::text_bytes).sum();
        assert!(
            total_after <= MAX_READ_CACHE_TEXT_BYTES,
            "retained memory {total_after} exceeded cap {MAX_READ_CACHE_TEXT_BYTES} after huge blank file"
        );
        // Full-coverage unchanged wide repeat still hits cache even when lines were omitted for memory cap.
        assert!(
            cache.lookup("read_file", &huge_args).is_some(),
            "full-coverage wide repeat must still deduplicate when line storage is omitted"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_multi_range_merges_clamps_and_caches_with_diff_awareness() {
        let root = temp_project();
        let text: String = (1..=200).map(|i| format!("row {i:03} body\n")).collect();
        std::fs::write(root.join("src/multi.txt"), &text).unwrap();
        let mut cache = ReadCache::new(&root);

        // 1. Overlapping, adjacent, out-of-order, object-form, and out-of-bounds-clamped ranges merge cleanly.
        let r1 = json!({
            "path": "src/multi.txt",
            "ranges": [
                {"start_line": 195, "end_line": 999},
                [0, 5],
                [4, 10],
                {"start": 11, "end": 15}
            ]
        });
        let mut out1 = read_file(&root, &r1);
        assert!(out1.ok, "{}", out1.output);
        assert!(out1.output.contains("--- lines 1-15 ---\n1 row 001 body\n"), "{}", out1.output);
        assert!(out1.output.contains("15 row 015 body\n"), "{}", out1.output);
        assert!(out1.output.contains("--- lines 195-200 ---\n195 row 195 body\n"), "{}", out1.output);
        assert!(out1.output.contains("200 row 200 body\n"), "{}", out1.output);
        assert!(!out1.output.contains("16 row 016"), "{}", out1.output);
        cache.observe("read_file", &r1, &mut out1, false);

        // 2. Narrow <=60L targeted subranges stay verbatim; wide >60L covered subranges hit ReadCache directly.
        assert!(
            cache.lookup("read_file", &json!({"path": "src/multi.txt", "ranges": [[2, 12], [196, 199]]})).is_none(),
            "narrow <=60L targeted ranges must stay verbatim"
        );
        let r_wide_seed = json!({"path": "src/multi.txt", "ranges": [[1, 90]]});
        let mut out_seed = read_file(&root, &r_wide_seed);
        cache.observe("read_file", &r_wide_seed, &mut out_seed, false);
        let hit = cache.lookup("read_file", &json!({"path": "src/multi.txt", "ranges": [[5, 80]]}));
        assert!(hit.is_some_and(|o| o.output.starts_with(UNCHANGED_READ_PREFIX)), "wide (>60L) covered subranges must hit cache");

        // 3. Partial cache hit on wide (>60L) multi-range: cached span [1, 90] stubs while new span [110, 120] renders verbatim.
        let r2 = json!({"path": "src/multi.txt", "ranges": [[1, 90], [110, 120]]});
        assert!(cache.lookup("read_file", &r2).is_none());
        let mut out2 = read_file(&root, &r2);
        cache.observe("read_file", &r2, &mut out2, false);
        assert!(out2.output.contains("[unchanged: src/multi.txt (lines 1-90)"), "{}", out2.output);
        assert!(out2.output.contains("--- lines 110-120 ---\n110 row 110 body\n"), "{}", out2.output);
        assert!(!out2.output.contains("5 row 005 body\n"), "{}", out2.output);

        // 4. Wide post-edit ranged re-read hits in-place after exact edit, and collapses +/-5 stretches after external change.
        let r_wide = json!({"path": "src/multi.txt", "ranges": [[1, 160]]});
        let mut out_w1 = read_file(&root, &r_wide);
        cache.observe("read_file", &r_wide, &mut out_w1, false);
        let mut ed = edit_file(&root, &json!({"path": "src/multi.txt", "old_string": "row 080 body\n", "new_string": "ROW 080 EDITED\n"}));
        assert!(ed.ok);
        cache.observe("edit_file", &json!({"path": "src/multi.txt"}), &mut ed, true);
        let mut out_inplace = read_file(&root, &r_wide);
        cache.observe("read_file", &r_wide, &mut out_inplace, false);
        assert!(out_inplace.output.starts_with(UNCHANGED_READ_PREFIX), "{}", out_inplace.output);

        let ext = std::fs::read_to_string(root.join("src/multi.txt")).unwrap().replace("ROW 080 EDITED\n", "ROW 080 EXT\n");
        std::fs::write(root.join("src/multi.txt"), ext).unwrap();
        let mut out_w2 = read_file(&root, &r_wide);
        cache.observe("read_file", &r_wide, &mut out_w2, false);
        assert!(out_w2.output.contains("80 ROW 080 EXT\n"), "{}", out_w2.output);
        assert!(out_w2.output.contains("[lines 1-74 unchanged]\n"), "{}", out_w2.output);
        assert!(out_w2.output.contains("[lines 86-160 unchanged]\n"), "{}", out_w2.output);

        // 5. Reversed ranges still fail clearly; past-EOF ranges clamp to the tail window.
        let rev = read_file(&root, &json!({"path": "src/multi.txt", "ranges": [[20, 10]]}));
        assert!(!rev.ok && rev.output.contains("before start"), "{}", rev.output);
        let eof = read_file(&root, &json!({"path": "src/multi.txt", "ranges": [[300, 310]]}));
        assert!(
            eof.ok
                && eof.output.contains("[EOF clamp: requested line 300 > 200 total lines; showing lines 101-200]\n")
                && eof.output.contains("101 row 101 body\n")
                && eof.output.contains("200 row 200 body\n"),
            "{}",
            eof.output
        );

        // 6. Huge (> MAX_FILE_BYTES) streamed multi-range read hitting MAX_READ_LINES before
        // max_bytes records cut_at and emits a continuation notice (and does not spuriously cut
        // when the requested range ends at MAX_READ_LINES).
        let mut huge = String::with_capacity(MAX_FILE_BYTES as usize + 8_192);
        for _ in 1..=1_600 {
            huge.push_str("a\n");
        }
        huge.push_str(&"z".repeat(MAX_FILE_BYTES as usize));
        huge.push('\n');
        std::fs::write(root.join("src/huge_ranges.txt"), &huge).unwrap();
        let cut = read_file(&root, &json!({"path": "src/huge_ranges.txt", "ranges": [[1, 1600]]}));
        assert!(cut.ok, "{}", cut.output);
        assert!(cut.output.contains("--- lines 1-1500 ---\n"), "{}", cut.output);
        assert!(!cut.output.contains("1501 a\n"), "{}", cut.output);
        assert!(
            cut.output.contains("output limit reached at line 1501 (file has 1601 lines; continue with offset=1501)"),
            "{}",
            cut.output
        );
        let exact = read_file(&root, &json!({"path": "src/huge_ranges.txt", "ranges": [[1, 1500]]}));
        assert!(exact.ok, "{}", exact.output);
        assert!(!exact.output.contains("output limit reached"), "{}", exact.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn read_file_files_batch_types_schema_caps_at_24kb_caches_and_enforces_permissions_and_hooks() {
        let root = temp_project();
        std::fs::write(root.join("src/a.txt"), "a1\na2\na3\n").unwrap();
        std::fs::write(root.join("src/b.txt"), "b1\nb2\nb3\n").unwrap();

        let schema = tool_schemas()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "read_file")
            .unwrap();
        let params = &schema["function"]["parameters"];
        assert!(params["properties"].get("ranges").is_some(), "read_file schema must keep ranges: {params}");
        assert_eq!(params["properties"]["files"]["type"].as_str(), Some("array"), "{params}");
        assert_eq!(params["properties"]["files"]["items"]["type"].as_str(), Some("object"), "{params}");
        assert!(params.get("required").is_none(), "read_file allows either path or files[]: {params}");

        // 1. Batched files[] reads multiple files with per-file ranges/offset and populates ReadCache.
        let batch_args = json!({
            "files": [
                {"path": "src/a.txt", "ranges": [[2, 3]]},
                {"file": "src/b.txt", "offset": 1, "limit": 2}
            ]
        });
        let mut batch = read_file(&root, &batch_args);
        assert!(batch.ok, "{}", batch.output);
        assert!(batch.output.contains("=== src/a.txt ===\n") && batch.output.contains("2 a2\n3 a3\n"), "{}", batch.output);
        assert!(batch.output.contains("=== src/b.txt ===\n") && batch.output.contains("1 b1\n2 b2\n"), "{}", batch.output);
        assert_eq!(summarize_call("read_file", &batch_args), "src/a.txt, src/b.txt");
        let mut cache = ReadCache::new(&root);
        cache.observe("read_file", &batch_args, &mut batch, false);
        let full_batch = json!({"files": [{"path": "src/a.txt"}, {"path": "src/b.txt"}]});
        let mut full_out = read_file(&root, &full_batch);
        cache.observe("read_file", &full_batch, &mut full_out, false);
        assert!(cache.lookup("read_file", &json!({"path": "src/a.txt"})).is_some(), "batch read populates single-file cache");
        assert!(cache.lookup("read_file", &full_batch).is_some(), "repeated unchanged batch hits cache");
        let (stamps, stamped_out) = cache.lookup_stamped_all("read_file", &full_batch).expect("multi-file lookup_stamped_all must hit cache");
        assert_eq!(stamps.len(), 2);
        assert!(stamped_out.output.contains("=== src/a.txt ===") && stamped_out.output.contains("=== src/b.txt ==="));

        // 2. Aggregate 24 KiB byte cap evenly budgets across 5 large (10 KB each) files.
        let line = format!("{}\n", "q".repeat(99));
        let mut five = Vec::new();
        for i in 0..5 {
            let rel = format!("docs/big_{i}.txt");
            std::fs::write(root.join(&rel), line.repeat(100)).unwrap();
            five.push(json!({"path": rel}));
        }
        let capped = read_file(&root, &json!({"files": five}));
        assert!(capped.ok, "{}", capped.output);
        for i in 0..5 {
            assert!(capped.output.contains(&format!("=== docs/big_{i}.txt ===")), "every file gets a share: {}", capped.output);
        }
        assert!(capped.output.len() <= MAX_BATCH_READ_BYTES + 1_024, "aggregate batch must stay near 24 KiB cap: {}", capped.output.len());

        // 3. Single-file `file` alias and `files[]` both enforce permissions.toml deny rules and pre_tool_use hooks.
        let alias = read_file(&root, &json!({"file": "src/a.txt", "ranges": [[2, 3]]}));
        assert!(alias.ok && alias.output.contains("2 a2\n3 a3\n"), "{}", alias.output);
        let data = root.join("data");
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\narg_regex = '^secrets/'\n",
        )
        .unwrap();
        let perms = crate::permissions::TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(
            &root,
            &data,
            crate::config::ApprovalMode::Auto,
        ));
        assert!(matches!(
            evaluate_permissions(&perms, "read_file", &json!({"file": "secrets/k.txt"})),
            crate::permissions::PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_permissions(&perms, "read_file", &json!({"files": [{"path": "src/a.txt"}, {"path": "secrets/k.txt"}]})),
            crate::permissions::PermissionDecision::Deny { .. }
        ));
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            root.join(".openmax/hooks/block_secret.toml"),
            "event = \"pre_tool_use\"\ntool = \"read_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"grep -q blocked_file && { echo blocked_by_hook >&2; exit 2; } || exit 0\"]\n",
        )
        .unwrap();
        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let cancel = Arc::new(CancelToken::default());
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "read_file", &json!({"files": [{"path": "src/a.txt"}, {"path": "blocked_file.txt"}]}), &root, &cancel).await,
            crate::hooks::PreToolResult::Block { .. }
        ));
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "read_file", &json!({"files": [{"path": "src/a.txt"}, {"path": "src/b.txt"}]}), &root, &cancel).await,
            crate::hooks::PreToolResult::Allow
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_outlines_large_unranged_code_files_and_keeps_small_or_ranged_verbatim() {
        let root = temp_project();
        // Medium (<= 500 lines on standard window) code file stays completely verbatim (kills 250L outline trap).
        let medium: String = (1..=400).map(|i| format!("pub fn s_{i}() {{}}\n")).collect();
        std::fs::write(root.join("src/medium.rs"), &medium).unwrap();
        let out_med = read_file(&root, &json!({"path": "src/medium.rs"}));
        assert!(out_med.ok && out_med.output.contains("400 pub fn s_400() {}\n"), "{}", out_med.output);
        assert!(!out_med.output.contains("outlined;"), "{}", out_med.output);

        // Compact >500-line code file that fits within max_bytes stays verbatim (not chopped to 180 lines!).
        let compact_long: String = (1..=540).map(|i| format!("pub fn c_{i}() {{}}\n")).collect();
        assert!(compact_long.len() <= MAX_READ_BYTES);
        std::fs::write(root.join("src/compact_long.rs"), &compact_long).unwrap();
        let out_compact = read_file(&root, &json!({"path": "src/compact_long.rs"}));
        assert!(out_compact.ok && out_compact.output.contains("500 pub fn c_500() {}\n") && !out_compact.output.contains("outlined;"), "{}", out_compact.output);

        // Compact 620-line code file fitting in 32 KiB on >=128k window is NOT chopped to 180 lines.
        let wide_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(128_000));
        let compact_620: String = (1..=620).map(|i| format!("pub fn w_{i:03}() {{}}\n")).collect();
        assert!(compact_620.len() <= wide_caps.read_bytes());
        std::fs::write(root.join("src/compact_620.rs"), &compact_620).unwrap();
        let mut wide_cache = ReadCache::with_caps(&root, wide_caps);
        let mut out_c620 = super::read_file(&root, &json!({"path": "src/compact_620.rs"}), wide_caps, &CancelToken::default());
        assert!(out_c620.ok && out_c620.output.contains("620 pub fn w_620() {}\n") && !out_c620.output.contains("outlined;"), "{}", out_c620.output);
        wide_cache.observe("read_file", &json!({"path": "src/compact_620.rs"}), &mut out_c620, false);
        assert!(wide_cache.lookup("read_file", &json!({"path": "src/compact_620.rs"})).is_some(), "repeat read of compact 620L file hits ReadCache");

        // Large (> 500 lines AND > 16 KiB on standard window, <= 24 KiB on >=128k window) code file:
        // un-ranged on standard window returns 1..=180 verbatim + [Lstart-Lend] structural outline.
        let mut large = String::new();
        for i in 1..=180 {
            large.push_str(&format!("// header line {i:03} padding comment text\n"));
        }
        large.push_str("pub struct Engine {\n");
        large.push_str("    field: usize,\n");
        large.push_str("}\n");
        large.push_str("impl Engine {\n");
        large.push_str("    pub fn run(&self) {\n");
        large.push_str("        let inner = 1;\n");
        large.push_str("    }\n");
        large.push_str("}\n");
        large.push_str("async def python_task():\n");
        large.push_str("    pass\n");
        large.push_str("export interface ApiConfig {}\n");
        for i in 192..=540 {
            large.push_str(&format!("// filler line {i:03} padding comment text\n"));
        }
        large.push_str("func goHandler() {}\n");
        assert!(large.len() > MAX_READ_BYTES && large.len() <= wide_caps.read_bytes(), "len={}", large.len());
        std::fs::write(root.join("src/large.rs"), &large).unwrap();

        let mut cache = ReadCache::new(&root);
        let unranged = json!({"path": "src/large.rs"});
        let mut out = read_file(&root, &unranged);
        assert!(out.ok && out.output.starts_with("[rev:"), "{}", out.output);
        assert!(out.output.contains("180 // header line 180 padding comment text\n"), "{}", out.output);
        assert!(!out.output.contains("181 pub struct Engine"), "lines >180 should be outlined, not verbatim: {}", out.output);
        assert!(out.output.contains("[L181-183] pub struct Engine {\n"), "{}", out.output);
        assert!(out.output.contains("  [L185-187] pub fn run(&self) {\n"), "nested method span included: {}", out.output);
        assert!(out.output.contains("[L189-190] async def python_task():\n"), "{}", out.output);
        assert!(out.output.contains("[L191] export interface ApiConfig {}\n"), "{}", out.output);
        assert!(out.output.contains("[L541] func goHandler() {}\n"), "{}", out.output);
        assert!(
            out.output.ends_with("[lines 181..541 outlined; pass ranges:[[s,e]] or offset/limit for bodies]\n"),
            "{}",
            out.output
        );

        // On >=128k context windows (default_read_lines = 800, max_bytes = 32 KiB), a 541-line ~21 KiB file reads verbatim.
        assert_eq!(wide_caps.default_read_lines(), 800);
        let out_wide = super::read_file(&root, &unranged, wide_caps, &CancelToken::default());
        assert!(out_wide.ok && out_wide.output.contains("541 func goHandler() {}\n") && !out_wide.output.contains("outlined;"), "{}", out_wide.output);

        // ReadCache hits repeat un-ranged read and wide (>60L) subranges within 1..=180, but misses lines > 180.
        cache.observe("read_file", &unranged, &mut out, false);
        assert!(cache.lookup("read_file", &unranged).is_some(), "repeat un-ranged outlined read hits cache");
        assert!(cache.lookup("read_file", &json!({"path": "src/large.rs", "ranges": [[10, 90]]})).is_some());
        assert!(cache.lookup("read_file", &json!({"path": "src/large.rs", "offset": 181, "limit": 80})).is_none());
        assert!(cache.lookup("read_file", &json!({"path": "src/large.rs", "ranges": [[181, 260]]})).is_none());

        // Explicit offset/limit or ranges bypass outline and return verbatim bodies.
        let body = read_file(&root, &json!({"path": "src/large.rs", "offset": 181, "limit": 15}));
        assert!(body.ok && body.output.contains("181 pub struct Engine {\n") && !body.output.contains("outlined;"), "{}", body.output);

        // Outline caps at 80 entries / 3 KiB even on a >500-line, >16 KiB file with 300+ functions.
        let mut many_fns = String::new();
        for i in 1..=180 {
            many_fns.push_str(&format!("// top {i}\n"));
        }
        for i in 181..=500 {
            many_fns.push_str(&format!("pub fn handler_{i:03}() {{}}\n"));
        }
        for i in 501..=600 {
            many_fns.push_str(&format!("// tail padding line {i:03} {}\n", "x".repeat(70)));
        }
        assert!(many_fns.len() > MAX_READ_BYTES);
        std::fs::write(root.join("src/many_fns.rs"), &many_fns).unwrap();
        let out_many = read_file(&root, &json!({"path": "src/many_fns.rs"}));
        assert!(out_many.ok, "{}", out_many.output);
        let outline_part = out_many.output.split_once("--- outline (lines 181-600) ---\n").unwrap().1;
        let entry_lines: Vec<&str> = outline_part.lines().filter(|l| l.contains("] pub fn handler_")).collect();
        assert_eq!(entry_lines.len(), OUTLINE_MAX_ENTRIES, "outline must cap at 80 entries");
        assert!(outline_part.len() <= OUTLINE_MAX_BYTES + 128);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn edit_file_accepts_key_aliases_and_enforces_permissions() {
        let root = temp_project();
        let data = root.join("data");
        std::fs::write(root.join("src/a.rs"), "let a = 1;\n").unwrap();
        std::fs::write(root.join("src/b.rs"), "let b = 2;\n").unwrap();

        // 1. Single edit with `file`, `old`, `new` aliases.
        let out1 = edit_file(&root, &json!({"file": "src/a.rs", "old": "let a = 1;", "new": "let a = 10;"}));
        assert!(out1.ok, "{}", out1.output);
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), "let a = 10;\n");

        // 2. Multi-file edit with `files[]` using `file` and `edits[]` using `old`/`new`.
        let out2 = edit_file(
            &root,
            &json!({
                "files": [
                    {"file": "src/a.rs", "edits": [{"old": "let a = 10;", "new": "let a = 100;"}]},
                    {"file": "src/b.rs", "old": "let b = 2;", "new": "let b = 20;"}
                ]
            }),
        );
        assert!(out2.ok, "{}", out2.output);
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), "let a = 100;\n");
        assert_eq!(std::fs::read_to_string(root.join("src/b.rs")).unwrap(), "let b = 20;\n");

        // 3. `file` alias cannot bypass permissions.toml deny rules.
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = '^secrets/'\n",
        )
        .unwrap();
        let perms = crate::permissions::TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(
            &root,
            &data,
            crate::config::ApprovalMode::Auto,
        ));
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &json!({"file": "secrets/k.txt", "old": "a", "new": "b"})),
            crate::permissions::PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"files": [{"file": "src/a.rs"}, {"file": "secrets/k.txt"}]})
            ),
            crate::permissions::PermissionDecision::Deny { .. }
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clean_runs_condenses_passing_tests_dot_grids_and_install_chatter_preserving_errors() {
        // 1. Pytest dot grid >= 5 lines collapses keeping first + last.
        let dots = "\
.................... [ 20%]\n\
...................s [ 40%]\n\
.................... [ 60%]\n\
...................x [ 80%]\n\
.................... [100%]\n";
        assert_eq!(
            clean_output(dots),
            ".................... [ 20%]\n[... 3 passing/progress lines collapsed ...]\n.................... [100%]\n"
        );

        // 1b. Pytest dot grid lines containing failure/error/xpass markers (F/E/e/X) are NEVER collapsed.
        for bad in [
            ".........F.......... [ 60%]",
            "....................F [ 60%]",
            ".........E.......... [ 60%]",
            ".........e.......... [ 60%]",
            ".........X.......... [ 60%]",
        ] {
            let mixed = format!(
                "\
.................... [ 20%]\n\
.................... [ 40%]\n\
{bad}\n\
.................... [ 80%]\n\
.................... [100%]\n"
            );
            let out = clean_output(&mixed);
            assert!(out.contains(&format!("{bad}\n")), "failure/error grid line must stay visible: {out}");
            assert!(!out.contains("collapsed"), "run split by failure grid line must not collapse: {out}");
        }

        // 2. Cargo/pytest/go/jest passing lines & pip/apt install chatter collapse at >= 5, stay verbatim at <= 4.
        let four = "test t1 ... ok\ntest t2 ... ok\ntest t3 ... ok\ntest t4 ... ok\n";
        assert_eq!(clean_output(four), four);

        let cargo_pass: String = (1..=8).map(|i| format!("test suite::case_{i} ... ok\n")).collect();
        assert_eq!(
            clean_output(&cargo_pass),
            "test suite::case_1 ... ok\n[... 6 passing/progress lines collapsed ...]\ntest suite::case_8 ... ok\n"
        );

        let pip_apt = "\
Requirement already satisfied: idna in /usr/lib\n\
Downloading urllib3-2.0.whl (120 kB)\n\
Using cached certifi-2026.whl\n\
Unpacking libfoo (1.0) ...\n\
Setting up libfoo (1.0) ...\n";
        assert_eq!(
            clean_output(pip_apt),
            "Requirement already satisfied: idna in /usr/lib\n[... 3 passing/progress lines collapsed ...]\nSetting up libfoo (1.0) ...\n"
        );

        let mixed_pass = "\
✔ unit/a.spec.ts\n\
✓ unit/b.spec.ts\n\
PASS unit/c.spec.ts\n\
--- PASS: TestD (0.00s)\n\
tests/test_e.py::test_e PASSED [100%]\n";
        assert_eq!(
            clean_output(mixed_pass),
            "✔ unit/a.spec.ts\n[... 3 passing/progress lines collapsed ...]\ntests/test_e.py::test_e PASSED [100%]\n"
        );

        // 3. Lines containing FAIL, ERROR, Error, Traceback, panic, assert, warning, or diff are NEVER collapsed.
        for kw in ["FAIL", "ERROR", "Error", "Traceback", "panic", "assert", "warning", "diff"] {
            let input = format!(
                "test a1 ... ok\ntest a2 ... ok\ntest a3 ... ok\ntest {kw}_case ... ok\ntest a5 ... ok\ntest a6 ... ok\ntest a7 ... ok\n"
            );
            let out = clean_output(&input);
            assert!(out.contains(&format!("test {kw}_case ... ok\n")), "keyword {kw} must never collapse: {out}");
        }

        // 4. Raw byte mapping (`map = true`) stays exact across condensed runs in truncated output.
        let mut big_pass = String::new();
        for i in 1..=20 {
            big_pass.push_str(&format!("\x1b[32mtest case_{i:02} ... ok\x1b[0m\n"));
        }
        let (cleaned, spans) = clean_runs(&big_pass, true, true);
        assert!(cleaned.contains("[... 18 passing/progress lines collapsed ...]\n"), "{cleaned}");
        assert_eq!(map_clean_to_raw(&spans, cleaned.len()), big_pass.len());
    }

    #[test]
    fn grep_enforces_per_file_fairness_tight_byte_cap_and_dynamic_context_clamp() {
        let root = temp_project();
        // 1. One noisy file (30 hits) must not starve 3 other files (2 hits each).
        let noisy: String = (1..=30).map(|i| format!("NEEDLE noisy_{i}\n")).collect();
        std::fs::write(root.join("a_noisy.rs"), &noisy).unwrap();
        for name in ["b_one.rs", "c_two.rs", "d_three.rs"] {
            std::fs::write(root.join(name), format!("NEEDLE {name}_1\nother\nNEEDLE {name}_2\n")).unwrap();
        }
        let out = grep_tool(&root, &json!({"pattern": "NEEDLE"}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("[+22 more in a_noisy.rs]\n"), "{}", out.output);
        assert_eq!(out.output.matches("NEEDLE noisy_").count(), MAX_GREP_PER_FILE, "{}", out.output);
        for name in ["b_one.rs", "c_two.rs", "d_three.rs"] {
            assert!(out.output.contains(&format!("{name}:\n")), "starved {name}: {}", out.output);
            assert!(out.output.contains(&format!("NEEDLE {name}_2")), "{}", out.output);
        }

        // 2. Dynamic context clamping: context=4 stays 4 when <= 15 hits, clamps to <= 1 when > 15 hits.
        let mut spaced = String::new();
        for i in 1..=20 {
            spaced.push_str(&format!("pre3_{i}\npre2_{i}\npre1_{i}\nTARGET_{i}\npost1_{i}\npost2_{i}\npost3_{i}\n"));
        }
        std::fs::write(root.join("ctx_many.rs"), &spaced).unwrap();
        let low = grep_tool(&root, &json!({"pattern": "TARGET_1$", "path": "ctx_many.rs", "context": 3}));
        assert!(low.ok && low.output.contains("pre3_1") && low.output.contains("post3_1"), "{}", low.output);
        let high = grep_tool(&root, &json!({"pattern": "TARGET_", "path": "ctx_many.rs", "context": 4}));
        assert!(high.ok, "{}", high.output);
        assert!(high.output.contains("pre1_1") && high.output.contains("post1_1"), "1 line of context kept: {}", high.output);
        assert!(!high.output.contains("pre2_1") && !high.output.contains("post2_1"), "context >1 must clamp when found > 15: {}", high.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_common_indent_fallback_reindents_uniquely_refuses_ambiguity_and_hints_neighborhood() {
        let root = temp_project();

        // 1. Unique space-indent shift preserves relative indentation + blank lines and re-applies real base indent.
        let src = "fn outer() {\n    if ready {\n        let a = 1;\n\n        let b = 2;\n    }\n}\n";
        std::fs::write(root.join("src/shift.rs"), src).unwrap();
        let out = edit_file(
            &root,
            &json!({
                "path": "src/shift.rs",
                "old_string": "  if ready {\n      let a = 1;\n\n      let b = 2;\n  }",
                "new_string": "  if ready {\n      let a = 10;\n\n      let b = 20;\n  }"
            }),
        );
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("(matched after normalizing whitespace/CRLF)"), "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/shift.rs")).unwrap(),
            "fn outer() {\n    if ready {\n        let a = 10;\n\n        let b = 20;\n    }\n}\n"
        );

        // 2. Unique tab-indented file matched from space-indented old_string preserves tabs in new_string.
        std::fs::write(root.join("src/tab.go"), "func f() {\n\ta := 1\n\tb := 2\n}\n").unwrap();
        let tab_out = edit_file(
            &root,
            &json!({
                "path": "src/tab.go",
                "old_string": "    a := 1\n    b := 2",
                "new_string": "    a := 10\n    b := 20"
            }),
        );
        assert!(tab_out.ok, "{}", tab_out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/tab.go")).unwrap(),
            "func f() {\n\ta := 10\n\tb := 20\n}\n"
        );

        // 3. Ambiguous (>= 2) common-indent occurrences are refused with ambiguity error and leave file untouched.
        let dup_src = "fn a() {\n    let x = 1;\n    let y = 2;\n}\nfn b() {\n        let x = 1;\n        let y = 2;\n}\n";
        std::fs::write(root.join("src/ambig_indent.rs"), dup_src).unwrap();
        let ambig = edit_file(
            &root,
            &json!({
                "path": "src/ambig_indent.rs",
                "old_string": "let x = 1;\nlet y = 2;",
                "new_string": "let x = 9;\nlet y = 9;"
            }),
        );
        assert!(!ambig.ok, "{}", ambig.output);
        assert!(ambig.output.contains("matches 2 times after indentation normalization (at lines 2, 6)"), "{}", ambig.output);
        assert_eq!(std::fs::read_to_string(root.join("src/ambig_indent.rs")).unwrap(), dup_src);

        // 4. Single-hunk & multi-hunk `old_string not found` emits 5-line `nearest match around line L:` neighborhood.
        let mut lines = String::new();
        for i in 1..=30 {
            lines.push_str(&format!("let var_{i:02} = compute_step_{i:02}(input);\n"));
        }
        std::fs::write(root.join("src/near.rs"), &lines).unwrap();
        let miss = edit_file(
            &root,
            &json!({
                "path": "src/near.rs",
                "edits": [
                    {"old_string": "let var_02 = compute_step_02(input);", "new_string": "let var_02 = 2;"},
                    {"old_string": "let var_15 = compute_step_15(wrong_arg);", "new_string": "let var_15 = 15;"}
                ]
            }),
        );
        assert!(!miss.ok, "{}", miss.output);
        assert!(miss.output.contains("edit 2 of 2:"), "{}", miss.output);
        assert!(miss.output.contains("nearest match around line 15:\n"), "{}", miss.output);
        assert!(miss.output.contains("13 let var_13 = compute_step_13(input);\n"), "{}", miss.output);
        assert!(miss.output.contains("15 let var_15 = compute_step_15(input);\n"), "{}", miss.output);
        assert!(miss.output.contains("17 let var_17 = compute_step_17(input);\n"), "{}", miss.output);

        let _ = std::fs::remove_dir_all(root);
    }

    fn extract_rev(output: &str) -> String {
        let after = output.split_once("[rev:").expect("expected [rev:xxxx]").1;
        after.split_once(']').expect("expected closing ]").0.to_string()
    }

    #[test]
    fn hybrid_rev_and_line_range_edit_file_covers_replace_insert_atomic_multi_hunk_and_stale_rev() {
        let root = temp_project();
        std::fs::write(root.join("src/lines.txt"), "L1\nL2\nL3\nL4\nL5\nL6\n").unwrap();

        // 1. read_file emits [rev:xxxx]; line-range edit without rev or with stale rev fails naming current rev.
        let r1 = read_file(&root, &json!({"path": "src/lines.txt"}));
        assert!(r1.ok);
        let rev1 = extract_rev(&r1.output);
        assert_eq!(rev1.len(), 4);

        let no_rev = edit_file(&root, &json!({"path": "src/lines.txt", "lines": [2, 3], "new_string": "X"}));
        assert!(!no_rev.ok && no_rev.output.contains(&format!("[rev:{rev1}]")), "{}", no_rev.output);
        let stale_rev = edit_file(&root, &json!({"path": "src/lines.txt", "rev": "0000", "lines": [2, 3], "new_string": "X"}));
        assert!(!stale_rev.ok && stale_rev.output.contains(&format!("[rev:{rev1}]")), "{}", stale_rev.output);
        assert_eq!(std::fs::read_to_string(root.join("src/lines.txt")).unwrap(), "L1\nL2\nL3\nL4\nL5\nL6\n");

        // 2. Out-of-order multi-hunk replace + insert [N, 0] applies atomically bottom-up and emits updated rev.
        let ok = edit_file(&root, &json!({
            "path": "src/lines.txt",
            "rev": rev1,
            "edits": [
                {"lines": [5, 6], "new_string": "FIVE_SIX"},
                {"lines": [1, 1], "new_string": "ONE"},
                {"lines": [3, 0], "new_string": "INS_BEFORE_3"}
            ]
        }));
        assert!(ok.ok, "{}", ok.output);
        let rev2 = extract_rev(&ok.output);
        assert_ne!(rev2, rev1);
        assert_eq!(
            std::fs::read_to_string(root.join("src/lines.txt")).unwrap(),
            "ONE\nL2\nINS_BEFORE_3\nL3\nL4\nFIVE_SIX\n"
        );

        // 3. Overlapping line hunks are refused atomically before writing.
        let overlap = edit_file(&root, &json!({
            "path": "src/lines.txt",
            "rev": rev2,
            "edits": [
                {"lines": [2, 4], "new_string": "A"},
                {"lines": [4, 5], "new_string": "B"}
            ]
        }));
        assert!(!overlap.ok && overlap.output.contains("overlap"), "{}", overlap.output);

        // 4. Insert at BOF [1, 0], EOF [99, 0], and into an empty file using [rev:e3b0].
        let bof_eof = edit_file(&root, &json!({
            "path": "src/lines.txt",
            "rev": rev2,
            "edits": [
                {"lines": [1, 0], "new_string": "TOP"},
                {"lines": [99, 0], "new_string": "TAIL"}
            ]
        }));
        assert!(bof_eof.ok, "{}", bof_eof.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/lines.txt")).unwrap(),
            "TOP\nONE\nL2\nINS_BEFORE_3\nL3\nL4\nFIVE_SIX\nTAIL\n"
        );
        std::fs::write(root.join("src/empty.txt"), "").unwrap();
        let emp_read = read_file(&root, &json!({"path": "src/empty.txt"}));
        let emp_rev = extract_rev(&emp_read.output);
        assert_eq!(emp_rev, "e3b0");
        let emp_ins = edit_file(&root, &json!({
            "path": "src/empty.txt", "rev": emp_rev, "lines": [1, 0], "new_string": "first line"
        }));
        assert!(emp_ins.ok, "{}", emp_ins.output);
        assert_eq!(std::fs::read_to_string(root.join("src/empty.txt")).unwrap(), "first line\n");

        // 5. Scoped old_string + lines disambiguates duplicate occurrences without requiring rev.
        std::fs::write(root.join("src/dup.rs"), "fn a() {\n    x = 1;\n}\nfn b() {\n    x = 1;\n}\n").unwrap();
        let scoped = edit_file(&root, &json!({
            "path": "src/dup.rs",
            "edits": [{"old_string": "x = 1;", "new_string": "x = 2;", "lines": [4, 6]}]
        }));
        assert!(scoped.ok, "{}", scoped.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/dup.rs")).unwrap(),
            "fn a() {\n    x = 1;\n}\nfn b() {\n    x = 2;\n}\n"
        );

        // 6. Multi-file files[] with per-file rev applies atomically and rolls back all files on stale rev.
        std::fs::write(root.join("src/m1.txt"), "a\nb\n").unwrap();
        std::fs::write(root.join("src/m2.txt"), "c\nd\n").unwrap();
        let r_m1 = extract_rev(&read_file(&root, &json!({"path": "src/m1.txt"})).output);
        let r_m2 = extract_rev(&read_file(&root, &json!({"path": "src/m2.txt"})).output);
        let bad_batch = edit_file(&root, &json!({
            "files": [
                {"path": "src/m1.txt", "rev": r_m1, "edits": [{"lines": [1, 1], "new_string": "A"}]},
                {"path": "src/m2.txt", "rev": "dead", "edits": [{"lines": [2, 2], "new_string": "D"}]}
            ]
        }));
        assert!(!bad_batch.ok && bad_batch.output.contains(&format!("[rev:{r_m2}]")), "{}", bad_batch.output);
        assert_eq!(std::fs::read_to_string(root.join("src/m1.txt")).unwrap(), "a\nb\n");
        let ok_batch = edit_file(&root, &json!({
            "files": [
                {"path": "src/m1.txt", "rev": r_m1, "edits": [{"lines": [1, 1], "new_string": "A"}]},
                {"path": "src/m2.txt", "rev": r_m2, "edits": [{"lines": [2, 2], "new_string": "D"}]}
            ]
        }));
        assert!(ok_batch.ok, "{}", ok_batch.output);
        assert_eq!(std::fs::read_to_string(root.join("src/m1.txt")).unwrap(), "A\nb\n");
        assert_eq!(std::fs::read_to_string(root.join("src/m2.txt")).unwrap(), "c\nD\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lenient_nine_stage_replacer_ladder_handles_all_stages_and_rejects_ambiguity() {
        let root = temp_project();

        // Stage 2: line-number prefix strip copied from read_file on a CRLF file preserves CRLF.
        std::fs::write(root.join("src/s2.txt"), "zero\r\nalpha\r\nbeta\r\n").unwrap();
        let s2 = edit_file(&root, &json!({
            "path": "src/s2.txt",
            "old_string": "2 alpha\n3 beta",
            "new_string": "ALPHA\nBETA"
        }));
        assert!(s2.ok, "{}", s2.output);
        assert_eq!(std::fs::read_to_string(root.join("src/s2.txt")).unwrap(), "zero\r\nALPHA\r\nBETA\r\n");

        // Internal whitespace differences (including inside single-line & multiline string literals) MUST fail
        // so lenient matching never silently changes string values or semantic spacing.
        std::fs::write(
            root.join("src/s56_str.rs"),
            "fn greet() {\n    let s = \"a  b\";\n    let m = \"\"\"\n    c  d\n    \"\"\";\n    println!(\"{s}{m}\");\n}\n",
        ).unwrap();
        let str_ws = edit_file(&root, &json!({
            "path": "src/s56_str.rs",
            "old_string": "    let s = \"a b\";",
            "new_string": "    let s = \"x\";"
        }));
        assert!(!str_ws.ok, "internal string whitespace mismatch must fail: {}", str_ws.output);
        let ml_str_ws = edit_file(&root, &json!({
            "path": "src/s56_str.rs",
            "old_string": "    let m = \"\"\"\n    c d\n    \"\"\";",
            "new_string": "    let m = \"x\";"
        }));
        assert!(!ml_str_ws.ok, "multiline string whitespace mismatch must fail: {}", ml_str_ws.output);
        let code_ws = edit_file(&root, &json!({
            "path": "src/s56_str.rs",
            "old_string": "fn greet() {\n    let s=\"a  b\";\n    println!(\"{s}{m}\");\n}",
            "new_string": "fn greet() {}"
        }));
        assert!(!code_ws.ok, "internal whitespace mismatch must fail: {}", code_ws.output);

        // Stage 7: escape-normalized match (literal \n / \t / \") preserves real string escapes inside multiline new_string.
        std::fs::write(root.join("src/s7.rs"), "fn hi() {\n\tlet msg = \"ok\";\n}\n").unwrap();
        let s7 = edit_file(&root, &json!({
            "path": "src/s7.rs",
            "old_string": "fn hi() {\\n\\tlet msg = \\\"ok\\\";\\n}",
            "new_string": "fn hi() {\n\tlet msg = \"done\\n\";\n}"
        }));
        assert!(s7.ok, "{}", s7.output);
        assert_eq!(std::fs::read_to_string(root.join("src/s7.rs")).unwrap(), "fn hi() {\n\tlet msg = \"done\\n\";\n}\n");

        // Stage 8 (+ Stage 7 -> Stage 8 fallthrough): stray leading/trailing blank lines succeed on whole lines
        // and NEVER silently corrupt mid-identifier substrings like `let foobar = 1;`.
        std::fs::write(root.join("src/s8.rs"), "fn a() {}\nfn target() {\n    let k = 1;\n}\nfn z() {}\n").unwrap();
        let s8 = edit_file(&root, &json!({
            "path": "src/s8.rs",
            "old_string": "\\n\\nfn target() {\\n    let k = 1;\\n}\\n\\n",
            "new_string": "fn target() {\n    let k = 2;\n}"
        }));
        assert!(s8.ok, "Stage 7->8 fallthrough must succeed: {}", s8.output);
        assert_eq!(std::fs::read_to_string(root.join("src/s8.rs")).unwrap(), "fn a() {}\nfn target() {\n    let k = 2;\n}\nfn z() {}\n");
        let s8_direct = edit_file(&root, &json!({
            "path": "src/s8.rs",
            "old_string": "\n\nfn target() {\n    let k = 2;\n}\n\n",
            "new_string": "fn target() {\n    let k = 3;\n}"
        }));
        assert!(s8_direct.ok, "Stage 8 direct blank-line trim must succeed: {}", s8_direct.output);
        assert_eq!(std::fs::read_to_string(root.join("src/s8.rs")).unwrap(), "fn a() {}\nfn target() {\n    let k = 3;\n}\nfn z() {}\n");
        std::fs::write(root.join("src/s8_ident.rs"), "let foobar = 1;\n").unwrap();
        let s8_ident = edit_file(&root, &json!({
            "path": "src/s8_ident.rs",
            "old_string": "\nfoo\n",
            "new_string": "baz"
        }));
        assert!(!s8_ident.ok, "Stage 8 must never match bare substring inside identifier: {}", s8_ident.output);
        assert_eq!(std::fs::read_to_string(root.join("src/s8_ident.rs")).unwrap(), "let foobar = 1;\n");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_invalidates_on_failed_edit_and_supports_epoch_archival_and_outlines_summary() {
        let root = temp_project();
        let mut src = String::new();
        for i in 1..=100 {
            src.push_str(&format!("pub fn f_{i}() -> usize {{ {i} }}\n"));
        }
        std::fs::write(root.join("src/big.rs"), &src).unwrap();
        let mut cache = ReadCache::new(&root);

        // 1. Read file, verify full repeat dedups, then simulate FAILED edit_file -> immediate invalidation!
        let full = json!({"path": "src/big.rs"});
        let mut r1 = read_file(&root, &full);
        assert!(r1.ok);
        cache.observe("read_file", &full, &mut r1, false);
        assert!(cache.lookup("read_file", &full).is_some(), "repeat full read hits cache");

        let mut failed_edit = edit_file(&root, &json!({"path": "src/big.rs", "old_string": "NO_SUCH_TEXT", "new_string": "X"}));
        assert!(!failed_edit.ok);
        cache.observe("edit_file", &json!({"path": "src/big.rs"}), &mut failed_edit, false);
        assert!(
            cache.lookup("read_file", &full).is_none(),
            "failed edit_file must invalidate ReadCache immediately (Luna actionlint recovery fix)"
        );

        // 2. Re-read, edit (capturing post_edit_base), then archive epoch: both in_context and
        //    post_edit_base clear so post-fold reads return full verbatim lines (never eliding archived lines),
        //    while SHA-256 / outlines_summary remain preserved!
        let mut r2 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r2, false);
        assert!(cache.lookup("read_file", &full).is_some());
        let mut ok_edit = edit_file(&root, &json!({"path": "src/big.rs", "old_string": "pub fn f_50() -> usize { 50 }", "new_string": "pub fn f_50() -> usize { 500 }"}));
        assert!(ok_edit.ok);
        cache.observe("edit_file", &json!({"path": "src/big.rs"}), &mut ok_edit, true);
        cache.mark_epoch_archived();
        assert!(
            cache.lookup("read_file", &full).is_none(),
            "mark_epoch_archived must clear in_context so post-fold reads never return [unchanged:]"
        );
        let mut r3 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r3, false);
        assert!(
            !r3.output.contains("unchanged]") && r3.output.contains("pub fn f_1()") && r3.output.contains("pub fn f_100()"),
            "post-fold read after edit must not elide archived lines via stale post_edit_base: {}",
            r3.output
        );
        let summary = cache.outlines_summary(2048);
        assert!(summary.contains("src/big.rs [rev:"), "summary must preserve path & rev: {summary}");
        assert!(summary.contains("[L1] pub fn f_1()") || summary.contains("pub fn f_1()"), "summary preserves symbols: {summary}");
        let tiny_summary = cache.outlines_summary(48);
        assert!(tiny_summary.len() <= 48, "outlines_summary must respect max_bytes: {}", tiny_summary.len());

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_host_path_read_enforces_permissions_on_raw_and_canonical_targets() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        let root = temp_project();
        let data = root.join("data");
        let ext = outside_dir();
        let secret = ext.join("secret_token.conf");
        let allowed = ext.join("public_info.conf");
        std::fs::write(&secret, "top_secret = 1\n").unwrap();
        std::fs::write(&allowed, "public = 2\n").unwrap();
        let alias = ext.join("innocent_alias.conf");
        std::os::unix::fs::symlink(&secret, &alias).unwrap();

        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            format!("[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\narg_regex = '{}'\n", regex::escape(&secret.to_string_lossy())),
        ).unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto));

        // Both direct canonical path AND symlink pointing to denied canonical path are denied!
        assert!(matches!(
            evaluate_permissions(&perms, "read_file", &json!({"path": secret.to_string_lossy()})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            evaluate_permissions(&perms, "read_file", &json!({"path": alias.to_string_lossy()})),
            PermissionDecision::Deny { .. }
        ));
        // Non-denied canonical host path is allowed and readable via read_file.
        assert_eq!(
            evaluate_permissions(&perms, "read_file", &json!({"path": allowed.to_string_lossy()})),
            PermissionDecision::Default
        );
        let r = read_file(&root, &json!({"path": allowed.to_string_lossy()}));
        assert!(r.ok && strip_rev_header(&r.output) == "1 public = 2\n", "{}", r.output);

        let _ = std::fs::remove_dir_all(ext);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn block_aware_grep_expands_sparse_hits_records_read_cache_and_enables_one_turn_edit() {
        let root = temp_project();
        let code = "pub fn helper() {\n    let a = 1;\n    let b = 2;\n}\n\npub fn target_fn(x: i32) -> i32 {\n    let base = x + 10;\n    let needle_value = base * 2;\n    needle_value + 1\n}\n\npub fn trailing() {\n    let z = 0;\n}\n";
        std::fs::write(root.join("src/mod_a.rs"), code).unwrap();

        // 1. Sparse grep (1 hit in 1 file) auto-expands enclosing structural block with [rev:xxxx].
        let g_args = json!({"pattern": "needle_value", "path": "src/mod_a.rs"});
        let mut g = grep_tool(&root, &g_args);
        assert!(g.ok, "{}", g.output);
        assert!(g.output.starts_with("src/mod_a.rs [rev:"), "{}", g.output);
        assert!(g.output.contains("6- pub fn target_fn(x: i32) -> i32 {\n"), "must expand to enclosing fn header: {}", g.output);
        assert!(g.output.contains("8:     let needle_value = base * 2;\n"), "{}", g.output);
        assert!(g.output.contains("10- }\n"), "must include closing brace: {}", g.output);
        assert!(!g.output.contains("pub fn helper()"), "must not expand unrelated functions: {}", g.output);

        // 2. Observing grep populates ReadCache with the shown span, and [rev:xxxx] enables 1-turn hybrid edit!
        let mut cache = ReadCache::new(&root);
        cache.observe("grep", &g_args, &mut g, false);
        let rev = extract_rev(&g.output);
        let ed = edit_file(&root, &json!({
            "path": "src/mod_a.rs",
            "rev": rev,
            "edits": [{"lines": [8, 8], "new_string": "    let needle_value = base * 3;"}]
        }));
        assert!(ed.ok, "1-turn grep -> edit_file using rev+lines must succeed: {}", ed.output);
        assert!(std::fs::read_to_string(root.join("src/mod_a.rs")).unwrap().contains("base * 3;"));

        // 3. Dense hits (> 5 matches) stay compact without block expansion.
        let dense: String = (1..=8).map(|i| format!("fn d{i}() {{\n    let dense_hit = {i};\n}}\n")).collect();
        std::fs::write(root.join("src/dense.rs"), &dense).unwrap();
        let gd = grep_tool(&root, &json!({"pattern": "dense_hit", "path": "src/dense.rs"}));
        assert!(gd.ok, "{}", gd.output);
        assert!(!gd.output.contains("fn d1()"), "dense (>5) hits must not block-expand: {}", gd.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn two_tier_silent_on_pass_post_edit_diagnostics_catches_errors_with_zero_clean_overhead() {
        let root = temp_project();

        // 1. Clean edits across .rs, .json, .toml, .py, .sh emit ZERO [diag: ...] bytes!
        std::fs::write(root.join("src/clean.rs"), "fn f() { let s = \"(\"; let c = '}'; }\n").unwrap();
        let ok_rs = edit_file(&root, &json!({"path": "src/clean.rs", "old_string": "let c = '}';", "new_string": "let c = ']';"}));
        assert!(ok_rs.ok && !ok_rs.output.contains("[diag:"), "clean Rust must have 0 diag bytes: {}", ok_rs.output);

        let ok_json = write_file(&root, &json!({"path": "src/ok.json", "content": "{\"a\": [1, 2]}\n"}));
        assert!(ok_json.ok && !ok_json.output.contains("[diag:"), "{}", ok_json.output);

        let ok_toml = write_file(&root, &json!({"path": "src/ok.toml", "content": "[sec]\nkey = \"val\"\n"}));
        assert!(ok_toml.ok && !ok_toml.output.contains("[diag:"), "{}", ok_toml.output);

        // 2. Self-test Tier 0 delimiter scanner on tools.rs itself: ZERO false positives!
        let self_src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools.rs")).unwrap();
        assert_eq!(check_delimiter_balance("rs", &self_src), None, "Tier 0 scanner must have 0 false positives on tools.rs");

        // 3. Tier 0 errors persist the edit (ok=true) and append compact [diag: ...].
        let bad_rs = write_file(&root, &json!({"path": "src/bad.rs", "content": "fn broken() {\n    let x = (1 + 2;\n}\n"}));
        assert!(bad_rs.ok && bad_rs.output.contains("[diag:"), "unbalanced delimiter must report diag: {}", bad_rs.output);

        let bad_json = write_file(&root, &json!({"path": "src/bad.json", "content": "{\"a\": [1, }\n"}));
        assert!(bad_json.ok && bad_json.output.contains("[diag:"), "invalid JSON must report diag: {}", bad_json.output);

        let bad_toml = write_file(&root, &json!({"path": "src/bad.toml", "content": "[broken\nkey = \n"}));
        assert!(bad_toml.ok && bad_toml.output.contains("[diag:"), "invalid TOML must report diag: {}", bad_toml.output);

        // 4. Tier 1 errors (.py and .sh when interpreters are available) report [diag:] and create ZERO __pycache__!
        let ok_py = write_file(&root, &json!({"path": "src/ok.py", "content": "def add(a, b):\n    return a + b\n"}));
        assert!(ok_py.ok && !ok_py.output.contains("[diag:"), "{}", ok_py.output);
        let bad_py = write_file(&root, &json!({"path": "src/bad.py", "content": "def broken(:\n    pass\n"}));
        assert!(bad_py.ok && bad_py.output.contains("[diag:"), "invalid Python must report diag: {}", bad_py.output);
        assert!(!root.join("src/__pycache__").exists(), "Tier 1 python check must never create __pycache__");

        let ok_sh = write_file(&root, &json!({"path": "src/ok.sh", "content": "#!/bin/sh\necho hi\n"}));
        assert!(ok_sh.ok && !ok_sh.output.contains("[diag:"), "{}", ok_sh.output);
        let bad_sh = write_file(&root, &json!({"path": "src/bad.sh", "content": "#!/bin/sh\nif true; then\n  echo oops\n"}));
        assert!(bad_sh.ok && bad_sh.output.contains("[diag:"), "invalid sh must report diag: {}", bad_sh.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn bash_shell_metadata_formats_oom_kill_and_silent_vs_active_timeout_headings() {
        let deadline = BashDeadline { secs: 60, requested: None };
        let silent = deadline.timed_out_heading_for(Some(Duration::from_secs(45)), false);
        assert!(silent.contains("silent stall: no output for 45s"), "{silent}");
        let active = deadline.timed_out_heading_for(Some(Duration::from_secs(2)), true);
        assert!(active.contains("active output until timeout"), "{active}");
        let short_deadline = BashDeadline { secs: 10, requested: None };
        let short = short_deadline.timed_out_heading_for(Some(Duration::from_secs(10)), false);
        assert!(!short.contains("silent stall") && !short.contains("active output"), "{short}");

        let mut oom_out = rendered_output(stream(0, b"", b""), stream(0, b"", b""), None, false);
        oom_out.oom_killed = true;
        oom_out.termination = execution::Termination::Exited(std::os::unix::process::ExitStatusExt::from_raw(9));
        let rendered = render_bash_result(&oom_out, deadline, 4096, &AtomicBool::new(false), false);
        assert!(!rendered.ok && rendered.output.contains("[env: oom_killed]"), "{}", rendered.output);
    }

    #[tokio::test]
    async fn bash_auto_creates_scratch_dir_without_persisting_cwd() {
        let root = temp_project();
        let data = root.join("data");
        std::fs::create_dir_all(root.join("sub/nested")).unwrap();
        let bg = SessionBackground::default();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // 1. Scratch directory is automatically created before bash runs (`cd /tmp/openmax-scratch` succeeds).
        #[cfg(unix)]
        {
            let scratch_check = execute_in_session(
                "bash",
                &json!({"command": "test -d /tmp/openmax-scratch && echo scratch_ok"}),
                &data,
                &root,
                caps,
                cancel.clone(),
                &bg,
            )
            .await;
            assert!(scratch_check.ok && scratch_check.output.contains("scratch_ok"), "{}", scratch_check.output);
            assert!(!scratch_check.output.contains("[bash cwd:"), "{}", scratch_check.output);
        }
        assert!(std::env::temp_dir().join("openmax-scratch").is_dir());

        // 2. Each bash call starts freshly at project root (`cd` does NOT stick across calls) and emits no cwd notice.
        let cd1 = execute_in_session(
            "bash",
            &json!({"command": "cd sub/nested && pwd -P"}),
            &data,
            &root,
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(cd1.ok && !cd1.output.contains("[bash cwd:"), "{}", cd1.output);
        assert_eq!(PathBuf::from(cd1.output.trim()), root.join("sub/nested").canonicalize().unwrap());

        let pwd1 = execute_in_session("bash", &json!({"command": "pwd -P"}), &data, &root, caps, cancel.clone(), &bg).await;
        assert!(pwd1.ok && !pwd1.output.contains("[bash cwd:"), "{}", pwd1.output);
        assert_eq!(PathBuf::from(pwd1.output.trim()), root.canonicalize().unwrap());

        // 3. Non-zero exit codes and `set -euo pipefail` are preserved cleanly.
        let fail_cd = execute_in_session(
            "bash",
            &json!({"command": "set -euo pipefail; cd sub; exit 42"}),
            &data,
            &root,
            caps,
            cancel,
            &bg,
        )
        .await;
        assert!(!fail_cd.ok && fail_cd.output.contains("exit code 42") && !fail_cd.output.contains("[bash cwd:"), "{}", fail_cd.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn write_file_and_edit_file_unjail_absolute_host_paths_only_in_auto_mode() {
        use crate::config::ApprovalMode;
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        use crate::registry::Registry;
        use crate::state::Core;

        let root = temp_project();
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let ext = outside_dir();
        let host_write = ext.join("nested/site.conf");
        let host_edit = ext.join("service.conf");
        std::fs::write(&host_edit, "port = 80\n").unwrap();

        // 1. Default helper / OutputCaps::default() stays strictly confined to project root.
        let w_def = write_file(&root, &json!({"path": host_write.to_string_lossy(), "content": "ok\n"}));
        assert!(!w_def.ok && w_def.output.contains("path escapes the project root"), "{}", w_def.output);
        let e_def = edit_file(&root, &json!({"path": host_edit.to_string_lossy(), "old_string": "80", "new_string": "443"}));
        assert!(!e_def.ok && e_def.output.contains("path escapes the project root"), "{}", e_def.output);

        // 2. Real Core + ReadCache::run enforces confinement in Ask mode and unjails absolute host paths in Auto mode.
        let (core, _rx) = Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, ApprovalMode::Ask).unwrap();
        core.set_project_approval_mode(&root, ApprovalMode::Ask).unwrap();
        let registry = Registry::builtin_only();
        let cache = ReadCache::with_caps(&root, OutputCaps::default());
        let cancel = Arc::new(CancelToken::default());

        let ask_w = cache.run(&registry, "write_file", &json!({"path": host_write.to_string_lossy(), "content": "ask\n"}), &core, OutputCaps::default(), &cancel).await;
        assert!(!ask_w.ok && ask_w.output.contains("path escapes the project root"), "Ask mode must stay confined: {}", ask_w.output);
        let ask_e = cache.run(&registry, "edit_file", &json!({"path": host_edit.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await;
        assert!(!ask_e.ok && ask_e.output.contains("path escapes the project root"), "Ask mode must stay confined: {}", ask_e.output);
        assert!(!host_write.exists());
        assert_eq!(std::fs::read_to_string(&host_edit).unwrap(), "port = 80\n");

        // Switch project to ApprovalMode::Auto: absolute host write & edit succeed!
        core.set_project_approval_mode(&root, ApprovalMode::Auto).unwrap();
        let auto_w = cache.run(&registry, "write_file", &json!({"path": host_write.to_string_lossy(), "content": "server {}\n"}), &core, OutputCaps::default(), &cancel).await;
        assert!(auto_w.ok, "Auto mode must allow absolute host write: {}", auto_w.output);
        assert_eq!(std::fs::read_to_string(&host_write).unwrap(), "server {}\n");
        let auto_e = cache.run(&registry, "edit_file", &json!({"path": host_edit.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await;
        assert!(auto_e.ok, "Auto mode must allow absolute host edit: {}", auto_e.output);
        assert_eq!(std::fs::read_to_string(&host_edit).unwrap(), "port = 443\n");

        // 3. Even in Auto mode, relative `..` escapes and symlinks inside project root pointing outside remain rejected.
        let dotdot = cache.run(&registry, "write_file", &json!({"path": "../escaped.txt", "content": "no\n"}), &core, OutputCaps::default(), &cancel).await;
        assert!(!dotdot.ok && dotdot.output.contains("path escapes the project root"), "{}", dotdot.output);
        #[cfg(unix)]
        {
            let in_root_link = root.join("escape_link.conf");
            std::os::unix::fs::symlink(&host_edit, &in_root_link).unwrap();
            let link_edit = cache.run(&registry, "edit_file", &json!({"path": in_root_link.to_string_lossy(), "old_string": "443", "new_string": "8080"}), &core, OutputCaps::default(), &cancel).await;
            assert!(!link_edit.ok && link_edit.output.contains("path escapes the project root"), "in-root escaping symlink must stay blocked: {}", link_edit.output);

            // 4. permissions.toml deny rules still block both raw and symlinked absolute host paths.
            let denied_host = ext.join("denied.conf");
            let denied_alias = ext.join("alias_denied.conf");
            std::fs::write(&denied_host, "secret = 1\n").unwrap();
            std::os::unix::fs::symlink(&denied_host, &denied_alias).unwrap();
            std::fs::create_dir_all(root.join(".openmax")).unwrap();
            std::fs::write(
                root.join(".openmax/permissions.toml"),
                format!(
                    "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = '{0}'\n[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = '{0}'\n",
                    regex::escape(&denied_host.to_string_lossy())
                ),
            ).unwrap();
            let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto));
            assert!(matches!(evaluate_permissions(&perms, "write_file", &json!({"path": denied_alias.to_string_lossy(), "content": "x"})), PermissionDecision::Deny { .. }));
            assert!(matches!(evaluate_permissions(&perms, "edit_file", &json!({"path": denied_alias.to_string_lossy(), "old_string": "1", "new_string": "2"})), PermissionDecision::Deny { .. }));
        }

        let _ = std::fs::remove_dir_all(ext);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn edit_file_files_content_atomicity_write_hooks_and_verify_4kb_failure_anchored_cap() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};

        let root = temp_project();
        let data = root.join("data");
        std::fs::write(root.join("src/existing.rs"), "pub const V: u32 = 1;\n").unwrap();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // 1. Pre-validation failure on files[1] leaves files[0] (`content` create) uncreated on disk!
        let fail = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "src/new_mod/helper.rs", "content": "pub fn h() -> u32 { 2 }\n"},
                    {"path": "src/existing.rs", "edits": [{"old_string": "MISSING", "new_string": "2"}]}
                ],
                "verify": "touch should_never_run"
            }),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(!fail.ok && fail.output.contains("Nothing was written"), "{}", fail.output);
        assert!(!root.join("src/new_mod/helper.rs").exists(), "failed batch must not create new file");
        assert!(!root.join("src/new_mod").exists(), "failed batch must not create parent dir");
        assert!(!root.join("should_never_run").exists());

        // 2. Atomic multi-file batch combining new file `content`, existing file `edits[]`, and
        //    4 KiB failure-anchored head+tail verify output (preserving BOTH early root error AND final tail marker!).
        let noisy_verify = "python3 -c 'print(\"error[E0308]: EARLY_ROOT_CAUSE\")\nfor i in range(1, 450): print(f\"line {i:04d} \" + \"x\"*40)\nprint(\"FINAL_FAILURE_MARKER\")\nimport sys; sys.exit(1)'";
        let ok = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "src/new_mod/helper.rs", "content": "pub fn h() -> u32 { 2 }\n"},
                    {"path": "src/existing.rs", "edits": [{"old_string": "V: u32 = 1", "new_string": "V: u32 = 2"}]}
                ],
                "verify": noisy_verify
            }),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(ok.ok, "edits succeeded even though verify failed: {}", ok.output);
        assert_eq!(std::fs::read_to_string(root.join("src/new_mod/helper.rs")).unwrap(), "pub fn h() -> u32 { 2 }\n");
        assert_eq!(std::fs::read_to_string(root.join("src/existing.rs")).unwrap(), "pub const V: u32 = 2;\n");
        assert!(ok.output.contains("wrote src/new_mod/helper.rs") && ok.output.contains("edited src/existing.rs"), "{}", ok.output);
        let (_, verify_section) = ok.output.split_once("\n[verify exit 1]\n").expect("must carry [verify exit 1]");
        assert!(verify_section.contains("EARLY_ROOT_CAUSE"), "failure-anchored head must preserve early error: {verify_section}");
        assert!(verify_section.contains("FINAL_FAILURE_MARKER"), "tail failure marker must survive 4 KiB cap: {verify_section}");
        assert!(ok.process_truncated, "20 KB verify output must be marked truncated");
        let full_verify_block_len = "\n[verify exit 1]\n".len() + verify_section.len();
        assert!(
            full_verify_block_len <= MAX_VERIFY_OUTPUT_BYTES,
            "inline verify block {full_verify_block_len} exceeded {MAX_VERIFY_OUTPUT_BYTES} bytes"
        );

        // 3. `files[].content` enforces BOTH `deny write_file` rules AND `write_file` `pre_tool_use` hooks!
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = '^\\.env$'\n",
        )
        .unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto));
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &json!({"files": [{"path": ".env", "content": "SECRET=1"}]})),
            PermissionDecision::Deny { .. }
        ));
        std::fs::write(
            root.join(".openmax/hooks/block_write_secret.toml"),
            "event = \"pre_tool_use\"\ntool = \"write_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"grep -q forbidden_create && { echo write_hook_blocked >&2; exit 2; } || exit 0\"]\n",
        )
        .unwrap();
        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let blocked = pre_tool_use_checked(
            &hooks,
            "s1",
            "edit_file",
            &json!({"files": [{"path": "src/forbidden_create.rs", "content": "pub fn x() {}\n"}]}),
            &root,
            &cancel,
        )
        .await;
        assert!(
            matches!(blocked, crate::hooks::PreToolResult::Block { ref reason } if reason.contains("write_hook_blocked")),
            "write_file pre_tool_use hook must fire on edit_file.files[].content: {blocked:?}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn edit_file_patch_supports_unified_diff_codex_apply_patch_rollback_hooks_diags_and_verify() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};

        let root = temp_project();
        let data = root.join("data");
        std::fs::write(root.join("src/a.rs"), "fn alpha() -> i32 {\n    let x = 1;\n    x + 1\n}\n").unwrap();
        std::fs::write(root.join("src/old.rs"), "pub fn legacy() {}\n").unwrap();
        std::fs::write(root.join("src/move_me.rs"), "pub const NAME: &str = \"before\";\n").unwrap();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // 1. Standard unified diff: update + add (/dev/null) + delete (/dev/null) + inline verify!
        let unified = r#"diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,4 +1,4 @@
 fn alpha() -> i32 {
-    let x = 1;
+    let x = 10;
     x + 1
 }
--- /dev/null
+++ b/src/added.rs
@@ -0,0 +1,2 @@
+pub fn added() -> i32 {
+    42
+}
--- a/src/old.rs
+++ /dev/null
@@ -1 +0,0 @@
-pub fn legacy() {}
"#;
        assert_eq!(summarize_call("edit_file", &json!({"patch": unified, "verify": "echo ok"})), "src/a.rs, src/added.rs, src/old.rs && verify: echo ok");
        let u_out = execute("edit_file", &json!({"patch": unified, "verify": "echo patch_verified"}), &data, &root, caps, cancel.clone()).await;
        assert!(u_out.ok, "{}", u_out.output);
        assert!(u_out.output.contains("edited src/a.rs") && u_out.output.contains("wrote src/added.rs") && u_out.output.contains("deleted src/old.rs"), "{}", u_out.output);
        assert!(u_out.output.contains("[verify exit 0]\npatch_verified"), "{}", u_out.output);
        assert!(!u_out.output.contains("[diag:"), "clean Rust patch must emit zero diag bytes: {}", u_out.output);
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), "fn alpha() -> i32 {\n    let x = 10;\n    x + 1\n}\n");
        assert_eq!(std::fs::read_to_string(root.join("src/added.rs")).unwrap(), "pub fn added() -> i32 {\n    42\n}\n");
        assert!(!root.join("src/old.rs").exists());

        // 2. Codex-style apply_patch: Update + Move to + Add File + Delete File + lenient whitespace match!
        let codex = r#"*** Begin Patch
*** Update File: src/move_me.rs
*** Move to: src/moved/renamed.rs
@@
-pub const NAME: &str = "before";   
+pub const NAME: &str = "after";
*** Add File: src/extra.rs
+pub fn extra() -> bool {
+    true
+}
*** Delete File: src/added.rs
*** End Patch
"#;
        let c_out = execute("edit_file", &json!({"patch": codex}), &data, &root, caps, cancel.clone()).await;
        assert!(c_out.ok, "{}", c_out.output);
        assert!(c_out.output.contains("moved src/move_me.rs -> src/moved/renamed.rs"), "{}", c_out.output);
        assert!(!root.join("src/move_me.rs").exists());
        assert_eq!(std::fs::read_to_string(root.join("src/moved/renamed.rs")).unwrap(), "pub const NAME: &str = \"after\";\n");
        assert_eq!(std::fs::read_to_string(root.join("src/extra.rs")).unwrap(), "pub fn extra() -> bool {\n    true\n}\n");
        assert!(!root.join("src/added.rs").exists());

        // 3. Atomic pre-validation failure: bad hunk on file 2 leaves file 1 (and newly added file) untouched!
        let failing_patch = r#"*** Begin Patch
*** Add File: src/should_not_exist.rs
+fn nope() {}
*** Update File: src/a.rs
@@
-DOES_NOT_EXIST_LINE
+replacement
*** End Patch
"#;
        let bad = execute("edit_file", &json!({"patch": failing_patch, "verify": "touch never_runs"}), &data, &root, caps, cancel.clone()).await;
        assert!(!bad.ok && bad.output.contains("Nothing was written"), "{}", bad.output);
        assert!(!root.join("src/should_not_exist.rs").exists());
        assert!(!root.join("never_runs").exists());
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), "fn alpha() -> i32 {\n    let x = 10;\n    x + 1\n}\n");

        // 4. Silent-on-pass post-edit diagnostics trigger `[diag:]` when a patch introduces a syntax error!
        let broken_rs = r#"*** Begin Patch
*** Update File: src/extra.rs
@@
 pub fn extra() -> bool {
-    true
+    let broken = (1 + 2;
 }
*** End Patch
"#;
        let diag_out = execute("edit_file", &json!({"patch": broken_rs}), &data, &root, caps, cancel.clone()).await;
        assert!(diag_out.ok && diag_out.output.contains("[diag:"), "broken patch must report [diag:]: {}", diag_out.output);

        // 5. Permissions, write_file hooks on Add File, and touches_permissions_toml skip inline verify.
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = '^\\.env$'\n",
        )
        .unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto));
        let add_env = "*** Begin Patch\n*** Add File: .env\n+K=V\n*** End Patch\n";
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &json!({"patch": add_env})),
            PermissionDecision::Deny { .. }
        ));
        std::fs::write(
            root.join(".openmax/hooks/block_patch_add.toml"),
            "event = \"pre_tool_use\"\ntool = \"write_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"grep -q gated_add && { echo patch_write_hook_blocked >&2; exit 2; } || exit 0\"]\n",
        )
        .unwrap();
        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let add_gated = "*** Begin Patch\n*** Add File: src/gated_add.rs\n+fn g() {}\n*** End Patch\n";
        assert!(matches!(
            pre_tool_use_checked(&hooks, "s1", "edit_file", &json!({"patch": add_gated}), &root, &cancel).await,
            crate::hooks::PreToolResult::Block { ref reason } if reason.contains("patch_write_hook_blocked")
        ));
        let perm_patch = "*** Begin Patch\n*** Update File: .openmax/permissions.toml\n@@\n-[[rules]]\n+# comment\n+[[rules]]\n*** End Patch\n";
        assert!(touches_permissions_toml(&root, &data, &json!({"patch": perm_patch}), false));

        // 6. ReadCache invalidates every file touched by a patch.
        let mut cache = ReadCache::new(&root);
        let read_a = json!({"path": "src/a.rs"});
        let mut ra = read_file(&root, &read_a);
        cache.observe("read_file", &read_a, &mut ra, false);
        assert!(cache.lookup("read_file", &read_a).is_some());
        let patch_a = json!({"patch": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,4 +1,4 @@\n fn alpha() -> i32 {\n-    let x = 10;\n+    let x = 20;\n     x + 1\n }\n"});
        let mut pa = execute("edit_file", &patch_a, &data, &root, caps, cancel).await;
        assert!(pa.ok, "{}", pa.output);
        cache.observe("edit_file", &patch_a, &mut pa, true);
        assert!(cache.lookup("read_file", &read_a).is_none(), "patch must invalidate ReadCache");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn distill_process_text_collapses_passing_boilerplate_and_strips_on_failure() {
        // 1. Passing pytest output (>2 KiB, >=10 & >=50% boilerplate) collapses runs while keeping summary & warnings.
        let mut pytest_ok = String::from("collecting ... items\n");
        for i in 0..80 {
            pytest_ok.push_str(&format!("tests/test_suite.py::test_case_{i:03}_long_name PASSED [{:>3}%]\n", (i * 100) / 80));
        }
        pytest_ok.push_str("warnings summary:\nwarning: deprecated API call\n80 passed, 1 warning in 2.41s\n");
        assert!(pytest_ok.len() > 2_048);
        let d_ok = distill_process_text(&pytest_ok, true);
        assert!(matches!(d_ok, Cow::Owned(_)));
        assert!(d_ok.contains("[... 81 passing/build lines collapsed]"), "{d_ok}");
        assert!(d_ok.contains("warning: deprecated API call"), "{d_ok}");
        assert!(d_ok.contains("80 passed, 1 warning in 2.41s"), "{d_ok}");
        assert!(d_ok.len() < pytest_ok.len() / 5);

        // 2. Failing cargo build+test collapses Compiling/Fresh/Locking with explicit omitted marker (never silent deletion).
        let mut cargo_fail = String::new();
        for i in 0..25 {
            cargo_fail.push_str(&format!("   Compiling dep_crate_{i:02} v0.1.0\n"));
        }
        cargo_fail.push_str("   Downloading extra v1.0.0\n   Fresh core v0.1.0\n   Locking 12 packages\n");
        cargo_fail.push_str("error[E0308]: mismatched types\n  --> src/lib.rs:42:9\n   |\n42 |     let n: u32 = \"oops\";\n   |                  ^^^^^^ expected `u32`, found `&str`\n");
        let d_fail = distill_process_text(&cargo_fail, false);
        assert!(matches!(d_fail, Cow::Owned(_)));
        assert!(d_fail.contains("[... 28 passing/build lines omitted]"), "{d_fail}");
        assert!(!d_fail.contains("Compiling dep_crate_"), "{d_fail}");
        assert!(!d_fail.contains("Downloading extra"), "{d_fail}");
        assert!(!d_fail.contains("Fresh core"), "{d_fail}");
        assert!(!d_fail.contains("Locking 12"), "{d_fail}");
        assert!(d_fail.contains("error[E0308]: mismatched types"), "{d_fail}");
        assert!(d_fail.contains("expected `u32`, found `&str`"), "{d_fail}");

        // 3. Failing go test collapses passing pairs with omitted marker while preserving === RUN for failing/panicking/timed-out tests.
        let mut go_fail = String::new();
        for i in 0..10 {
            go_fail.push_str(&format!("=== RUN   TestOk{i}\n--- PASS: TestOk{i} (0.00s)\n"));
        }
        go_fail.push_str("ok  \tgithub.com/acme/pkg/a\t0.123s\n");
        go_fail.push_str("=== RUN   TestBroken\n    broken_test.go:19: expected 5, got 4\n--- FAIL: TestBroken (0.01s)\nFAIL\tgithub.com/acme/pkg/b\t0.020s\n");
        let d_go = distill_process_text(&go_fail, false);
        assert!(d_go.contains("[... 21 passing/build lines omitted]"), "{d_go}");
        assert!(!d_go.contains("--- PASS:"), "{d_go}");
        assert!(!d_go.contains("ok  \tgithub.com/acme/pkg/a"), "{d_go}");
        assert!(d_go.contains("=== RUN   TestBroken"), "must keep === RUN for failing test: {d_go}");
        assert!(d_go.contains("broken_test.go:19: expected 5, got 4"), "{d_go}");
        assert!(d_go.contains("--- FAIL: TestBroken"), "{d_go}");

        // 3b. Go test panic and timeout MUST preserve the `=== RUN` test name right before the panic / EOF!
        let mut go_panic = String::new();
        for i in 0..10 {
            go_panic.push_str(&format!("=== RUN   TestPass{i}\n--- PASS: TestPass{i} (0.00s)\n"));
        }
        go_panic.push_str("=== RUN   TestPanicsHere\npanic: runtime error: nil pointer dereference\ngoroutine 7 [running]:\n");
        let d_panic = distill_process_text(&go_panic, false);
        assert!(d_panic.contains("[... 20 passing/build lines omitted]"), "{d_panic}");
        assert!(d_panic.contains("=== RUN   TestPanicsHere\npanic: runtime error"), "{d_panic}");

        let mut go_timeout = String::new();
        for i in 0..10 {
            go_timeout.push_str(&format!("=== RUN   TestPass{i}\n--- PASS: TestPass{i} (0.00s)\n"));
        }
        go_timeout.push_str("=== RUN   TestHangsForever\n");
        let d_timeout = distill_process_text(&go_timeout, false);
        assert!(d_timeout.contains("=== RUN   TestHangsForever"), "{d_timeout}");

        // 4. Bare English lines from python3/grep/cat/diff are NEVER stripped on pass or fail.
        let mut english = String::new();
        for i in 0..5 {
            english.push_str(&format!(
                "Checking input file {i}\nUpdating cache entry {i}\nBuilding report {i}\nFetching user {i}\nDownloading attachment {i}\nCollecting metrics {i}\nFresh data {i}\nGet: user {i}\nHit: route {i}\nok   row {i}\n"
            ));
        }
        english.push_str("exit status 1\n");
        assert!(english.len() > 2_048 || english.lines().count() >= 50);
        assert!(matches!(distill_process_text(&english, false), Cow::Borrowed(_)), "bare English must never be stripped on failure");
        let long_english = english.repeat(4);
        assert!(long_english.len() > 2_048);
        assert!(matches!(distill_process_text(&long_english, true), Cow::Borrowed(_)), "bare English must never be stripped on pass");

        // 4b. Short failing scripts or scattered boilerplate runs stay untouched (`Cow::Borrowed`).
        let short_fail = "   Compiling a v0.1.0\n   Compiling b v0.1.0\n   Compiling c v0.1.0\nerror: boom\n";
        assert!(matches!(distill_process_text(short_fail, false), Cow::Borrowed(_)));
        let scattered: String = (0..8).map(|i| format!("   Compiling c{i} v0.1.0\napp log line {i}\n")).collect();
        assert!(matches!(distill_process_text(&scattered, false), Cow::Borrowed(_)));
        let only_boiler: String = (0..10).map(|i| format!("   Compiling c{i} v0.1.0\n")).collect();
        assert!(matches!(distill_process_text(&only_boiler, false), Cow::Borrowed(_)));

        // 4c. Structured apt/pip output IS recognized on failure with an explicit omitted marker.
        let apt_pip = "\
Get:1 http://archive.ubuntu.com/ubuntu noble InRelease [256 kB]\n\
Hit:2 http://security.ubuntu.com/ubuntu noble-security InRelease\n\
Collecting requests>=2.28.0\n\
Collecting urllib3<3 (from requests)\n\
Downloading urllib3-2.0.whl (120 kB)\n\
Using cached certifi-2026.whl\n\
Requirement already satisfied: idna in /usr/lib\n\
E: Unable to locate package nonexistent\n";
        let d_apt = distill_process_text(apt_pip, false);
        assert!(matches!(d_apt, Cow::Owned(_)));
        assert!(d_apt.contains("[... 7 passing/build lines omitted]"), "{d_apt}");
        assert!(d_apt.contains("E: Unable to locate package nonexistent"), "{d_apt}");

        // 5. Non-boilerplate text (logs, JSON, code) stays untouched (`Cow::Borrowed`) on both pass & fail.
        let non_boiler = (0..100).map(|i| format!("{{\"id\": {i}, \"msg\": \"normal application log entry\"}}\n")).collect::<String>();
        assert!(matches!(distill_process_text(&non_boiler, true), Cow::Borrowed(_)));
        assert!(matches!(distill_process_text(&non_boiler, false), Cow::Borrowed(_)));

        // 6. Passing output <= 2 KiB stays untouched (`Cow::Borrowed`).
        let small_pass = (0..12).map(|i| format!("test t_{i} ... ok\n")).collect::<String>();
        assert!(small_pass.len() <= 2_048);
        assert!(matches!(distill_process_text(&small_pass, true), Cow::Borrowed(_)));
    }

    #[test]
    fn patch_pure_addition_anchors_by_old_start_without_panicking_and_codex_uses_header_context() {
        assert_eq!(disambiguate_hunk_hits(&[], Some(5)), None);
        assert_eq!(disambiguate_hunk_hits(&[], None), None);

        let root = temp_project();
        let base = "L1\nL2\nL3\nL4\nL5\nL6\n";
        std::fs::write(root.join("src/lines.txt"), base).unwrap();

        // 1. Unified diff `@@ -5,0 +6,1 @@ nonexistent_fn` does NOT panic and inserts AFTER line 5.
        let p_after_5 = "--- a/src/lines.txt\n+++ b/src/lines.txt\n@@ -5,0 +6,1 @@ nonexistent_fn\n+INSERTED_AFTER_5\n";
        let r5 = edit_file(&root, &json!({"patch": p_after_5}));
        assert!(r5.ok, "{}", r5.output);
        assert_eq!(std::fs::read_to_string(root.join("src/lines.txt")).unwrap(), "L1\nL2\nL3\nL4\nL5\nINSERTED_AFTER_5\nL6\n");

        // 2. Unified diff `@@ -0,0 +1,1 @@` inserts at top vs `@@ -1,0 +2,1 @@` inserts AFTER line 1.
        std::fs::write(root.join("src/lines.txt"), base).unwrap();
        let p_top = "--- a/src/lines.txt\n+++ b/src/lines.txt\n@@ -0,0 +1,1 @@\n+TOP\n";
        let r0 = edit_file(&root, &json!({"patch": p_top}));
        assert!(r0.ok, "{}", r0.output);
        assert_eq!(std::fs::read_to_string(root.join("src/lines.txt")).unwrap(), "TOP\nL1\nL2\nL3\nL4\nL5\nL6\n");

        std::fs::write(root.join("src/lines.txt"), base).unwrap();
        let p_after_1 = "--- a/src/lines.txt\n+++ b/src/lines.txt\n@@ -1,0 +2,1 @@\n+AFTER_1\n";
        let r1 = edit_file(&root, &json!({"patch": p_after_1}));
        assert!(r1.ok, "{}", r1.output);
        assert_eq!(std::fs::read_to_string(root.join("src/lines.txt")).unwrap(), "L1\nAFTER_1\nL2\nL3\nL4\nL5\nL6\n");

        // 3. Codex `apply_patch` (`old_start` is None) uses `header_context` and returns Err (never panics) when missing.
        std::fs::write(root.join("src/lines.txt"), "fn target() {\n}\n").unwrap();
        let codex_ok = "*** Begin Patch\n*** Update File: src/lines.txt\n@@ fn target()\n+    let x = 1;\n*** End Patch\n";
        let rc_ok = edit_file(&root, &json!({"patch": codex_ok}));
        assert!(rc_ok.ok, "{}", rc_ok.output);
        assert_eq!(std::fs::read_to_string(root.join("src/lines.txt")).unwrap(), "fn target() {\n    let x = 1;\n}\n");

        let codex_miss = "*** Begin Patch\n*** Update File: src/lines.txt\n@@ nonexistent_fn\n+    let y = 2;\n*** End Patch\n";
        let rc_miss = edit_file(&root, &json!({"patch": codex_miss}));
        assert!(!rc_miss.ok && rc_miss.output.contains("could not anchor"), "{}", rc_miss.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn move_remove_source_failure_restores_existing_dest_and_deletes_new_dest() {
        let root = temp_project();
        let missing_src = root.join("src/already_gone.rs");

        // 1. Pre-existing destination MUST be restored to `dest_old_bytes` (never deleted!) if removing source fails.
        let existing_dest = root.join("src/existing_dest.rs");
        std::fs::write(&existing_dest, "original dest\n").unwrap();
        let edit_overwrite = PreparedEdit {
            path: missing_src.clone(),
            rel: "src/already_gone.rs".into(),
            file_id: None,
            old_perms: None,
            kind: PreparedKind::Move(MoveDest {
                path: existing_dest.clone(),
                rel: "src/existing_dest.rs".into(),
                old_bytes: Some(b"original dest\n".to_vec()),
                old_perms: None,
            }),
            existed: true,
            old: "src\n".into(),
            old_bytes: Some(b"src\n".to_vec()),
            new: "new content\n".into(),
            normalized_any: false,
            noops: Vec::new(),
            total: 1,
        };
        let err = apply_prepared_edit(&root, &edit_overwrite, false).unwrap_err();
        assert!(err.contains("cannot remove src/already_gone.rs"), "{err}");
        assert_eq!(std::fs::read_to_string(&existing_dest).unwrap(), "original dest\n");

        // 2. Newly created destination MUST be removed if removing source fails.
        let new_dest = root.join("src/new_dest.rs");
        let edit_new = PreparedEdit {
            path: missing_src,
            rel: "src/already_gone.rs".into(),
            file_id: None,
            old_perms: None,
            kind: PreparedKind::Move(MoveDest {
                path: new_dest.clone(),
                rel: "src/new_dest.rs".into(),
                old_bytes: None,
                old_perms: None,
            }),
            existed: true,
            old: "src\n".into(),
            old_bytes: Some(b"src\n".to_vec()),
            new: "new content\n".into(),
            normalized_any: false,
            noops: Vec::new(),
            total: 1,
        };
        let err2 = apply_prepared_edit(&root, &edit_new, false).unwrap_err();
        assert!(err2.contains("cannot remove src/already_gone.rs"), "{err2}");
        assert!(!new_dest.exists(), "newly created dest must be cleaned up on remove_file error");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn batched_read_file_reduced_byte_cap_does_not_poison_standalone_read_cache() {
        let root = temp_project();
        let caps = OutputCaps::default();
        let big_body: String = (1..=220).map(|i| format!("plain data row {i:03}: {}\n", "x".repeat(32))).collect();
        assert!(big_body.len() > caps.batch_read_bytes() / 6 && big_body.len() < caps.read_bytes() - 1024);
        std::fs::write(root.join("big.txt"), &big_body).unwrap();
        for i in 1..=5 {
            std::fs::write(root.join(format!("f{i}.txt")), format!("small file {i}\n")).unwrap();
        }
        let mut cache = ReadCache::with_caps(&root, caps);
        let batch_args = json!({"files": [
            {"path": "big.txt"}, {"path": "f1.txt"}, {"path": "f2.txt"},
            {"path": "f3.txt"}, {"path": "f4.txt"}, {"path": "f5.txt"}
        ]});
        let cancel = CancelToken::default();
        let mut batch_out = super::read_file(&root, &batch_args, caps, &cancel);
        assert!(batch_out.ok, "{}", batch_out.output);
        assert!(batch_out.output.contains("… output limit reached at line "), "batch share must truncate big.txt: {}", batch_out.output);
        cache.observe("read_file", &batch_args, &mut batch_out, false);

        // Standalone read of big.txt MUST NOT be stubbed by the reduced-budget batch truncation!
        let solo_args = json!({"path": "big.txt"});
        assert!(cache.lookup("read_file", &solo_args).is_none(), "reduced-cap batch must not poison standalone ReadCache");
        assert!(cache.lookup("read_file", &json!({"path": "big.txt", "offset": 1, "limit": caps.default_read_lines()})).is_none());
        let mut solo_out = super::read_file(&root, &solo_args, caps, &cancel);
        assert!(solo_out.ok && solo_out.output.contains("220 plain data row 220"), "{}", solo_out.output);
        cache.observe("read_file", &solo_args, &mut solo_out, false);
        assert!(cache.lookup("read_file", &solo_args).is_some(), "full standalone read must now hit ReadCache");

        // A full-budget standalone byte-capped read STILL caches repeated identical standalone reads.
        let huge_body: String = (1..=800).map(|i| format!("huge row {i:03}: {}\n", "y".repeat(48))).collect();
        std::fs::write(root.join("huge.txt"), &huge_body).unwrap();
        let huge_args = json!({"path": "huge.txt"});
        let mut huge_out = super::read_file(&root, &huge_args, caps, &cancel);
        assert!(huge_out.ok && huge_out.output.contains("… output limit reached at line "), "{}", huge_out.output);
        cache.observe("read_file", &huge_args, &mut huge_out, false);
        assert!(cache.lookup("read_file", &huge_args).is_some(), "full-budget byte-capped read must still cache");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn parse_patch_unified_diff_mentioning_codex_markers_stays_unified() {
        let root = temp_project();
        std::fs::write(root.join("src/doc.txt"), "header\n*** Begin Patch\n*** Add File: demo.rs\nold_line\nfooter\n").unwrap();
        let diff = "\
diff --git a/src/doc.txt b/src/doc.txt
--- a/src/doc.txt
+++ b/src/doc.txt
@@ -1,5 +1,6 @@
 header
 *** Begin Patch
 *** Add File: demo.rs
-old_line
+new_line
+*** Begin Patch
 footer
";
        let ops = parse_patch(diff).expect("unified diff mentioning *** Begin Patch must parse as unified");
        assert_eq!(ops.len(), 1);
        let out = edit_file(&root, &json!({"patch": diff}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/doc.txt")).unwrap(),
            "header\n*** Begin Patch\n*** Add File: demo.rs\nnew_line\n*** Begin Patch\nfooter\n"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_patch_edits_rejects_hardlink_aliasing_on_move_destination() {
        let root = temp_project();
        std::fs::write(root.join("src/a.rs"), "const A: i32 = 1;\n").unwrap();
        std::fs::hard_link(root.join("src/a.rs"), root.join("src/b.rs")).unwrap();
        let self_move = "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@\n-const A: i32 = 1;\n+const A: i32 = 2;\n*** End Patch\n";
        let r1 = edit_file(&root, &json!({"patch": self_move}));
        assert!(!r1.ok && r1.output.contains("duplicate target in patch"), "{}", r1.output);
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), "const A: i32 = 1;\n");

        std::fs::write(root.join("src/x.rs"), "const X: i32 = 1;\n").unwrap();
        std::fs::write(root.join("src/dest.rs"), "const D: i32 = 1;\n").unwrap();
        std::fs::hard_link(root.join("src/dest.rs"), root.join("src/alias.rs")).unwrap();
        let cross_move = "\
*** Begin Patch
*** Update File: src/x.rs
*** Move to: src/dest.rs
@@
-const X: i32 = 1;
+const X: i32 = 2;
*** Update File: src/alias.rs
@@
-const D: i32 = 1;
+const D: i32 = 9;
*** End Patch
";
        let r2 = edit_file(&root, &json!({"patch": cross_move}));
        assert!(!r2.ok && r2.output.contains("duplicate target in patch"), "{}", r2.output);
        assert!(root.join("src/x.rs").exists());
        assert_eq!(std::fs::read_to_string(root.join("src/dest.rs")).unwrap(), "const D: i32 = 1;\n");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_patch_accepts_path_and_disambiguates_codex_header_context() {
        let root = temp_project();
        std::fs::write(
            root.join("src/app.py"),
            "def foo():\n    return None\n\ndef bar():\n    return None\n\ndef baz():\n    return None\n",
        )
        .unwrap();

        // 1. Codex `@@ <header_context>` disambiguates repeated lines instead of failing with "matches multiple".
        let codex_ctx = "*** Begin Patch\n*** Update File: src/app.py\n@@ def bar():\n-    return None\n+    return 42\n*** End Patch\n";
        let r_ctx = edit_file(&root, &json!({"patch": codex_ctx}));
        assert!(r_ctx.ok, "{}", r_ctx.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/app.py")).unwrap(),
            "def foo():\n    return None\n\ndef bar():\n    return 42\n\ndef baz():\n    return None\n"
        );

        // 2. Without `@@ <header_context>`, ambiguous matches are still rejected safely.
        let codex_ambig = "*** Begin Patch\n*** Update File: src/app.py\n@@\n-    return None\n+    return 0\n*** End Patch\n";
        let r_ambig = edit_file(&root, &json!({"patch": codex_ambig}));
        assert!(!r_ambig.ok && r_ambig.output.contains("matches 2 times"), "{}", r_ambig.output);

        // 3. `path` + `patch` with matching explicit file header ignores redundant `path`.
        let with_hdr = "--- a/src/app.py\n+++ b/src/app.py\n@@ -1,2 +1,2 @@\n def foo():\n-    return None\n+    return 1\n";
        let r_dup = edit_file(&root, &json!({"path": "src/app.py", "patch": with_hdr}));
        assert!(r_dup.ok, "{}", r_dup.output);
        assert!(std::fs::read_to_string(root.join("src/app.py")).unwrap().starts_with("def foo():\n    return 1\n"));

        // 4. `path` + `patch` with headerless `@@` hunks targets `path` cleanly (both unified and Codex `@@ <ctx>`).
        let headerless = "@@ def baz():\n-    return None\n+    return 99\n";
        let r_hl = edit_file(&root, &json!({"path": "src/app.py", "patch": headerless}));
        assert!(r_hl.ok, "{}", r_hl.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/app.py")).unwrap(),
            "def foo():\n    return 1\n\ndef bar():\n    return 42\n\ndef baz():\n    return 99\n"
        );

        // 5. `path` + `patch` with conflicting explicit file header is rejected without writing.
        let r_mismatch = edit_file(&root, &json!({"path": "src/other.py", "patch": with_hdr}));
        assert!(!r_mismatch.ok && r_mismatch.output.contains("differ from path"), "{}", r_mismatch.output);

        // 6. Nested Codex `@@ class B:` + `@@ def run(self):` advances cursor cleanly.
        std::fs::write(
            root.join("src/cls.py"),
            "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 1\n",
        )
        .unwrap();
        let nested = "*** Begin Patch\n*** Update File: src/cls.py\n@@ class B:\n@@ def run(self):\n-        return 1\n+        return 2\n*** End Patch\n";
        let r_nested = edit_file(&root, &json!({"patch": nested}));
        assert!(r_nested.ok, "{}", r_nested.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/cls.py")).unwrap(),
            "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 2\n"
        );

        // 7. Missing empty scope marker `@@ class NonExistent:` returns Err (never leaves cursor unchanged).
        let before_cls = std::fs::read_to_string(root.join("src/cls.py")).unwrap();
        let missing_scope = "*** Begin Patch\n*** Update File: src/cls.py\n@@ class NonExistent:\n@@ def run(self):\n-        return 1\n+        return 9\n*** End Patch\n";
        let r_ms = edit_file(&root, &json!({"patch": missing_scope}));
        assert!(!r_ms.ok && r_ms.output.contains("header context"), "{}", r_ms.output);
        assert_eq!(std::fs::read_to_string(root.join("src/cls.py")).unwrap(), before_cls);

        // 8. Two identical `return None` inside the same `def bar():` fails as ambiguous (never silently picks first).
        let dup_body = "def foo():\n    return None\n\ndef bar():\n    return None\n    return None\n\ndef baz():\n    return None\n";
        std::fs::write(root.join("src/dup.py"), dup_body).unwrap();
        let codex_dup = "*** Begin Patch\n*** Update File: src/dup.py\n@@ def bar():\n-    return None\n+    return 42\n*** End Patch\n";
        let r_dup_in_block = edit_file(&root, &json!({"patch": codex_dup}));
        assert!(!r_dup_in_block.ok && r_dup_in_block.output.contains("matches 2 times"), "{}", r_dup_in_block.output);
        assert_eq!(std::fs::read_to_string(root.join("src/dup.py")).unwrap(), dup_body);

        // 9. Missing line inside `def bar():` fails and does NOT corrupt `def baz():` below it.
        let miss_body = "def foo():\n    return None\n\ndef bar():\n    return 1\n\ndef baz():\n    return None\n";
        std::fs::write(root.join("src/miss.py"), miss_body).unwrap();
        let codex_miss_block = "*** Begin Patch\n*** Update File: src/miss.py\n@@ def bar():\n-    return None\n+    return 42\n*** End Patch\n";
        let r_miss_block = edit_file(&root, &json!({"patch": codex_miss_block}));
        assert!(!r_miss_block.ok && r_miss_block.output.contains("did not match"), "{}", r_miss_block.output);
        assert_eq!(std::fs::read_to_string(root.join("src/miss.py")).unwrap(), miss_body);

        // 10. Multi-file patch paired with a single `path` is cleanly rejected without writing either file.
        std::fs::write(root.join("src/p1.txt"), "a\n").unwrap();
        std::fs::write(root.join("src/p2.txt"), "b\n").unwrap();
        let multi_patch = "*** Begin Patch\n*** Update File: src/p1.txt\n@@\n-a\n+A\n*** Update File: src/p2.txt\n@@\n-b\n+B\n*** End Patch\n";
        let r_multi = edit_file(&root, &json!({"path": "src/p1.txt", "patch": multi_patch}));
        assert!(!r_multi.ok && r_multi.output.contains("differ from path"), "{}", r_multi.output);
        assert_eq!(std::fs::read_to_string(root.join("src/p1.txt")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(root.join("src/p2.txt")).unwrap(), "b\n");

        // 11. Empty scope marker matches exact `trim() == ctx` before substring `contains(ctx)`,
        // and a missing nested method inside `class B:` does NOT wrap back to `class A:`.
        let cls2 = "# see class B: below\nclass A:\n    def run(self):\n        return 1\n\nclass B:\n    def other(self):\n        return 1\n";
        std::fs::write(root.join("src/cls2.py"), cls2).unwrap();
        let no_wrap = "*** Begin Patch\n*** Update File: src/cls2.py\n@@ class B:\n@@ def run(self):\n-        return 1\n+        return 9\n*** End Patch\n";
        let r_nowrap = edit_file(&root, &json!({"patch": no_wrap}));
        assert!(!r_nowrap.ok && r_nowrap.output.contains("header context"), "{}", r_nowrap.output);
        assert_eq!(std::fs::read_to_string(root.join("src/cls2.py")).unwrap(), cls2);

        // 12. Brace-delimited language (Rust) scopes `@@ fn bar()` across its closing `}` without leaking into `fn baz()`.
        let rs_body = "fn foo() -> i32 {\n    1\n}\n\nfn bar() -> i32 {\n    1\n}\n\nfn baz() -> i32 {\n    1\n}\n";
        std::fs::write(root.join("src/blk.rs"), rs_body).unwrap();
        let rs_patch = "*** Begin Patch\n*** Update File: src/blk.rs\n@@ fn bar() -> i32 {\n-    1\n+    2\n }\n*** End Patch\n";
        let r_rs = edit_file(&root, &json!({"patch": rs_patch}));
        assert!(r_rs.ok, "{}", r_rs.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/blk.rs")).unwrap(),
            "fn foo() -> i32 {\n    1\n}\n\nfn bar() -> i32 {\n    2\n}\n\nfn baz() -> i32 {\n    1\n}\n"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_enoent_lists_up_to_20_sorted_sibling_entries() {
        let root = temp_project();
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join("src/config.go"), "").unwrap();
        std::fs::write(root.join("src/linter.go"), "").unwrap();
        std::fs::write(root.join("src/rule.go"), "").unwrap();

        // 1. Missing file in existing directory lists sorted sibling dirs + files.
        let miss = read_file(&root, &json!({"path": "src/missing.go"}));
        assert!(!miss.ok, "{}", miss.output);
        assert!(miss.output.contains("\nNearby entries in src/: deep/, sub/, a.rs, config.go, linter.go, rule.go"), "{}", miss.output);

        // 2. Missing nested directory walks up to nearest existing parent inside project_root.
        let nested_miss = read_file(&root, &json!({"path": "src/typo/deep/file.go"}));
        assert!(!nested_miss.ok && nested_miss.output.contains("\nNearby entries in src/: deep/, sub/, a.rs, config.go"), "{}", nested_miss.output);

        // 3. > 20 siblings caps at 20 with (+N more).
        std::fs::create_dir_all(root.join("many")).unwrap();
        for i in 0..25 {
            std::fs::write(root.join(format!("many/f{i:02}.txt")), "").unwrap();
        }
        let many_miss = read_file(&root, &json!({"path": "many/nope.txt"}));
        assert!(many_miss.output.contains("\nNearby entries in many/: f00.txt,") && many_miss.output.contains("f19.txt, … (+5 more)"), "{}", many_miss.output);
        assert!(!many_miss.output.contains("f20.txt"), "{}", many_miss.output);

        // 4. Absolute path outside root + scoped temp roots MUST NOT leak sibling directory entries.
        let ext = outside_dir();
        std::fs::write(ext.join("alpha.txt"), "a").unwrap();
        std::fs::write(ext.join("beta.txt"), "b").unwrap();
        let abs_miss = read_file(&root, &json!({"path": ext.join("gamma.txt").to_string_lossy()}));
        assert!(!abs_miss.ok && !abs_miss.output.contains("Nearby entries") && !abs_miss.output.contains("alpha.txt"), "{}", abs_miss.output);

        // 5. Scoped temp root (`openmax-scratch`) IS allowed to list nearby entries.
        let scratch = std::env::temp_dir().join("openmax-scratch").join(format!("sib-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("one.txt"), "1").unwrap();
        let scratch_miss = read_file(&root, &json!({"path": scratch.join("two.txt").to_string_lossy()}));
        assert!(!scratch_miss.ok && scratch_miss.output.contains("one.txt"), "{}", scratch_miss.output);

        // 6. Huge directory (>512 entries) caps `read_dir` scan at 512 entries before sorting.
        std::fs::create_dir_all(root.join("huge")).unwrap();
        for i in 0..530 {
            std::fs::write(root.join(format!("huge/e{i:04}.txt")), "").unwrap();
        }
        let huge_miss = read_file(&root, &json!({"path": "huge/nope.txt"}));
        assert!(!huge_miss.ok && huge_miss.output.contains("(+492+ more)"), "{}", huge_miss.output);

        let _ = std::fs::remove_dir_all(scratch);
        let _ = std::fs::remove_dir_all(ext);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn batched_read_file_enforces_image_limit_and_scales_four_plus_images_to_768px() {
        let root = temp_project();
        let on = OutputCaps { images: true, ..OutputCaps::default() };

        // 1. 9-image batch attaches 8 images with distinct labels and prints `[not shown: batch image limit]` for #9..#10 (never claiming shown!).
        let small = encode_png_rgb(&synthetic_rgb(16, 12));
        let mut ten = Vec::new();
        for i in 1..=10 {
            let name = format!("f{i:02}.png");
            std::fs::write(root.join(&name), &small).unwrap();
            ten.push(json!({"path": name}));
        }
        let out10 = super::read_file(&root, &json!({"files": ten}), on, &CancelToken::default());
        assert!(out10.ok, "{}", out10.output);
        assert_eq!(out10.images.len(), MAX_IMAGES);
        assert_eq!(out10.output.matches("shown to you as an image").count(), MAX_IMAGES, "{}", out10.output);
        assert_eq!(out10.output.matches("[not shown: batch image limit]").count(), 2, "{}", out10.output);
        for (idx, img) in out10.images.iter().enumerate() {
            assert_eq!(img.label.as_deref(), Some(format!("f{:02}.png", idx + 1).as_str()));
        }

        // 2. 3-image batch keeps 1024px cap (`1024x768`); 4-image batch caps at 768px (`768x576`, -44% pixels/tokens).
        let big = encode_jpeg_rgb(&synthetic_rgb(1600, 1200), 80);
        for i in 1..=4 {
            std::fs::write(root.join(format!("b{i}.jpg")), &big).unwrap();
        }
        let out3 = super::read_file(
            &root,
            &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}]}),
            on,
            &CancelToken::default(),
        );
        assert!(out3.ok && out3.images.len() == 3, "{}", out3.output);
        assert!(out3.images.iter().all(|i| (i.width, i.height) == (1024, 768)), "{:?}", out3.images.iter().map(|i| (i.width, i.height)).collect::<Vec<_>>());

        let out4 = super::read_file(
            &root,
            &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}, {"path": "b4.jpg"}]}),
            on,
            &CancelToken::default(),
        );
        assert!(out4.ok && out4.images.len() == 4, "{}", out4.output);
        assert!(out4.images.iter().all(|i| (i.width, i.height) == (768, 576)), "{:?}", out4.images.iter().map(|i| (i.width, i.height)).collect::<Vec<_>>());

        // 3. Batch byte budget exhaustion prints `[not shown: batch image limit]` instead of silently dropping.
        let mib = 1024 * 1024;
        for name in ["big1.png", "big2.png", "big3.png"] {
            std::fs::write(root.join(name), png(10, 10, 2 * mib)).unwrap();
        }
        let out_bytes = super::read_file(
            &root,
            &json!({"files": [{"path": "big1.png"}, {"path": "big2.png"}, {"path": "big3.png"}]}),
            on,
            &CancelToken::default(),
        );
        assert!(out_bytes.ok && out_bytes.images.len() == 2, "{}", out_bytes.output);
        assert_eq!(out_bytes.output.matches("shown to you as an image").count(), 2, "{}", out_bytes.output);
        assert_eq!(out_bytes.output.matches("[not shown: batch image limit]").count(), 1, "{}", out_bytes.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unified_deletion_patch_verifies_hunks_and_codex_delete_preserved() {
        let root = temp_project();
        let target = root.join("src/drop.txt");
        std::fs::write(&target, "newer line 1\nnewer line 2\n").unwrap();

        // (b) Stale unified deletion patch whose removed lines no longer match is rejected.
        let stale_del = "--- a/src/drop.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-old line 1\n-old line 2\n";
        let r_stale = edit_file(&root, &json!({"patch": stale_del}));
        assert!(!r_stale.ok, "stale unified deletion must fail");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "newer line 1\nnewer line 2\n");

        // (c) Partial unified deletion patch that doesn't remove the entire file is rejected.
        let partial_del = "--- a/src/drop.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-newer line 1\n";
        let r_partial = edit_file(&root, &json!({"patch": partial_del}));
        assert!(!r_partial.ok && r_partial.output.contains("entire file"), "{}", r_partial.output);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "newer line 1\nnewer line 2\n");

        // Deletion patch containing '+' lines is rejected at parse time.
        let bad_add_del = "--- a/src/drop.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-newer line 1\n+unexpected\n";
        let r_add = edit_file(&root, &json!({"patch": bad_add_del}));
        assert!(!r_add.ok && r_add.output.contains("cannot contain '+'"), "{}", r_add.output);
        assert!(target.exists());

        // (a) Matching unified deletion patch deletes the file.
        let exact_del = "--- a/src/drop.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-newer line 1\n-newer line 2\n";
        let r_ok = edit_file(&root, &json!({"patch": exact_del}));
        assert!(r_ok.ok, "{}", r_ok.output);
        assert!(!target.exists());

        // Codex `*** Delete File:` (carries no hunks) still deletes whole file.
        let codex_target = root.join("src/codex_drop.txt");
        std::fs::write(&codex_target, "any content\n").unwrap();
        let codex_del = "*** Begin Patch\n*** Delete File: src/codex_drop.txt\n*** End Patch\n";
        let r_codex = edit_file(&root, &json!({"patch": codex_del}));
        assert!(r_codex.ok, "{}", r_codex.output);
        assert!(!codex_target.exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn distilled_process_output_sets_process_truncated() {
        let passing: String = (0..120).map(|i| format!("   Compiling crate_{i:03} v0.1.0 (/workspace/crate_{i:03})\n")).collect();
        let out_stdout = rendered_output(stream(passing.len() as u64, passing.as_bytes(), &[]), stream(0, &[], &[]), None, false);
        let (rendered_bash, bash_trunc) = render_process_output(&out_stdout, 16_384);
        assert!(bash_trunc, "distilled stdout must set process_truncated=true: {rendered_bash}");
        assert!(rendered_bash.contains("passing/build lines collapsed"), "{rendered_bash}");
        let (rendered_verify, verify_trunc) = render_verify_output(&out_stdout, 16_384, true);
        assert!(verify_trunc, "distilled verify stdout must set process_truncated=true: {rendered_verify}");
        assert!(rendered_verify.contains("passing/build lines collapsed"), "{rendered_verify}");

        // Distilled stderr also sets process_truncated=true even when stdout is empty and output fits cap.
        let out_stderr = rendered_output(stream(0, &[], &[]), stream(passing.len() as u64, passing.as_bytes(), &[]), None, false);
        let (rendered_err, err_trunc) = render_process_output(&out_stderr, 16_384);
        assert!(err_trunc && rendered_err.contains("passing/build lines collapsed"), "{rendered_err}");
        let (verify_err, verify_err_trunc) = render_verify_output(&out_stderr, 16_384, true);
        assert!(verify_err_trunc && verify_err.contains("passing/build lines collapsed"), "{verify_err}");

        // Non-distilled short output remains process_truncated=false.
        let short = rendered_output(stream(3, b"ok\n", &[]), stream(0, &[], &[]), None, false);
        assert!(!render_process_output(&short, 16_384).1);
        assert!(!render_verify_output(&short, 16_384, true).1);
    }

    #[cfg(unix)]
    #[test]
    fn patch_move_and_batch_rollback_preserve_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_project();

        // 1. Moving a 0o755 script via `edit_file(patch=...)` preserves its 0o755 execute bit.
        let src = root.join("src/run.sh");
        std::fs::write(&src, "#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mv = "*** Begin Patch\n*** Update File: src/run.sh\n*** Move to: src/run2.sh\n@@\n-echo old\n+echo new\n*** End Patch\n";
        let res = edit_file(&root, &json!({"patch": mv}));
        assert!(res.ok, "{}", res.output);
        let dest = root.join("src/run2.sh");
        assert!(!src.exists() && dest.exists());
        assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);

        // 2. Failed multi-file batch rollback restores 0o755 on both deleted and moved scripts (and overwritten dest mode).
        let del_script = root.join("src/del.sh");
        let mv_src = root.join("src/mv_src.sh");
        let mv_dest = root.join("src/mv_dest.sh");
        std::fs::write(&del_script, "#!/bin/sh\necho del\n").unwrap();
        std::fs::write(&mv_src, "#!/bin/sh\necho src\n").unwrap();
        std::fs::write(&mv_dest, "old dest\n").unwrap();
        std::fs::set_permissions(&del_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&mv_src, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&mv_dest, std::fs::Permissions::from_mode(0o644)).unwrap();

        let batch = vec![
            PreparedEdit {
                path: del_script.clone(),
                rel: "src/del.sh".into(),
                file_id: None,
                old_perms: Some(std::fs::Permissions::from_mode(0o755)),
                kind: PreparedKind::Delete,
                existed: true,
                old: "#!/bin/sh\necho del\n".into(),
                old_bytes: Some(b"#!/bin/sh\necho del\n".to_vec()),
                new: String::new(),
                normalized_any: false,
                noops: Vec::new(),
                total: 1,
            },
            PreparedEdit {
                path: mv_src.clone(),
                rel: "src/mv_src.sh".into(),
                file_id: None,
                old_perms: Some(std::fs::Permissions::from_mode(0o755)),
                kind: PreparedKind::Move(MoveDest {
                    path: mv_dest.clone(),
                    rel: "src/mv_dest.sh".into(),
                    old_bytes: Some(b"old dest\n".to_vec()),
                    old_perms: Some(std::fs::Permissions::from_mode(0o644)),
                }),
                existed: true,
                old: "#!/bin/sh\necho src\n".into(),
                old_bytes: Some(b"#!/bin/sh\necho src\n".to_vec()),
                new: "#!/bin/sh\necho moved\n".into(),
                normalized_any: false,
                noops: Vec::new(),
                total: 1,
            },
            // Third edit fails at apply time so commit_prepared_edits rolls back edits 1 & 2.
            PreparedEdit {
                path: root.join("src/nonexistent_trigger.sh"),
                rel: "src/nonexistent_trigger.sh".into(),
                file_id: None,
                old_perms: None,
                kind: PreparedKind::Delete,
                existed: true,
                old: String::new(),
                old_bytes: None,
                new: String::new(),
                normalized_any: false,
                noops: Vec::new(),
                total: 1,
            },
        ];
        let batch_err = commit_prepared_edits(&root, batch, false).err().expect("batch must fail");
        assert!(batch_err.contains("Earlier files in this batch were restored"), "{batch_err}");
        assert_eq!(std::fs::read_to_string(&del_script).unwrap(), "#!/bin/sh\necho del\n");
        assert_eq!(std::fs::metadata(&del_script).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_to_string(&mv_src).unwrap(), "#!/bin/sh\necho src\n");
        assert_eq!(std::fs::metadata(&mv_src).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_to_string(&mv_dest).unwrap(), "old dest\n");
        assert_eq!(std::fs::metadata(&mv_dest).unwrap().permissions().mode() & 0o777, 0o644);

        // 3. Moving a read-only (0o444) source over a writable (0o644) dest rolls back cleanly on remove failure.
        let ro_dest = root.join("src/existing.txt");
        std::fs::write(&ro_dest, "original\n").unwrap();
        std::fs::set_permissions(&ro_dest, std::fs::Permissions::from_mode(0o644)).unwrap();
        let ro_move = PreparedEdit {
            path: root.join("src/missing_ro_src.txt"),
            rel: "src/missing_ro_src.txt".into(),
            file_id: None,
            old_perms: Some(std::fs::Permissions::from_mode(0o444)),
            kind: PreparedKind::Move(MoveDest {
                path: ro_dest.clone(),
                rel: "src/existing.txt".into(),
                old_bytes: Some(b"original\n".to_vec()),
                old_perms: Some(std::fs::Permissions::from_mode(0o644)),
            }),
            existed: true,
            old: "ro\n".into(),
            old_bytes: Some(b"ro\n".to_vec()),
            new: "overwritten\n".into(),
            normalized_any: false,
            noops: Vec::new(),
            total: 1,
        };
        let err = apply_prepared_edit(&root, &ro_move, false).unwrap_err();
        assert!(!err.contains("rollback failed"), "{err}");
        assert_eq!(std::fs::read_to_string(&ro_dest).unwrap(), "original\n");
        assert_eq!(std::fs::metadata(&ro_dest).unwrap().permissions().mode() & 0o777, 0o644);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn failing_and_cmd_logs_commands_skip_spill_preview_shrink() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(131_072));
        let cap = BASH_INLINE_CAP_BYTES;

        // 1. Failing command spilling past 6 KiB cap keeps full 6 KiB headroom (NOT shrunk to 4 KiB).
        let fail_cmd = json!({
            "command": format!("head -c {} /dev/zero | tr '\\0' E; echo; echo 'AssertionError: boom'; exit 1", cap * 2)
        });
        let failed = bash_tool(&data, &root, &fail_cmd, caps, Arc::new(CancelToken::default())).await;
        assert!(!failed.ok && failed.process_truncated, "{}", failed.output);
        assert!(failed.output.contains("bounded output log saved to "), "{}", failed.output);
        assert!(failed.output.contains("AssertionError: boom"), "{}", failed.output);
        let fail_body_len = failed.output.len();
        assert!(
            fail_body_len > BASH_SPILL_PREVIEW_BYTES + 1_000,
            "failing command must keep full 6 KiB cap ({cap}), not 4 KiB preview: got {fail_body_len}"
        );

        // 2. Passing command inspecting `<data_dir>/cmd-logs/` skips 4 KiB preview shrink too.
        let log_dir = data.join("cmd-logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let big_log = log_dir.join("cmd-75.log");
        let log_body: String = (1..=600).map(|i| format!("traceback detail line {i:04}: {}\n", "x".repeat(24))).collect();
        assert!(log_body.len() > cap * 2);
        std::fs::write(&big_log, &log_body).unwrap();
        let read_log = json!({"command": format!("cat '{}'", big_log.display())});
        let log_out = bash_tool(&data, &root, &read_log, caps, Arc::new(CancelToken::default())).await;
        assert!(log_out.ok && log_out.process_truncated, "{}", log_out.output);
        let (_, log_rendered_body) = log_out.output.split_once('\n').unwrap();
        assert!(
            log_rendered_body.len() > BASH_SPILL_PREVIEW_BYTES + 1_000 && log_rendered_body.len() <= cap + 128,
            "cmd-logs inspection must skip 4 KiB shrink: got {} for cap {cap}",
            log_rendered_body.len()
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn batch_read_caps_aggregate_at_32kb_and_single_entry_at_12kb() {
        let root = temp_project();
        let line = format!("{}\n", "m".repeat(99));
        for i in 0..4 {
            std::fs::write(root.join(format!("docs/b{i}.txt")), line.repeat(200)).unwrap();
        }
        // 2 huge files in a batch: each is capped at <= 12 KiB (not 16 KiB).
        let two = read_file(&root, &json!({"files": [{"path": "docs/b0.txt"}, {"path": "docs/b1.txt"}]}));
        assert!(two.ok, "{}", two.output);
        let parts: Vec<&str> = two.output.split("=== docs/b").collect();
        assert_eq!(parts.len(), 3);
        for part in &parts[1..] {
            assert!(
                part.len() <= MAX_BATCH_FILE_READ_BYTES + 256,
                "each batch entry must cap near 12 KiB: got {}",
                part.len()
            );
        }
        // 4 huge files in a batch: aggregate reaches past old 24 KiB cap up to 32 KiB.
        let four = read_file(
            &root,
            &json!({"files": [{"path": "docs/b0.txt"}, {"path": "docs/b1.txt"}, {"path": "docs/b2.txt"}, {"path": "docs/b3.txt"}]}),
        );
        assert!(four.ok, "{}", four.output);
        assert!(four.output.len() > 26_000 && four.output.len() <= MAX_BATCH_READ_BYTES + 1_024, "len={}", four.output.len());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn codex_bare_hunk_tiebreaks_forward_cursor_and_eof_while_rejecting_single_line_ambiguity() {
        let root = temp_project();

        // 1. Duplicate identical blocks with a single h_idx == 0 bare-`@@` hunk are REJECTED (never silently patching block 1).
        let src = "fn one() {\n    let x = 1;\n    do_work();\n    return x;\n}\n\nfn two() {\n    let x = 1;\n    do_work();\n    return x;\n}\n";
        std::fs::write(root.join("src/seq.rs"), src).unwrap();
        let ambig_first = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/seq.rs\n",
            "@@\n",
            "     let x = 1;\n",
            "-    do_work();\n",
            "+    do_first();\n",
            "     return x;\n",
            "*** End Patch\n",
        );
        let r_ambig = edit_file(&root, &json!({"patch": ambig_first}));
        assert!(!r_ambig.ok && r_ambig.output.contains("matches 2 times"), "{}", r_ambig.output);
        assert_eq!(std::fs::read_to_string(root.join("src/seq.rs")).unwrap(), src);

        // Fuzzy TrimBoth bare-`@@` hunk on h_idx == 0 is also REJECTED.
        let ambig_fuzzy = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/seq.rs\n",
            "@@\n",
            "   let x = 1;\n",
            "-  do_work();\n",
            "+  do_first();\n",
            "   return x;\n",
            "*** End Patch\n",
        );
        let r_fuzzy = edit_file(&root, &json!({"patch": ambig_fuzzy}));
        assert!(!r_fuzzy.ok && r_fuzzy.output.contains("matches 2 times"), "{}", r_fuzzy.output);

        // 2. Sequential multi-hunk where hunk 0 is uniquely anchored and hunk 1 (h_idx > 0) has a unique forward match >= cursor_line succeeds.
        let seq_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/seq.rs\n",
            "@@\n",
            " fn one() {\n",
            "     let x = 1;\n",
            "-    do_work();\n",
            "+    do_first();\n",
            "     return x;\n",
            "@@\n",
            "     let x = 1;\n",
            "-    do_work();\n",
            "+    do_second();\n",
            "     return x;\n",
            "*** End Patch\n",
        );
        let r_seq = edit_file(&root, &json!({"patch": seq_patch}));
        assert!(r_seq.ok, "{}", r_seq.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/seq.rs")).unwrap(),
            "fn one() {\n    let x = 1;\n    do_first();\n    return x;\n}\n\nfn two() {\n    let x = 1;\n    do_second();\n    return x;\n}\n"
        );

        // Sequential multi-hunk with TWO forward matches >= cursor_line is REJECTED.
        let triple = "fn one() {\n    let x = 1;\n    do_work();\n    return x;\n}\nfn two() {\n    let x = 1;\n    do_work();\n    return x;\n}\nfn three() {\n    let x = 1;\n    do_work();\n    return x;\n}\n";
        std::fs::write(root.join("src/triple.rs"), triple).unwrap();
        let triple_patch = seq_patch.replace("src/seq.rs", "src/triple.rs");
        let r_triple = edit_file(&root, &json!({"patch": triple_patch}));
        assert!(!r_triple.ok && r_triple.output.contains("matches 2 times"), "{}", r_triple.output);

        // 3. Bare-`@@` trailing append WITHOUT `*** End of File` is REJECTED; WITH `*** End of File` succeeds at EOF (even with trailing blank line).
        let ts = "describe('a', () => {\n  it('x', () => {\n    expect(1).toBe(1);\n  });\n});\n\ndescribe('b', () => {\n  it('y', () => {\n    expect(2).toBe(2);\n  });\n});\n\n";
        std::fs::write(root.join("src/spec.ts"), ts).unwrap();
        let no_eof_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/spec.ts\n",
            "@@\n",
            "   });\n",
            " });\n",
            "+\n",
            "+describe('c', () => {});\n",
            "*** End Patch\n",
        );
        let r_no_eof = edit_file(&root, &json!({"patch": no_eof_patch}));
        assert!(!r_no_eof.ok && r_no_eof.output.contains("matches 2 times"), "{}", r_no_eof.output);

        let eof_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/spec.ts\n",
            "@@\n",
            "   });\n",
            " });\n",
            "+\n",
            "+describe('c', () => {});\n",
            "*** End of File\n",
            "*** End Patch\n",
        );
        let r_eof = edit_file(&root, &json!({"patch": eof_patch}));
        assert!(r_eof.ok, "{}", r_eof.output);
        let got_ts = std::fs::read_to_string(root.join("src/spec.ts")).unwrap();
        assert!(got_ts.contains("expect(2).toBe(2);\n  });\n});\n\ndescribe('c', () => {});\n"), "{got_ts}");
        assert!(!got_ts.contains("expect(1).toBe(1);\n  });\n});\n\ndescribe('c'"), "must append at EOF, not first block:\n{got_ts}");

        // 4. Single-line bare-`@@` append (only 1 non-empty context line) is STILL rejected as ambiguous.
        std::fs::write(root.join("src/single.rs"), "fn a() {\n}\n\nfn b() {\n}\n").unwrap();
        let single_ambig = "*** Begin Patch\n*** Update File: src/single.rs\n@@\n }\n+fn c() {}\n*** End Patch\n";
        let r_single = edit_file(&root, &json!({"patch": single_ambig}));
        assert!(!r_single.ok && r_single.output.contains("matches 2 times"), "{}", r_single.output);

        // 5. Wrapped-backwards ambiguity (both hits < cursor_line) is STILL rejected.
        let wrap_src = "fn a() {\n    let k = 1;\n    run();\n    done();\n}\nfn b() {\n    let k = 1;\n    run();\n    done();\n}\nfn tail() {\n    end_marker();\n}\n";
        std::fs::write(root.join("src/wrap.rs"), wrap_src).unwrap();
        let wrap_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: src/wrap.rs\n",
            "@@\n",
            " fn tail() {\n",
            "-    end_marker();\n",
            "+    end_marker_v2();\n",
            " }\n",
            "@@\n",
            "     let k = 1;\n",
            "-    run();\n",
            "+    run_v2();\n",
            "     done();\n",
            "*** End Patch\n",
        );
        let r_wrap = edit_file(&root, &json!({"patch": wrap_patch}));
        assert!(!r_wrap.ok && r_wrap.output.contains("matches 2 times"), "{}", r_wrap.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_accepts_flat_ranges_and_clamps_past_eof_requests() {
        let root = temp_project();
        let body: String = (1..=200).map(|i| format!("line {i:03}\n")).collect();
        std::fs::write(root.join("src/f.txt"), &body).unwrap();

        // 1. Flat integer pairs [s, e] and [s1, e1, s2, e2] (plus JSON string form) parse cleanly.
        let r1 = read_file(&root, &json!({"path": "src/f.txt", "ranges": [10, 12]}));
        assert!(r1.ok && r1.output.contains("--- lines 10-12 ---\n10 line 010\n11 line 011\n12 line 012\n"), "{}", r1.output);
        let r2 = read_file(&root, &json!({"path": "src/f.txt", "ranges": [10, 11, 199, 200]}));
        assert!(r2.ok && r2.output.contains("10 line 010\n") && r2.output.contains("200 line 200\n"), "{}", r2.output);
        let r_str = read_file(&root, &json!({"path": "src/f.txt", "ranges": "[150, 152]"}));
        assert!(r_str.ok && r_str.output.contains("150 line 150\n151 line 151\n152 line 152\n"), "{}", r_str.output);

        // Odd-length or reversed flat arrays fail cleanly.
        let r_odd = read_file(&root, &json!({"path": "src/f.txt", "ranges": [10, 12, 20]}));
        assert!(!r_odd.ok, "{}", r_odd.output);
        let r_rev = read_file(&root, &json!({"path": "src/f.txt", "ranges": [50, 20]}));
        assert!(!r_rev.ok && r_rev.output.contains("before start"), "{}", r_rev.output);

        // 2. Past-EOF offset clamps to explicit limit or default 100-line tail and preserves header in ReadCache.
        let mut cache = ReadCache::new(&root);
        let mut full = read_file(&root, &json!({"path": "src/f.txt"}));
        cache.observe("read_file", &json!({"path": "src/f.txt"}), &mut full, false);

        let args_lim = json!({"path": "src/f.txt", "offset": 999, "limit": 20});
        let mut clamped_lim = read_file(&root, &args_lim);
        assert!(
            clamped_lim.ok
                && clamped_lim.output.contains("[EOF clamp: requested line 999 > 200 total lines; showing lines 181-200]\n")
                && clamped_lim.output.contains("181 line 181\n")
                && clamped_lim.output.contains("200 line 200\n"),
            "{}",
            clamped_lim.output
        );
        cache.observe("read_file", &args_lim, &mut clamped_lim, false);
        assert!(clamped_lim.output.contains("[EOF clamp: requested line 999 > 200 total lines; showing lines 181-200]\n"));

        let clamped_def = read_file(&root, &json!({"path": "src/f.txt", "offset": 500}));
        assert!(
            clamped_def.ok
                && clamped_def.output.contains("[EOF clamp: requested line 500 > 200 total lines; showing lines 101-200]\n")
                && clamped_def.output.contains("101 line 101\n"),
            "{}",
            clamped_def.output
        );

        // 3. File whose content mentions "[EOF clamp:" (like tools.rs itself) is NOT misclassified as clamped.
        let mention_body: String = (1..=80)
            .map(|i| if i == 10 { "let s = \"[EOF clamp: fake]\";\n".into() } else { format!("code line {i:03}\n") })
            .collect();
        std::fs::write(root.join("src/mention.rs"), &mention_body).unwrap();
        let mention_args = json!({"path": "src/mention.rs"});
        let mut m1 = read_file(&root, &mention_args);
        cache.observe("read_file", &mention_args, &mut m1, false);
        let mut m2 = read_file(&root, &mention_args);
        cache.observe("read_file", &mention_args, &mut m2, false);
        assert!(m2.output.starts_with(UNCHANGED_READ_PREFIX), "content mentioning [EOF clamp: must still dedup: {}", m2.output);

        // 4. EOF-clamped read where line 1 exceeds max_bytes emits 0-line message, NEVER "showing lines S-S".
        let wide_line = format!("{}\n", "z".repeat(400));
        std::fs::write(root.join("src/wide.txt"), wide_line.repeat(5)).unwrap();
        let tiny_caps = OutputCaps::default();
        let empty_off = read_single_file(&root, &json!({"path": "src/wide.txt", "offset": 99}), tiny_caps, 32, ReadImageLimits::single(), &CancelToken::default());
        assert!(
            empty_off.ok
                && empty_off.output.contains("[EOF clamp: requested line 99 > 5 total lines; 0 lines fit within output limit]\n")
                && !empty_off.output.contains("showing lines"),
            "{}",
            empty_off.output
        );
        let empty_rng = read_single_file(&root, &json!({"path": "src/wide.txt", "ranges": [99, 120]}), tiny_caps, 32, ReadImageLimits::single(), &CancelToken::default());
        assert!(
            empty_rng.ok
                && empty_rng.output.contains("[EOF clamp: requested line 99 > 5 total lines; 0 lines fit within output limit]\n")
                && !empty_rng.output.contains("showing lines"),
            "{}",
            empty_rng.output
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bash_deadline_auto_bumps_for_explicit_shell_timeout_commands() {
        let dl = |v: Value| {
            let d = bash_deadline(&v);
            (d.secs, d.requested)
        };
        assert_eq!(dl(json!({"command": "echo hi"})), (60, None));
        assert_eq!(dl(json!({"command": "timeout 570 ./flat"})), (580, None));
        assert_eq!(dl(json!({"command": "timeout 40 node vm.js"})), (60, None));
        assert_eq!(dl(json!({"command": "timeout 90 node vm.js"})), (100, None));
        assert_eq!(dl(json!({"command": "timeout 150 pytest"})), (160, None));
        assert_eq!(dl(json!({"command": "timeout -k 5 --signal=KILL 200 ./sim"})), (210, None));
        assert_eq!(dl(json!({"command": "timeout 5m ./sim"})), (310, None));
        assert_eq!(dl(json!({"command": "timeout 2.5m ./sim"})), (160, None));
        assert_eq!(dl(json!({"command": "timeout 900 ./huge"})), (BASH_MAX_TIMEOUT_SECS, None));
        assert_eq!(dl(json!({"command": "cd sub && FOO=1 /usr/bin/gtimeout --preserve-status 240 ./run"})), (250, None));
        // Wrapper flags: `env -i` and `sudo -n` are boolean flags, while `stdbuf -i 0` and `env -u K` consume args.
        assert_eq!(dl(json!({"command": "env -i timeout 240 ./run"})), (250, None));
        assert_eq!(dl(json!({"command": "/usr/bin/env -i -u HOME FOO=1 timeout 240 ./run"})), (250, None));
        assert_eq!(dl(json!({"command": "stdbuf -i 0 -o L timeout 240 ./run"})), (250, None));
        assert_eq!(dl(json!({"command": "sudo -n -u root timeout 240 ./run"})), (250, None));
        // Explicit smaller timeout_secs is always respected.
        assert_eq!(dl(json!({"command": "timeout 570 ./flat", "timeout_secs": 30})), (30, None));
        // Quoted strings, comments, heredoc bodies, and flags do NOT trigger shell timeout auto-bump.
        assert_eq!(dl(json!({"command": "echo 'timeout 570'"})), (60, None));
        assert_eq!(dl(json!({"command": "# timeout 570\necho hi"})), (60, None));
        assert_eq!(dl(json!({"command": "curl --connect-timeout 300 https://example.com"})), (60, None));
        assert_eq!(dl(json!({"command": "cat <<EOF\ntimeout 570 ./fake\nEOF\necho ok"})), (60, None));
        assert_eq!(dl(json!({"command": "cat <<- 'EOF'\n\ttimeout 570 ./fake\n\tEOF"})), (60, None));
        assert_eq!(dl(json!({"command": "cat <<'EOF' > s.sh\ntimeout 570 ./fake\nEOF\ntimeout 200 ./real"})), (210, None));
    }

    #[test]
    fn read_cache_persists_post_edit_base_across_consecutive_edits_and_partial_reads() {
        let root = temp_project();
        let path = root.join("docs/multi_edit.txt");
        let text: String = (1..=250).map(|i| format!("stable row number {i:03}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let canon = path.canonicalize().unwrap();
        let mut cache = ReadCache::new(&root);

        // 1. Read full file, then apply TWO consecutive edits (via mark_edited) without reading in between.
        let full = json!({"path": "docs/multi_edit.txt"});
        let mut r0 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r0, false);

        let e1 = edit_file(&root, &json!({"path": "docs/multi_edit.txt", "old_string": "stable row number 040\n", "new_string": "EDITED ROW 040\n"}));
        assert!(e1.ok);
        cache.mark_edited(&canon);

        let e2 = edit_file(&root, &json!({"path": "docs/multi_edit.txt", "old_string": "stable row number 180\n", "new_string": "EDITED ROW 180\n"}));
        assert!(e2.ok);
        cache.mark_edited(&canon);

        let mut r_after2 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r_after2, false);
        assert!(r_after2.output.contains("[lines 1-34 unchanged]\n"), "{}", r_after2.output);
        assert!(r_after2.output.contains("40 EDITED ROW 040\n"), "{}", r_after2.output);
        assert!(r_after2.output.contains("[lines 46-174 unchanged]\n"), "{}", r_after2.output);
        assert!(r_after2.output.contains("180 EDITED ROW 180\n"), "{}", r_after2.output);
        assert!(r_after2.output.contains("[lines 186-250 unchanged]\n"), "{}", r_after2.output);

        // 2. Edit #3 -> partial wide read (lines 1..100, >60L) -> Edit #4 -> full read collapses already-seen 1..100 AND untouched 101..204!
        let e3 = edit_file(&root, &json!({"path": "docs/multi_edit.txt", "old_string": "stable row number 060\n", "new_string": "EDITED ROW 060\n"}));
        assert!(e3.ok);
        cache.mark_edited(&canon);

        let partial1 = json!({"path": "docs/multi_edit.txt", "offset": 1, "limit": 100});
        let mut r_p1 = read_file(&root, &partial1);
        cache.observe("read_file", &partial1, &mut r_p1, false);
        assert!(r_p1.output.contains("60 EDITED ROW 060\n") && r_p1.output.contains("[lines 1-54 unchanged]\n"), "{}", r_p1.output);

        let e4 = edit_file(&root, &json!({"path": "docs/multi_edit.txt", "old_string": "stable row number 210\n", "new_string": "EDITED ROW 210\n"}));
        assert!(e4.ok);
        cache.mark_edited(&canon);

        let mut r_after4 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r_after4, false);
        assert!(
            r_after4.output.contains("210 EDITED ROW 210\n")
                && r_after4.output.contains("[lines 1-204 unchanged]\n")
                && !r_after4.output.contains("120 stable row number 120\n"),
            "post_edit_base must survive partial read + consecutive edit: {}",
            r_after4.output
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_cache_shows_reverted_line_after_partial_read_and_clears_base_on_file_shrink() {
        let root = temp_project();
        let path = root.join("docs/revert_shrink.txt");
        let v0: String = (1..=250).map(|i| format!("stable row number {i:03}\n")).collect();
        std::fs::write(&path, &v0).unwrap();
        let canon = path.canonicalize().unwrap();
        let mut cache = ReadCache::new(&root);
        let full = json!({"path": "docs/revert_shrink.txt"});
        let partial = json!({"path": "docs/revert_shrink.txt", "offset": 1, "limit": 100});

        // (a) Read 250L V0 -> edit L40 V1 (mark_edited) -> partial read 1..100 V1 -> revert L40 back to V0 -> read 1..100 MUST show L40 reverted!
        let mut r0 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r0, false);

        let e_v1 = edit_file(&root, &json!({"path": "docs/revert_shrink.txt", "old_string": "stable row number 040\n", "new_string": "TEMP EDIT 040\n"}));
        assert!(e_v1.ok);
        cache.mark_edited(&canon);

        let mut r_p1 = read_file(&root, &partial);
        cache.observe("read_file", &partial, &mut r_p1, false);
        assert!(r_p1.output.contains("40 TEMP EDIT 040\n"), "{}", r_p1.output);

        // Revert via mark_edited -> read 1..100 must show L40 reverted, NEVER [lines 1-100 unchanged].
        let e_rev = edit_file(&root, &json!({"path": "docs/revert_shrink.txt", "old_string": "TEMP EDIT 040\n", "new_string": "stable row number 040\n"}));
        assert!(e_rev.ok);
        cache.mark_edited(&canon);

        let mut r_rev = read_file(&root, &partial);
        cache.observe("read_file", &partial, &mut r_rev, false);
        assert!(
            r_rev.output.contains("40 stable row number 040\n") && !r_rev.output.contains("[lines 1-100 unchanged]"),
            "reverted L40 must be shown after partial read + mark_edited revert: {}",
            r_rev.output
        );

        // Also test in-place edit_file followed by external revert (no mark_edited): read 1..100 MUST show L40 reverted!
        let mut e_v2 = edit_file(&root, &json!({"path": "docs/revert_shrink.txt", "old_string": "stable row number 040\n", "new_string": "TEMP EDIT TWO 040\n"}));
        assert!(e_v2.ok);
        cache.observe("edit_file", &json!({"path": "docs/revert_shrink.txt"}), &mut e_v2, true);
        std::fs::write(&path, &v0).unwrap();
        let mut r_ext_rev = read_file(&root, &partial);
        cache.observe("read_file", &partial, &mut r_ext_rev, false);
        assert!(
            r_ext_rev.output.contains("40 stable row number 040\n") && !r_ext_rev.output.contains("[lines 1-100 unchanged]"),
            "reverted L40 must be shown after in-place edit + external revert: {}",
            r_ext_rev.output
        );

        // (b) Read 250L V0 -> delete 50 lines (200L V1) -> full read 1..200 clears post_edit_bases (no permanent pin).
        let mut r_full_v0 = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r_full_v0, false);
        let v_shrunk: String = (1..=200).map(|i| format!("stable row number {i:03}\n")).collect();
        std::fs::write(&path, &v_shrunk).unwrap();
        cache.mark_edited(&canon);
        assert!(!cache.entries[&canon].post_edit_bases.is_empty());
        let mut r_shrunk = read_file(&root, &full);
        cache.observe("read_file", &full, &mut r_shrunk, false);
        assert!(
            cache.entries[&canon].post_edit_bases.is_empty(),
            "full read 1..200 of shrunk file must clear post_edit_bases"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn edit_file_files_direct_old_new_replace_all_mixed_and_atomic() {
        let root = temp_project();
        let data = root.join("data");
        std::fs::write(root.join("a.rs"), "fn alpha() { let x = 1; let y = x + x; }\n").unwrap();
        std::fs::write(root.join("b.rs"), "fn beta() { old_call(); }\n").unwrap();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // Direct old_string/new_string/replace_all mixed with edits[] and content + verify.
        let ok = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "a.rs", "old_string": "x", "new_string": "z", "replace_all": true},
                    {"path": "b.rs", "edits": [{"old_string": "old_call", "new_string": "new_call"}]},
                    {"path": "c.rs", "content": "pub const CREATED: usize = 42;\n"}
                ],
                "verify": "cat a.rs b.rs c.rs"
            }),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(ok.ok, "{}", ok.output);
        assert!(ok.output.contains("[verify exit 0]"), "{}", ok.output);
        assert_eq!(std::fs::read_to_string(root.join("a.rs")).unwrap(), "fn alpha() { let z = 1; let y = z + z; }\n");
        assert_eq!(std::fs::read_to_string(root.join("b.rs")).unwrap(), "fn beta() { new_call(); }\n");
        assert_eq!(std::fs::read_to_string(root.join("c.rs")).unwrap(), "pub const CREATED: usize = 42;\n");

        // Failure on second direct entry rolls back (never writes a.rs) and skips verify.
        let fail = execute(
            "edit_file",
            &json!({
                "files": [
                    {"path": "a.rs", "old_string": "alpha", "new_string": "changed"},
                    {"path": "b.rs", "old_string": "nonexistent", "new_string": "x"}
                ],
                "verify": "touch should_not_exist"
            }),
            &data,
            &root,
            caps,
            cancel,
        )
        .await;
        assert!(!fail.ok && fail.output.contains("Nothing was written"), "{}", fail.output);
        assert!(std::fs::read_to_string(root.join("a.rs")).unwrap().contains("alpha"));
        assert!(!root.join("should_not_exist").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outline_reserves_budget_for_long_heads_drops_empty_outline_and_reports_more_symbols() {
        let root = temp_project();
        // 1. Long head lines (140 B each * 180 = 25 KiB > 16 KiB): head shrinks so outline is NOT silently dropped!
        let mut long_head = String::new();
        for i in 1..=180 {
            long_head.push_str(&format!("// long header {i:03} {}\n", "p".repeat(120)));
        }
        for i in 181..=540 {
            if i % 3 == 0 {
                long_head.push_str(&format!("pub fn sym_{i:03}() {{\n    let v = {i};\n}}\n"));
            } else {
                long_head.push_str(&format!("// filler {i}\n"));
            }
        }
        std::fs::write(root.join("src/long_head.rs"), &long_head).unwrap();
        let out = read_file(&root, &json!({"path": "src/long_head.rs"}));
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("--- outline (lines "), "long head must reserve outline budget: {}", out.output);
        assert!(out.output.contains("] pub fn sym_183() {"), "{}", out.output);
        assert!(out.output.contains("(+") && out.output.contains(" more symbols through line "), "truncated outline must report remaining symbols: {}", out.output);

        // 2. build_outline_section returns None when budget cannot fit even one symbol (never emits empty footer).
        let syms = vec![SymbolSpan { start: 200, end: 210, depth: 0, header: "pub fn foo() {".into() }];
        assert!(build_outline_section(&syms, 180, 500, 40).is_none());
        assert!(build_outline_section(&syms, 250, 500, 4096).is_none());
        // With tiny explicit max_output_bytes where no outline entry fits, read_file falls back cleanly without empty outline footer.
        let tiny_caps = OutputCaps::from_settings(&crate::config::Settings { max_output_bytes: Some(1_000), ..Default::default() }, None);
        let out_tiny = super::read_file(&root, &json!({"path": "src/long_head.rs"}), tiny_caps, &CancelToken::default());
        assert!(out_tiny.ok, "{}", out_tiny.output);
        assert!(!out_tiny.output.contains("outlined;\n") && (!out_tiny.output.contains("outlined;") || out_tiny.output.contains("--- outline (")), "{}", out_tiny.output);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn read_file_batch_resolves_per_entry_read_cache_and_budgets_only_uncached_files() {
        let root = temp_project();
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = crate::state::Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, crate::config::ApprovalMode::Auto).unwrap();
        core.set_project_approval_mode(&root, crate::config::ApprovalMode::Auto).unwrap();
        let registry = crate::registry::Registry::builtin_only();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());

        // Write 3 ~9 KB files and 1 ~13 KB new file.
        let mk_file = |tag: &str, lines: usize| -> String {
            (1..=lines).map(|i| format!("{tag} line {i:03} {}\n", "v".repeat(55))).collect()
        };
        std::fs::write(root.join("src/c1.txt"), mk_file("c1", 130)).unwrap();
        std::fs::write(root.join("src/c2.txt"), mk_file("c2", 130)).unwrap();
        std::fs::write(root.join("src/c3.txt"), mk_file("c3", 130)).unwrap();
        std::fs::write(root.join("src/new_big.txt"), mk_file("new", 190)).unwrap();

        let mut cache = ReadCache::with_caps(&root, caps);
        // Warm cache with c1, c2, c3 via standalone reads.
        for p in ["src/c1.txt", "src/c2.txt", "src/c3.txt"] {
            let a = json!({"path": p});
            let mut o = cache.run(&registry, "read_file", &a, &core, caps, &cancel).await;
            assert!(o.ok, "{}", o.output);
            cache.observe("read_file", &a, &mut o, false);
        }

        // Batch reading 3 cached + 1 new 13 KB file: cached entries stub as `[unchanged: <path> rev:<tag>]`,
        // and new_big.txt gets the full remaining budget without truncation (line 190 shown!).
        let mixed = json!({"files": [
            {"path": "src/c1.txt"},
            {"path": "src/c2.txt"},
            {"path": "src/c3.txt"},
            {"path": "src/new_big.txt"}
        ]});
        let mut out = cache.run(&registry, "read_file", &mixed, &core, caps, &cancel).await;
        assert!(out.ok, "{}", out.output);
        for p in ["src/c1.txt", "src/c2.txt", "src/c3.txt"] {
            assert!(out.output.contains(&format!("=== {p} ===\n[unchanged: {p} rev:")), "cached entry must emit compact stub: {}", out.output);
            assert!(!out.output.contains(&format!("1 {} line 001", &p[4..6])), "cached entry must not re-emit body");
        }
        assert!(out.output.contains("=== src/new_big.txt ===\n[rev:"), "{}", out.output);
        assert!(out.output.contains("190 new line 190"), "uncached file must get full remaining budget without starvation: {}", out.output);
        assert!(!out.output.contains("output limit reached"), "{}", out.output);

        // Observing the batch records new_big.txt so subsequent standalone & batch reads hit cache!
        cache.observe("read_file", &mixed, &mut out, false);
        assert!(cache.lookup("read_file", &json!({"path": "src/new_big.txt"})).is_some(), "new batch entry must populate standalone ReadCache");
        let full_hit = cache.lookup("read_file", &mixed).expect("repeat batch must now hit ReadCache for all 4 files");
        assert!(full_hit.output.contains("[unchanged: src/new_big.txt rev:"), "{}", full_hit.output);

        // Direct read_file + observe path (used by batch.rs) also collapses cached entries while recording uncached ones.
        std::fs::write(root.join("src/c2.txt"), "c2 modified content\n").unwrap();
        let mut direct = super::read_file(&root, &mixed, caps, &cancel);
        cache.observe("read_file", &mixed, &mut direct, false);
        assert!(direct.output.contains("[unchanged: src/c1.txt rev:"), "observe must collapse unchanged batch section: {}", direct.output);
        assert!(direct.output.contains("1 c2 modified content"), "modified entry must remain verbatim: {}", direct.output);
        assert!(cache.lookup("read_file", &json!({"path": "src/c2.txt"})).is_some(), "modified batch entry must update ReadCache");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn python_multiline_def_and_class_spans_work_in_outline_and_sparse_grep() {
        let root = temp_project();
        let py = r#"class WorkerPool(
    BasePool,
    Mixin,
):  # manages workers
    async def run_job(
        self,
        items: list[str] = ["a:b # not comment"],
        opts: dict = {"k": 1},
    ) -> dict[str, int]:  # trailing comment with )
        total = 0
        for item in items:
            if item == "UNIQUE_PY_NEEDLE":
                total += 1
        return {"total": total}

    def single_with_comment(self): # comment
        return 42

class JsStyle {
    method() {
        return 1;
    }
}
"#;
        let lines: Vec<&str> = py.lines().collect();
        let syms = scan_structural_symbols(&lines);
        let find = |prefix: &str| syms.iter().find(|s| s.header.starts_with(prefix)).expect(prefix);
        let cls = find("class WorkerPool(");
        assert_eq!((cls.start, cls.end, cls.depth), (1, 17, 0));
        let run = find("async def run_job(");
        assert_eq!((run.start, run.end, run.depth), (5, 14, 1));
        let single = find("def single_with_comment(self):");
        assert_eq!((single.start, single.end, single.depth), (16, 17, 1));
        let js = find("class JsStyle {");
        assert_eq!((js.start, js.end), (19, 23));

        // Sparse grep hitting line 12 inside multiline async def expands the full enclosing function [L5-14].
        std::fs::write(root.join("src/pool.py"), py).unwrap();
        let g = grep_tool(&root, &json!({"pattern": "UNIQUE_PY_NEEDLE"}));
        assert!(g.ok, "{}", g.output);
        assert!(g.output.contains("5-     async def run_job(") && g.output.contains("12:             if item == \"UNIQUE_PY_NEEDLE\":") && g.output.contains("14-         return {\"total\": total}"), "{}", g.output);

        // Large Python file outline also emits full [Lstart-Lend] spans for multiline def/class.
        let mut big_py = (1..=185).map(|i| format!("# header {i:03} {}\n", "h".repeat(80))).collect::<String>();
        big_py.push_str("def multi_sig(\n    alpha: int,\n    beta: str,\n) -> bool: # comment\n    x = alpha\n    return bool(x)\n");
        for i in 192..=530 {
            big_py.push_str(&format!("# tail {i:03} {}\n", "t".repeat(40)));
        }
        std::fs::write(root.join("src/big.py"), &big_py).unwrap();
        let r = read_file(&root, &json!({"path": "src/big.py"}));
        assert!(r.ok && r.output.contains("[L186-191] def multi_sig(\n"), "{}", r.output);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grep_overflow_rollup_lists_files_or_dir_groups_and_glob_supports_path() {
        let root = temp_project();
        // 1. <= 30 unshown files: lists `path (N)` sorted by hit count desc then path asc, right before trailer.
        for (idx, hits) in [(0, 10), (1, 10), (2, 10), (3, 10), (4, 10), (5, 10), (6, 3), (7, 15), (8, 7), (9, 15)] {
            std::fs::write(root.join(format!("src/g{idx:02}.txt")), "OVERFLOW_TOKEN\n".repeat(hits)).unwrap();
        }
        let g_small = grep_tool(&root, &json!({"pattern": "OVERFLOW_TOKEN"}));
        assert!(g_small.ok, "{}", g_small.output);
        let (_, rollup_and_trailer) = g_small.output.split_once("--- 4 more matching files ---\n").expect("<=30 unshown rollup header");
        let (rollup, trailer) = rollup_and_trailer.split_once("… the first ").expect("rollup must precede trailer");
        assert!(rollup.len() <= 1_500, "rollup {} > 1500", rollup.len());
        assert_eq!(rollup, "src/g07.txt (15)\nsrc/g09.txt (15)\nsrc/g08.txt (7)\nsrc/g06.txt (3)\n");
        assert!(trailer.contains("in 10 files"), "{trailer}");

        // 2. > 30 unshown files: groups by top 1-2 path components `dir/ (F files, H hits)` sorted by hits desc + top files.
        for i in 0..20 {
            std::fs::create_dir_all(root.join("crates/core/src")).unwrap();
            std::fs::write(root.join(format!("crates/core/src/c{i:02}.rs")), "WIDE_HIT\n".repeat(12)).unwrap();
        }
        for i in 0..18 {
            std::fs::create_dir_all(root.join("crates/tui/src")).unwrap();
            std::fs::write(root.join(format!("crates/tui/src/t{i:02}.rs")), "WIDE_HIT\n".repeat(5)).unwrap();
        }
        for i in 0..8 {
            std::fs::write(root.join(format!("docs/d{i:02}.md")), "WIDE_HIT\n".repeat(4)).unwrap();
        }
        std::fs::write(root.join("root_hit.txt"), "WIDE_HIT\n".repeat(25)).unwrap();
        let g_wide = grep_tool(&root, &json!({"pattern": "WIDE_HIT"}));
        assert!(g_wide.ok, "{}", g_wide.output);
        let (_, rest) = g_wide.output.split_once("--- 41 more matching files by dir ---\n").expect(">30 unshown dir rollup");
        let (dir_rollup, _) = rest.split_once("… the first ").expect("dir rollup must precede trailer");
        assert!(dir_rollup.len() <= 1_500, "rollup {} > 1500", dir_rollup.len());
        assert!(dir_rollup.contains("crates/core/ (14 files, 168 hits)\n"), "{dir_rollup}");
        assert!(dir_rollup.contains("crates/tui/ (18 files, 90 hits)\n"), "{dir_rollup}");
        assert!(dir_rollup.contains("docs/ (8 files, 32 hits)\n"), "{dir_rollup}");
        assert!(dir_rollup.contains("./ (1 file, 25 hits)\n"), "{dir_rollup}");
        assert!(dir_rollup.contains("top files: root_hit.txt (25)"), "{dir_rollup}");
        assert_eq!(grep_tool(&root, &json!({"pattern": "WIDE_HIT"})).output, g_wide.output, "dir rollup must be deterministic");

        // 3. glob_tool honors optional `path` subdir safely and rejects escapes / `.git` / non-dir trailing slash.
        let scoped = glob_tool(&root, &json!({"pattern": "*.rs", "path": "src/deep"}));
        assert!(scoped.ok && scoped.output == "src/deep/b.rs", "{}", scoped.output);
        let rel_sub = glob_tool(&root, &json!({"pattern": "deep/*.rs", "path": "src"}));
        assert!(rel_sub.ok && rel_sub.output == "src/deep/b.rs", "{}", rel_sub.output);
        let escape = glob_tool(&root, &json!({"pattern": "*", "path": "../outside"}));
        assert!(!escape.ok && escape.output.contains("escapes the project root"), "{}", escape.output);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "x").unwrap();
        let git = glob_tool(&root, &json!({"pattern": "*", "path": ".git"}));
        assert!(!git.ok && git.output.contains(".git is excluded"), "{}", git.output);
        let not_dir = glob_tool(&root, &json!({"pattern": "*", "path": "src/a.rs/"}));
        assert!(!not_dir.ok && not_dir.output.contains("not a directory"), "{}", not_dir.output);
        let reg_file = glob_tool(&root, &json!({"pattern": "*", "path": "src/a.rs"}));
        assert!(!reg_file.ok && reg_file.output.contains("not a directory: src/a.rs"), "{}", reg_file.output);

        // 4. 1-file MAX_GREP_BYTES truncation emits ZERO "more matching file" rollup, and multi-file
        // MAX_GREP_BYTES truncation keeps body.len() <= MAX_GREP_BYTES without listing partially shown files!
        let wide_line = format!("LONG_CAP_HIT {}\n", "x".repeat(270));
        std::fs::write(root.join("src/solo_wide.txt"), wide_line.repeat(50)).unwrap();
        let g_solo = grep_tool(&root, &json!({"pattern": "LONG_CAP_HIT", "path": "src/solo_wide.txt"}));
        assert!(g_solo.ok, "{}", g_solo.output);
        assert!(!g_solo.output.contains("more matching file"), "1-file truncation must emit zero rollup: {}", g_solo.output);
        let (solo_body, solo_trailer) = g_solo.output.trim_end_matches('\n').rsplit_once('\n').unwrap();
        assert!(solo_body.len() <= MAX_GREP_BYTES, "solo body {} > {MAX_GREP_BYTES}", solo_body.len());
        assert!(solo_trailer.contains("output limit reached after"), "{solo_trailer}");

        for i in 0..12 {
            let line = format!("MULTI_CAP_HIT file{i:02} {}\n", "y".repeat(260));
            std::fs::write(root.join(format!("src/mc{i:02}.txt")), line.repeat(10)).unwrap();
        }
        let g_multi = grep_tool(&root, &json!({"pattern": "MULTI_CAP_HIT"}));
        assert!(g_multi.ok, "{}", g_multi.output);
        let (multi_body, multi_trailer) = g_multi.output.trim_end_matches('\n').rsplit_once('\n').unwrap();
        assert!(multi_body.len() <= MAX_GREP_BYTES, "multi body {} > {MAX_GREP_BYTES}", multi_body.len());
        assert!(multi_trailer.contains("output limit reached after"), "{multi_trailer}");
        assert!(multi_body.contains("more matching file"), "multi-file byte truncation must include rollup: {multi_body}");
        let (shown_part, rollup_part) = multi_body.split_once("--- ").unwrap();
        assert!(shown_part.contains("src/mc00.txt:\n"), "{shown_part}");
        assert!(!rollup_part.contains("src/mc00.txt"), "shown file must not repeat in rollup: {rollup_part}");

        // 5. Symlinked project root (like macOS /var/folders -> /private/var/folders) produces relative paths!
        #[cfg(unix)]
        {
            let link_root = std::env::temp_dir().join(format!("omx-sym-root-{}", uuid::Uuid::new_v4()));
            std::os::unix::fs::symlink(&root, &link_root).unwrap();
            let g_sym = grep_tool(&link_root, &json!({"pattern": "WIDE_HIT"}));
            let _ = std::fs::remove_file(&link_root);
            assert!(g_sym.ok, "{}", g_sym.output);
            assert!(g_sym.output.contains("crates/core/ (14 files, 168 hits)\n"), "symlinked root must emit relative dir rollup: {}", g_sym.output);
            assert!(!g_sym.output.contains("/tmp/"), "must not leak absolute root prefix: {}", g_sym.output);
        }

        // 6. Reduced-budget batched `files[]` outlined read on a partially-cached file preserves its outline section!
        let mut outlined_src = (1..=185).map(|i| format!("// header line {i:03} {}\n", "h".repeat(60))).collect::<String>();
        outlined_src.push_str("pub fn alpha_entry() {\n    let x = 1;\n}\n");
        for i in 189..=550 {
            outlined_src.push_str(&format!("// body line {i:03} {}\n", "b".repeat(55)));
        }
        outlined_src.push_str("pub fn omega_tail() {\n    let z = 9;\n}\n");
        std::fs::write(root.join("src/big_out.rs"), &outlined_src).unwrap();
        std::fs::write(root.join("src/peer.rs"), "pub fn peer() {}\n").unwrap();
        let mut cache = ReadCache::new(&root);
        let cancel = CancelToken::default();
        let caps = OutputCaps::default();
        // Partially cache lines 1..=100 of big_out.rs first.
        let partial_args = json!({"path": "src/big_out.rs", "offset": 1, "limit": 100});
        let mut partial_out = super::read_file(&root, &partial_args, caps, &cancel);
        assert!(partial_out.ok);
        cache.observe("read_file", &partial_args, &mut partial_out, false);
        // Now read both peer.rs and big_out.rs in one batch (reduced budget per file -> big_out.rs outlines!).
        let batch_args = json!({"files": [{"path": "src/peer.rs"}, {"path": "src/big_out.rs"}]});
        let mut batch_out = super::read_file(&root, &batch_args, caps, &cancel);
        assert!(batch_out.ok && batch_out.output.contains("omega_tail"), "raw batch read must outline: {}", batch_out.output);
        cache.observe("read_file", &batch_args, &mut batch_out, false);
        assert!(batch_out.output.contains("omega_tail") && batch_out.output.contains("alpha_entry"), "ReadCache::observe must preserve reduced-budget batch outline: {}", batch_out.output);
        assert!(cache.lookup("read_file", &json!({"path": "src/big_out.rs"})).is_none(), "reduced-budget batch outline must not promote full-budget outlined_unranged");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grep_files_only_returns_compact_file_counts_without_snippets() {
        let root = temp_project();
        std::fs::write(root.join("src/alpha.rs"), "needle one\nother\nneedle two\n").unwrap();
        std::fs::write(root.join("src/beta.rs"), "just needle here\n").unwrap();
        std::fs::write(root.join("src/gamma.txt"), "needle in txt\n").unwrap();

        let out = grep_tool(&root, &json!({"pattern": "needle", "files_only": true}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "src/alpha.rs (2)\nsrc/beta.rs (1)\nsrc/gamma.txt (1)\n");
        assert!(!out.output.contains("needle one"), "files_only must not emit match snippets: {}", out.output);

        // Stringified boolean + glob filter also work cleanly.
        let filtered = grep_tool(&root, &json!({"pattern": "needle", "glob": "*.rs", "files_only": "true"}));
        assert!(filtered.ok, "{}", filtered.output);
        assert_eq!(filtered.output, "src/alpha.rs (2)\nsrc/beta.rs (1)\n");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v6_schemas_whitespace_fallback_and_post_compaction_read_cache_full_reread() {
        // 1. Typed read_file.files[] items + symmetric top-level edit_file old_string/new_string.
        let schemas = tool_schemas().as_array().unwrap();
        let rf = schemas.iter().find(|t| t["function"]["name"] == "read_file").unwrap();
        let rf_item_props = &rf["function"]["parameters"]["properties"]["files"]["items"]["properties"];
        assert_eq!(rf_item_props["path"]["type"], "string");
        assert_eq!(rf_item_props["offset"]["type"], "integer");
        assert_eq!(rf_item_props["limit"]["type"], "integer");
        let ef = schemas.iter().find(|t| t["function"]["name"] == "edit_file").unwrap();
        assert_eq!(ef["function"]["description"], "Edit; files[], verify.");
        assert_eq!(ef["function"]["parameters"]["properties"]["old_string"]["type"], "string");
        assert_eq!(ef["function"]["parameters"]["properties"]["new_string"]["type"], "string");
        assert!(ef["function"]["parameters"]["properties"]["edits"].is_object());
        assert!(ef["function"]["parameters"]["properties"]["files"].is_object());
        assert!(ef["function"]["parameters"]["properties"]["verify"].is_object());

        let root = temp_project();

        // 2. Exact match strictly wins over indent-shifted twin; non-uniform relative indent & ambiguous trailing-ws fail cleanly.
        let prec = "fn a() {\n  let k = 1;\n}\nfn b() {\n      let k = 1;\n}\n";
        std::fs::write(root.join("src/prec.rs"), prec).unwrap();
        let exact_win = edit_file(&root, &json!({
            "path": "src/prec.rs", "old_string": "\n  let k = 1;\n", "new_string": "\n  let k = 9;\n"
        }));
        assert!(exact_win.ok && !exact_win.output.contains("normalizing"), "{}", exact_win.output);
        assert_eq!(std::fs::read_to_string(root.join("src/prec.rs")).unwrap(), "fn a() {\n  let k = 9;\n}\nfn b() {\n      let k = 1;\n}\n");

        // Combined trailing horizontal whitespace + negative indent shift (6 -> 2 spaces) preserves relative indentation.
        std::fs::write(root.join("src/dedent.rs"), "fn f() {\n  if ok {  \n      work();\t\n  }\n}\n").unwrap();
        let dedent = edit_file(&root, &json!({
            "path": "src/dedent.rs",
            "old_string": "      if ok {\n          work();\n      }",
            "new_string": "      if ok {\n          work2();\n      }"
        }));
        assert!(dedent.ok, "{}", dedent.output);
        assert_eq!(std::fs::read_to_string(root.join("src/dedent.rs")).unwrap(), "fn f() {\n  if ok {\n      work2();\n  }\n}\n");

        // Non-uniform relative indentation mismatch must be rejected.
        let bad_rel = edit_file(&root, &json!({
            "path": "src/dedent.rs",
            "old_string": "    if ok {\n      work2();\n    }",
            "new_string": "    if ok {\n      work3();\n    }"
        }));
        assert!(!bad_rel.ok, "non-uniform relative indent must fail: {}", bad_rel.output);

        // Ambiguous trailing-whitespace normalized match (count == 2) must be rejected without editing.
        let dup_ws = "let x = 1;  \nmid()\nlet x = 1;\t\n";
        std::fs::write(root.join("src/dup_ws.rs"), dup_ws).unwrap();
        let ambig_ws = edit_file(&root, &json!({
            "path": "src/dup_ws.rs", "old_string": "let x = 1;\n", "new_string": "let x = 2;\n"
        }));
        assert!(!ambig_ws.ok, "ambiguous trailing-ws match must fail: {}", ambig_ws.output);
        assert_eq!(std::fs::read_to_string(root.join("src/dup_ws.rs")).unwrap(), dup_ws);

        // 3. Post-compaction ReadCache: mark_epoch_archived clears in_context (no [unchanged:] stub)
        //    and returns full verbatim file contents without outline-intercepting moderate (>180L) files.
        let mut big_src = String::new();
        for i in 1..=300 {
            big_src.push_str(&format!("pub fn sym_{i:03}() -> usize {{ {i} }}\n"));
        }
        std::fs::write(root.join("src/large_arch.rs"), &big_src).unwrap();
        let large_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(1_000_000));
        let mut cache = ReadCache::with_caps(&root, large_caps);
        let full = json!({"path": "src/large_arch.rs"});
        let mut pre = super::read_file(&root, &full, large_caps, &CancelToken::default());
        assert!(pre.ok && pre.output.contains("300 pub fn sym_300()"), "pre-compaction read fits whole");
        cache.observe("read_file", &full, &mut pre, false);

        cache.mark_epoch_archived();
        assert!(cache.lookup("read_file", &full).is_none(), "archived entry must not emit [unchanged:]");

        // Unbounded post-compaction read returns full verbatim contents without compact_archived outline intercept.
        let mut post_unbounded = super::read_file(&root, &full, large_caps, &CancelToken::default());
        let raw_len = post_unbounded.output.len();
        cache.observe("read_file", &full, &mut post_unbounded, false);
        assert_eq!(post_unbounded.output.len(), raw_len, "post-compaction reread must return full verbatim lines");
        assert!(post_unbounded.output.contains("300 pub fn sym_300()"), "{}", post_unbounded.output);
        assert!(!post_unbounded.output.contains("--- outline (lines 181-300) ---"), "{}", post_unbounded.output);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v7_batch_read_ranges_and_self_documenting_schemas() {
        let schemas = tool_schemas().as_array().unwrap();
        let rf = schemas.iter().find(|t| t["function"]["name"] == "read_file").unwrap();
        let rf_ranges = &rf["function"]["parameters"]["properties"]["files"]["items"]["properties"]["ranges"];
        assert_eq!(rf_ranges["type"], "array");
        assert_eq!(rf_ranges["items"]["type"], "array");
        assert_eq!(rf_ranges["items"]["items"]["type"], "integer");
        let ef = schemas.iter().find(|t| t["function"]["name"] == "edit_file").unwrap();
        let ef_props = &ef["function"]["parameters"]["properties"];
        assert_eq!(ef_props["verify"]["description"], "shell cmd after edit");
        let fl_props = &ef_props["files"]["items"]["properties"];
        assert_eq!(fl_props["content"]["type"], "string");
        assert_eq!(fl_props["edits"]["items"]["properties"]["old_string"]["type"], "string");
        assert_eq!(fl_props["edits"]["items"]["properties"]["new_string"]["type"], "string");

        let root = temp_project();
        let body_a: String = (1..=100).map(|i| format!("alpha line {i:03}\n")).collect();
        let body_b: String = (1..=100).map(|i| format!("beta line {i:03}\n")).collect();
        std::fs::write(root.join("src/a.txt"), &body_a).unwrap();
        std::fs::write(root.join("src/b.txt"), &body_b).unwrap();

        let batch = json!({
            "files": [
                {"path": "src/a.txt", "ranges": [[1, 3], [80, 82]]},
                {"path": "src/b.txt", "ranges": [[10, 90]]}
            ]
        });
        let mut out = read_file(&root, &batch);
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("=== src/a.txt ===\n") && out.output.contains("1 alpha line 001\n") && out.output.contains("82 alpha line 082\n"), "{}", out.output);
        assert!(!out.output.contains("40 alpha line 040\n"), "{}", out.output);
        assert!(out.output.contains("=== src/b.txt ===\n") && out.output.contains("10 beta line 010\n") && out.output.contains("90 beta line 090\n"), "{}", out.output);
        let mut cache = ReadCache::new(&root);
        cache.observe("read_file", &batch, &mut out, false);
        assert!(cache.lookup("read_file", &json!({"path": "src/b.txt", "ranges": [[15, 85]]})).is_some(), "batched ranged read must seed ReadCache");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v7_read_cache_write_seed_inplace_edit_diff_eof_and_failed_edit() {
        let root = temp_project();
        let mut cache = ReadCache::new(&root);

        // Bug 1: write_file seeds ReadCache (wide/unranged reread stubs, narrow stays verbatim, external formatter shows +/-5 diff, outline seeded).
        let written: String = (1..=120).map(|i| if i == 10 { "pub fn new_rule() -> bool { true }\n".into() } else { format!("// line {i:03}\n") }).collect();
        let w_args = json!({"path": "src/rule.rs", "content": written});
        let mut w_out = write_file(&root, &w_args);
        assert!(w_out.ok, "{}", w_out.output);
        cache.observe("write_file", &w_args, &mut w_out, true);
        let r_rule = json!({"path": "src/rule.rs"});
        assert!(cache.lookup("read_file", &r_rule).is_some_and(|o| o.output.starts_with(UNCHANGED_READ_PREFIX)), "write_file must seed ReadCache");
        assert!(cache.lookup("read_file", &json!({"path": "src/rule.rs", "offset": 1, "limit": 20})).is_none(), "narrow read after write stays verbatim");
        assert!(cache.outlines_summary(512).contains("new_rule"), "write_file must seed outline: {}", cache.outlines_summary(512));
        let ext_rule = std::fs::read_to_string(root.join("src/rule.rs")).unwrap().replace("// line 060\n", "// FORMATTED 060\n");
        std::fs::write(root.join("src/rule.rs"), ext_rule).unwrap();
        let mut r_fmt = read_file(&root, &r_rule);
        cache.observe("read_file", &r_rule, &mut r_fmt, false);
        assert!(r_fmt.output.contains("[lines 1-54 unchanged]\n") && r_fmt.output.contains("60 // FORMATTED 060\n") && r_fmt.output.contains("[lines 66-120 unchanged]\n"), "{}", r_fmt.output);

        // Bug 2a: edit_file shifts partial shown_line_intervals in-place (read 1..100, insert 3 lines at L50 -> 1..103 covered).
        let wide_src: String = (1..=160).map(|i| format!("wide row {i:03}\n")).collect();
        std::fs::write(root.join("src/shift.txt"), &wide_src).unwrap();
        let p_args = json!({"path": "src/shift.txt", "offset": 1, "limit": 100});
        let mut p_out = read_file(&root, &p_args);
        cache.observe("read_file", &p_args, &mut p_out, false);
        let mut ed_shift = edit_file(&root, &json!({"path": "src/shift.txt", "old_string": "wide row 050\n", "new_string": "wide row 050a\nwide row 050b\nwide row 050c\nwide row 050d\n"}));
        assert!(ed_shift.ok);
        cache.observe("edit_file", &json!({"path": "src/shift.txt"}), &mut ed_shift, true);
        assert!(cache.lookup("read_file", &p_args).is_some(), "in-place edit keeps shifted 1..100 covered");
        let mut rest = read_file(&root, &json!({"path": "src/shift.txt"}));
        cache.observe("read_file", &json!({"path": "src/shift.txt"}), &mut rest, false);
        assert!(rest.output.contains("[lines 1-100 unchanged since earlier read]\n") && rest.output.contains("104 wide row 101\n"), "{}", rest.output);

        // Bug 2b: small <=60L file stays verbatim once after edit_file, then caches on subsequent repeat.
        let small_src: String = (1..=30).map(|i| format!("small {i:02}\n")).collect();
        std::fs::write(root.join("src/small.txt"), &small_src).unwrap();
        let s_args = json!({"path": "src/small.txt"});
        let mut s1 = read_file(&root, &s_args);
        cache.observe("read_file", &s_args, &mut s1, false);
        let mut s_ed = edit_file(&root, &json!({"path": "src/small.txt", "old_string": "small 10\n", "new_string": "SMALL 10\n"}));
        assert!(s_ed.ok);
        cache.observe("edit_file", &json!({"path": "src/small.txt"}), &mut s_ed, true);
        assert!(cache.lookup("read_file", &s_args).is_none(), "small <=60L edited file stays verbatim once");
        let mut s2 = read_file(&root, &s_args);
        cache.observe("read_file", &s_args, &mut s2, false);
        assert!(s2.output.contains("10 SMALL 10\n") && !s2.output.starts_with(UNCHANGED_READ_PREFIX), "{}", s2.output);
        assert!(cache.lookup("read_file", &s_args).is_some(), "second reread of small file caches");

        // Bug 3: multi-range total span > 60L (3x40 = 120L) collapses + 50% match floor collapses 66% matched file.
        let multi_src: String = (1..=180).map(|i| format!("multi line {i:03}\n")).collect();
        std::fs::write(root.join("src/mr.txt"), &multi_src).unwrap();
        let mr_full = json!({"path": "src/mr.txt"});
        let mut mr1 = read_file(&root, &mr_full);
        cache.observe("read_file", &mr_full, &mut mr1, false);
        let mr_3x40 = json!({"path": "src/mr.txt", "ranges": [[1, 40], [60, 99], [120, 159]]});
        assert!(cache.lookup("read_file", &mr_3x40).is_some(), "3x40=120L total multi-range must hit cache");
        let sixty_six_pct: String = (1..=180).map(|i| if (61..=120).contains(&i) { format!("CHANGED {i:03}\n") } else { format!("multi line {i:03}\n") }).collect();
        std::fs::write(root.join("src/mr.txt"), &sixty_six_pct).unwrap();
        let mut mr_diff = read_file(&root, &mr_full);
        cache.observe("read_file", &mr_full, &mut mr_diff, false);
        assert!(mr_diff.output.contains("[lines 1-55 unchanged]\n") && mr_diff.output.contains("[lines 126-180 unchanged]\n"), "67% matched must collapse under 50% floor: {}", mr_diff.output);

        // Bug 4: EOF-clamped wide tail hits [unchanged: ..., EOF at line N] while narrow limit<=60 preserves [EOF clamp:].
        let eof_wide = json!({"path": "src/mr.txt", "offset": 500});
        assert!(cache.lookup("read_file", &eof_wide).is_some_and(|o| o.output.starts_with(UNCHANGED_READ_PREFIX) && o.output.contains("EOF at line 180")));
        let eof_rng = json!({"path": "src/mr.txt", "ranges": [[500, 600]]});
        assert!(cache.lookup("read_file", &eof_rng).is_some_and(|o| o.output.starts_with(UNCHANGED_READ_PREFIX) && o.output.contains("EOF at line 180")));
        let mut eof_obs = read_file(&root, &eof_wide);
        cache.observe("read_file", &eof_wide, &mut eof_obs, false);
        assert!(eof_obs.output.starts_with(UNCHANGED_READ_PREFIX) && eof_obs.output.contains("EOF at line 180"), "{}", eof_obs.output);
        let eof_narrow = json!({"path": "src/mr.txt", "offset": 500, "limit": 20});
        assert!(cache.lookup("read_file", &eof_narrow).is_none());
        let mut eof_n_out = read_file(&root, &eof_narrow);
        cache.observe("read_file", &eof_narrow, &mut eof_n_out, false);
        assert!(eof_n_out.output.contains("[EOF clamp: requested line 500 > 180 total lines; showing lines 161-180]\n"), "{}", eof_n_out.output);

        // Bug 5: failed edit_file clears in_context without dropping post_edit_bases or outline_spans; 0-diff recovery stays verbatim while disk-changed recovery collapses.
        let mut bad_ed = edit_file(&root, &json!({"path": "src/rule.rs", "old_string": "DOES_NOT_EXIST", "new_string": "x"}));
        assert!(!bad_ed.ok);
        cache.observe("edit_file", &json!({"path": "src/rule.rs"}), &mut bad_ed, true);
        assert!(cache.lookup("read_file", &r_rule).is_none(), "failed edit clears in_context");
        assert!(cache.outlines_summary(512).contains("new_rule"), "failed edit preserves outline_spans");
        let mut rec_same = read_file(&root, &r_rule);
        cache.observe("read_file", &r_rule, &mut rec_same, false);
        assert!(rec_same.output.contains("10 pub fn new_rule()") && !rec_same.output.contains("unchanged]"), "0-diff recovery must stay verbatim: {}", rec_same.output);
        let mut bad_ed2 = edit_file(&root, &json!({"path": "src/rule.rs", "old_string": "DOES_NOT_EXIST", "new_string": "x"}));
        cache.observe("edit_file", &json!({"path": "src/rule.rs"}), &mut bad_ed2, true);
        let ext2 = std::fs::read_to_string(root.join("src/rule.rs")).unwrap().replace("// line 090\n", "// EXT 090\n");
        std::fs::write(root.join("src/rule.rs"), ext2).unwrap();
        let mut rec_diff = read_file(&root, &r_rule);
        cache.observe("read_file", &r_rule, &mut rec_diff, false);
        assert!(rec_diff.output.contains("[lines 1-84 unchanged]\n") && rec_diff.output.contains("90 // EXT 090\n"), "failed edit must preserve post_edit_bases: {}", rec_diff.output);

        // Intervening external write (e.g. bash) before edit_file must invalidate shifted coverage so wide reads never hide the external edit.
        let mut ext_file: String = (1..=120).map(|i| format!("// row {i:03}\n")).collect();
        std::fs::write(root.join("src/intervene.rs"), &ext_file).unwrap();
        let r_int = json!({"path": "src/intervene.rs"});
        let mut r_int0 = read_file(&root, &r_int);
        cache.observe("read_file", &r_int, &mut r_int0, false);
        assert!(cache.lookup("read_file", &r_int).is_some());
        ext_file = ext_file.replace("// row 015\n", "// BASH CHANGED 015\n");
        std::fs::write(root.join("src/intervene.rs"), &ext_file).unwrap();
        let ed_int_args = json!({"path": "src/intervene.rs", "old_string": "// row 100", "new_string": "// EDITED 100"});
        let mut ed_int = edit_file(&root, &ed_int_args);
        assert!(ed_int.ok, "{}", ed_int.output);
        cache.observe("edit_file", &ed_int_args, &mut ed_int, false);
        assert!(cache.lookup("read_file", &r_int).is_none(), "stale pre-edit hash must not grant [unchanged:] hit");
        let mut r_int1 = read_file(&root, &r_int);
        cache.observe("read_file", &r_int, &mut r_int1, false);
        assert!(
            !r_int1.output.starts_with(UNCHANGED_READ_PREFIX) && r_int1.output.contains("15 // BASH CHANGED 015\n") && r_int1.output.contains("100 // EDITED 100\n"),
            "wide read after intervening bash write + edit_file must expose both changes: {}",
            r_int1.output
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v7_outlines_summary_prioritizes_edited_and_recent_over_alphabetical() {
        let root = temp_project();
        let mut cache = ReadCache::new(&root);
        for i in 1..=10 {
            let p = format!("src/a{i:02}.rs");
            std::fs::write(root.join(&p), format!("pub fn alpha_{i:02}() {{}}\n")).unwrap();
            let args = json!({"path": p});
            let mut out = read_file(&root, &args);
            cache.observe("read_file", &args, &mut out, false);
        }
        std::fs::write(root.join("src/z_recent.rs"), "pub fn recent_read() {}\n").unwrap();
        let zr = json!({"path": "src/z_recent.rs"});
        let mut zr_out = read_file(&root, &zr);
        cache.observe("read_file", &zr, &mut zr_out, false);

        std::fs::write(root.join("src/z_edited.rs"), "pub fn before_edit() {}\n").unwrap();
        let ze = json!({"path": "src/z_edited.rs"});
        let mut ze_r = read_file(&root, &ze);
        cache.observe("read_file", &ze, &mut ze_r, false);
        let mut ze_e = edit_file(&root, &json!({"path": "src/z_edited.rs", "old_string": "before_edit", "new_string": "after_edit"}));
        assert!(ze_e.ok);
        cache.observe("edit_file", &ze, &mut ze_e, true);

        let zw_args = json!({"path": "src/z_written.rs", "content": "pub fn fresh_written() {}\n"});
        let mut zw_out = write_file(&root, &zw_args);
        assert!(zw_out.ok);
        cache.observe("write_file", &zw_args, &mut zw_out, true);

        // Under tight byte cap, edited/written files MUST beat alphabetically earlier stale a01..a10!
        cache.mark_epoch_archived();
        let summary = cache.outlines_summary(240);
        let pos_written = summary.find("src/z_written.rs").expect(&summary);
        let pos_edited = summary.find("src/z_edited.rs").expect(&summary);
        let pos_recent = summary.find("src/z_recent.rs").expect(&summary);
        assert!(pos_written < pos_edited && pos_edited < pos_recent, "expected written > edited > recent order:\n{summary}");
        assert!(summary.contains("fresh_written") && summary.contains("after_edit"), "{summary}");
        assert!(!summary.contains("src/a01.rs"), "stale alphabetical file must not crowd out active files:\n{summary}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v7_bash_nonzero_exit_prioritizes_failure_highlights_with_3k_budget() {
        let root = temp_project();
        let data = root.join("data");
        let cmd = json!({
            "command": "python3 -c 'print(\"ok setup line \" * 4 + \"\\n\" * 1, end=\"\"); [print(f\"noise {i:04d} \" + \"x\"*80) for i in range(120)]; [print(f\"FAILED tests/test_mod.py::test_case_{i:02d} - AssertionError: expected {i} got {i+1}\") for i in range(30)]; [print(f\"tail noise {i:04d} \" + \"y\"*80) for i in range(120)]; import sys; sys.exit(1)'"
        });
        let out = bash_tool(&data, &root, &cmd, OutputCaps::default(), Arc::new(CancelToken::default())).await;
        assert!(!out.ok && out.process_truncated, "{}", out.output);
        let (_, hl) = out.output.split_once(FAILURE_HIGHLIGHTS_HEADER).expect("non-zero spill must emit failure highlights");
        let hl_section = hl.split("\n[stderr]\n").next().unwrap_or(hl);
        assert!(hl_section.len() > MAX_FAILURE_HIGHLIGHTS_BYTES, "non-zero exit should exceed 1.2 KiB exit-0 highlight cap: len={}:\n{hl_section}", hl_section.len());
        assert!(hl_section.contains("FAILED tests/test_mod.py::test_case_00") && hl_section.contains("test_case_20"), "{hl_section}");
        let _ = std::fs::remove_dir_all(root);
    }
}
