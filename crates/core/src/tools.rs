use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fmt::Write as _,
    fs,
    io::{self, Read as _},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use crate::client::truncate;
use crate::config::ApprovalMode;
use crate::execution::{
    self, CaptureSpec, IdleWatch, ProcessError, ProcessOutput, ProcessRequest, StdinMode, Termination,
};
use crate::hooks::{HookFailure, Hooks, PreToolResult};
use crate::permissions::{PermissionDecision, TurnPermissions};
use crate::registry::Registry;
use crate::state::{CancelToken, Core};
use crate::text::{ceil_char_boundary, floor_char_boundary};
use crate::types::Image;
use ignore::gitignore::Gitignore;
use serde_json::{json, Value};
use similar::{ChangeTag, DiffTag, TextDiff};
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
const MAX_RESULTS: usize = 200;
const MAX_GREP_RESULTS: usize = 100;
const MAX_GREP_PER_FILE: usize = 16;
const MAX_GREP_BYTES: usize = 24 * 1024;
const MAX_GREP_CONTEXT: usize = 5;
const MAX_GREP_CONTEXT_CLAMP_HITS: usize = 15;
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_WINDOW_OUTPUT_BYTES: usize = 24 * 1024;
const LARGE_WINDOW_BASH_OUTPUT_BYTES: usize = 32 * 1024;
const LARGE_WINDOW_BASH_FAIL_BYTES: usize = 16 * 1024;
const MAX_VERIFY_OUTPUT_BYTES: usize = 8 * 1024;
const LARGE_WINDOW_VERIFY_OUTPUT_BYTES: usize = 24 * 1024;
const BASH_INLINE_CAP_BYTES: usize = 8 * 1024;
const BASH_OK_INLINE_CAP_BYTES: usize = 6 * 1024;
const BASH_SPILL_PREVIEW_BYTES: usize = 10 * 1024;
const HEAD_SHARE_DIVISOR: usize = 4;
const DEFAULT_READ_LINES: usize = 500;
const LARGE_WINDOW_READ_LINES: usize = 1_500;
const UNRANGED_OUTLINE_LINES: usize = 450;
const UNRANGED_OUTLINE_BYTES: usize = 16_384;
const LARGE_OUTLINE_LINES: usize = 800;
const LARGE_OUTLINE_BYTES: usize = 32_768;
const MAX_READ_LINES: usize = 1_500;
const OUTLINE_HEAD_LINES: usize = 250;
const OUTLINE_MAX_BYTES: usize = 3_584;
const OUTLINE_MAX_ENTRIES: usize = 80;
const GREP_SPARSE_MAX_HITS: usize = 10;
const GREP_SPARSE_MAX_FILES: usize = 6;
const GREP_BLOCK_MAX_LINES: usize = 35;
const MAX_READ_BYTES: usize = 16_384;
const MAX_SMALL_WINDOW_BATCH_READ_BYTES: usize = 96 * 1024;
const MAX_BATCH_READ_BYTES: usize = 128 * 1024;
const MAX_BATCH_FILE_READ_BYTES: usize = 48 * 1024;
const EOF_CLAMP_TAIL_LINES: usize = 100;
const MAX_LARGE_WINDOW_READ_BYTES: usize = 64 * 1024;
const LARGE_WINDOW_READ_THRESHOLD: usize = 128_000;
const MAX_DIR_ENTRIES: usize = 200;
const MAX_LIST_DIR_BYTES: usize = 8 * 1024;
const DEFAULT_STUCK_IDLE_SECS: u64 = 180;
const MIN_STUCK_SECS: u64 = 30;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_FILE_BYTES: u64 = 1_500_000;
pub(crate) const UNCHANGED_READ_PREFIX: &str = "[unchanged: ";
const READ_CACHE_NARROW_LINES: usize = 80;
const READ_CACHE_NARROW_BYTES: usize = 4_096;
const READ_CACHE_OVERLAP_COLLAPSE_MIN: usize = 20;
const READ_CACHE_OVERLAP_CONTEXT: usize = 3;
const READ_CACHE_DIFF_CONTEXT: usize = 5;
const READ_CACHE_DIFF_COLLAPSE_MIN: usize = 12;
const MAX_READ_CACHE_TEXT_BYTES: usize = 8 * 1024 * 1024;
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
            Some(s) => IdleWatch::AfterIdle(Duration::from_secs(s.max(MIN_STUCK_SECS))),
        };
        Self {
            command_bytes,
            explicit_output_bytes,
            large_window,
            allow_outside_root: false,
            images: settings.image_input == Some(true),
            idle_watch,
        }
    }
    fn cap_pair(self, big: usize, small: usize) -> usize {
        let cap = if self.large_window { big } else { small };
        self.explicit_output_bytes.map_or(cap, |b| b.min(cap))
    }
    pub(crate) fn read_bytes(self) -> usize { self.cap_pair(MAX_LARGE_WINDOW_READ_BYTES, MAX_READ_BYTES) }
    pub(crate) fn batch_read_bytes(self) -> usize { self.cap_pair(MAX_BATCH_READ_BYTES, MAX_SMALL_WINDOW_BATCH_READ_BYTES) }
    pub(crate) fn default_read_lines(self) -> usize {
        if self.large_window { LARGE_WINDOW_READ_LINES } else { DEFAULT_READ_LINES }
    }
    pub(crate) fn outline_limits(self, max: usize) -> (usize, usize) {
        let (ol, ob) = if self.large_window {
            (LARGE_OUTLINE_LINES, LARGE_OUTLINE_BYTES)
        } else {
            (UNRANGED_OUTLINE_LINES, UNRANGED_OUTLINE_BYTES)
        };
        (self.default_read_lines().min(ol), max.min(ob))
    }
    pub(crate) fn bash_output_bytes(self) -> usize {
        match self.explicit_output_bytes {
            Some(b) => b,
            None if self.large_window => LARGE_WINDOW_BASH_OUTPUT_BYTES.max(self.command_bytes),
            None => self.command_bytes,
        }
    }
    pub(crate) fn verify_output_bytes(self) -> usize {
        self.cap_pair(LARGE_WINDOW_VERIFY_OUTPUT_BYTES, MAX_VERIFY_OUTPUT_BYTES).min(self.bash_output_bytes())
    }
}
#[derive(Clone, serde::Serialize)]
pub struct DiffInfo { pub path: String, pub diff: String, pub added: usize, pub removed: usize }
type LineSpans = (String, Vec<(u32, u32)>);
#[derive(Clone, Default)]
struct CachedLines(Option<Arc<LineSpans>>);
impl CachedLines {
    fn from_owned(text: String, cap: bool) -> (Self, usize) {
        let b = text.as_bytes();
        if b.is_empty() { return (Self(None), 0); }
        let (mut spans, mut s) = (Vec::with_capacity((b.len() / 40).max(16)), 0usize);
        for nl in memchr::memchr_iter(b'\n', b) {
            spans.push((s as u32, if nl > s && b[nl - 1] == b'\r' { nl - 1 } else { nl } as u32));
            s = nl + 1;
        }
        if s < b.len() { spans.push((s as u32, b.len() as u32)); }
        let n = spans.len();
        if b.len() > u32::MAX as usize || (cap && n.saturating_mul(8).saturating_add(b.len()) > MAX_READ_CACHE_TEXT_BYTES) {
            return (Self(None), n);
        }
        (Self(Some(Arc::new((text, spans)))), n)
    }
    fn into_cached(self) -> Self {
        Self(self.0.filter(|x| x.1.len().saturating_mul(8).saturating_add(x.0.len()) <= MAX_READ_CACHE_TEXT_BYTES))
    }
    fn bash_promotable(&self) -> bool {
        self.0.as_deref().is_some_and(|(t, sp)| {
            t.len() as u64 <= MAX_FILE_BYTES && memchr::memchr(0, t.as_bytes()).is_none()
                && !(t.len() >= 12 && image_mime(&t.as_bytes()[..12]).is_some())
                && sp.iter().all(|&(s, e)| (e - s) as usize <= MAX_LINE_CHARS)
        })
    }
    fn len(&self) -> usize { self.0.as_ref().map_or(0, |x| x.1.len()) }
    fn is_empty(&self) -> bool { self.len() == 0 }
    fn get(&self, i: usize) -> &str { let (t, sp) = self.0.as_deref().unwrap(); &t[sp[i].0 as usize..sp[i].1 as usize] }
    fn str_refs(&self) -> Vec<&str> { self.0.as_deref().map_or_else(Vec::new, |(t, sp)| sp.iter().map(|&(s, e)| &t[s as usize..e as usize]).collect()) }
    fn slice_bytes(&self, lo: usize, hi: usize) -> usize { self.0.as_deref().map_or(0, |(_, sp)| sp[lo..hi].iter().map(|&(s, e)| (e - s) as usize + 1).sum()) }
    fn mem_bytes(&self) -> usize { self.0.as_ref().map_or(0, |x| x.0.capacity().saturating_add(x.1.capacity().saturating_mul(8))) }
}
#[derive(Clone, Default)]
pub(crate) struct ReadSnapshot {
    path: PathBuf,
    stamp: [u8; 32],
    lines: CachedLines,
    shown_spans: Vec<(usize, usize)>,
    total_lines: usize,
    file_bytes: usize,
    reached_eof: bool,
    byte_capped: bool,
    outlined_unranged: bool,
    outlined_full: bool,
    is_ranged: bool,
    is_explicit_window: bool,
    req_window: Option<(usize, usize)>,
    batch_span: Option<(usize, usize)>,
    from_write: bool,
    prev_stamp: Option<[u8; 32]>,
}
impl ReadSnapshot {
    fn ranged(path: PathBuf, stamp: [u8; 32], lines: CachedLines, shown_spans: Vec<(usize, usize)>, total_lines: usize, file_bytes: usize, byte_capped: bool) -> Self {
        let reached_eof = total_lines == 0 || (!byte_capped && intervals_contain(&shown_spans, total_lines));
        Self { path, stamp, lines, shown_spans, total_lines, file_bytes, reached_eof, byte_capped, is_ranged: true, is_explicit_window: true, ..Default::default() }
    }
}
#[derive(Clone, Default)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    pub diff: Option<DiffInfo>,
    pub process_bytes: Option<u64>,
    pub process_truncated: bool,
    pub images: Vec<Image>,
    pub(crate) read_snapshots: Vec<ReadSnapshot>,
    pub(crate) shell_sub_outcomes: Vec<(String, ToolOutcome)>,
    pub(crate) spill_log: Option<PathBuf>,
}
impl ToolOutcome {
    pub(crate) fn ok(output: String) -> Self { Self { ok: true, output, ..Self::default() } }
    pub(crate) fn err(output: impl Into<String>) -> Self { Self { ok: false, output: output.into(), ..Self::default() } }
    pub(crate) fn from_killed_process(output: impl Into<String>, p: &ProcessOutput) -> Self {
        Self::from_process(false, output.into(), p, p.stdout.total_bytes.saturating_add(p.stderr.total_bytes) > 0)
    }
    pub(crate) fn from_process(ok: bool, output: String, p: &ProcessOutput, truncated: bool) -> Self {
        Self {
            ok,
            output,
            process_bytes: Some(p.stdout.total_bytes.saturating_add(p.stderr.total_bytes)),
            process_truncated: truncated,
            spill_log: p.log_path.clone(),
            ..Self::default()
        }
    }
}
pub fn is_mutating(name: &str) -> bool { matches!(name, "write_file" | "edit_file" | "bash") }
pub const TOOL_NAMES: &[&str] = &["list_dir", "read_file", "write_file", "edit_file", "glob", "grep", "bash"];
pub fn verify_command(args: &Value) -> Option<&str> {
    args["verify"].as_str().map(str::trim).filter(|s| !s.is_empty())
}
pub fn parse_bash_commands(args: &Value) -> Result<Vec<String>, String> {
    if let Some(c) = args["command"].as_str().filter(|c| !c.trim().is_empty()) { return Ok(vec![c.into()]); }
    let cmds: Vec<String> = args["commands"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(Into::into).collect();
    (!cmds.is_empty()).then_some(cmds).ok_or_else(|| "missing required argument: command".into())
}
fn parse_usize_value(v: &Value) -> Option<usize> {
    v.as_u64().and_then(|n| usize::try_from(n).ok()).or_else(|| v.as_str()?.trim().parse().ok())
}
pub(crate) fn parse_json_array(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str(s).ok(),
        _ => None,
    }
}
pub(crate) fn parse_read_ranges(args: &Value) -> Result<Option<Vec<(usize, usize)>>, String> {
    if args["ranges"].is_null() { return Ok(None); }
    let bad = "ranges must be a non-empty list of [start, end] line pairs";
    let items = parse_json_array(&args["ranges"]).filter(|a| !a.is_empty()).ok_or(bad)?;
    let raw: Vec<(usize, usize)> = if items.len().is_multiple_of(2) && items.iter().all(|v| parse_usize_value(v).is_some()) {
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
    raw.into_iter().enumerate().map(|(i, (rs, re))| {
        let (s, e) = (rs.max(1), re.max(1));
        (e >= s).then_some((s, e)).ok_or_else(|| format!("ranges[{i}] end ({re}) is before start ({rs})"))
    }).collect::<Result<Vec<_>, _>>().map(Some)
}
fn with_canonical_path_key(args: &Value) -> Cow<'_, Value> {
    if args["path"].as_str().is_some_and(|p| !p.trim().is_empty()) { return Cow::Borrowed(args); }
    if let Some(file) = args["file"].as_str().filter(|p| !p.trim().is_empty()) {
        let mut cloned = args.clone();
        if let Some(obj) = cloned.as_object_mut() { obj.insert("path".into(), Value::String(file.into())); }
        return Cow::Owned(cloned);
    }
    Cow::Borrowed(args)
}
fn parse_batch_entries(args: &Value, allow_str: bool, bad: &str, item_err: &str) -> Result<Vec<Value>, String> {
    if args["files"].is_null() { return Ok(vec![args.clone()]); }
    let items = parse_json_array(&args["files"]).ok_or(bad)?;
    let mut entries: Vec<Value> = file_path_arg(args).map(|_| args.clone()).into_iter().collect();
    for (i, item) in items.into_iter().enumerate() {
        match item {
            Value::Object(_) => entries.push(item),
            Value::String(s) if allow_str && !s.trim().is_empty() => entries.push(json!({"path": s})),
            _ => return Err(format!("files[{i}] {item_err}")),
        }
    }
    if entries.is_empty() { return Err(bad.into()); }
    Ok(entries)
}
fn parse_edit_file_entries(args: &Value) -> Result<Vec<Value>, String> {
    let ops = |v: &Value| parse_json_array(&v["edits"]).is_some_and(|a| !a.is_empty()) || "old_string|old|new_string|new".split('|').any(|k| v[k].as_str().is_some_and(|s| !s.is_empty()));
    let blank = |v: &Value| !ops(v) && (v["content"].is_null() || v["content"].as_str() == Some(""));
    let clean = |v: &mut Value| if ops(v) && v["content"].as_str() == Some("") { if let Some(m) = v.as_object_mut() { m.remove("content"); } };
    let mut es = parse_batch_entries(args, false, "files must be a non-empty list of {path, old_string, new_string} or {path, edits|content} objects", "must be an object with path and old_string/new_string, edits, or content")?;
    es.iter_mut().for_each(clean);
    let (has_top, top_p) = (ops(args) || !args["content"].is_null(), file_path_arg(args));
    if top_p.is_some() && es.len() > 1 {
        let top = es.remove(0);
        if has_top { es.retain(|e| file_path_arg(e).is_some() || !blank(e)); }
        let k = |v: &Value| json!([file_path_arg(v).map(str::trim), parse_json_array(&v["edits"]), v["old_string"].as_str().or(v["old"].as_str()), v["new_string"].as_str().or(v["new"].as_str()), arg(v, "replace_all", Value::as_bool).unwrap_or(false), v["content"].as_str()]);
        if es.first().is_some_and(|e| k(&top) == k(e) || (has_top && top_p.map(str::trim) == file_path_arg(e).map(str::trim) && blank(e))) { es.remove(0); }
        es.insert(0, top);
    } else if top_p.is_none() && es.len() == 1 && file_path_arg(&es[0]).is_some() && blank(&es[0]) && has_top {
        if let (Some(dst), Some(src)) = (es[0].as_object_mut(), args.as_object()) {
            for k in "edits|old_string|old|new_string|new|replace_all|content".split('|') {
                if let Some(v) = src.get(k).filter(|v| !v.is_null()) { dst.insert(k.into(), v.clone()); }
            }
        }
        clean(&mut es[0]);
    }
    Ok(es)
}
fn single_or_batch_entries(args: &Value) -> Option<Vec<Value>> {
    args["files"].is_null().then(|| vec![args.clone()]).or_else(|| parse_read_file_entries(args).ok())
}
fn parse_read_file_entries(args: &Value) -> Result<Vec<Value>, String> {
    parse_batch_entries(args, true, "files must be a non-empty list of {path, offset?, limit?, ranges?} objects", "must be an object with path")
}
fn target_paths(args: &Value, allow_str: bool) -> Vec<String> {
    let mut paths: Vec<String> = file_path_arg(args).map(Into::into).into_iter().collect();
    if let Some(items) = parse_json_array(&args["files"]) {
        paths.extend(items.iter().filter_map(|i| {
            file_path_arg(i).or_else(|| allow_str.then(|| i.as_str().filter(|s| !s.trim().is_empty())).flatten())
        }).map(Into::into));
    }
    paths
}
pub(crate) fn edit_target_paths(args: &Value) -> Vec<String> { target_paths(args, false) }
pub(crate) fn read_target_paths(args: &Value) -> Vec<String> { target_paths(args, true) }
pub(crate) fn bash_commands_for_notes(args: &Value) -> Vec<String> { parse_bash_commands(args).unwrap_or_default() }
pub(crate) fn ran_shell_command(name: &str, args: &Value) -> bool {
    match name { "bash" => args["command"].is_string(), "edit_file" | "write_file" => verify_command(args).is_some(), _ => false }
}
fn combine_permission(a: PermissionDecision, b: PermissionDecision) -> PermissionDecision {
    let rank = |d: &PermissionDecision| match d {
        PermissionDecision::Deny { .. } => 3u8,
        PermissionDecision::Ask => 2,
        PermissionDecision::Default => 1,
        PermissionDecision::Allow => 0,
    };
    if rank(&b) > rank(&a) { b } else { a }
}
fn tool_check_targets<'a>(name: &'a str, args: &'a Value) -> (Vec<(&'a str, Value, bool)>, Option<&'a str>) {
    let mut primary = Vec::new();
    let mut verify = None;
    match name {
        "read_file" => {
            for e in parse_read_file_entries(args).unwrap_or_else(|_| vec![args.clone()]) {
                primary.push(("read_file", with_canonical_path_key(&e).into_owned(), false));
            }
        }
        "edit_file" => {
            for e in parse_edit_file_entries(args).unwrap_or_else(|_| vec![args.clone()]) {
                let norm = with_canonical_path_key(&e).into_owned();
                primary.push(("edit_file", norm.clone(), false));
                if e.get("content").is_some_and(|v| !v.is_null()) { primary.push(("write_file", norm, true)); }
            }
            verify = verify_command(args);
        }
        "write_file" => {
            primary.push(("write_file", with_canonical_path_key(args).into_owned(), false));
            verify = verify_command(args);
        }
        "grep" => {
            if let Some(arr) = args.get("path").and_then(Value::as_array) {
                for p in arr {
                    let mut obj = args.clone();
                    if let Some(m) = obj.as_object_mut() { m.insert("path".into(), p.clone()); }
                    primary.push(("grep", obj, false));
                }
            }
            if primary.is_empty() { primary.push(("grep", args.clone(), false)); }
        }
        _ => primary.push((name, args.clone(), false)),
    }
    (primary, verify)
}
pub fn evaluate_permissions(permissions: &TurnPermissions, name: &str, args: &Value) -> PermissionDecision {
    let (primary, verify) = tool_check_targets(name, args);
    let mut dec: Option<PermissionDecision> = None;
    for (tool, val, secondary) in primary {
        let d = if matches!(tool, "read_file" | "edit_file" | "write_file" | "grep") {
            let norm = if tool == "grep" { Cow::Borrowed(&val) } else { with_canonical_path_key(&val) };
            let mut d = permissions.evaluate(tool, &norm);
            let path_arg = if tool == "grep" { norm.get("path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) } else { file_path_arg(&norm) };
            if let Some(rel) = path_arg {
                let raw = Path::new(rel.trim());
                if raw.is_absolute() && !raw.components().any(|c| matches!(c, Component::ParentDir)) {
                    if let Ok((canon, _)) = canonical_target(raw.to_path_buf()) {
                        let cs = canon.to_string_lossy();
                        if cs != rel { d = combine_permission(d, permissions.evaluate(tool, &json!({"path": cs}))); }
                    }
                }
            }
            d
        } else {
            permissions.evaluate(tool, &val)
        };
        if secondary && !matches!(d, PermissionDecision::Deny { .. } | PermissionDecision::Ask) { continue; }
        dec = Some(dec.map_or(d.clone(), |cur| combine_permission(cur, d)));
    }
    let mut dec = dec.unwrap_or(PermissionDecision::Default);
    if let Some(v) = verify { dec = combine_permission(dec, permissions.evaluate("bash", &json!({"command": v}))); }
    dec
}
pub(crate) async fn pre_tool_use_checked(
    hooks: &Hooks, sid: &str, name: &str, args: &Value, cwd: &Path, cancel: &Arc<CancelToken>,
) -> PreToolResult {
    let (primary, verify) = tool_check_targets(name, args);
    for (tool, val, _) in primary {
        let res = hooks.pre_tool_use(sid, tool, &val, cwd, cancel).await;
        if !matches!(res, PreToolResult::Allow) { return res; }
    }
    match verify {
        Some(v) => hooks.pre_tool_use(sid, "bash", &json!({"command": v}), cwd, cancel).await,
        None => PreToolResult::Allow,
    }
}
pub(crate) async fn post_tool_use_checked(
    hooks: &Hooks, sid: &str, name: &str, args: &Value, cwd: &Path, outcome: &ToolOutcome, cancel: &Arc<CancelToken>,
) -> Vec<HookFailure> {
    let mut fails = hooks.post_tool_use(sid, name, args, cwd, outcome, cancel).await;
    for (cmd, sub) in &outcome.shell_sub_outcomes {
        fails.extend(hooks.post_tool_use(sid, "bash", &json!({"command": cmd}), cwd, sub, cancel).await);
    }
    fails
}
pub fn summarize_call(name: &str, args: &Value) -> String {
    let with_v = |b: String| verify_command(args).map_or_else(|| b.clone(), |v| format!("{b} && verify: {v}"));
    let join = |ps: Vec<String>| if !ps.is_empty() { ps.join(", ") } else { "?".into() };
    match name {
        "bash" => args["command"].as_str().unwrap_or("?").into(),
        "write_file" => with_v(file_path_arg(args).unwrap_or("?").into()),
        "edit_file" => with_v(join(edit_target_paths(args))),
        "read_file" => join(read_target_paths(args)),
        "list_dir" => args["path"].as_str().unwrap_or(".").into(),
        "glob" | "grep" => args["pattern"].as_str().unwrap_or("?").into(),
        _ => String::new(),
    }
}
#[cfg(target_os = "linux")]
pub(crate) const BASH_DESCRIPTION: &str = "180..600s; chain/parallel; bg ends, setsid keeps";
#[cfg(not(target_os = "linux"))]
pub(crate) const BASH_DESCRIPTION: &str = "180..600s; chain/parallel; bg ends, tmux keeps";
pub static IMAGE_INPUT: AtomicBool = AtomicBool::new(false);
pub(crate) const READ_FILE_DESCRIPTION: &str = "1-based; files[]/ranges/last_lines";
pub(crate) const READ_FILE_IMAGE_DESCRIPTION: &str = "1-based; files[]/ranges/last_lines; images";
pub(crate) const APPROVAL_DETAIL_KEYS: &[&str] = &[
    "path", "files", "command", "verify", "old_string", "new_string", "edits", "content", "pattern", "glob"
];
pub fn tool_schemas() -> &'static Value {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let (s, i, b) = (|| json!({"type": "string"}), || json!({"type": "integer"}), || json!({"type": "boolean"}));
        let arr = |it: Value| json!({"type": "array", "items": it});
        let obj = |p: Value| json!({"type": "object", "properties": p});
        let t = |name: &str, desc: &str, props: Value, req: &[&str]| {
            let mut params = obj(props);
            if !req.is_empty() { params["required"] = json!(req); }
            let mut func = json!({"name": name, "parameters": params});
            if !desc.is_empty() { func["description"] = json!(desc); }
            json!({"type": "function", "function": func})
        };
        let fl_ed = obj(json!({"old_string": s(), "new_string": s()}));
        let mut ed = obj(json!({"old_string": s(), "new_string": s(), "replace_all": b(), "line": i()}));
        ed["required"] = json!(["old_string", "new_string"]);
        let fl = obj(json!({"path": s(), "edits": arr(fl_ed), "content": s()}));
        let rf = obj(json!({"path": s(), "offset": i(), "limit": i(), "ranges": arr(arr(i()))}));
        Value::Array(vec![
            t("list_dir", "", json!({"path": s(), "depth": i()}), &[]),
            t("read_file", READ_FILE_DESCRIPTION, json!({"path": s(), "offset": i(), "limit": i(), "last_lines": i(), "ranges": arr(arr(i())), "files": arr(rf)}), &[]),
            t("write_file", "prefer edit_file; verify", json!({"path": s(), "content": s(), "verify": s(), "timeout_secs": i()}), &["path", "content"]),
            t("edit_file", "edits/files; verify; line", json!({
                "path": s(), "old_string": s(), "new_string": s(), "replace_all": b(),
                "edits": arr(ed), "files": arr(fl), "verify": s(), "timeout_secs": i(),
            }), &[]),
            t("glob", "newest first", json!({"pattern": s(), "path": s()}), &["pattern"]),
            t("grep", "", json!({"pattern": s(), "path": s(), "glob": s(), "context": i(), "files_only": b(), "ignore_case": b(), "fixed": b()}), &["pattern"]),
            t("bash", BASH_DESCRIPTION, json!({"command": s(), "timeout_secs": i()}), &["command"]),
        ])
    })
}
fn check_not_dir(raw: &Path, canon: &Path, names_dir: bool, rel: &str) -> Result<(), String> {
    if fs::metadata(raw).is_err_and(|e| e.kind() == io::ErrorKind::NotADirectory) || (names_dir && !canon.is_dir()) {
        return Err(format!("not a directory: {rel}"));
    }
    Ok(())
}
pub(crate) fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let root_canon = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
    resolve_with_canon(root, &root_canon, rel)
}
fn resolve_with_canon(root: &Path, root_canon: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() || rel == "." { return Ok(root_canon.to_path_buf()); }
    #[cfg(target_os = "linux")]
    if !rel.contains(['/', '\\']) && rel != ".." {
        let p = root_canon.join(rel);
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) { return Ok(p); }
    }
    let joined = root.join(rel);
    let bytes = joined.as_os_str().as_encoded_bytes();
    let names_dir = bytes.strip_suffix(b".").unwrap_or(bytes).last().is_some_and(|&b| std::path::is_separator(char::from(b)));
    if !names_dir {
        if let Ok(canon) = joined.canonicalize() {
            if !canon.starts_with(root_canon) { return Err(format!("path escapes the project root: {rel}")); }
            #[cfg(not(target_os = "linux"))]
            check_not_dir(&joined, &canon, false, rel)?;
            return Ok(canon);
        }
    }
    let (canon, names_dir) = canonical_target(joined.clone())?;
    if !canon.starts_with(root_canon) { return Err(format!("path escapes the project root: {rel}")); }
    check_not_dir(&joined, &canon, names_dir, rel)?;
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
pub(crate) fn resolve_read_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    resolve_write_path(root, rel, false, true)
}
fn resolve_write_path(root: &Path, rel: &str, allow_write: bool, allow_outside_root: bool) -> Result<PathBuf, String> {
    resolve_scoped_path(root, rel, allow_write, allow_outside_root, false).map(|(_, p)| p)
}
fn resolve_scoped_path(root: &Path, rel: &str, wr: bool, out: bool, dir: bool) -> Result<(PathBuf, PathBuf), String> {
    let root_canon = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
    resolve_scoped_path_with_canon(root, &root_canon, rel, wr, out, dir)
}
fn resolve_scoped_path_with_canon(root: &Path, root_canon: &Path, rel: &str, wr: bool, out: bool, dir: bool) -> Result<(PathBuf, PathBuf), String> {
    let err = match resolve_with_canon(root, root_canon, rel) { Ok(c) => return Ok((root_canon.to_path_buf(), c)), Err(e) => e };
    let trimmed = rel.trim();
    let raw = Path::new(trimmed);
    let has_parent = |p: &Path| p.components().any(|c| matches!(c, Component::ParentDir));
    if !raw.is_absolute() || has_parent(raw) { return Err(err); }
    let (canon, names_dir) = canonical_target(raw.to_path_buf())?;
    if has_parent(&canon) { return Err(err); }
    let allowed = scoped_temp_roots();
    let scoped = !out || raw.starts_with(root) || raw.starts_with(root_canon) || allowed.iter().any(|d| raw.starts_with(d));
    let ar = if scoped {
        if dir && !allowed.iter().any(|d| raw.starts_with(d)) { return Err(err); }
        Some(allowed.iter().find(|d| canon.starts_with(d) && (dir || canon != **d)).ok_or_else(|| err.clone())?)
    } else { None };
    check_not_dir(raw, &canon, names_dir, trimmed)?;
    if let (true, Some(ar), Some(parent)) = (wr, ar, canon.parent()) {
        if !parent.exists() { fs::create_dir_all(parent).map_err(|e| format!("cannot create directories: {e}"))?; }
        if !parent.canonicalize().map_err(|e| format!("cannot resolve path: {e}"))?.starts_with(ar) { return Err(err); }
    }
    Ok((ar.cloned().unwrap_or_else(|| root_canon.to_path_buf()), canon))
}
fn canonical_target(mut path: PathBuf) -> Result<(PathBuf, bool), String> {
    let mut names_dir = false;
    for _ in 0..40 {
        let bytes = path.as_os_str().as_encoded_bytes();
        let bytes = bytes.strip_suffix(b".").unwrap_or(bytes);
        names_dir |= bytes.last().is_some_and(|&b| std::path::is_separator(char::from(b)));
        let (mut probe, mut tail): (PathBuf, Vec<_>) = (path.components().collect(), Vec::new());
        while probe.symlink_metadata().is_err() {
            let (Some(name), Some(parent)) = (probe.file_name(), probe.parent()) else { return Err("invalid path".into()); };
            tail.push(name.to_os_string());
            probe = parent.to_path_buf();
        }
        let mut canon = match probe.canonicalize() {
            Ok(c) => c,
            Err(_) if probe.is_symlink() => {
                let target = fs::read_link(&probe).map_err(|e| format!("cannot resolve path: {e}"))?;
                path = probe.parent().map_or(target.clone(), |d| d.join(&target));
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
fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned()
}
pub(crate) fn arg<T: std::str::FromStr>(args: &Value, key: &str, native: fn(&Value) -> Option<T>) -> Option<T> {
    let v = &args[key];
    native(v).or_else(|| v.as_str()?.trim().to_ascii_lowercase().parse().ok())
}
fn file_path_arg(args: &Value) -> Option<&str> {
    args["path"].as_str().or_else(|| args["file"].as_str()).filter(|p| !p.trim().is_empty())
}
type PostEditBase = (CachedLines, Vec<(usize, usize)>);
type PostEditBaseRef<'a> = (&'a CachedLines, &'a [(usize, usize)]);
#[derive(Default)]
struct CachedFile {
    sha256: Option<[u8; 32]>,
    in_context: bool,
    from_edit: bool,
    edited: bool,
    last_access_seq: u64,
    last_shown_round: u64,
    last_stubbed_round: Option<u64>,
    shown_line_intervals: Vec<(usize, usize)>,
    lines: CachedLines,
    outline_spans: Option<Vec<SymbolSpan>>,
    total_lines: usize,
    reached_eof: bool,
    outlined_head_end: usize,
    has_outline_symbols: bool,
    byte_capped_starts: Vec<(usize, usize, usize)>,
    seen_requests: Vec<(usize, usize)>,
    post_edit_bases: Vec<PostEditBase>,
}
fn format_line_range(s: usize, e: usize) -> String {
    if s == e { format!("line {s}") } else { format!("lines {s}-{e}") }
}
fn spans_line_count(spans: &[(usize, usize)]) -> usize {
    spans.iter().map(|&(s, e)| e.saturating_sub(s).saturating_add(1)).sum()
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
fn intervals_contain(iv: &[(usize, usize)], line: usize) -> bool { iv.iter().any(|&(a, b)| a <= line && line <= b) }
fn covering_interval(iv: &[(usize, usize)], s: usize, e: usize) -> Option<(usize, usize)> {
    iv.iter().copied().find(|&(a, b)| a <= s && e <= b)
}
fn collapse_unchanged_overlap(
    lines: &CachedLines, shown: &[(usize, usize)], start: usize, end: usize, trailer: Option<&str>,
) -> Option<String> {
    let len = end.saturating_sub(start).saturating_add(1);
    let ov: usize = shown.iter().map(|&(a, b)| { let (lo, hi) = (a.max(start), b.min(end)); usize::from(lo <= hi) * (hi.saturating_sub(lo) + 1) }).sum();
    if start == 0 || end < start || end > lines.len() || (ov < 15 && ov.saturating_mul(4) < len) { return None; }
    let unseen: Vec<bool> = (start..=end).map(|ln| !intervals_contain(shown, ln)).collect();
    if unseen.iter().all(|&u| !u) { return None; }
    let mut keep = vec![false; len];
    for (i, &u) in unseen.iter().enumerate() {
        if u { keep[i.saturating_sub(READ_CACHE_OVERLAP_CONTEXT)..=(i + READ_CACHE_OVERLAP_CONTEXT).min(len - 1)].fill(true); }
    }
    render_collapsed_window(lines, start, &keep, READ_CACHE_OVERLAP_COLLAPSE_MIN, " unchanged since earlier read", trailer)
}
fn prune_post_edit_bases(bases: &mut Vec<PostEditBase>, shown: &[(usize, usize)], clear_all: bool) {
    if clear_all { bases.clear(); return; }
    for (_, bs) in bases.iter_mut() {
        for &(rs, re) in shown {
            *bs = bs.iter().flat_map(|&(a, b)| {
                if re < a || rs > b { [Some((a, b)), None] }
                else { [(a < rs).then(|| (a, rs - 1)), (b > re).then(|| (re + 1, b))] }
            }).flatten().collect();
        }
    }
    bases.retain(|(bl, bs)| !bl.is_empty() && !bs.is_empty());
}
fn push_post_edit_base(bases: &mut Vec<PostEditBase>, lines: CachedLines, shown: Vec<(usize, usize)>) {
    if lines.is_empty() || shown.is_empty() { return; }
    prune_post_edit_bases(bases, &shown, false);
    bases.insert(0, (lines, shown));
    bases.truncate(3);
}
fn collapse_post_edit_diff(
    bases: &[PostEditBaseRef<'_>], new_lines: &CachedLines, start: usize, end: usize, trailer: Option<&str>,
) -> Option<String> {
    let span_len = end.saturating_sub(start).saturating_add(1);
    if start == 0 || end < start || end > new_lines.len() || bases.is_empty() { return None; }
    let new_refs = new_lines.str_refs();
    let deadline = Instant::now() + DIFF_BUDGET;
    let n = new_lines.len();
    let mut matched_shown = vec![false; n];
    let mut claimed = vec![false; n];
    let mut changed = vec![false; n];
    for &(old_lines, old_shown) in bases {
        if old_lines.is_empty() || old_shown.is_empty() { continue; }
        let old_refs = old_lines.str_refs();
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
                        if !prev[ni] {
                            claimed[ni] = true;
                            changed[ni] = true;
                        }
                    }
                }
                DiffTag::Delete => {
                    let at = op.new_range().start;
                    for p in [Some(at), at.checked_sub(1)].into_iter().flatten() {
                        if p < n && !prev[p] { changed[p] = true; }
                    }
                }
            }
        }
    }
    let slice_start = start - 1;
    if !changed.iter().any(|&c| c) || (slice_start..end).filter(|&i| matched_shown[i]).count() * 2 < span_len {
        return None;
    }
    let mut keep = vec![false; span_len];
    for (idx, _) in changed.iter().enumerate().filter(|&(_, &c)| c) {
        let lo = idx.saturating_sub(READ_CACHE_DIFF_CONTEXT).max(slice_start);
        let hi = idx.saturating_add(READ_CACHE_DIFF_CONTEXT).min(n - 1).min(end - 1);
        if lo <= hi { keep[lo - slice_start..=hi - slice_start].fill(true); }
    }
    for (k, slot) in keep.iter_mut().enumerate() { *slot |= !matched_shown[slice_start + k]; }
    render_collapsed_window(new_lines, start, &keep, READ_CACHE_DIFF_COLLAPSE_MIN, " unchanged", trailer)
}
fn render_collapsed_window(
    lines: &CachedLines, start: usize, keep: &[bool], min_collapse: usize, suffix: &str, trailer: Option<&str>,
) -> Option<String> {
    let mut out = String::new();
    let mut collapsed = false;
    let mut i = 0;
    let push_ln = |out: &mut String, idx: usize| {
        let ln = start + idx;
        let line = lines.get(ln - 1);
        push_numbered_line(out, ln, " ", line, line.len(), MAX_LINE_CHARS);
    };
    while i < keep.len() {
        if keep[i] { push_ln(&mut out, i); i += 1; continue; }
        let rs = i;
        while i < keep.len() && !keep[i] { i += 1; }
        if i - rs > min_collapse {
            let _ = writeln!(out, "[lines {}-{}{suffix}]", start + rs, start + i - 1);
            collapsed = true;
        } else {
            for k in rs..i { push_ln(&mut out, k); }
        }
    }
    if !collapsed { return None; }
    if let Some(t) = trailer { out.push_str(t); out.push('\n'); }
    Some(out)
}
fn normalize_read_ranges(raw: &[(usize, usize)], total: usize) -> Vec<(usize, usize)> {
    let mut iv = Vec::with_capacity(raw.len());
    for &(s, e) in raw { if s <= total && total > 0 { merge_interval(&mut iv, s.max(1), e.min(total)); } }
    iv
}
impl CachedFile {
    fn slice_bytes(&self, start: usize, end: usize) -> Option<usize> {
        if self.lines.is_empty() { return None; }
        let lo = start.saturating_sub(1).min(self.lines.len());
        let hi = end.min(self.lines.len());
        if lo >= hi { return Some(0); }
        Some(self.lines.slice_bytes(lo, hi))
    }
    fn slice_is_narrow(&self, start: usize, end: usize, req_lines: usize) -> bool {
        if req_lines > READ_CACHE_NARROW_LINES { return false; }
        self.slice_bytes(start, end).is_none_or(|b| b <= READ_CACHE_NARROW_BYTES)
    }
    fn ranges_are_narrow(&self, raw: &[(usize, usize)]) -> bool {
        if spans_line_count(raw) > READ_CACHE_NARROW_LINES { return false; }
        if self.lines.is_empty() { return true; }
        let total_b: usize = normalize_read_ranges(raw, self.total_lines).into_iter()
            .filter_map(|(s, e)| self.slice_bytes(s, e)).sum();
        total_b <= READ_CACHE_NARROW_BYTES
    }
    fn active_empty(&self) -> Option<bool> { (self.in_context && self.sha256.is_some()).then_some(self.total_lines == 0) }
    fn covered_full_file(&self) -> bool {
        self.total_lines == 0 || covering_interval(&self.shown_line_intervals, 1, self.total_lines).is_some()
    }
    fn eof_tail_label(&self, tail_lines: usize) -> Option<String> {
        if !self.reached_eof || self.total_lines == 0 { return None; }
        let start = eof_clamp_tail_start(self.total_lines, tail_lines);
        let span_lines = self.total_lines.saturating_sub(start).saturating_add(1);
        if self.slice_is_narrow(start, self.total_lines, span_lines) { return None; }
        let (a, b) = covering_interval(&self.shown_line_intervals, start, self.total_lines)?;
        Some(format!("{}, EOF at line {}", format_line_range(a, b), self.total_lines))
    }
    fn covered_range(&self, offset: usize, req_end: usize, limit: usize) -> Option<String> {
        if self.active_empty()? { return Some("empty".into()); }
        let span = if self.reached_eof {
            (offset <= self.total_lines)
                .then(|| covering_interval(&self.shown_line_intervals, offset, req_end.min(self.total_lines)))
                .flatten()
        } else {
            covering_interval(&self.shown_line_intervals, offset, req_end).or_else(|| {
                self.byte_capped_starts
                    .iter()
                    .find(|&&(s, e, cap)| s == offset && (limit >= cap || req_end >= e))
                    .map(|&(s, e, _)| (s, e))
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
            let l = format_line_range(a, b);
            if !labels.contains(&l) { labels.push(l); }
        }
        Some(labels.join(", "))
    }
    fn covered_unranged(&self, default_read_lines: usize, outline_lines: usize) -> Option<String> {
        if self.active_empty()? { return Some("empty".into()); }
        if self.outlined_head_end > 0 { return Some(format!("lines 1-{} + outline", self.outlined_head_end)); }
        if self.total_lines > outline_lines && self.has_outline_symbols && !self.covered_full_file() { return None; }
        self.covered_range(1, default_read_lines, default_read_lines)
    }
    fn set_lines(&mut self, lines: CachedLines) {
        if lines.is_empty() { return; }
        self.outline_spans = None;
        self.lines = lines;
    }
    fn record_shown(&mut self, spans: &[(usize, usize)], byte_capped: bool) {
        for &(s, e) in spans { merge_interval(&mut self.shown_line_intervals, s, e); }
        let full = self.covered_full_file();
        self.reached_eof |= !byte_capped && full;
        prune_post_edit_bases(&mut self.post_edit_bases, spans, full);
    }
    fn update_has_outline(&mut self, outlined: bool, total: usize, file_bytes: usize, outline_lines: usize, outline_bytes: usize) {
        if outlined { self.has_outline_symbols = true; return; }
        if total <= outline_lines { self.has_outline_symbols = false; return; }
        let text_b = self.lines.slice_bytes(0, self.lines.len());
        if file_bytes.max(text_b) <= outline_bytes { self.has_outline_symbols = false; return; }
        if self.outline_spans.is_none() && !self.lines.is_empty() {
            self.outline_spans = Some(scan_structural_symbols(&self.lines.str_refs()));
        }
        self.has_outline_symbols = self.outline_spans.as_deref().unwrap_or(&[]).iter().any(|s| s.start > OUTLINE_HEAD_LINES);
    }
    fn take_bases(&mut self, push_current: bool) -> Vec<PostEditBase> {
        let mut bases = std::mem::take(&mut self.post_edit_bases);
        if push_current {
            push_post_edit_base(&mut bases, std::mem::take(&mut self.lines), std::mem::take(&mut self.shown_line_intervals));
        }
        bases
    }
    fn text_bytes(&self) -> usize {
        let base: usize = self.post_edit_bases.iter().map(|(l, iv)| {
            l.mem_bytes().saturating_add(iv.capacity().saturating_mul(std::mem::size_of::<(usize, usize)>()))
        }).sum();
        self.lines.mem_bytes().saturating_add(base)
    }
}
const READ_CACHE_STALE_ROUNDS: u64 = 15;
const BASH_ERR_CTX_MAX_FILES: usize = 5;
const BASH_ERR_CTX_RADIUS: usize = 12;
const BASH_ERR_CTX_MAX_BYTES_LARGE: usize = 4_096;
const BASH_ERR_CTX_MAX_BYTES_SMALL: usize = 2_400;
const BASH_ERR_SUMMARY_MAX_BYTES: usize = 1_200;
pub(crate) struct ReadCache {
    root: PathBuf,
    root_canon: PathBuf,
    default_read_lines: usize,
    outline_lines: usize,
    outline_bytes: usize,
    seq: u64,
    round: u64,
    entries: HashMap<PathBuf, CachedFile>,
}
fn read_line_limit(args: &Value, default_lines: usize) -> usize {
    arg(args, "limit", Value::as_u64).filter(|&l| l > 0).map_or(default_lines, |l| l.min(MAX_READ_LINES as u64) as usize)
}
pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    out
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatStamp { pub(crate) dev: u64, pub(crate) ino: u64, pub(crate) len: u64, pub(crate) mtime: (i64, i64), pub(crate) ctime: (i64, i64) }
pub(crate) fn stat_stamp_any(m: &fs::Metadata) -> Option<StatStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        (m.mtime() < now.saturating_sub(1) && m.ctime() < now.saturating_sub(1)).then(|| StatStamp {
            dev: m.dev(), ino: m.ino(), len: m.len(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    { let _ = m; None }
}
pub(crate) fn stat_stamp(m: &fs::Metadata) -> Option<StatStamp> {
    m.file_type().is_file().then(|| stat_stamp_any(m)).flatten()
}
type StatMap = HashMap<PathBuf, (StatStamp, [u8; 32])>;
static STAT_CACHE: OnceLock<Mutex<StatMap>> = OnceLock::new();
fn cache_stat(path: &Path, st: Option<StatStamp>, sha: [u8; 32]) {
    let mut g = STAT_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = st else { g.remove(path); return; };
    if g.len() >= 512 && !g.contains_key(path) { g.clear(); }
    g.insert(path.to_path_buf(), (s, sha));
}
fn file_fingerprint(path: &Path) -> Option<[u8; 32]> {
    let (mut file, meta) = open_regular(path).ok()?;
    if meta.len() > MAX_FILE_BYTES { return None; }
    let st0 = stat_stamp(&meta);
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let (mut buf, mut total) = ([0u8; 16_384], 0u64);
    loop {
        match file.read(&mut buf) {
            Ok(0) => {
                let sha: [u8; 32] = ctx.finish().as_ref().try_into().ok()?;
                let st = st0.filter(|b| file.metadata().ok().as_ref().and_then(stat_stamp) == Some(*b));
                cache_stat(path, st, sha);
                return Some(sha);
            }
            Ok(n) if total + n as u64 <= MAX_FILE_BYTES => { total += n as u64; ctx.update(&buf[..n]); }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}
fn stat_cached(path: &Path, meta: &fs::Metadata) -> Option<[u8; 32]> {
    let cur = stat_stamp(meta)?;
    let g = lock(STAT_CACHE.get_or_init(Default::default));
    g.get(path).filter(|&&(st, _)| st == cur).map(|&(_, sha)| sha)
}
pub(crate) fn cached_file_sha256(path: &Path, meta: &fs::Metadata) -> Option<[u8; 32]> {
    if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES { return None; }
    stat_cached(path, meta).or_else(|| file_fingerprint(path))
}
pub(crate) fn file_matches_stamp(path: &Path, stamp: [u8; 32]) -> bool {
    fs::metadata(path).ok().and_then(|m| cached_file_sha256(path, &m)) == Some(stamp)
}
pub(crate) fn parse_read_span(output: &str) -> Option<(usize, usize, bool, bool)> {
    if output == "(empty file)" { return Some((1, 0, true, false)); }
    let (mut first, mut last, mut capped, mut more) = (None, None, false, false);
    for line in output.lines() {
        if let Some(num) = line.split_once(' ').and_then(|(n, _)| n.parse::<usize>().ok()) {
            first.get_or_insert(num);
            last = Some(num);
        } else if line.starts_with("… output limit reached at line ") {
            capped = true;
        } else if line.starts_with("… ") && line.contains(" more lines (") {
            more = true;
        }
    }
    Some((first?, last?, !capped && !more, capped))
}
pub(crate) type StampedReadHit = (Vec<(PathBuf, [u8; 32])>, ToolOutcome);
fn make_mutation_snapshot(
    path: PathBuf, text: String, from_write: bool, prev_stamp: Option<[u8; 32]>, stamp: Option<[u8; 32]>,
) -> Option<ReadSnapshot> {
    let file_bytes = text.len();
    if file_bytes as u64 > MAX_FILE_BYTES { return None; }
    let stamp = stamp.unwrap_or_else(|| sha256_bytes(text.as_bytes()));
    let (lines, total_lines) = CachedLines::from_owned(text, true);
    Some(ReadSnapshot { path, stamp, lines, total_lines, file_bytes, reached_eof: true, from_write, prev_stamp, ..Default::default() })
}
fn shift_shown_after_edit(
    old: &CachedLines, shown: &[(usize, usize)], reached_eof: bool, new: &CachedLines,
) -> Option<(Vec<(usize, usize)>, bool)> {
    let n = new.len();
    if n == 0 { return Some((Vec::new(), true)); }
    if reached_eof && !old.is_empty() && covering_interval(shown, 1, old.len()).is_some() {
        return Some((vec![(1, n)], true));
    }
    let (orefs, nrefs) = (old.str_refs(), new.str_refs());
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
        } else if !nr.is_empty() && shown.iter().any(|&(a, b)| {
            let s0 = a.saturating_sub(1);
            if or.is_empty() { s0 < or.start && or.start < b } else { s0 < or.end && b > or.start }
        }) {
            merge_interval(&mut out, nr.start + 1, nr.end);
        }
    }
    let eof = reached_eof && intervals_contain(&out, n);
    Some((out, eof))
}
fn read_small_utf8_text(path: &Path) -> Option<(String, Option<StatStamp>)> {
    let (mut f, m) = open_regular(path).ok().filter(|(_, m)| m.len() <= MAX_FILE_BYTES)?;
    let raw = read_bytes_bounded(&mut f, m.len(), MAX_FILE_BYTES).ok()?;
    if raw.len() as u64 > MAX_FILE_BYTES || memchr::memchr(0, &raw).is_some() { return None; }
    let text = String::from_utf8(raw).ok()?;
    let st = stat_stamp(&m).filter(|b| f.metadata().ok().as_ref().and_then(stat_stamp) == Some(*b));
    Some((text, st))
}
fn parse_colon_frame(tok: &str) -> Option<(&str, usize)> {
    let t = tok.trim_matches(|c: char| "()[]'\"`,;<>:".contains(c));
    if t.len() < 3 || t.contains("://") { return None; }
    for (i, _) in t.match_indices(':') {
        let (p, rest) = (&t[..i], &t[i + 1..]);
        let win_drv = cfg!(windows) && p.as_bytes().get(1) == Some(&b':') && p.as_bytes()[0].is_ascii_alphabetic() && !p[2..].contains(':');
        if p.is_empty() || p.starts_with('-') || p.bytes().all(|b| b.is_ascii_digit()) || (p.contains(':') && !win_drv) { continue; }
        let d = rest.bytes().take_while(u8::is_ascii_digit).count();
        let tail = &rest[d..];
        let col_ok = tail.is_empty() || tail.strip_prefix(':').is_some_and(|c| {
            let cd = c.bytes().take_while(u8::is_ascii_digit).count();
            cd > 0 && matches!(c.as_bytes().get(cd), None | Some(b':'))
        });
        if d > 0 && col_ok { return rest[..d].parse::<usize>().ok().filter(|&n| n >= 1).map(|ln| (p, ln)); }
    }
    None
}
fn path_priority(rel: &str) -> u8 {
    let is_test = rel.rsplit('/').next().is_some_and(|f| f.starts_with("test_"))
        || "tests/|test/|/tests/|/test/|.test.|.spec.".split('|').any(|p| rel.contains(p))
        || "_test.go|_test.rs|_test.py".split('|').any(|s| rel.ends_with(s));
    if is_test { 2 }
    else if "src/|crates/|lib/|pkg/|app/".split('|').any(|p| rel.starts_with(p)) || rel.contains("/src/") { 0 }
    else { 1 }
}
type FailureParsed = (Vec<(String, usize, String)>, Vec<String>);
fn parse_failure_frames(text: &str, out: &mut FailureParsed) {
    fn paren(tok: &str) -> Option<(&str, usize)> {
        let (p, r) = tok.trim_matches(|c: char| "[]'\"`,;<>:".contains(c)).split_once('(')?;
        let (ls, cs) = (!p.is_empty() && !p.starts_with('-') && !p.contains("://")).then(|| r.split_once(')')?.0.split_once(','))??;
        (cs.bytes().all(|b| b.is_ascii_digit()) && !cs.is_empty()).then(|| ls.parse::<usize>().ok().filter(|&n| n >= 1).map(|ln| (p, ln)))?
    }
    let (mut py, mut rs_err) = (Vec::new(), None);
    for t in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if t.starts_with("error[") || t.starts_with("error:") { rs_err = Some(truncate(t, 120)); }
        if let Some((p, ln)) = t.strip_prefix("--> ").and_then(|r| r.split_whitespace().next()).and_then(parse_colon_frame) {
            out.0.push((p.into(), ln, rs_err.take().unwrap_or_default()));
        } else if let Some((p, r)) = t.split_once("File \"").and_then(|(_, a)| a.split_once("\", line ")) {
            let d = r.bytes().take_while(u8::is_ascii_digit).count();
            if let Some(ln) = r[..d].parse::<usize>().ok().filter(|&n| n >= 1) { py.push((p.into(), ln, String::new())); }
        } else if let Some((fp, r)) = t.strip_prefix("FAILED ").and_then(|s| s.split_once("::")) {
            let tn = r.split_whitespace().next().unwrap_or("").rsplit("::").next().unwrap_or("");
            if !fp.is_empty() && !tn.is_empty() { out.0.push((fp.into(), 0, tn.into())); }
        } else if let Some(tn) = t.strip_prefix("--- FAIL:").and_then(|r| r.split_whitespace().next()) {
            out.1.push(tn.into());
        } else if let Some((p, ln)) = t.split_whitespace().find_map(paren) {
            out.0.push((p.into(), ln, truncate(t.split_once("):").map_or("", |(_, m)| m.trim()), 120)));
        } else if let Some((tok, p, ln)) = t.split_whitespace().find_map(|w| parse_colon_frame(w).map(|(p, l)| (w, p, l))) {
            let m = t.split_once(tok).map_or("", |(_, m)| m.trim().trim_start_matches(':').trim());
            out.0.push((p.into(), ln, truncate(m, 120)));
        }
    }
    if !py.is_empty() { py.reverse(); out.0.splice(0..0, py); }
}
type FreshMap = HashMap<PathBuf, ([u8; 32], usize, Vec<(usize, usize)>)>;
type LoadedFile = Option<([u8; 32], usize, CachedLines)>;
fn load_err_ctx_file<'a>(cache: &'a mut HashMap<PathBuf, LoadedFile>, canon: &Path) -> Option<&'a ([u8; 32], usize, CachedLines)> {
    cache.entry(canon.to_path_buf()).or_insert_with(|| {
        let (text, st) = read_small_utf8_text(canon).filter(|(t, _)| !t.is_empty())?;
        let (fb, stamp) = (text.len(), sha256_bytes(text.as_bytes()));
        cache_stat(canon, st, stamp);
        let (lines, total) = CachedLines::from_owned(text, false);
        (!lines.is_empty() && total > 0).then_some((stamp, fb, lines))
    }).as_ref()
}
pub(crate) fn extract_spill_log_path(text: &str) -> Option<&str> {
    text.split("bounded output log saved to ").nth(1)?.split(';').next().map(str::trim).filter(|s| !s.is_empty())
}
fn build_failure_context(
    sources: Vec<(String, Option<PathBuf>)>, (root, rc, spill_dir): (PathBuf, PathBuf, PathBuf),
    perms: Option<TurnPermissions>, fresh: FreshMap, cap: usize, cancel: Arc<CancelToken>,
) -> (String, Vec<ReadSnapshot>) {
    let allow = |p: &str| perms.as_ref().is_none_or(|pm| matches!(evaluate_permissions(pm, "read_file", &json!({"path": p})), PermissionDecision::Allow | PermissionDecision::Default));
    let resolve_ok = |raw: &str| {
        let c = allow(raw).then(|| resolve_with_canon(&root, &rc, raw).ok()).flatten()?;
        let rel = rel_display(&rc, &c);
        (c != rc && allow(&rel)).then_some((c, rel))
    };
    let spill_dir = spill_dir.canonicalize().ok();
    let open_spill = |sp: PathBuf| {
        let ok = spill_dir.is_some() && fs::symlink_metadata(&sp).is_ok_and(|m| m.file_type().is_file());
        let c = ok.then(|| sp.canonicalize().ok()).flatten()?;
        (c.parent() == spill_dir.as_deref()).then(|| open_regular(&c).ok()).flatten()
    };
    let (mut parsed, mut spilled) = (FailureParsed::default(), false);
    for (txt, spill) in sources {
        parse_failure_frames(&txt, &mut parsed);
        let mut buf = Vec::new();
        if spill.and_then(open_spill).is_some_and(|(f, _)| f.take(SPILL_SCAN_BYTES).read_to_end(&mut buf).is_ok()) && !buf.is_empty() {
            spilled = true;
            parse_failure_frames(&strip_ansi(&String::from_utf8_lossy(&buf)), &mut parsed);
        }
    }
    let mut fcache = HashMap::<PathBuf, LoadedFile>::new();
    let (mut by_file, mut order, mut seen) = (HashMap::<PathBuf, (String, Vec<(usize, String)>)>::new(), Vec::new(), HashSet::new());
    for (raw, mut line, mut msg) in parsed.0 {
        if cancel.is_cancelled() || seen.len() >= 128 { continue; }
        let Some((c, rel)) = resolve_ok(&raw) else { continue };
        let Some((_, _, ls)) = load_err_ctx_file(&mut fcache, &c) else { continue };
        if line == 0 {
            let pat = format!("def {}", msg.split('[').next().unwrap_or(&msg));
            line = (0..ls.len()).find(|&i| pat.len() > 4 && ls.get(i).contains(&pat)).map_or(1, |i| i + 1);
            msg = format!("FAILED {rel}::{msg}");
        }
        if ls.len() < line { continue; }
        if seen.insert((c.clone(), line)) {
            if !by_file.contains_key(&c) { order.push(c.clone()); }
            by_file.entry(c).or_insert_with(|| (rel, Vec::new())).1.push((line, msg));
        } else if !msg.is_empty() {
            if let Some(e) = by_file.get_mut(&c).and_then(|(_, es)| es.iter_mut().find(|(l, m)| *l == line && m.is_empty())) { e.1 = msg; }
        }
    }
    if order.is_empty() { return (String::new(), Vec::new()); }
    order.sort_by_key(|p| path_priority(&by_file[p].0));
    if let Some(i) = order.iter().position(|p| path_priority(&by_file[p].0) == 2).filter(|&i| i >= BASH_ERR_CTX_MAX_FILES) {
        let t = order.remove(i);
        order.insert(BASH_ERR_CTX_MAX_FILES - 1, t);
    }
    let (mut ctx, mut emitted, mut files, mut snaps) = (String::new(), Vec::<(PathBuf, usize, usize)>::new(), HashSet::new(), Vec::new());
    for pass in 0..2 {
        for p in &order {
            if cancel.is_cancelled() || ctx.len() >= cap || (pass == 0 && files.len() >= BASH_ERR_CTX_MAX_FILES) { break; }
            if pass == 1 && !files.contains(p) { continue; }
            let (rel, es) = &by_file[p];
            let Some((stamp, fb, ls)) = fcache.get(p).and_then(Option::as_ref) else { continue };
            for &(line, _) in if pass == 0 { &es[..es.len().min(1)] } else { &es[1.min(es.len())..] } {
                if cancel.is_cancelled() || ctx.len() >= cap || emitted.iter().any(|(q, a, b)| q == p && *a <= line && line <= *b) { continue; }
                let (s0, end) = (line.saturating_sub(BASH_ERR_CTX_RADIUS).max(1), line.saturating_add(BASH_ERR_CTX_RADIUS).min(ls.len()));
                if fresh.get(p).is_some_and(|(sha, tot, sp)| *tot >= line && covering_interval(sp, s0, end.min(*tot)).is_some() && file_matches_stamp(p, *sha)) { continue; }
                let hdr = format!("\n[error context: {rel}:{line}]\n");
                let rem = cap.saturating_sub(ctx.len() + hdr.len());
                for from in [s0, line] {
                    let (blk, sp, _) = emit_in_memory_ranges(ls, &[(from, end)], rem, BASH_ERR_CTX_RADIUS * 2 + 1, false);
                    if let Some(&(a, hi)) = sp.first().filter(|&&(_, hi)| hi >= line) {
                        ctx.push_str(&hdr);
                        ctx.push_str(&blk);
                        emitted.push((p.clone(), a, hi));
                        files.insert(p.clone());
                        snaps.push(ReadSnapshot::ranged(p.clone(), *stamp, ls.clone().into_cached(), vec![(a, hi)], ls.len(), *fb, false));
                        break;
                    }
                }
            }
        }
    }
    let mut out = String::new();
    if (seen.len() >= 2 || by_file.len() >= 2 || spilled) && (!ctx.is_empty() || spilled || by_file.len() >= 2) {
        let _ = writeln!(out, "\n[failure summary: {} distinct errors across {} files]", seen.len(), by_file.len());
        let rows = order.iter().flat_map(|p| {
            let (rel, es) = &by_file[p];
            es.iter().map(move |(ln, m)| if m.is_empty() { format!("- {rel}:{ln}\n") } else { format!("- {rel}:{ln}: {m}\n") })
        }).chain(parsed.1.into_iter().take(4).map(|gf| format!("- FAIL {gf}\n")));
        for row in rows {
            if out.len() + row.len() > BASH_ERR_SUMMARY_MAX_BYTES { break; }
            out.push_str(&row);
        }
    }
    out.push_str(&ctx);
    (out, snaps)
}
impl ReadCache {
    #[cfg(test)]
    pub(crate) fn new(root: &Path) -> Self { Self::with_caps(root, OutputCaps::default()) }
    pub(crate) fn with_caps(root: &Path, caps: OutputCaps) -> Self {
        let (outline_lines, outline_bytes) = caps.outline_limits(caps.read_bytes());
        Self { root: root.to_path_buf(), root_canon: crate::state::canonical_root(root), default_read_lines: caps.default_read_lines(), outline_lines, outline_bytes, seq: 0, round: 0, entries: HashMap::new() }
    }
    pub(crate) fn next_round(&mut self) { self.round = self.round.saturating_add(1); }
    fn bump_seq(&mut self) -> u64 { self.seq = self.seq.saturating_add(1); self.seq }
    fn touch_stub(&mut self, canon: &Path) {
        let (seq, round) = (self.bump_seq(), self.round);
        if let Some(e) = self.entries.get_mut(canon) {
            e.last_access_seq = seq;
            if e.last_shown_round < round { e.last_stubbed_round = Some(round); }
        }
    }
    fn stub_bypassed(&self, e: &CachedFile) -> bool {
        self.round.saturating_sub(e.last_shown_round) >= READ_CACHE_STALE_ROUNDS
            || e.last_stubbed_round.is_some_and(|r| r < self.round && self.round - r <= 2)
    }
    fn stub(&self, canon: &Path, range: &str) -> String {
        format!("{UNCHANGED_READ_PREFIX}{} ({range}) is already in context above; edit directly or pass a different offset/limit]", rel_display(&self.root_canon, canon))
    }
    fn edit_stub(&self, canon: &Path, range: &str) -> String {
        format!("{UNCHANGED_READ_PREFIX}{} ({range}) unchanged since your edit; pass ranges to inspect specific lines]", rel_display(&self.root_canon, canon))
    }
    fn batch_stub(&self, canon: &Path) -> String {
        format!("{UNCHANGED_READ_PREFIX}{}]", rel_display(&self.root_canon, canon))
    }
    #[cfg(test)]
    pub(crate) fn clear(&mut self) { self.entries.clear(); }
    #[cfg(test)]
    pub(crate) fn mark_epoch_archived(&mut self) {
        self.mark_epoch_archived_keeping(&HashSet::new());
    }
    pub(crate) fn mark_epoch_archived_keeping(&mut self, keep: &HashSet<PathBuf>) {
        for (p, e) in &mut self.entries {
            if keep.contains(p) { e.post_edit_bases.clear(); e.seen_requests.clear(); continue; }
            *e = CachedFile {
                sha256: e.sha256, lines: std::mem::take(&mut e.lines), outline_spans: e.outline_spans.take(),
                total_lines: e.total_lines, has_outline_symbols: e.has_outline_symbols, edited: e.edited,
                last_access_seq: e.last_access_seq, ..Default::default()
            };
        }
    }
    pub(crate) fn outline_snapshot(&self) -> ReadOutlineSnapshot {
        let mut rows: Vec<OutlineRow> = self.entries.iter().map(|(p, e)| OutlineRow {
            rel: rel_display(&self.root_canon, p), path: p.clone(), sha: e.sha256,
            lines: e.total_lines,
            spans: e.outline_spans.clone().unwrap_or_else(|| if !e.lines.is_empty() { scan_structural_symbols(&e.lines.str_refs()) } else { Vec::new() }),
            edited: e.edited, seq: e.last_access_seq,
        }).collect();
        rows.sort_by(|a, b| (b.edited, b.seq).cmp(&(a.edited, a.seq)).then_with(|| a.rel.cmp(&b.rel)));
        ReadOutlineSnapshot { rows }
    }
    #[cfg(test)]
    pub(crate) fn outlines_summary(&self, max_bytes: usize) -> String { self.outline_snapshot().summarize(max_bytes) }
    fn resolve_read(&self, rel: &str) -> Result<PathBuf, String> {
        resolve_scoped_path_with_canon(&self.root, &self.root_canon, rel, false, true, false).map(|(_, p)| p)
    }
    fn mark_edited(&mut self, canon: &Path) {
        let seq = self.bump_seq();
        let disk = read_small_utf8_text(canon).map(|(t, _)| t);
        let entry = self.entries.entry(canon.to_path_buf()).or_default();
        let (bases, shown_round) = (entry.take_bases(true), entry.last_shown_round);
        let (outline_spans, total_lines) = disk.as_deref().map_or_else(
            || (entry.outline_spans.take(), entry.total_lines),
            |t| { let ls: Vec<&str> = t.lines().collect(); (Some(scan_structural_symbols(&ls)), ls.len()) },
        );
        *entry = CachedFile { outline_spans, total_lines, post_edit_bases: bases, edited: true, last_access_seq: seq, last_shown_round: shown_round, ..Default::default() };
    }
    fn apply_mutation_snapshot(&mut self, snap: ReadSnapshot) {
        let (seq, round, canon) = (self.bump_seq(), self.round, snap.path.canonicalize().unwrap_or(snap.path));
        let entry = self.entries.entry(canon.clone()).or_default();
        let shown_round = if snap.from_write { round } else { entry.last_shown_round };
        let (bases, shifted) = if snap.from_write {
            let iv = if snap.total_lines > 0 { vec![(1, snap.total_lines)] } else { Vec::new() };
            (Vec::new(), Some((iv, true)))
        } else {
            let (mut b, old_l, old_s) = (std::mem::take(&mut entry.post_edit_bases), std::mem::take(&mut entry.lines), std::mem::take(&mut entry.shown_line_intervals));
            let same = snap.prev_stamp.is_some_and(|p| entry.sha256 == Some(p));
            let ok_l = (!old_l.is_empty() || entry.total_lines == 0) && (snap.total_lines == 0 || !snap.lines.is_empty());
            let res = (entry.in_context && same && ok_l).then(|| shift_shown_after_edit(&old_l, &old_s, entry.reached_eof, &snap.lines)).flatten();
            push_post_edit_base(&mut b, old_l, old_s);
            (b, res)
        };
        *entry = CachedFile { edited: true, last_access_seq: seq, last_shown_round: shown_round, total_lines: snap.total_lines, post_edit_bases: bases, ..Default::default() };
        if let Some((shown, eof)) = shifted {
            entry.sha256 = Some(snap.stamp);
            (entry.in_context, entry.from_edit, entry.reached_eof) = (true, !snap.from_write, eof);
            entry.shown_line_intervals = shown;
            entry.set_lines(snap.lines);
            entry.update_has_outline(false, snap.total_lines, snap.file_bytes, self.outline_lines, self.outline_bytes);
        } else {
            entry.outline_spans = Some(scan_structural_symbols(&snap.lines.str_refs()));
        }
        self.enforce_memory_cap(&canon);
    }
    fn enforce_memory_cap(&mut self, keep_path: &Path) {
        let mut total: usize = self.entries.values().map(CachedFile::text_bytes).sum();
        if total <= MAX_READ_CACHE_TEXT_BYTES { return; }
        for (p, e) in &mut self.entries {
            if p != keep_path && total > MAX_READ_CACHE_TEXT_BYTES {
                total = total.saturating_sub(e.text_bytes());
                (e.lines, e.post_edit_bases) = (CachedLines::default(), Vec::new());
            }
        }
        if total > MAX_READ_CACHE_TEXT_BYTES {
            if let Some(e) = self.entries.get_mut(keep_path) {
                let b = e.text_bytes();
                e.post_edit_bases = Vec::new();
                if total.saturating_sub(b - e.text_bytes()) > MAX_READ_CACHE_TEXT_BYTES { e.lines = CachedLines::default(); }
            }
        }
    }
    fn lookup_single_stamped(&self, args: &Value) -> Option<(PathBuf, [u8; 32], ToolOutcome)> {
        let canon = self.resolve_read(file_path_arg(args)?).ok()?;
        let e = self.entries.get(&canon).filter(|e| e.in_context)?;
        if self.stub_bypassed(e) { return None; }
        let expected = e.sha256?;
        let (range, from_edit_whole) = if !args["ranges"].is_null() {
            if e.from_edit { return None; }
            let rs = parse_read_ranges(args).ok()??;
            if e.ranges_are_narrow(&rs) { return None; }
            (e.covered_ranges(&rs).or_else(|| normalize_read_ranges(&rs, e.total_lines).is_empty().then(|| e.eof_tail_label(EOF_CLAMP_TAIL_LINES)).flatten())?, false)
        } else if let Some(ll) = arg(args, "last_lines", Value::as_u64).filter(|&l| l > 0) {
            if e.from_edit { return None; }
            let lim = ll.min(MAX_READ_LINES as u64) as usize;
            let start = eof_clamp_tail_start(e.total_lines, lim);
            if !e.reached_eof || e.slice_is_narrow(start, e.total_lines, lim) { return None; }
            ((e.total_lines == 0).then(|| "empty".into()).or_else(|| e.covered_range(start, e.total_lines, lim))?, false)
        } else {
            let (off_a, lim_a) = (arg(args, "offset", Value::as_u64), arg(args, "limit", Value::as_u64).filter(|&l| l > 0));
            if off_a.is_none() && lim_a.is_none() {
                (e.covered_unranged(self.default_read_lines, self.outline_lines)?, e.from_edit)
            } else {
                if e.from_edit { return None; }
                let (off, lim) = (off_a.unwrap_or(1).max(1) as usize, read_line_limit(args, self.default_read_lines));
                let req_end = off.saturating_add(lim).saturating_sub(1);
                if e.slice_is_narrow(off, req_end, lim) { return None; }
                let tail = lim_a.map_or(EOF_CLAMP_TAIL_LINES, |_| lim);
                (e.covered_range(off, req_end, lim)
                    .or_else(|| (off > e.total_lines).then(|| e.eof_tail_label(tail)).flatten())?, false)
            }
        };
        if !file_matches_stamp(&canon, expected) { return None; }
        let msg = if from_edit_whole { self.edit_stub(&canon, &range) } else { self.stub(&canon, &range) };
        Some((canon.clone(), expected, ToolOutcome::ok(msg)))
    }
    #[cfg(test)]
    pub(crate) fn lookup_stamped(&self, name: &str, args: &Value) -> Option<(PathBuf, [u8; 32], ToolOutcome)> {
        let es = (name == "read_file").then(|| single_or_batch_entries(args)).flatten()?;
        (es.len() == 1).then(|| self.lookup_single_stamped(&es[0])).flatten()
    }
    pub(crate) fn lookup_stamped_all(&self, name: &str, args: &Value) -> Option<StampedReadHit> {
        let entries = if name == "bash" {
            let cand = try_promote_pure_read_bash(args["command"].as_str()?)?;
            let cand_entries = single_or_batch_entries(&cand)?;
            for ce in &cand_entries {
                let canon = resolve_with_canon(&self.root, &self.root_canon, file_path_arg(ce)?).ok()?;
                let e = self.entries.get(&canon).filter(|e| e.in_context && !self.stub_bypassed(e))?;
                if e.total_lines > 0 && (e.lines.len() != e.total_lines || !e.lines.bash_promotable()) { return None; }
                if ce["offset"].as_u64().is_some_and(|o| o > 1 && o as usize > e.total_lines) { return None; }
            }
            cand_entries
        } else if name == "read_file" {
            single_or_batch_entries(args)?
        } else { return None; };
        if entries.len() == 1 {
            let (c, s, out) = self.lookup_single_stamped(&entries[0])?;
            return Some((vec![(c, s)], out));
        }
        let (mut stamps, mut parts) = (Vec::with_capacity(entries.len()), Vec::with_capacity(entries.len()));
        for e in &entries {
            let (c, s, _) = self.lookup_single_stamped(e)?;
            parts.push(format!("=== {} ===\n{}", file_path_arg(e).unwrap_or("?"), self.batch_stub(&c)));
            stamps.push((c, s));
        }
        Some((stamps, ToolOutcome::ok(parts.join("\n"))))
    }
    pub(crate) fn lookup(&self, name: &str, args: &Value) -> Option<ToolOutcome> { self.lookup_stamped_all(name, args).map(|(_, o)| o) }
    #[cfg(test)]
    pub(crate) async fn run(
        &self, registry: &Registry, name: &str, args: &Value, core: &Core, caps: OutputCaps, cancel: &Arc<CancelToken>,
    ) -> ToolOutcome {
        self.run_checked(registry, name, args, core, caps, cancel, None, false).await
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_checked(
        &self, registry: &Registry, name: &str, args: &Value, core: &Core, caps: OutputCaps,
        cancel: &Arc<CancelToken>, perms: Option<&TurnPermissions>, skip_err_ctx: bool,
    ) -> ToolOutcome {
        if let Some(cached) = self.lookup(name, args) { return cached; }
        let caps = OutputCaps { allow_outside_root: core.approval_mode_canonical(&self.root_canon) == ApprovalMode::Auto, ..caps };
        if name == "read_file" && !args["files"].is_null() {
            if let Some(entries) = parse_read_file_entries(args).ok().filter(|e| e.len() > 1) {
                let stubs: Vec<_> = entries.iter().map(|e| self.lookup_single_stamped(e).map(|(c, _, _)| self.batch_stub(&c))).collect();
                if stubs.iter().any(Option::is_some) {
                    if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
                    let (root, tc) = (self.root.clone(), cancel.clone());
                    return finish_file_task(tokio::task::spawn_blocking(move || read_file_batch(&root, &entries, Some(&stubs), caps, &tc)), false, cancel.clone()).await;
                }
            }
        }
        let mut out = registry.execute(name, args, &core.data_dir, &self.root, caps, cancel.clone()).await;
        let has_fail_sub = out.shell_sub_outcomes.iter().any(|(_, s)| !s.ok);
        if !skip_err_ctx && !cancel.is_cancelled() && ((name == "bash" && !out.ok) || has_fail_sub) {
            self.append_bash_error_context(&mut out, &core.data_dir, caps.large_window, perms, cancel).await;
        }
        out
    }
    async fn append_bash_error_context(&self, out: &mut ToolOutcome, data_dir: &Path, large_window: bool, perms: Option<&TurnPermissions>, cancel: &Arc<CancelToken>) {
        let mut sources = Vec::new();
        if !out.ok { sources.push((out.output.clone(), out.spill_log.clone())); }
        for (_, sub) in &out.shell_sub_outcomes { if !sub.ok { sources.push((sub.output.clone(), sub.spill_log.clone())); } }
        if sources.is_empty() { return; }
        let cap = if large_window { BASH_ERR_CTX_MAX_BYTES_LARGE } else { BASH_ERR_CTX_MAX_BYTES_SMALL };
        let fresh: FreshMap = self.entries.iter()
            .filter(|(_, e)| e.in_context && !self.stub_bypassed(e))
            .filter_map(|(p, e)| e.sha256.map(|s| (p.clone(), (s, e.total_lines, e.shown_line_intervals.clone()))))
            .collect();
        let paths = (self.root.clone(), self.root_canon.clone(), data_dir.join("cmd-logs"));
        let (perms, cancel) = (perms.cloned(), cancel.clone());
        let Ok((appended, snaps)) = tokio::task::spawn_blocking(move || build_failure_context(sources, paths, perms, fresh, cap, cancel)).await else { return };
        out.output.push_str(&appended);
        out.read_snapshots.extend(snaps);
    }
    fn apply_read_snapshot(&mut self, snap: ReadSnapshot, keep_bases: bool) {
        let (seq, round, canon, stamp) = (self.bump_seq(), self.round, snap.path, snap.stamp);
        let (s0, e0) = snap.shown_spans.first().copied().unwrap_or((1, 0));
        let limit = snap.req_window.map_or(self.default_read_lines, |(_, l)| l);
        let e = self.entries.entry(canon.clone()).or_default();
        let stale = e.in_context && round.saturating_sub(e.last_shown_round) >= READ_CACHE_STALE_ROUNDS;
        if e.sha256 != Some(stamp) || stale {
            let bases = if keep_bases && snap.total_lines > 0 && !stale { e.take_bases(e.in_context) } else { Default::default() };
            *e = CachedFile { sha256: Some(stamp), in_context: true, edited: e.edited, last_access_seq: seq, last_shown_round: round, last_stubbed_round: None, total_lines: snap.total_lines, reached_eof: snap.reached_eof, outlined_head_end: if snap.outlined_full { e0 } else { 0 }, post_edit_bases: bases, ..Default::default() };
            e.set_lines(snap.lines);
            e.update_has_outline(snap.outlined_full, snap.total_lines, snap.file_bytes, self.outline_lines, self.outline_bytes);
        } else {
            (e.in_context, e.last_access_seq) = (true, seq);
            if keep_bases || e.shown_line_intervals.is_empty() { (e.last_shown_round, e.last_stubbed_round) = (round, None); }
            if keep_bases { e.from_edit = false; }
            if e.lines.is_empty() && !snap.lines.is_empty() { e.set_lines(snap.lines); }
            (e.total_lines, e.reached_eof) = (e.total_lines.max(snap.total_lines), e.reached_eof || snap.reached_eof);
            if keep_bases {
                e.update_has_outline(snap.outlined_full || e.has_outline_symbols, e.total_lines, snap.file_bytes, self.outline_lines, self.outline_bytes);
                if snap.outlined_full { (e.outlined_head_end, e.has_outline_symbols) = (e.outlined_head_end.max(e0), true); }
            }
        }
        if snap.total_lines > 0 {
            e.record_shown(&snap.shown_spans, snap.byte_capped);
            if keep_bases && !snap.is_ranged && snap.byte_capped && e0 >= s0 { e.byte_capped_starts.push((s0, e0, limit)); }
        }
        if keep_bases {
            if let Some(req) = snap.req_window.filter(|r| !snap.is_ranged && !snap.outlined_unranged && !e.seen_requests.contains(r)) { e.seen_requests.push(req); }
        }
        self.enforce_memory_cap(&canon);
    }
    fn collapse_snapshot(&self, snap: &ReadSnapshot, output: &mut String, shown_same: Option<&[(usize, usize)]>, bases: &[PostEditBaseRef<'_>], trailer: Option<&str>) -> bool {
        if output.starts_with("[EOF clamp:") || output.contains("\n--- outline (lines ") || snap.outlined_unranged || snap.total_lines == 0 || snap.lines.is_empty() { return false; }
        let one = |s, e, tr| shown_same.and_then(|sh| collapse_unchanged_overlap(&snap.lines, sh, s, e, tr)).or_else(|| collapse_post_edit_diff(bases, &snap.lines, s, e, tr));
        if !snap.is_ranged {
            let (s0, e0) = snap.shown_spans.first().copied().unwrap_or((1, 0));
            if e0 >= s0 && e0 - s0 + 1 > READ_CACHE_NARROW_LINES {
                if let Some(v) = one(s0, e0, trailer).filter(|v| v.len() < output.len()) { *output = v; return true; }
            }
            return false;
        }
        if spans_line_count(&snap.shown_spans) <= READ_CACHE_NARROW_LINES { return false; }
        let (mut rebuilt, mut any) = (String::new(), false);
        for &(s, e) in &snap.shown_spans {
            if let Some((a, b)) = shown_same.and_then(|sh| covering_interval(sh, s, e)) {
                let _ = writeln!(rebuilt, "{UNCHANGED_READ_PREFIX}{} ({}) already in context above]", rel_display(&self.root_canon, &snap.path), format_line_range(a, b));
                any = true;
            } else if let Some(view) = one(s, e, None) {
                let _ = write!(rebuilt, "--- lines {s}-{e} ---\n{view}");
                any = true;
            } else {
                let _ = writeln!(rebuilt, "--- lines {s}-{e} ---");
                for ln in s..=e { let l = snap.lines.get(ln - 1); push_numbered_line(&mut rebuilt, ln, " ", l, l.len(), MAX_LINE_CHARS); }
            }
        }
        if let Some(t) = trailer { let _ = writeln!(rebuilt, "{t}"); }
        if any && rebuilt.len() < output.len() { *output = rebuilt; return true; }
        false
    }
    fn observe_snapshot(&mut self, snap: ReadSnapshot, output: &mut String) -> bool {
        if !file_matches_stamp(&snap.path, snap.stamp) { self.entries.remove(&snap.path); return false; }
        let trailer = output.lines().rfind(|l| l.starts_with("… ")).map(str::to_string);
        let (off, lim) = snap.req_window.unwrap_or((1, self.default_read_lines));
        let eof_clamped = output.starts_with("[EOF clamp:");
        let (mut modified, mut stub_hit) = (false, None);
        if let Some(e) = self.entries.get(&snap.path) {
            let (same, bypassed) = (e.sha256 == Some(snap.stamp), self.stub_bypassed(e));
            let mut bases: Vec<PostEditBaseRef<'_>> = e.post_edit_bases.iter().map(|(l, s)| (l, s.as_slice())).collect();
            if !same && e.in_context && !e.lines.is_empty() && !e.shown_line_intervals.is_empty() {
                bases.insert(0, (&e.lines, &e.shown_line_intervals));
            }
            if !same {
                if !bypassed && !bases.is_empty() { modified = self.collapse_snapshot(&snap, output, None, &bases, trailer.as_deref()); }
            } else if e.in_context && !bypassed && !(e.from_edit && (snap.is_ranged || snap.is_explicit_window)) {
                let wide_eof = e.reached_eof && !e.ranges_are_narrow(&snap.shown_spans);
                let eof_lbl = |r: String| if eof_clamped { format!("{r}, EOF at line {}", e.total_lines) } else { r };
                let hit = if snap.is_ranged {
                    (!e.ranges_are_narrow(&snap.shown_spans) && (!eof_clamped || wide_eof)).then(|| e.covered_ranges(&snap.shown_spans)).flatten()
                        .map(|r| { let f = snap.total_lines == 0 && !eof_clamped && r == "empty"; (eof_lbl(r), f) })
                } else if snap.outlined_unranged {
                    e.covered_unranged(self.default_read_lines, self.outline_lines).map(|r| (r, false))
                } else if snap.is_explicit_window && e.slice_is_narrow(off, off.saturating_add(lim).saturating_sub(1), lim) {
                    None
                } else if !eof_clamped {
                    e.covered_range(off, off.saturating_add(lim).saturating_sub(1), lim)
                        .map(|r| { let f = e.seen_requests.contains(&(off, lim)) || (snap.total_lines == 0 && r == "empty"); (r, f) })
                } else if wide_eof {
                    e.covered_ranges(&snap.shown_spans).map(|r| (eof_lbl(r), false))
                } else { None };
                if let Some((lbl, force)) = hit {
                    let stub = snap.batch_span.map_or_else(
                        || if e.from_edit { self.edit_stub(&snap.path, &lbl) } else { self.stub(&snap.path, &lbl) },
                        |_| self.batch_stub(&snap.path),
                    );
                    if force || output.len() > stub.len() { stub_hit = Some(stub); }
                }
                if stub_hit.is_none() && (!snap.is_ranged || !eof_clamped) && !snap.outlined_unranged {
                    modified = self.collapse_snapshot(&snap, output, Some(&e.shown_line_intervals), &bases, trailer.as_deref());
                }
            }
        }
        if let Some(stub) = stub_hit { self.touch_stub(&snap.path); *output = stub; return true; }
        let prev_shown = modified.then(|| self.entries.get(&snap.path).map(|e| e.last_shown_round)).flatten();
        let mod_path = modified.then(|| snap.path.clone());
        self.apply_read_snapshot(snap, true);
        if let Some(p) = mod_path {
            if let Some(e) = self.entries.get_mut(&p) {
                if let Some(r) = prev_shown { e.last_shown_round = r; }
                if e.last_shown_round < self.round { e.last_stubbed_round = Some(self.round); }
            }
        }
        modified
    }
    pub(crate) fn observe(&mut self, name: &str, args: &Value, outcome: &mut ToolOutcome, is_mutating: bool) {
        let rd_paths = || match name {
            "read_file" => read_target_paths(args),
            "bash" => args["command"].as_str().and_then(try_promote_pure_read_bash).map(|ra| read_target_paths(&ra)).unwrap_or_default(),
            _ => Vec::new(),
        };
        match name {
            "read_file" | "bash" if outcome.ok && outcome.output.starts_with(UNCHANGED_READ_PREFIX) => {
                for rel in rd_paths() { if let Ok(c) = self.resolve_read(&rel) { self.touch_stub(&c); } }
            }
            "read_file" | "bash" if outcome.ok => {
                let is_batch = outcome.output.starts_with("=== ")
                    && ((name == "read_file" && !args["files"].is_null()) || (name == "bash" && !outcome.read_snapshots.is_empty()));
                if is_batch {
                    let (mut edits, mut seen) = (Vec::new(), HashSet::new());
                    for snap in std::mem::take(&mut outcome.read_snapshots) {
                        seen.insert(snap.path.clone());
                        let Some((s, e)) = snap.batch_span.filter(|&(s, e)| s <= e && e <= outcome.output.len()) else {
                            if file_matches_stamp(&snap.path, snap.stamp) { self.apply_read_snapshot(snap, true); } else { self.entries.remove(&snap.path); }
                            continue;
                        };
                        let mut body = outcome.output[s..e].to_string();
                        if self.observe_snapshot(snap, &mut body) {
                            if !body.ends_with('\n') { body.push('\n'); }
                            edits.push((s, e, body));
                        }
                    }
                    for rel in rd_paths() {
                        if let Ok(c) = self.resolve_read(&rel) {
                            if !seen.contains(&c) && outcome.output.contains(&self.batch_stub(&c)) { self.touch_stub(&c); }
                        }
                    }
                    for (s, e, rep) in edits.into_iter().rev() { outcome.output.replace_range(s..e, &rep); }
                } else if outcome.images.is_empty() {
                    if let Some(snap) = outcome.read_snapshots.pop() { self.observe_snapshot(snap, &mut outcome.output); }
                }
            }
            n if (n == "grep" && outcome.ok) || (n == "bash" && !outcome.ok) => {
                for snap in std::mem::take(&mut outcome.read_snapshots) {
                    if file_matches_stamp(&snap.path, snap.stamp) { self.apply_read_snapshot(snap, false); }
                }
            }
            "write_file" | "edit_file" if outcome.ok || name == "edit_file" => {
                let paths = edit_target_paths(args);
                let resolved: Vec<PathBuf> = paths.iter().filter_map(|r| self.resolve_read(r).ok()).collect();
                if !outcome.ok {
                    for c in &resolved {
                        if let Some(e) = self.entries.get_mut(c) {
                            (e.post_edit_bases, e.in_context, e.from_edit, e.sha256) = (e.take_bases(e.in_context), false, false, None);
                        }
                    }
                }
                let mut handled = HashSet::new();
                for snap in std::mem::take(&mut outcome.read_snapshots) {
                    if !file_matches_stamp(&snap.path, snap.stamp) { continue; }
                    if snap.is_ranged || !snap.shown_spans.is_empty() {
                        self.apply_read_snapshot(snap, false);
                    } else {
                        handled.insert(snap.path.clone());
                        self.apply_mutation_snapshot(snap);
                    }
                }
                if !outcome.ok { return; }
                if handled.is_empty() && paths.is_empty() { self.entries.clear(); return; }
                for c in resolved.into_iter().filter(|c| !handled.contains(c)) {
                    if c.exists() { self.mark_edited(&c); } else { self.entries.remove(&c); }
                }
            }
            "read_file" | "grep" | "edit_file" | "write_file" | "bash" => {}
            _ if is_mutating => self.entries.clear(),
            _ => {}
        }
    }
}
struct OutlineRow { rel: String, path: PathBuf, sha: Option<[u8; 32]>, lines: usize, spans: Vec<SymbolSpan>, edited: bool, seq: u64 }
pub(crate) struct ReadOutlineSnapshot { rows: Vec<OutlineRow> }
impl ReadOutlineSnapshot {
    pub(crate) fn summarize(self, max_bytes: usize) -> String {
        if max_bytes == 0 || self.rows.is_empty() { return String::new(); }
        let mut out = String::new();
        for OutlineRow { rel, path, sha, lines, spans, edited, .. } in self.rows {
            let Ok((_, meta)) = open_regular(&path) else { continue };
            let (total, refreshed) = if meta.len() > MAX_FILE_BYTES {
                sha.map_or((lines, None), |_| (0, Some(Vec::new())))
            } else if sha.is_some_and(|s| file_matches_stamp(&path, s)) {
                (lines, None)
            } else {
                read_small_utf8_text(&path).map_or((0, Some(Vec::new())), |(t, _)| {
                    let ls: Vec<&str> = t.lines().collect();
                    (ls.len(), Some(scan_structural_symbols(&ls)))
                })
            };
            let spans = refreshed.as_deref().unwrap_or(&spans);
            let syms: Vec<String> = spans.iter().take(if edited { 6 } else { 4 }).map(|s| {
                let tail = if s.end > s.start { format!("-{}", s.end) } else { Default::default() };
                format!("{} [L{}{tail}]", truncate(&s.header, 48), s.start)
            }).collect();
            let ed = if edited { " [edited]" } else { "" };
            let len = if total > 0 { format!(" ({total}L)") } else { Default::default() };
            let tail = if !syms.is_empty() { format!(": {}", syms.join(", ")) } else { Default::default() };
            let mut line = format!("- {rel}{ed}{len}{tail}\n");
            if out.len() + line.len() > max_bytes {
                let avail = max_bytes.saturating_sub(out.len());
                if avail >= 8 {
                    line.truncate(floor_char_boundary(&line, avail - '…'.len_utf8()));
                    out.push_str(line.trim_end());
                    out.push('…');
                }
                break;
            }
            out.push_str(&line);
        }
        out
    }
}
#[derive(Default)]
pub(crate) struct SessionBackground {
    pub(crate) noted: AtomicBool,
    pub(crate) detached: Mutex<Vec<(u32, u64)>>,
    pub(crate) detached_exited: AtomicBool,
}
pub async fn execute(
    name: &str, args: &Value, data_dir: &Path, root: &Path, caps: OutputCaps, cancel: Arc<CancelToken>,
) -> ToolOutcome {
    execute_in_session(name, args, data_dir, root, caps, cancel, &SessionBackground::default()).await
}
thread_local! {
    static IN_BLOCKING_TOOL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
struct BlockingToolGuard(bool);
impl BlockingToolGuard {
    fn enter() -> Self { Self(IN_BLOCKING_TOOL.with(|c| c.replace(true))) }
}
impl Drop for BlockingToolGuard {
    fn drop(&mut self) { IN_BLOCKING_TOOL.with(|c| c.set(self.0)); }
}
static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
pub(crate) async fn execute_in_session(
    name: &str, args: &Value, data_dir: &Path, root: &Path, caps: OutputCaps, cancel: Arc<CancelToken>, bg: &SessionBackground,
) -> ToolOutcome {
    if name == "bash" { return run_bash(data_dir, root, args, caps, cancel, bg).await; }
    if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
    let mutating = is_mutating(name);
    let verify = matches!(name, "write_file" | "edit_file").then(|| verify_command(args).map(str::to_string)).flatten();
    let touches_perms = verify.is_some() && {
        let rc = root.canonicalize().ok();
        let dc = data_dir.canonicalize().ok();
        let targets = [
            rc.as_ref().map(|r| r.join(".openmax/permissions.toml")),
            rc.as_ref().map(|r| r.join(".openmax/permissions.json")),
            dc.as_ref().map(|d| d.join("permissions.toml")),
            dc.as_ref().map(|d| d.join("permissions.json")),
        ];
        edit_target_paths(args).into_iter().any(|rel| {
            resolve_write_path(root, &rel, false, caps.allow_outside_root).is_ok_and(|p| {
                targets.iter().flatten().any(|t| {
                    p == t.canonicalize().unwrap_or_else(|_| t.to_path_buf())
                        || (cfg!(unix) && fs::metadata(&p).ok().zip(fs::metadata(t).ok()).is_some_and(|(a, b)| same_file(&a, &b)))
                })
            })
        })
    };
    let (name_s, args_o) = (name.to_string(), args.clone());
    let (root_o, tc) = (root.to_path_buf(), cancel.clone());
    let task = tokio::task::spawn_blocking(move || {
        let _guard = BlockingToolGuard::enter();
        match name_s.as_str() {
            "list_dir" => list_dir(&root_o, &args_o),
            "read_file" => read_file(&root_o, &args_o, caps, &tc),
            "write_file" => write_file_with_policy(&root_o, &args_o, caps.allow_outside_root),
            "edit_file" => edit_file_with_policy(&root_o, &args_o, caps.allow_outside_root, &tc),
            "glob" => glob_tool(&root_o, &args_o),
            "grep" => grep_tool(&root_o, &args_o),
            other => ToolOutcome::err(format!("unknown tool: {other}; the available tools are {}", TOOL_NAMES.join(", "))),
        }
    });
    let mut outcome = finish_file_task(task, mutating, cancel.clone()).await;
    if let Some(vcmd) = verify.filter(|_| outcome.ok) {
        if touches_perms {
            outcome.output.push_str("\n[verify skipped: editing permissions config requires a separate bash call so updated rules apply]");
        } else if cancel.is_cancelled() {
            outcome.output.push_str("\n[verify cancelled]");
        } else {
            let dl = bash_deadline_for(args, Some(&vcmd));
            let vcap = caps.verify_output_bytes();
            let opts = (dl.secs, caps.bash_output_bytes().max(vcap.saturating_mul(2)), caps.idle_watch, false);
            let (res, meta) = run_bash_process(data_dir, root, &vcmd, opts, Vec::new(), cancel, bg).await;
            match res {
                Err(err) => {
                    let msg = process_error_text(err);
                    outcome.shell_sub_outcomes.push((vcmd, ToolOutcome::err(msg.clone())));
                    let _ = write!(outcome.output, "\n[verify error]\n{msg}");
                }
                Ok(output) => {
                    let (label, body, sub) = render_proc_core(&output, None, dl.secs, vcap, &bg.noted, meta.allow_wake_exit, true, None, true, (meta.oom_delta, cgroup_memory_max_mib()));
                    (outcome.process_bytes, outcome.process_truncated) = (sub.process_bytes, sub.process_truncated);
                    outcome.shell_sub_outcomes.push((vcmd, sub));
                    let _ = write!(outcome.output, "\n[verify {label}]\n{body}");
                }
            }
            outcome.read_snapshots.retain(|s| file_matches_stamp(&s.path, s.stamp));
        }
    }
    outcome
}
async fn finish_file_task(task: tokio::task::JoinHandle<ToolOutcome>, mutating: bool, cancel: Arc<CancelToken>) -> ToolOutcome {
    let map = |r: Result<ToolOutcome, tokio::task::JoinError>| r.unwrap_or_else(|e| ToolOutcome::err(format!("tool execution failed: {e}")));
    if mutating { return map(task.await); }
    tokio::select! {
        _ = cancel.cancelled() => ToolOutcome::err("tool cancelled by user"),
        res = task => map(res),
    }
}
fn sorted_dir_entries(dir: &Path, max_scan: Option<usize>) -> io::Result<(Vec<String>, bool)> {
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    let mut iter = fs::read_dir(dir)?.flatten();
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
fn list_dir_recursive(dir: &Path, scope_canon: &Path, depth: usize, max_depth: usize, out: &mut String, shown: &mut usize, omitted: &mut usize) -> io::Result<()> {
    let (entries, _) = sorted_dir_entries(dir, None)?;
    let pad = "  ".repeat(depth);
    for (idx, entry) in entries.iter().enumerate() {
        let line_len = usize::from(*shown > 0) + pad.len() + entry.len();
        if *shown >= MAX_DIR_ENTRIES || (*shown > 0 && out.len() + line_len > MAX_LIST_DIR_BYTES) {
            *omitted += entries.len() - idx;
            break;
        }
        if *shown > 0 { out.push('\n'); }
        out.push_str(&pad);
        out.push_str(entry);
        *shown += 1;
        if depth + 1 < max_depth {
            if let Some(sub) = entry.strip_suffix('/') {
                let child = dir.join(sub);
                if child.canonicalize().is_ok_and(|c| c.starts_with(scope_canon)) {
                    let _ = list_dir_recursive(&child, scope_canon, depth + 1, max_depth, out, shown, omitted);
                }
            }
        }
    }
    Ok(())
}
fn list_dir(root: &Path, args: &Value) -> ToolOutcome {
    let rel = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(".");
    let depth = arg(args, "depth", Value::as_u64).unwrap_or(1).clamp(1, 3) as usize;
    let (scope_canon, dir) = match resolve_scoped_path(root, rel, false, false, true) { Ok(p) => p, Err(e) => return ToolOutcome::err(e) };
    let (mut out, mut shown, mut omitted) = (String::new(), 0usize, 0usize);
    if let Err(e) = list_dir_recursive(&dir, &scope_canon, 0, depth, &mut out, &mut shown, &mut omitted) {
        return ToolOutcome::err(format!("cannot list {rel}: {e}"));
    }
    if shown == 0 { return ToolOutcome::ok("(empty directory)".into()); }
    if omitted > 0 { let _ = write!(out, "\n… {omitted} more entries not shown (use glob to find specific files)"); }
    ToolOutcome::ok(out)
}
pub fn image_mime(head: &[u8]) -> Option<&'static str> {
    match head {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}
fn jpeg_scan<'a>(bytes: &'a [u8], mut f: impl FnMut(u8, &'a [u8]) -> Option<bool>) -> bool {
    let mut i = 2;
    while bytes.get(i) == Some(&0xFF) {
        while bytes.get(i + 1) == Some(&0xFF) { i += 1; }
        let Some(&m) = bytes.get(i + 1) else { break };
        if m == 0xD9 { break; }
        if matches!(m, 0x00 | 0x01 | 0xD0..=0xD8) {
            if let Some(hit) = f(m, &[]) { return hit; }
            i += 2;
            continue;
        }
        let body = if m == 0xDA {
            &bytes[i + 2..]
        } else {
            let Some(&[a, b]) = bytes.get(i + 2..i + 4) else { break };
            let n = usize::from(u16::from_be_bytes([a, b]));
            if n < 2 { break; }
            let end = (i + 2 + n).min(bytes.len());
            let slice = &bytes[i + 4..end];
            i += 2 + n;
            slice
        };
        if let Some(hit) = f(m, body) { return hit; }
        if m == 0xDA { break; }
    }
    false
}
pub fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be = |s: &[u8], i, n| s.get(i..i + n).map(|x| x.iter().fold(0u32, |a, &v| a << 8 | u32::from(v)));
    let le = |i, n| b.get(i..i + n).map(|x| x.iter().rev().fold(0u32, |a, &v| a << 8 | u32::from(v)));
    let size = match image_mime(b)? {
        "image/png" => (be(b, 16, 4)?, be(b, 20, 4)?),
        "image/gif" => (le(6, 2)?, le(8, 2)?),
        "image/webp" => match b.get(12..16)? {
            b"VP8 " => (le(26, 2)? & 0x3FFF, le(28, 2)? & 0x3FFF),
            b"VP8L" => le(21, 4).map(|v| ((v & 0x3FFF) + 1, (v >> 14 & 0x3FFF) + 1))?,
            b"VP8X" => (le(24, 3)? + 1, le(27, 3)? + 1),
            _ => return None,
        },
        _ => {
            let mut found = None;
            jpeg_scan(b, |m, body| {
                if (0xC0..=0xCF).contains(&m) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
                    found = be(body, 3, 2).zip(be(body, 1, 2));
                    return Some(found.is_some());
                }
                None
            });
            found?
        }
    };
    Some(size).filter(|&(w, h)| w > 0 && h > 0)
}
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
pub const IMAGE_DIR_ENV: &str = "OPENMAX_IMAGE_DIR";
#[cold]
#[inline(never)]
fn downscale_image(
    mime: &str, bytes: &[u8], w0: u32, h0: u32, budget: u64, max_dim: u32, max_area: u64,
) -> Option<(&'static str, Vec<u8>, [u32; 4])> {
    let ok_dims = |w: u32, h: u32| {
        let area = u64::from(w) * u64::from(h);
        w > 0 && h > 0 && area <= MAX_IMAGE_PIXELS && (w.max(h) > max_dim || area > max_area || bytes.len() as u64 > budget)
    };
    if !ok_dims(w0, h0) { return None; }
    let (raw, sw, sh, ch, orient) = match mime {
        "image/jpeg" => {
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().ok()?;
            let info = dec.info()?;
            let (sw, sh) = (u32::from(info.width), u32::from(info.height));
            if !ok_dims(sw, sh) { return None; }
            let pix = dec.decode().ok()?;
            let rgb = match info.pixel_format {
                jpeg_decoder::PixelFormat::RGB24 => pix,
                jpeg_decoder::PixelFormat::L8 => pix.iter().flat_map(|&g| [g, g, g]).collect(),
                _ => return None,
            };
            let mut t = &[][..];
            jpeg_scan(bytes, |m, body| {
                if m == 0xE1 {
                    if let Some(exif) = body.strip_prefix(b"Exif\0\0") { t = exif; return Some(true); }
                }
                None
            });
            let le = t.starts_with(b"II");
            let u = |o, k| -> Option<u32> { (0..k).try_fold(0, |v, i| Some(v << 8 | u32::from(*t.get(o + if le { k - 1 - i } else { i })?))) };
            let ifd = ((le || t.starts_with(b"MM")) && u(2, 2) == Some(42)).then(|| u(4, 4)).flatten().unwrap_or(0) as usize;
            let n = (ifd >= 8 && ifd < t.len()).then(|| u(ifd, 2)).flatten().unwrap_or(0) as usize;
            let orient = (0..n.min(t.len() / 12)).map(|k| ifd + 2 + k * 12)
                .find_map(|e| u(e + 8, 2).filter(|v| u(e, 2) == Some(0x0112) && (1..=8).contains(v))).unwrap_or(1);
            (rgb, sw, sh, 3usize, orient)
        }
        "image/png" => {
            let mut dec = png::Decoder::new(io::Cursor::new(bytes));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut r = dec.read_info().ok()?;
            let (sw, sh) = (r.info().width, r.info().height);
            if !ok_dims(sw, sh) { return None; }
            let mut buf = vec![0u8; r.output_buffer_size()];
            let frame = r.next_frame(&mut buf).ok()?;
            r.finish().ok()?;
            buf.truncate(frame.buffer_size());
            let (buf, ch) = match frame.color_type {
                png::ColorType::Rgb => (buf, 3),
                png::ColorType::Rgba => (buf, 4),
                png::ColorType::Grayscale => (buf.iter().flat_map(|&g| [g, g, g]).collect(), 3),
                png::ColorType::GrayscaleAlpha => {
                    (buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(), 4)
                }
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
        let span = |o: u32, s: u32, d: u32| {
            let a = (u64::from(o) * u64::from(s) / u64::from(d)) as u32;
            a..((u64::from(o + 1) * u64::from(s) / u64::from(d)) as u32).max(a + 1).min(s)
        };
        for oy in 0..nh {
            let rys = span(oy, eh, nh);
            for ox in 0..nw {
                let rxs = span(ox, ew, nw);
                let (mut s, mut n) = ([0u64; 4], 0u64);
                for ry in rys.clone() {
                    for rx in rxs.clone() {
                        let (a, b) = if orient >= 5 { (ry, rx) } else { (rx, ry) };
                        let sx = matches!(orient, 2 | 3 | 7 | 8).then(|| sw - 1 - a).unwrap_or(a);
                        let sy = matches!(orient, 3 | 4 | 6 | 7).then(|| sh - 1 - b).unwrap_or(b);
                        let p = (sy as usize * sw as usize + sx as usize) * ch;
                        let w = if ch == 4 { u64::from(raw[p + 3]) } else { 1 };
                        for c in 0..3 { s[c] += u64::from(raw[p + c]) * w; }
                        s[3] += w;
                        n += 1;
                    }
                }
                let o = (oy as usize * nw as usize + ox as usize) * ch;
                if ch == 4 { dst[o + 3] = ((s[3] + n / 2) / n) as u8; }
                for c in 0..3 { if let Some(v) = (s[c] + s[3] / 2).checked_div(s[3]) { dst[o + c] = v as u8; } }
            }
        }
        dst
    };
    let pix = &dst[..nw as usize * nh as usize * ch];
    let encode_jpg = || -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for q in [85, 65] {
            out.clear();
            jpeg_encoder::Encoder::new(&mut out, q).encode(pix, nw as u16, nh as u16, jpeg_encoder::ColorType::Rgb).ok()?;
            if out.len() as u64 <= budget { break; }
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
#[cold]
#[inline(never)]
fn validate_image_payload(mime: &str, bytes: &[u8]) -> Result<(), String> {
    let bad = |k, e: &dyn std::fmt::Display| format!("corrupt or truncated {k}: {e}");
    let has_idat = || {
        let mut i = 8;
        while let Some(h) = bytes.get(i..i + 8) {
            if !h[4..8].iter().all(u8::is_ascii_alphabetic) { break; }
            if &h[4..8] == b"IDAT" { return true; }
            let Some(next) = i.checked_add(12).and_then(|n| n.checked_add(u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize)) else { break };
            i = next;
        }
        false
    };
    match mime {
        "image/png" if has_idat() => {
            let mut r = png::Decoder::new(io::Cursor::new(bytes)).read_info().map_err(|e| bad("PNG", &e))?;
            if u64::from(r.info().width) * u64::from(r.info().height) > MAX_IMAGE_PIXELS { return Ok(()); }
            while r.next_interlaced_row().map_err(|e| bad("PNG", &e))?.is_some() {}
            r.finish().map_err(|e| bad("PNG", &e))
        }
        "image/jpeg" if jpeg_scan(bytes, |m, _| (m == 0xDA).then_some(true)) => {
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().map_err(|e| bad("JPEG", &e))?;
            if dec.info().is_some_and(|i| u64::from(i.width) * u64::from(i.height) > MAX_IMAGE_PIXELS) { return Ok(()); }
            dec.decode().map(|_| ()).map_err(|e| bad("JPEG", &e))
        }
        _ => Ok(()),
    }
}
fn img_omitted(name: &str, len: u64, why: impl std::fmt::Display) -> String {
    format!("[image {name} ({len} bytes) not shown: {why}]")
}
#[cold]
#[inline(never)]
fn prepare_single_image_bytes(
    name: &str, mut bytes: Vec<u8>, orig: &mut Option<(u32, u32)>, left: u64, max_dim: u32, max_area: u64,
) -> Result<Image, String> {
    use base64::Engine;
    let mut len = bytes.len() as u64;
    if len > MAX_IMAGE_FILE_BYTES { return Err(img_omitted(name, len, "over the 25 MiB source limit for an image")); }
    let why = match (image_mime(&bytes), image_size(&bytes)) {
        (None, _) => "not a PNG, JPEG, GIF or WebP image".into(),
        (Some(mime), None) => format!("{mime} whose header gives no size"),
        (Some(mut mime), Some((mut w, mut h))) => {
            let mut valid = false;
            if let Some((om, b, [nw, nh, ow, oh])) = downscale_image(mime, &bytes, w, h, left.min(MAX_SINGLE_IMAGE_BYTES), max_dim, max_area) {
                valid = true;
                let resized = (nw, nh) != (ow, oh);
                if (b.len() as u64 <= left && (resized || b.len() < bytes.len())) || (bytes.len() as u64 > left && b.len() < bytes.len()) {
                    (mime, len, bytes, w, h) = (om, b.len() as u64, b, nw, nh);
                    if resized { *orig = Some((ow, oh)); }
                }
            }
            if !valid {
                if let Err(err) = validate_image_payload(mime, &bytes) { return Err(img_omitted(name, len, err)); }
            }
            if bytes.len() as u64 > left {
                format!("over the 5 MiB of images one call shows, {left} bytes of it left")
            } else {
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return Ok(Image { mime: mime.into(), data, width: w, height: h, label: (!name.is_empty()).then(|| name.into()) });
            }
        }
    };
    Err(img_omitted(name, len, why))
}
#[cold]
#[inline(never)]
pub(crate) fn prepare_images(files: &[(String, PathBuf)], orig: &mut Option<(u32, u32)>) -> (Vec<Image>, Vec<String>) {
    let (mut images, mut omitted, mut spent) = (Vec::new(), Vec::new(), 0u64);
    const OVER: &str = "over the 25 MiB source limit for an image";
    for (name, path) in files {
        let len = fs::metadata(path).map_or(0, |m| m.len());
        let why = if images.len() == MAX_IMAGES { format!("one call shows at most {MAX_IMAGES} images") }
        else if len > MAX_IMAGE_FILE_BYTES { OVER.into() }
        else {
            let mut bytes = Vec::with_capacity((len as usize).min(MAX_IMAGE_FILE_BYTES as usize));
            match fs::File::open(path).and_then(|f| f.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut bytes)) {
                Err(e) => format!("unreadable: {e}"),
                Ok(_) => match prepare_single_image_bytes(name, bytes, orig, IMAGE_BUDGET.saturating_sub(spent), MAX_IMAGE_DIM, MAX_IMAGE_AREA) {
                    Ok(img) => { spent += base64_decoded_len(&img.data) as u64; images.push(img); continue; }
                    Err(msg) => { omitted.push(msg); continue; }
                },
            }
        };
        omitted.push(img_omitted(name, len, why));
    }
    (images, omitted)
}
pub(crate) fn take_tool_images(dir: &Path) -> (Vec<Image>, Vec<String>) {
    let mut entries: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
    entries.sort();
    let (files, links): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(_, p)| p.symlink_metadata().is_ok_and(|m| m.is_file()));
    let (images, mut omitted) = prepare_images(&files, &mut None);
    omitted.extend(links.iter().map(|(n, _)| format!("[image {n} not shown: not a regular file]")));
    let _ = fs::remove_dir_all(dir);
    (images, omitted)
}
#[derive(Clone)]
struct SymbolSpan { start: usize, end: usize, depth: usize, header: String }
fn is_symbol_decl(trimmed: &str, indent: usize) -> bool {
    const BLOCK: &str = "fn |pub |pub(|async fn |unsafe fn |const fn |extern |macro_rules!|struct |enum |trait |impl |impl<|mod |def |async def |class |export |function |async function |interface |type |func |namespace |public |private |protected |abstract ";
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") { return false; }
    if BLOCK.split('|').any(|p| trimmed.starts_with(p)) { return indent <= 12; }
    indent == 0 && "const |let |var |static ".split('|').any(|p| trimmed.starts_with(p))
}
fn scan_slice(line: &str) -> &str { &line[..floor_char_boundary(line, 512)] }
fn is_brace_func_decl(lines: &[&str], idx: usize, pre: usize, indent: usize) -> bool {
    const KW: &str = "if|else|for|while|switch|catch|try|do|with|return|throw|new|yield|await|typeof|delete|case|default|match|loop|unsafe|move|where|goto|sizeof|use|import|from|package|let|const|var|mut|break|continue|assert";
    let t = scan_slice(lines[idx]).trim();
    if pre > 1 || indent > 12 || t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with(['*', '#']) { return false; }
    let Some((head, _)) = t.split_once('(') else { return false };
    let head = head.trim();
    if head.is_empty() || head.bytes().any(|b| b"=;.,!?+-/|\"'`{}".contains(&b)) { return false; }
    let first = head.split_whitespace().next().unwrap_or("");
    let last = head.split_whitespace().last().unwrap_or("").trim_start_matches(['*', '&', '~']).split('<').next().unwrap_or("");
    if crate::notes::has_tok(KW, first) || last.is_empty() || crate::notes::has_tok(KW, last) || !last.bytes().all(|b| b.is_ascii_alphanumeric() || b"_$:#".contains(&b)) { return false; }
    let (mut pd, mut saw) = (0isize, false);
    for &line in &lines[idx..(idx + 10).min(lines.len())] {
        let b = &line.as_bytes()[..line.len().min(512)];
        for (i, &c) in b.iter().enumerate() {
            if c == b'/' && b.get(i + 1) == Some(&b'/') { break; }
            match c {
                b'(' => { pd += 1; saw = true; }
                b')' => { pd -= 1; if pd < 0 { return false; } }
                b';' if pd == 0 => return false,
                b'=' if pd == 0 && b.get(i + 1) == Some(&b'>') => return false,
                b'{' if pd == 0 && saw => return true,
                _ => {}
            }
        }
    }
    false
}
fn py_decorator_start(lines: &[&str], indents: &[usize], idx: usize) -> Option<usize> {
    let (ind, mut cur, mut best) = (indents[idx], idx, None);
    while cur > 0 && idx - cur < 10 {
        let (k, t) = (cur - 1, scan_slice(lines[cur - 1]).trim());
        if t.is_empty() { break; }
        if indents[k] == ind && t.starts_with('@') { (best, cur) = (Some(k), k); }
        else if indents[k] > ind || t.starts_with([')', ']']) { cur = k; }
        else { break; }
    }
    best
}
fn line_brace_counts(line: &str) -> (usize, usize) {
    let b = &line.as_bytes()[..line.len().min(512)];
    let hash_comment = b.iter().find(|&&c| !c.is_ascii_whitespace()) == Some(&b'#');
    let (mut i, mut open, mut close) = (0, 0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => break,
            b'#' if hash_comment => break,
            b'"' | b'\'' | b'`' => {
                let (q, mut j, mut closed) = (b[i], i + 1, false);
                while j < b.len() {
                    if b[j] == b'\\' { j += 2; } else if b[j] == q { j += 1; closed = true; break; } else { j += 1; }
                }
                i = if q == b'\'' && !closed { i + 1 } else { j };
            }
            b'{' => { open += 1; i += 1; }
            b'}' => { close += 1; i += 1; }
            _ => i += 1,
        }
    }
    (open, close)
}
fn py_sig_end(lines: &[&str], idx: usize) -> Option<usize> {
    let t = scan_slice(lines[idx]).trim();
    if !(t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class ")) { return None; }
    let mut depth = 0isize;
    for (off, &raw) in lines[idx..(idx + 12).min(lines.len())].iter().enumerate() {
        let line = scan_slice(raw);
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
fn scan_structural_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let n = lines.len();
    if n == 0 { return Vec::new(); }
    let indents: Vec<usize> = lines.iter()
        .map(|l| l.bytes().take(512).take_while(|&b| matches!(b, b' ' | b'\t')).map(|b| if b == b'\t' { 4 } else { 1 }).sum()).collect();
    let braces: Vec<(usize, usize)> = lines.iter().map(|l| line_brace_counts(l)).collect();
    let (mut brace_end, mut stack, mut pref) = (vec![n; n], Vec::<(usize, isize)>::new(), 0isize);
    for (j, &(bo, bc)) in braces.iter().enumerate() {
        stack.push((j, pref));
        pref += bo as isize - bc as isize;
        while stack.last().is_some_and(|&(_, base)| pref <= base) { brace_end[stack.pop().unwrap().0] = j + 1; }
    }
    let (mut out, mut depth) = (Vec::new(), 0usize);
    for idx in 0..n {
        let (trimmed, (op, cl), pre) = (scan_slice(lines[idx]).trim(), braces[idx], depth);
        if (is_symbol_decl(trimmed, indents[idx]) && pre <= 2) || is_brace_func_decl(lines, idx, pre, indents[idx]) {
            let py_end = py_sig_end(lines, idx);
            let dec = py_end.and_then(|_| py_decorator_start(lines, &indents, idx));
            let start = dec.unwrap_or(idx) + 1;
            let end = if let Some(sig) = py_end {
                let mut last = sig + 1;
                for j in (sig + 1)..n {
                    let tj = scan_slice(lines[j]).trim();
                    if tj.is_empty() || (indents[j] <= indents[idx] && tj.starts_with('#')) { continue; }
                    if indents[j] <= indents[idx] { break; }
                    last = j + 1;
                }
                last
            } else if let Some(oj) = (idx..(idx + 10).min(n)).take_while(|&j| j == idx || !scan_slice(lines[j - 1]).trim_end().ends_with(';')).find(|&j| braces[j].0 > 0) {
                brace_end[oj]
            } else { start };
            let sym_d = py_end.map_or(pre, |_| indents[idx] / 4).min(2);
            let header = match dec {
                Some(d) => truncate(&format!("{} {trimmed}", scan_slice(lines[d]).trim().split('(').next().unwrap_or("")), 140),
                None => truncate(trimmed, 140),
            };
            out.push(SymbolSpan { start, end, depth: sym_d, header });
        }
        depth = depth.saturating_add(op).saturating_sub(cl);
    }
    out
}
fn build_outline_section(symbols: &[SymbolSpan], head_lines: usize, total: usize, budget: usize) -> Option<String> {
    let tail: Vec<&SymbolSpan> = symbols.iter().filter(|s| s.start > head_lines).collect();
    if tail.is_empty() { return None; }
    let header = format!("--- outline (lines {}-{total}) ---\n", head_lines + 1);
    let footer = format!("[lines {}..{total} outlined; pass ranges:[[s,e]] or offset/limit for bodies]\n", head_lines + 1);
    let last_line = tail.last().map_or(total, |s| s.end.max(s.start));
    let reserve = format!("(+{} more symbols through line {last_line})\n", tail.len()).len();
    let cap = OUTLINE_MAX_BYTES.min(budget.saturating_sub(header.len() + footer.len())).saturating_sub(reserve);
    let (mut entries, mut shown) = (String::new(), 0usize);
    for sym in tail.iter().take(OUTLINE_MAX_ENTRIES) {
        let end = if sym.end > sym.start { format!("-{}", sym.end) } else { Default::default() };
        let ent = format!("{}[L{}{end}] {}\n", "  ".repeat(sym.depth), sym.start, sym.header);
        if entries.len() + ent.len() > cap { break; }
        entries.push_str(&ent);
        shown += 1;
    }
    if entries.is_empty() { return None; }
    if shown < tail.len() { let _ = writeln!(entries, "(+{} more symbols through line {last_line})", tail.len() - shown); }
    Some(format!("{header}{entries}{footer}"))
}
struct StreamedRanges { total: usize, output: String, cut_at: Option<usize>, shown_spans: Vec<(usize, usize)> }
fn stream_ranges(
    file: fs::File, raw_ranges: &[(usize, usize)], max_bytes: usize, max_lines: usize, with_hdr: bool, cancel: &CancelToken,
) -> io::Result<StreamedRanges> {
    let mut merged = Vec::new();
    for &(s, e) in raw_ranges { merge_interval(&mut merged, s.max(1), e.max(1)); }
    let (mut reader, mut kept) = (io::BufReader::with_capacity(64 * 1024, Cancellable { file, cancel }), Vec::new());
    let (mut out, mut buf, mut spans) = (String::new(), String::new(), Vec::new());
    let (mut n, mut emitted, mut cut_at) = (0usize, 0usize, None);
    for &(rs, re) in &merged {
        if cut_at.is_some() { break; }
        n += skip_newlines(&mut reader, rs.saturating_sub(n + 1))?;
        let (mut s, mut e) = (0usize, 0usize);
        while n < re {
            let Some(len) = next_line(&mut reader, &mut kept, MAX_LINE_CHARS)? else { break };
            n += 1;
            if emitted >= max_lines { cut_at = Some(n); break; }
            let (prev, pad) = (buf.len(), usize::from(with_hdr && buf.is_empty()) * 24);
            let line = match std::str::from_utf8(&kept) {
                Ok(l) => l,
                Err(e) if e.error_len().is_none() && len > kept.len() => std::str::from_utf8(&kept[..e.valid_up_to()]).unwrap_or_default(),
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            };
            push_numbered_line(&mut buf, n, " ", line, len, MAX_LINE_CHARS);
            if out.len() + pad + buf.len() > max_bytes { buf.truncate(prev); cut_at = Some(n); break; }
            if s == 0 { s = n; }
            (e, emitted) = (n, emitted + 1);
        }
        if !buf.is_empty() && s > 0 {
            if with_hdr { let _ = writeln!(out, "--- lines {s}-{e} ---"); }
            out.push_str(&buf);
            spans.push((s, e));
            buf.clear();
        }
        if n < re && cut_at.is_none() { return Ok(StreamedRanges { total: n, output: out, cut_at, shown_spans: spans }); }
    }
    n += skip_newlines(&mut reader, usize::MAX)?;
    Ok(StreamedRanges { total: n, output: out, cut_at, shown_spans: spans })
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
        let _ = writeln!(out, "… output limit reached at line {cut} (file has {total} lines; continue with offset={cut})");
    }
}
fn emit_in_memory_ranges(lines: &CachedLines, spans_in: &[(usize, usize)], max_bytes: usize, max_lines: usize, with_hdr: bool) -> (String, Vec<(usize, usize)>, Option<usize>) {
    let (mut out, mut spans, mut emitted, mut cut_at) = (String::new(), Vec::new(), 0usize, None);
    for &(s, e) in spans_in {
        let (mut blk, mut last, hdr_est) = (String::new(), 0usize, if with_hdr { format!("--- lines {s}-{e} ---\n").len() } else { 0 });
        for ln in s..=e {
            if emitted >= max_lines { cut_at = Some(ln); break; }
            let (prev, raw) = (blk.len(), lines.get(ln - 1));
            push_numbered_line(&mut blk, ln, " ", raw, raw.len(), MAX_LINE_CHARS);
            if out.len() + hdr_est + blk.len() > max_bytes { blk.truncate(prev); cut_at = Some(ln); break; }
            (last, emitted) = (ln, emitted + 1);
        }
        if last >= s {
            if with_hdr { let _ = writeln!(out, "--- lines {s}-{last} ---"); }
            out.push_str(&blk);
            spans.push((s, last));
        }
        if cut_at.is_some() { break; }
    }
    (out, spans, cut_at)
}
#[derive(Clone, Copy)]
struct ReadImageLimits { remaining_slots: usize, remaining_bytes: u64, max_dim: u32, max_area: u64 }
impl ReadImageLimits {
    const fn single() -> Self {
        Self { remaining_slots: MAX_IMAGES, remaining_bytes: IMAGE_BUDGET, max_dim: MAX_IMAGE_DIM, max_area: MAX_IMAGE_AREA }
    }
}
fn base64_decoded_len(data: &str) -> usize {
    (data.len() / 4 * 3).saturating_sub(data.bytes().rev().take_while(|&b| b == b'=').count())
}
fn levenshtein_bounded(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().take(64).collect(), b.chars().take(64).collect());
    let (m, n) = (a.len(), b.len());
    if m == 0 { return n; }
    if n == 0 { return m; }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut cur = vec![0usize; n + 1];
    for i in 1..=m {
        cur[0] = i;
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[n]
}
fn closest_siblings<'a>(missing: &str, entries: &'a [String]) -> Vec<&'a str> {
    let target = missing.to_ascii_lowercase();
    let t_stem = target.rsplit_once('.').map_or(target.as_str(), |(s, _)| s);
    let mut scored = Vec::new();
    for entry in entries {
        let cand = entry.trim_end_matches('/').to_ascii_lowercase();
        let c_stem = cand.rsplit_once('.').map_or(cand.as_str(), |(s, _)| s);
        let pfx = target.bytes().zip(cand.bytes()).take_while(|(a, b)| a == b).count();
        let contains = t_stem.len() >= 3 && (c_stem.contains(t_stem) || t_stem.contains(c_stem));
        let lev_full = levenshtein_bounded(&target, &cand);
        let lev_stem = levenshtein_bounded(t_stem, c_stem);
        let max_full = (target.len().max(cand.len()) / 3).max(2);
        let max_stem = if t_stem.len() <= 2 { 1 } else { (t_stem.len().max(c_stem.len()) / 2).max(1) };
        let good_pfx = pfx >= 3 && pfx * 2 >= t_stem.len().min(c_stem.len()).max(1);
        if contains || good_pfx || (lev_full <= max_full && lev_stem <= max_stem) {
            scored.push((std::cmp::Reverse(contains), lev_stem, lev_full, std::cmp::Reverse(pfx), entry.as_str()));
        }
    }
    scored.sort_unstable();
    scored.into_iter().take(3).map(|x| x.4).collect()
}
fn enoent_sibling_hint(root: &Path, path: &Path) -> String {
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let temps = scoped_temp_roots();
    let dir = std::iter::once(&root_canon).chain(&temps).find(|r| path.starts_with(r)).and_then(|b| {
        std::iter::successors(path.parent(), |p| p.parent()).take_while(|p| p.starts_with(b)).find(|p| p.is_dir())
    });
    let Some(dir) = dir else { return String::new() };
    let Ok((entries, trunc)) = sorted_dir_entries(dir, Some(512)) else { return String::new() };
    if entries.is_empty() { return String::new(); }
    let dym = if path.parent() == Some(dir) {
        path.file_name().and_then(OsStr::to_str).map(|missing| closest_siblings(missing, &entries))
            .filter(|s| !s.is_empty())
            .map(|s| format!("\ndid you mean: {}?", s.join(", ")))
            .unwrap_or_default()
    } else { String::new() };
    let label = (dir == root_canon).then(|| "./".into())
        .or_else(|| dir.strip_prefix(&root_canon).ok().map(|r| format!("{}/", r.display())))
        .unwrap_or_else(|| format!("{}/", dir.display().to_string().trim_end_matches('/')));
    let more = if entries.len() > 20 || trunc { format!(", … (+{}{} more)", entries.len().saturating_sub(20), if trunc { "+" } else { "" }) } else { Default::default() };
    format!("{dym}\nNearby entries in {label}: {}{more}", entries[..entries.len().min(20)].join(", "))
}
#[cfg(test)]
pub(crate) fn read_file_for_test(root: &Path, args: &Value, caps: OutputCaps, cancel: &CancelToken) -> ToolOutcome {
    read_file(root, args, caps, cancel)
}
fn read_file(root: &Path, args: &Value, caps: OutputCaps, cancel: &CancelToken) -> ToolOutcome {
    let entries = match parse_read_file_entries(args) { Ok(e) => e, Err(e) => return ToolOutcome::err(e) };
    if entries.len() == 1 {
        return read_single_file(root, &entries[0], caps, caps.read_bytes(), ReadImageLimits::single(), cancel)
            .unwrap_or_else(ToolOutcome::err);
    }
    read_file_batch(root, &entries, None, caps, cancel)
}
fn render_batch_entries(
    entries: &[Value], pre_stubs: Option<&[Option<String>]>, caps: OutputCaps, img_dims: (u32, u64),
    cancel: &CancelToken, mut render_one: impl FnMut(usize, &Value, usize, usize, ReadImageLimits) -> Option<ToolOutcome>,
) -> Option<ToolOutcome> {
    let (batch_cap, single) = (caps.batch_read_bytes(), caps.read_bytes());
    let mut rem = (0..entries.len()).filter(|&i| pre_stubs.and_then(|s| s.get(i)?.as_deref()).is_none()).count();
    let mut stub_res: usize = pre_stubs.map_or(0, |s| s.iter().flatten().map(|x| x.len() + 24).sum());
    let per_cap = if rem == 1 { single } else { single.min(MAX_BATCH_FILE_READ_BYTES) };
    let (mut out, mut any_ok, mut images, mut img_b, mut snaps) = (String::new(), false, Vec::new(), 0u64, Vec::with_capacity(entries.len()));
    for (idx, entry) in entries.iter().enumerate() {
        if cancel.is_cancelled() { return None; }
        let (rel, sep) = (file_path_arg(entry).unwrap_or("?"), if out.is_empty() { "" } else { "\n" });
        let hdr = format!("=== {rel} ===\n");
        if let Some(stub) = pre_stubs.and_then(|s| s.get(idx)?.as_deref()) {
            stub_res = stub_res.saturating_sub(stub.len() + 24);
            let _ = writeln!(out, "{sep}{hdr}{stub}");
            any_ok = true;
            continue;
        }
        let avail = batch_cap.saturating_sub(out.len() + sep.len() + stub_res);
        if avail <= hdr.len() + 32 {
            let skip: Vec<&str> = entries[idx..].iter().map(|e| file_path_arg(e).unwrap_or("?")).collect();
            let _ = writeln!(out, "{sep}… batch output limit ({batch_cap} bytes) reached; {} remaining file(s) not read: {}", skip.len(), skip.join(", "));
            break;
        }
        let max_e = avail - hdr.len();
        let sh = (avail / rem.max(1)).saturating_sub(hdr.len()).clamp(128.min(max_e), max_e).min(per_cap);
        rem = rem.saturating_sub(1);
        let lim = ReadImageLimits { remaining_slots: MAX_IMAGES - images.len(), remaining_bytes: IMAGE_BUDGET - img_b, max_dim: img_dims.0, max_area: img_dims.1 };
        let sub = render_one(idx, entry, max_e, sh, lim)?;
        let _ = write!(out, "{sep}{hdr}");
        if !sub.ok { let _ = writeln!(out, "[error: {}]", sub.output); continue; }
        any_ok = true;
        let s0 = out.len();
        out.push_str(&sub.output);
        if !out.ends_with('\n') { out.push('\n'); }
        let s1 = out.len();
        snaps.extend(sub.read_snapshots.into_iter().map(|mut s| { s.batch_span = Some((s0, s1)); s }));
        for img in sub.images {
            let raw = base64_decoded_len(&img.data) as u64;
            if images.len() < MAX_IMAGES && img_b + raw <= IMAGE_BUDGET { img_b += raw; images.push(img); }
        }
    }
    Some(ToolOutcome { ok: any_ok, output: out, images, read_snapshots: snaps, ..Default::default() })
}
fn read_file_batch(
    root: &Path, entries: &[Value], pre_stubs: Option<&[Option<String>]>, caps: OutputCaps, cancel: &CancelToken,
) -> ToolOutcome {
    let n_img = if caps.images {
        entries.iter().filter(|e| {
            file_path_arg(e).and_then(|r| resolve_read_path(root, r).ok()).and_then(|p| open_regular(&p).ok())
                .is_some_and(|(mut f, _)| { let mut h = [0u8; 12]; f.read_exact(&mut h).is_ok() && image_mime(&h).is_some() })
        }).count()
    } else { 0 };
    let img_dims = if n_img >= BATCH_IMAGE_THRESHOLD { (BATCH_IMAGE_DIM, BATCH_IMAGE_AREA) } else { (MAX_IMAGE_DIM, MAX_IMAGE_AREA) };
    render_batch_entries(entries, pre_stubs, caps, img_dims, cancel, |_, entry, _, sh, lim| {
        Some(read_single_file(root, entry, caps, sh, lim, cancel).unwrap_or_else(ToolOutcome::err))
    }).unwrap_or_else(|| ToolOutcome::err("tool cancelled by user"))
}
fn read_bytes_bounded(file: &mut fs::File, len_hint: u64, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(len_hint.min(limit) as usize + 1);
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(buf)
}
fn render_image_read_outcome(
    rel: &str, mime: &str, file_len: u64, bytes: Vec<u8>, img_lim: ReadImageLimits,
) -> Result<ToolOutcome, String> {
    let blim = || ToolOutcome::ok(format!("{rel}: {mime}, {file_len} bytes [not shown: batch image limit]"));
    if img_lim.remaining_slots == 0 { return Ok(blim()); }
    let mut orig = None;
    match prepare_single_image_bytes(rel, bytes, &mut orig, img_lim.remaining_bytes, img_lim.max_dim, img_lim.max_area) {
        Ok(i) => {
            let from = orig.map_or_else(String::new, |(w, h)| format!(" (resized from {w}x{h})"));
            let out = format!("{rel}: {}, {}x{}{from}, {} bytes, shown to you as an image", i.mime, i.width, i.height, base64_decoded_len(&i.data));
            Ok(ToolOutcome { ok: true, output: out, images: vec![i], ..Default::default() })
        }
        Err(raw) => {
            if img_lim.remaining_bytes < IMAGE_BUDGET && raw.contains("over the 5 MiB of images") { return Ok(blim()); }
            if let Some(why) = raw.rsplit_once("not shown: ").and_then(|(_, r)| r.strip_suffix(']')).filter(|r| r.starts_with("corrupt or truncated ")) {
                return Ok(ToolOutcome::ok(format!("{rel}: {mime}, {file_len} bytes ({why}; not attached as image)")));
            }
            Err(raw)
        }
    }
}
fn parse_read_window(args: &Value, caps: OutputCaps) -> (usize, usize, usize, bool, Option<usize>) {
    let (offset, limit) = (arg(args, "offset", Value::as_u64), arg(args, "limit", Value::as_u64).filter(|&l| l > 0));
    let last_lines = arg(args, "last_lines", Value::as_u64).filter(|&l| l > 0).map(|l| l.min(MAX_READ_LINES as u64) as usize);
    let off = last_lines.map_or(offset.unwrap_or(1).max(1) as usize, |_| usize::MAX);
    let lim = last_lines.unwrap_or_else(|| read_line_limit(args, caps.default_read_lines()));
    let tail = last_lines.unwrap_or_else(|| limit.map_or(EOF_CLAMP_TAIL_LINES, |_| lim));
    (off, lim, tail, offset.is_some() || limit.is_some() || last_lines.is_some(), last_lines)
}
fn finish_read_window(off: usize, lim: usize, mut out: String, cut_at: Option<usize>, rel: &str, total: usize) -> ToolOutcome {
    if off > total && total > 0 { return ToolOutcome::err(format!("offset {off} is past the end of {rel} ({total} lines); retry with a smaller offset")); }
    let end = (off - 1).saturating_add(lim);
    if cut_at.is_some() { push_output_limit_trailer(&mut out, cut_at, total); }
    else if total > end { let _ = writeln!(out, "… {} more lines (file has {total} lines; continue with offset={})", total - end, end + 1); }
    else if off > 1 && total > 0 { let _ = writeln!(out, "… end of file (showing lines {off}..{total} of {total})"); }
    ToolOutcome::ok(if out.is_empty() { "(empty file)".into() } else { out })
}
#[allow(clippy::too_many_arguments)]
fn render_in_memory_read(
    path: PathBuf, rel: &str, text: String, st: Option<StatStamp>, args: &Value, ranges: Option<&[(usize, usize)]>,
    caps: OutputCaps, max_bytes: usize,
) -> ToolOutcome {
    let file_bytes = text.len();
    let stamp = (file_bytes as u64 <= MAX_FILE_BYTES).then(|| sha256_bytes(text.as_bytes()));
    if let Some(s) = stamp { cache_stat(&path, st, s); }
    let (lines, total) = CachedLines::from_owned(text, false);
    if total == 0 {
        let mut out = ToolOutcome::ok("(empty file)".into());
        if let Some(s) = stamp {
            out.read_snapshots.push(if ranges.is_some() {
                ReadSnapshot::ranged(path, s, Default::default(), Vec::new(), 0, file_bytes, false)
            } else {
                let (off, lim, _, asked, _) = parse_read_window(args, caps);
                ReadSnapshot { path, stamp: s, file_bytes, reached_eof: true, is_explicit_window: asked, req_window: Some((off, lim)), ..Default::default() }
            });
        }
        return out;
    }
    let full_b = max_bytes >= caps.read_bytes();
    let (mut outcome, mut spans, eof_req, rem_src, mut snap) = if let Some(raw_ranges) = ranges {
        let mut merged = normalize_read_ranges(raw_ranges, total);
        let eof_req = merged.is_empty().then(|| {
            merged.push((eof_clamp_tail_start(total, EOF_CLAMP_TAIL_LINES), total));
            raw_ranges.iter().map(|&(s, _)| s).min().unwrap_or(1)
        });
        let (mut out, spans, cut_at) = emit_in_memory_ranges(&lines, &merged, max_bytes, MAX_READ_LINES, true);
        push_output_limit_trailer(&mut out, cut_at, total);
        let snap = stamp.map(|s| ReadSnapshot::ranged(path, s, lines.clone().into_cached(), spans.clone(), total, file_bytes, cut_at.is_some()));
        let rem = cut_at.is_some().then_some((merged, MAX_READ_LINES, true));
        (ToolOutcome::ok(out), spans, eof_req, rem, snap)
    } else {
        let (mut off, mut lim, tail_l, asked, last_lines) = parse_read_window(args, caps);
        let eof_req = if let Some(ll) = last_lines { (off, lim) = (eof_clamp_tail_start(total, ll), ll); None }
        else { (off > total).then(|| { let req = off; (off, lim) = (eof_clamp_tail_start(total, tail_l), tail_l); req }) };
        let (ol, ob) = caps.outline_limits(max_bytes);
        let can_ol = !asked && total > ol && file_bytes > ob;
        let syms = if can_ol { scan_structural_symbols(&lines.str_refs()) } else { Vec::new() };
        let use_ol = can_ol && syms.iter().any(|s| s.start > OUTLINE_HEAD_LINES);
        let (hc, el) = if use_ol { (max_bytes.saturating_sub(OUTLINE_MAX_BYTES.min(max_bytes / 3)), OUTLINE_HEAD_LINES) } else { (max_bytes, lim) };
        let mut end_b = (off - 1).saturating_add(el).min(total);
        let (mut out, mut spans, mut cut_at) = emit_in_memory_ranges(&lines, &[(off, end_b)], hc, el, false);
        let otail = (use_ol && spans.last().is_some_and(|&(_, e)| e >= off))
            .then(|| build_outline_section(&syms, spans.last().unwrap().1, total, max_bytes.saturating_sub(out.len()))).flatten();
        let outlined = otail.is_some();
        if use_ol && !outlined {
            end_b = (off - 1).saturating_add(lim).min(total);
            (out, spans, cut_at) = emit_in_memory_ranges(&lines, &[(off, end_b)], max_bytes, lim, false);
        }
        let capped = !outlined && cut_at.is_some();
        let lcap = asked && !outlined && !capped && total > end_b && arg(args, "limit", Value::as_u64).is_none_or(|l| l == 0 || l as usize > MAX_READ_LINES);
        let snap = stamp.map(|stamp| ReadSnapshot {
            path, stamp, lines: lines.clone().into_cached(), shown_spans: spans.clone(), total_lines: total,
            file_bytes, reached_eof: !capped && !outlined && total <= end_b, byte_capped: capped && full_b,
            outlined_unranged: outlined, outlined_full: outlined && full_b, is_explicit_window: asked,
            req_window: (!outlined).then_some((off, lim)), ..Default::default()
        });
        let outcome = match otail {
            Some(t) => { out.push_str(&t); ToolOutcome::ok(out) }
            None => finish_read_window(off, lim, out, cut_at, rel, total),
        };
        let rem = (asked && (capped || lcap)).then(|| (vec![(off, end_b)], lim, false));
        (outcome, spans, eof_req, rem, snap)
    };
    if outcome.ok {
        let after = spans.last().map_or(0, |&(_, e)| e);
        if let Some((re_sp, re_lim, hdr)) = rem_src.filter(|_| after < total && max_bytes >= 128) {
            let (rem_cap, syms) = (1_536.min(max_bytes / 2), scan_structural_symbols(&lines.str_refs()));
            let eof_r = eof_req.map_or(0, |r| eof_clamp_header(r, total, Some((total, total))).len());
            if let Some(sec) = build_outline_section(&syms, after, total, rem_cap) {
                if outcome.output.len() + sec.len() + eof_r <= max_bytes {
                    outcome.output.push_str(&sec);
                } else {
                    let cap = max_bytes.saturating_sub(rem_cap + eof_r + 96);
                    let (mut o2, sp2, c2) = emit_in_memory_ranges(&lines, &re_sp, cap, re_lim, hdr);
                    push_output_limit_trailer(&mut o2, c2, total);
                    let bud = max_bytes.saturating_sub(o2.len() + eof_r).min(rem_cap);
                    if let Some(s2) = sp2.last().filter(|&&(_, a)| a < total).and_then(|&(_, a)| build_outline_section(&syms, a, total, bud)) {
                        o2.push_str(&s2);
                        (outcome.output, spans) = (o2, sp2);
                        if let Some(s) = &mut snap { (s.shown_spans, s.reached_eof, s.byte_capped) = (spans.clone(), false, c2.is_some() && (hdr || full_b)); }
                    }
                }
            }
        }
        if let Some(req) = eof_req { outcome.output = format!("{}{}", eof_clamp_header(req, total, spans.first().copied()), outcome.output); }
        outcome.read_snapshots.extend(snap);
    }
    outcome
}
fn read_single_file(
    root: &Path, args: &Value, caps: OutputCaps, max_bytes: usize, img_lim: ReadImageLimits, cancel: &CancelToken,
) -> Result<ToolOutcome, String> {
    let rel = file_path_arg(args).ok_or("missing required argument: path")?;
    let ranges = parse_read_ranges(args)?;
    let path = resolve_read_path(root, rel)?;
    let read_err = |e: io::Error| match e.kind() {
        io::ErrorKind::InvalidData => format!("{rel} is not a UTF-8 text file"),
        _ => format!("cannot read {rel}: {e}"),
    };
    let (mut file, meta) = open_regular(&path).map_err(|e| match e {
        NotRegular::Directory => format!("{rel} is a directory; use list_dir to see its entries"),
        NotRegular::Io(e) if e.kind() == io::ErrorKind::NotFound => format!("{}{}", NotRegular::Io(e).message(rel), enoent_sibling_hint(root, &path)),
        other => other.message(rel),
    })?;
    let st0 = stat_stamp(&meta);
    if meta.len() <= MAX_FILE_BYTES {
        let raw = read_bytes_bounded(&mut file, meta.len(), MAX_FILE_BYTES).map_err(read_err)?;
        if caps.images && raw.len() >= 12 {
            if let Some(mime) = image_mime(&raw) {
                return render_image_read_outcome(rel, mime, raw.len() as u64, raw, img_lim);
            }
        }
        if raw.len() as u64 <= MAX_FILE_BYTES {
            let text = String::from_utf8(raw).map_err(|e| read_err(io::Error::new(io::ErrorKind::InvalidData, e)))?;
            let st = st0.filter(|b| file.metadata().ok().as_ref().and_then(stat_stamp) == Some(*b));
            return Ok(render_in_memory_read(path, rel, text, st, args, ranges.as_deref(), caps, max_bytes));
        }
        // File grew past MAX_FILE_BYTES while reading: rewind and fall through to streaming path.
        io::Seek::seek(&mut file, io::SeekFrom::Start(0)).map_err(read_err)?;
    } else if caps.images {
        let mut head = [0u8; 12];
        let sniffed = file.read_exact(&mut head).is_ok() && io::Seek::seek(&mut file, io::SeekFrom::Start(0)).is_ok();
        if let Some(mime) = sniffed.then(|| image_mime(&head)).flatten() {
            if meta.len() > MAX_IMAGE_FILE_BYTES {
                return Err(img_omitted(rel, meta.len(), "over the 25 MiB source limit for an image"));
            }
            let bytes = read_bytes_bounded(&mut file, meta.len(), MAX_IMAGE_FILE_BYTES).map_err(read_err)?;
            return render_image_read_outcome(rel, mime, meta.len(), bytes, img_lim);
        }
    }
    let stream_err = |e: io::Error| if cancel.is_cancelled() { "tool cancelled by user".into() } else { read_err(e) };
    let (with_hdr, req_ranges, mut eff_lim, tail_l, last_lines, mut eff_off) = if let Some(rr) = ranges {
        (true, rr, MAX_READ_LINES, EOF_CLAMP_TAIL_LINES, None, 0usize)
    } else {
        let (off, lim, tl, asked, ll) = parse_read_window(args, caps);
        if !asked { return Err(format!("file too large ({} bytes); read a range of lines with offset and limit", meta.len())); }
        (false, vec![(off, off.saturating_add(lim).saturating_sub(1))], lim, tl, ll, off)
    };
    let mut sr = stream_ranges(file, &req_ranges, max_bytes, eff_lim, with_hdr, cancel).map_err(stream_err)?;
    let mut clamped_req = None;
    if sr.total > 0 && sr.shown_spans.is_empty() && sr.cut_at.is_none() {
        let req = req_ranges.iter().map(|&(s, _)| s).min().unwrap_or(1);
        let start = eof_clamp_tail_start(sr.total, tail_l);
        if let Ok((f2, _)) = open_regular(&path) {
            sr = stream_ranges(f2, &[(start, sr.total)], max_bytes, tail_l, with_hdr, cancel).map_err(stream_err)?;
            (eff_off, eff_lim) = (start, tail_l);
            if last_lines.is_none() && sr.total > 0 && start <= sr.total { clamped_req = Some(req); }
        } else if with_hdr {
            return Err(format!("range start {req} is past the end of {rel} ({} lines); retry with smaller line numbers", sr.total));
        }
    }
    if sr.total == 0 { return Ok(ToolOutcome::ok("(empty file)".into())); }
    let mut outcome = if with_hdr {
        push_output_limit_trailer(&mut sr.output, sr.cut_at, sr.total);
        ToolOutcome::ok(sr.output)
    } else {
        finish_read_window(eff_off, eff_lim, sr.output, sr.cut_at, rel, sr.total)
    };
    if let Some(r) = clamped_req.filter(|_| outcome.ok) {
        outcome.output = format!("{}{}", eof_clamp_header(r, sr.total, sr.shown_spans.first().copied()), outcome.output);
    }
    Ok(outcome)
}
pub(crate) enum NotRegular { Directory, Special(&'static str), Io(io::Error) }
impl NotRegular {
    fn message(&self, rel: &str) -> String {
        match self {
            Self::Directory => format!("{rel} is a directory, not a regular file"),
            Self::Special(k) => format!("{rel} is a {k}, not a regular file"),
            Self::Io(e) => format!("cannot read {rel}: {e}"),
        }
    }
}
pub(crate) fn open_regular(path: &Path) -> Result<(fs::File, fs::Metadata), NotRegular> {
    if let Some(bad) = fs::metadata(path).ok().as_ref().and_then(not_regular) { return Err(bad); }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK);
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.kind() != io::ErrorKind::NotFound {
            if let Some(bad) = fs::metadata(path).ok().as_ref().and_then(not_regular) { return bad; }
        }
        NotRegular::Io(e)
    })?;
    let meta = file.metadata().map_err(NotRegular::Io)?;
    not_regular(&meta).map_or(Ok((file, meta)), Err)
}
fn not_regular(meta: &fs::Metadata) -> Option<NotRegular> {
    let k = meta.file_type();
    if k.is_file() { return None; }
    if k.is_dir() { return Some(NotRegular::Directory); }
    #[cfg(unix)]
    let name = {
        use std::os::unix::fs::FileTypeExt;
        match () {
            _ if k.is_fifo() => "named pipe",
            _ if k.is_socket() => "socket",
            _ if k.is_block_device() || k.is_char_device() => "device",
            _ => "special file",
        }
    };
    #[cfg(not(unix))]
    let name = "special file";
    Some(NotRegular::Special(name))
}
fn read_all_sized(file: &mut fs::File, len_hint: u64) -> io::Result<String> {
    let mut raw = Vec::with_capacity(usize::try_from(len_hint).unwrap_or(0).min(16 * 1024 * 1024) + 1);
    file.read_to_end(&mut raw)?;
    String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
fn write_regular(path: &Path, rel: &str, bytes: &[u8], create_mode: u32) -> Result<(), String> {
    let unchanged = |e: io::Error| format!("cannot write {rel}: {e}; {rel} is unchanged");
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return crate::sessions::replace_atomic_opts(path, bytes, create_mode, false, |_| Ok(()))
                .map_err(|e| format!("cannot write {rel}: {e}; {rel} was not created"));
        }
        Err(e) => return Err(fs::metadata(path).ok().as_ref().and_then(not_regular).map_or_else(|| unchanged(e), |k| k.message(rel))),
    };
    let meta = file.metadata().map_err(unchanged)?;
    if let Some(k) = not_regular(&meta) { return Err(k.message(rel)); }
    #[cfg(unix)]
    let other_links = std::os::unix::fs::MetadataExt::nlink(&meta) > 1;
    #[cfg(not(unix))]
    let other_links = false;
    if !other_links {
        let mut ready = false;
        let setup = |tmp: &fs::File| -> io::Result<()> {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let fresh = tmp.metadata()?;
                #[cfg(test)]
                CREATED_MODE.with(|c| c.set(Some(fresh.mode())));
                if (fresh.uid(), fresh.gid()) != (meta.uid(), meta.gid()) {
                    std::os::unix::fs::fchown(tmp, Some(meta.uid()), Some(meta.gid()))?;
                }
                take_acl(tmp, &file)?;
                fs::Permissions::from_mode(meta.mode() & 0o1777)
            };
            #[cfg(not(unix))]
            let mode = meta.permissions();
            tmp.set_permissions(mode)?;
            ready = true;
            Ok(())
        };
        match crate::sessions::replace_atomic_opts(path, bytes, 0o600, false, setup) {
            Ok(()) => return Ok(()),
            Err(_) if !ready => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy) => {}
            Err(e) => return Err(unchanged(e)),
        }
    }
    write_in_place(path, file, &meta, rel, bytes)
}
#[cfg(target_os = "linux")]
fn take_acl(tmp: &fs::File, target: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    const ACCESS: &std::ffi::CStr = c"system.posix_acl_access";
    let none = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP));
    match get_xattr(target, ACCESS) {
        Ok(acl) if unsafe { libc::fsetxattr(tmp.as_raw_fd(), ACCESS.as_ptr(), acl.as_ptr().cast(), acl.len(), 0) } == -1 => {
            Err(io::Error::last_os_error())
        }
        Ok(_) => Ok(()),
        Err(e) if none(&e) => {
            if unsafe { libc::fremovexattr(tmp.as_raw_fd(), ACCESS.as_ptr()) } == -1 {
                let err = io::Error::last_os_error();
                if !none(&err) { return Err(err); }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}
#[cfg(target_os = "linux")]
fn get_xattr(file: &fs::File, name: &std::ffi::CStr) -> io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let sz = usize::try_from(unsafe { libc::fgetxattr(fd, name.as_ptr(), std::ptr::null_mut(), 0) }).map_err(|_| io::Error::last_os_error())?;
    let mut val = vec![0u8; sz];
    let rd = usize::try_from(unsafe { libc::fgetxattr(fd, name.as_ptr(), val.as_mut_ptr().cast(), val.len()) }).map_err(|_| io::Error::last_os_error())?;
    val.truncate(rd);
    Ok(val)
}
#[cfg(target_vendor = "apple")]
fn take_acl(tmp: &fs::File, target: &fs::File) -> io::Result<()> {
    if has_acl(target)? || has_acl(tmp)? { return Err(io::Error::other("an access control list cannot be copied")); }
    Ok(())
}
#[cfg(target_vendor = "apple")]
fn has_acl(file: &fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut w = libc::attrlist { bitmapcount: libc::ATTR_BIT_MAP_COUNT, reserved: 0, commonattr: libc::ATTR_CMN_EXTENDED_SECURITY, volattr: 0, dirattr: 0, fileattr: 0, forkattr: 0 };
    let mut reply = [0u8; 256];
    if unsafe { libc::fgetattrlist(file.as_raw_fd(), (&raw mut w).cast(), reply.as_mut_ptr().cast(), reply.len(), 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let word = |at: usize| Some(u32::from_ne_bytes(reply.get(at..at + 4)?.try_into().ok()?));
    let count = word(4).and_then(|o| usize::try_from(o as i32).ok()).and_then(|o| word(4 + o + 36));
    match (word(8), count) {
        (Some(0), _) | (Some(_), Some(0 | u32::MAX)) => Ok(false),
        (Some(_), Some(_)) => Ok(true),
        _ => Err(io::Error::other("an access control list that does not fit")),
    }
}
#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn take_acl(_: &fs::File, _: &fs::File) -> io::Result<()> { Ok(()) }
#[cfg(all(test, unix))]
thread_local! { static CREATED_MODE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) }; }
fn write_in_place(path: &Path, mut file: fs::File, meta: &fs::Metadata, rel: &str, bytes: &[u8]) -> Result<(), String> {
    use io::{Seek, Write};
    let old = open_regular(path).ok().filter(|(_, s)| same_file(s, meta)).and_then(|(mut r, _)| {
        let mut buf = Vec::new();
        r.read_to_end(&mut buf).ok().map(|_| buf)
    });
    let Some(old) = old else {
        return Err(format!("cannot write {rel} in place: its contents could not be read to put back if the write failed; {rel} is unchanged"));
    };
    let overwrite = |f: &mut fs::File, bs: &[u8]| {
        #[expect(clippy::disallowed_methods, reason = "a failed write in place puts back the bytes read above")]
        f.set_len(0)?;
        f.rewind()?;
        f.write_all(bs)?;
        crate::sessions::sync(f, Path::new(rel))
    };
    let Err(e) = overwrite(&mut file, bytes) else { return Ok(()) };
    Err(match overwrite(&mut file, &old) {
        Ok(()) => format!("cannot write {rel}: {e}; its old contents were written back"),
        Err(again) => format!("cannot write {rel}: {e}, and writing its old contents back failed too ({again}), so it may be partly written"),
    })
}
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; (a.dev(), a.ino()) == (b.dev(), b.ino()) }
    #[cfg(not(unix))]
    { let _ = (a, b); true }
}
fn skip_newlines(reader: &mut impl io::BufRead, limit: usize) -> io::Result<usize> {
    let (mut n, mut partial) = (0usize, false);
    while n < limit {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() { return Ok(n + usize::from(partial)); }
        let used = if limit - n > chunk.len() {
            n += memchr::memchr_iter(b'\n', chunk).count();
            partial = *chunk.last().unwrap() != b'\n';
            chunk.len()
        } else {
            let stop = memchr::memchr_iter(b'\n', chunk).find(|_| { n += 1; n >= limit }).map(|p| p + 1);
            partial = stop.is_none() && *chunk.last().unwrap() != b'\n';
            stop.unwrap_or(chunk.len())
        };
        reader.consume(used);
    }
    Ok(n)
}
struct Cancellable<'a> { file: fs::File, cancel: &'a CancelToken }
impl io::Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() { return Err(io::Error::other("tool cancelled by user")); }
        self.file.read(buf)
    }
}
fn next_line(reader: &mut impl io::BufRead, kept: &mut Vec<u8>, keep: usize) -> io::Result<Option<usize>> {
    kept.clear();
    let (mut len, mut last) = (0, None);
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() { return Ok((len > 0).then_some(len)); }
        let nl = memchr::memchr(b'\n', chunk);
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
fn push_numbered_line(out: &mut String, n: usize, sep: &str, line: &str, len: usize, cap: usize) {
    if len > cap {
        let end = floor_char_boundary(line, cap);
        let _ = writeln!(out, "{n}{sep}{}… [line clipped; {} more bytes]", &line[..end], len - end);
    } else {
        let _ = writeln!(out, "{n}{sep}{line}");
    }
}
const DIFF_BUDGET: Duration = Duration::from_millis(200);
fn compact_diag(text: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<String> = text.lines().map(str::trim).filter(|l| !l.is_empty()).take(max_lines).map(|l| truncate(l, 160)).collect();
    (!lines.is_empty()).then(|| truncate(&lines.join(" | "), 300))
}
static DELIM_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let (mut k, common, ws) = (0, b"\n\"'()[]{}", b" \t\r\x0b\x0c");
    while k < common.len() { t[common[k] as usize] |= 1; k += 1; }
    k = 0;
    while k < ws.len() { t[ws[k] as usize] |= 64; k += 1; }
    t[b'/' as usize] |= 2; t[b'#' as usize] |= 4; t[b'r' as usize] |= 8; t[b'R' as usize] |= 16; t[b'`' as usize] |= 32;
    t
};
fn check_delimiter_balance(ext: &str, content: &str) -> Option<String> {
    let (py, rs, go) = (ext == "py", ext == "rs", ext == "go");
    let js = matches!(ext, "js" | "mjs" | "ts" | "tsx" | "jsx");
    let (jsx, cpp) = (matches!(ext, "tsx" | "jsx"), matches!(ext, "c" | "h" | "cpp" | "cc"));
    let mask = 1u8 | [2, 4][usize::from(py)] | (u8::from(rs) << 3) | (u8::from(cpp) << 4) | (u8::from(go || js) << 5);
    let (b, mut i, mut line, mut prev, mut stack) = (content.as_bytes(), 0usize, 1usize, b'\n', Vec::<(u8, usize)>::new());
    let skip_seq = |i: &mut usize, line: &mut usize, end: &[u8], esc: bool| {
        while *i < b.len() {
            let hit = if esc { memchr::memchr2(end[0], b'\\', &b[*i..]) } else { memchr::memchr(end[0], &b[*i..]) };
            let Some(off) = hit else { *line += memchr::memchr_iter(b'\n', &b[*i..]).count(); *i = b.len(); return; };
            *line += memchr::memchr_iter(b'\n', &b[*i..*i + off]).count();
            *i += off;
            if esc && b[*i] == b'\\' && *i + 1 < b.len() { *line += usize::from(b[*i + 1] == b'\n'); *i += 2; }
            else if b[*i..].starts_with(end) { *i += end.len(); return; }
            else { *line += usize::from(b[*i] == b'\n'); *i += 1; }
        }
    };
    while i < b.len() {
        while i < b.len() && (DELIM_LUT[b[i] as usize] & mask) == 0 {
            if js && (DELIM_LUT[b[i] as usize] & 64) == 0 { prev = b[i]; }
            i += 1;
        }
        if i >= b.len() { break; }
        let (c, r) = (b[i], &b[i..]);
        match c {
            b'\n' => { line += 1; prev = b'\n'; i += 1; }
            b'(' | b'[' | b'{' => { if !jsx || c == b'{' { stack.push((c, line)); } prev = c; i += 1; }
            b')' | b']' | b'}' => {
                if !jsx || c == b'}' {
                    let want = (*b"([{")[usize::from(c == b']') + 2 * usize::from(c == b'}')];
                    match stack.pop() {
                        Some((o, _)) if o == want => {}
                        Some((o, ol)) => {
                            let exp = [')', ']', '}'][usize::from(o == b'[') + 2 * usize::from(o == b'{')];
                            return Some(format!("unmatched '{}' at line {line} (expected '{exp}' for '{}' opened at line {ol})", c as char, o as char));
                        }
                        None => return Some(format!("unexpected '{}' at line {line}", c as char)),
                    }
                }
                prev = c; i += 1;
            }
            b'#' if py => i += memchr::memchr(b'\n', r).unwrap_or(r.len()),
            b'/' if !py && r.starts_with(b"//") => i += memchr::memchr(b'\n', r).unwrap_or(r.len()),
            b'/' if !py && r.starts_with(b"/*") => {
                let mut d = 1usize;
                i += 2;
                while i < b.len() && d > 0 {
                    if rs && b[i..].starts_with(b"/*") { d += 1; i += 2; }
                    else if b[i..].starts_with(b"*/") { d -= 1; i += 2; }
                    else { line += usize::from(b[i] == b'\n'); i += 1; }
                }
            }
            b'/' if js && b"=([,:;!&|?{}\n".contains(&prev) => {
                let (mut j, mut cls) = (i + 1, false);
                while j < b.len() && b[j] != b'\n' {
                    if b[j] == b'\\' { j += 2; continue; }
                    if b[j] == b'[' { cls = true; } else if b[j] == b']' { cls = false; }
                    else if b[j] == b'/' && !cls { i = j + 1; prev = b'/'; break; }
                    j += 1;
                }
                if i <= j { prev = c; i += 1; }
            }
            b'r' if rs && matches!(r.get(1), Some(b'"' | b'#')) && (i == 0 || !b[i - 1].is_ascii_alphanumeric() || matches!(b[i - 1], b'b' | b'c')) => {
                let h = r[1..].iter().take_while(|&&x| x == b'#').count();
                if r.get(1 + h) == Some(&b'"') {
                    let mut end = vec![b'"'];
                    end.resize(1 + h, b'#');
                    i += 2 + h;
                    skip_seq(&mut i, &mut line, &end, false);
                    prev = b'"';
                } else { i += 1; }
            }
            b'R' if cpp && r.starts_with(b"R\"") => {
                let d = r[2..].iter().take(17).take_while(|&&x| x != b'(' && x != b'\n').count();
                if d <= 16 && r.get(2 + d) == Some(&b'(') {
                    i += 3 + d;
                    skip_seq(&mut i, &mut line, &[b")", &r[2..2 + d], b"\""].concat(), false);
                    prev = b'"';
                } else { prev = c; i += 1; }
            }
            b'`' if go || js => {
                let mut tb = 0usize;
                i += 1;
                while i < b.len() {
                    if js && b[i] == b'\\' && i + 1 < b.len() { line += usize::from(b[i + 1] == b'\n'); i += 2; }
                    else if js && b[i..].starts_with(b"${") { tb += 1; i += 2; }
                    else if js && tb > 0 && matches!(b[i], b'{' | b'}') { tb = if b[i] == b'{' { tb + 1 } else { tb - 1 }; i += 1; }
                    else if tb == 0 && b[i] == b'`' { i += 1; break; }
                    else { line += usize::from(b[i] == b'\n'); i += 1; }
                }
                prev = b'`';
            }
            b'"' | b'\'' if py && r.starts_with(&[c, c, c]) => { i += 3; skip_seq(&mut i, &mut line, &[c, c, c], true); prev = c; }
            b'\'' if rs => {
                let mut j = i + 1;
                if b.get(j) == Some(&b'\\') {
                    j += 2;
                    while j < b.len() && !matches!(b[j], b'\'' | b'\n') && j - i <= 12 { j += 1; }
                } else if j < b.len() && b[j] != b'\n' {
                    j += content[j..].chars().next().map_or(1, char::len_utf8);
                }
                i = if b.get(j) == Some(&b'\'') { prev = b'\''; j + 1 } else { i + 1 };
            }
            b'\'' if cpp && i > 0 && b[i - 1].is_ascii_hexdigit() && r.get(1).is_some_and(u8::is_ascii_hexdigit) => i += 1,
            b'"' | b'\'' => {
                i += 1;
                loop {
                    let Some(off) = memchr::memchr3(c, b'\\', b'\n', &b[i..]) else { i = b.len(); break; };
                    i += off;
                    match b[i] { b'\\' => { i += 2; if i >= b.len() { break; } } b'\n' => break, _ => { i += 1; break; } }
                }
                prev = c;
            }
            _ => { if !c.is_ascii_whitespace() { prev = c; } i += 1; }
        }
    }
    stack.last().map(|&(o, ol)| format!("unclosed '{}' opened at line {ol}", o as char))
}
fn run_tier1_syntax_check(program: &Path, args: &[&OsStr]) -> Option<String> {
    run_tier1_syntax_check_opts(program, args, 3, 400)
}
fn run_tier1_syntax_check_opts(program: &Path, args: &[&OsStr], max_lines: usize, timeout_ms: u64) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().ok()?;
    let mut stderr = child.stderr.take()?;
    #[cfg(unix)]
    let fd = {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stderr);
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK); }
        }
        fd
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let max_buf = (max_lines * 512).max(4096);
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 1024]);
    let mut drain = |b: &mut Vec<u8>| {
        while b.len() < max_buf { match stderr.read(&mut tmp) { Ok(n) if n > 0 => b.extend_from_slice(&tmp[..n]), _ => break } }
    };
    let status = loop {
        drain(&mut buf);
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                };
                #[cfg(unix)]
                {
                    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    let ms = rem.as_millis().min(20) as libc::c_int;
                    unsafe { libc::poll(&raw mut pfd, 1, ms.max(1)); }
                }
                #[cfg(not(unix))]
                std::thread::sleep(rem.min(Duration::from_millis(5)));
            }
            Err(_) => { let _ = child.kill(); let _ = child.wait(); return None; }
        }
    };
    drain(&mut buf);
    (!status.success()).then(|| compact_diag(&String::from_utf8_lossy(&buf), max_lines)).flatten()
}
fn tier1_bin(i: usize, name: &str) -> Option<&'static PathBuf> {
    static BINS: [OnceLock<Option<PathBuf>>; 4] = [const { OnceLock::new() }; 4];
    BINS[i].get_or_init(|| std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())).as_ref()
}
fn clean_worker_syntax_diag(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some(after_mod) = s.find("in <module> ") {
        s = s[after_mod + "in <module> ".len()..].trim();
    }
    if let Some(at_frame) = s.find(" at new Script").or_else(|| s.find(" at Object.")).or_else(|| s.find(" at node:")) {
        let head = s[..at_frame].trim();
        if !head.is_empty() { s = head; }
    }
    compact_diag(s, 3)
}
fn warm_syntax_check(kind: crate::worker::WorkerKind, path: &Path) -> Option<Option<String>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let in_blocking = IN_BLOCKING_TOOL.with(std::cell::Cell::get);
    let is_mt = handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread;
    if !in_blocking && !is_mt { return None; }
    let has_bin = match kind {
        crate::worker::WorkerKind::Python => tier1_bin(0, "python3").is_some(),
        crate::worker::WorkerKind::Node => tier1_bin(2, "node").is_some(),
        _ => false,
    };
    if !has_bin { return Some(None); }
    let res = if in_blocking {
        handle.block_on(crate::worker::syntax_check(kind, path, ""))
    } else {
        tokio::task::block_in_place(|| handle.block_on(crate::worker::syntax_check(kind, path, "")))
    };
    match res {
        Ok(()) => Some(None),
        Err(e) if e.starts_with("failed to start worker ") || e.starts_with("timed out after ") || e.starts_with("worker ") => None,
        Err(e) => Some(clean_worker_syntax_diag(&e)),
    }
}
fn batch_py_tier1_checks(items: &[&Path]) -> HashMap<PathBuf, String> {
    let mut diags = HashMap::new();
    let mut warm_ok = !items.is_empty();
    for &p in items {
        match warm_syntax_check(crate::worker::WorkerKind::Python, p) {
            Some(Some(d)) => { diags.insert(p.to_path_buf(), d); }
            Some(None) => {}
            None => { warm_ok = false; break; }
        }
    }
    if warm_ok { return diags; }
    diags.clear();
    let Some(py) = tier1_bin(0, "python3") else { return diags };
    let script = OsStr::new("import sys\nrc=0\nfor p in sys.argv[1:]:\n try:\n  compile(open(p,'rb').read(), p, 'exec')\n except Exception as e:\n  sys.stderr.write(f'{p}\\t{type(e).__name__}: {e}\\n')\n  rc=1\nsys.exit(rc)\n");
    let mut args: Vec<&OsStr> = Vec::with_capacity(items.len() + 3);
    args.extend([OsStr::new("-S"), OsStr::new("-c"), script]);
    args.extend(items.iter().map(|p| p.as_os_str()));
    let ms = (400u64 + (items.len() as u64).saturating_mul(150)).min(2000);
    if let Some(err) = run_tier1_syntax_check_opts(py, &args, items.len().max(3), ms) {
        for part in err.split(" | ") {
            if let Some((p, msg)) = part.split_once('\t') {
                diags.entry(PathBuf::from(p)).or_insert_with(|| msg.to_string());
            }
        }
        if diags.is_empty() {
            if let Some(&first) = items.first() { diags.insert(first.to_path_buf(), err); }
        }
    }
    diags
}
fn post_edit_diagnostic(path: &Path, content: &str, skip_tier1: bool) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "json" => return serde_json::from_str::<serde::de::IgnoredAny>(content).err().and_then(|e| compact_diag(&format!("json: {e}"), 2)),
        "toml" => return toml::from_str::<toml::Value>(content).err().and_then(|e| compact_diag(&format!("toml: {e}"), 3)),
        "rs" | "go" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "cc" | "java" => {
            if let Some(err) = check_delimiter_balance(&ext, content) { return Some(err); }
        }
        _ => {}
    }
    if skip_tier1 { return None; }
    let (p, os) = (path.as_os_str(), OsStr::new);
    match ext.as_str() {
        "py" => warm_syntax_check(crate::worker::WorkerKind::Python, path).unwrap_or_else(|| {
            run_tier1_syntax_check(tier1_bin(0, "python3")?, &[os("-S"), os("-c"), os("import sys; compile(open(sys.argv[1],'rb').read(), sys.argv[1], 'exec')"), p])
        }),
        "go" => run_tier1_syntax_check(tier1_bin(1, "gofmt")?, &[os("-e"), p]),
        "js" | "mjs" => warm_syntax_check(crate::worker::WorkerKind::Node, path).unwrap_or_else(|| {
            run_tier1_syntax_check(tier1_bin(2, "node")?, &[os("--check"), p])
        }),
        "sh" | "bash" => run_tier1_syntax_check(tier1_bin(3, "bash")?, &[os("-n"), p]),
        _ => None,
    }
}
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}
fn common_suffix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count()
}
fn changed_file(verb: &str, root: &Path, p: &Path, old: &str, new: &str, t1: bool) -> ToolOutcome {
    let rel = rel_display(root, p);
    let deadline = Instant::now() + DIFF_BUDGET;
    let (ob, nb) = (old.as_bytes(), new.as_bytes());
    let pfx = common_prefix_len(ob, nb);
    let (old_mid, new_mid, skip) = if pfx == ob.len() && pfx == nb.len() { ("", "", 0) } else {
        let prev_nl = |n: usize| memchr::memrchr(b'\n', &ob[..n]).map_or(0, |i| i + 1);
        let mut s = prev_nl(pfx);
        for _ in 0..3 { s = prev_nl(s.saturating_sub(1)); }
        let (or, nr) = (&ob[s..], &nb[s..]);
        let sfx = common_suffix_len(or, nr);
        let tail = or.len() - sfx;
        let keep = memchr::memchr_iter(b'\n', &or[tail..]).nth(3).map_or(sfx, |i| i + 1);
        (&old[s..(s + tail + keep).min(old.len())], &new[s..(s + nr.len() - sfx + keep).min(new.len())], memchr::memchr_iter(b'\n', &ob[..s]).count())
    };
    let td = TextDiff::configure().deadline(deadline).diff_lines(old_mid, new_mid);
    let gave_up = Instant::now() > deadline;
    let (mut added, mut removed) = (0, 0);
    for op in td.ops().iter().filter(|o| o.tag() != DiffTag::Equal) {
        removed += op.old_range().len();
        added += op.new_range().len();
    }
    let anchor = if verb == "edited" && !gave_up { edit_anchor(&td, skip) } else { String::new() };
    let diff = if gave_up {
        format!("--- a/{rel}\n+++ b/{rel}\n(diff not shown: the change was too large to compare in time, so +{added} −{removed} may overcount)\n")
    } else {
        let raw = td.unified_diff().context_radius(3).header(&format!("a/{rel}"), &format!("b/{rel}")).to_string();
        if skip > 0 && !raw.is_empty() {
            let shift = |t: &str| {
                let (a, b) = t[1..].split_once(',').unwrap_or((&t[1..], ""));
                let n = a.parse::<usize>().map_or(0, |n| n + skip);
                if b.is_empty() { format!("{}{n}", &t[..1]) } else { format!("{}{n},{b}", &t[..1]) }
            };
            let mut out = String::with_capacity(raw.len() + 32);
            for line in raw.split_inclusive('\n') {
                let mut it = line.strip_prefix("@@ ").into_iter().flat_map(str::split_whitespace);
                if let (Some(a), Some(b), Some("@@")) = (it.next(), it.next(), it.next()) {
                    let _ = writeln!(out, "@@ {} {} @@", shift(a), shift(b));
                } else { out.push_str(line); }
            }
            out
        } else { raw }
    };
    let mut summary = format!("{verb} {rel} (+{added} −{removed}){anchor}");
    if gave_up { summary.push_str(" · counts are an upper bound"); }
    if let Some(diag) = post_edit_diagnostic(p, new, !t1) { let _ = write!(summary, "\n[diag: {diag}]"); }
    ToolOutcome { ok: true, output: summary, diff: Some(DiffInfo { path: rel, diff: truncate(&diff, 40_000), added, removed }), ..Default::default() }
}
fn edit_anchor(diff: &TextDiff<'_, '_, '_, str>, line_offset: usize) -> String {
    let (mut ranges, mut ws, new) = (Vec::<(usize, usize)>::new(), false, diff.new_slices());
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
fn create_mode_for(root: &Path, path: &Path, skip: bool) -> u32 {
    if skip { return 0o666; }
    let rc = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let rel = rel_display(&rc, path);
    let rel = rel.strip_prefix("./").unwrap_or(&rel);
    let in_dir = rel.starts_with(".openmax/tools/") || rel.starts_with(".openmax/hooks/");
    let manifest = path.extension().and_then(OsStr::to_str).is_some_and(|e| "toml|json|md|yaml|yml".split('|').any(|x| e.eq_ignore_ascii_case(x)));
    if in_dir && !manifest { 0o777 } else { 0o666 }
}
#[cfg(test)]
fn write_file(root: &Path, args: &Value) -> ToolOutcome { write_file_with_policy(root, args, false) }
fn write_file_with_policy(root: &Path, args: &Value, allow_outside_root: bool) -> ToolOutcome {
    let inner = || -> Result<ToolOutcome, String> {
        let rel = file_path_arg(args).ok_or("missing required argument: path")?;
        let content = args["content"].as_str().ok_or("missing required argument: content")?;
        let path = resolve_write_path(root, rel, true, allow_outside_root)?;
        let (existed, old) = match open_regular(&path) {
            Ok((mut f, m)) => (true, read_all_sized(&mut f, m.len()).unwrap_or_default()),
            Err(NotRegular::Io(e)) if e.kind() == io::ErrorKind::NotFound => (false, String::new()),
            Err(e) => return Err(e.message(rel)),
        };
        if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("cannot create directories: {e}"))?; }
        write_regular(&path, rel, content.as_bytes(), create_mode_for(root, &path, existed))?;
        let mut outcome = changed_file("wrote", root, &path, &old, content, verify_command(args).is_none());
        outcome.read_snapshots.extend(make_mutation_snapshot(path, content.to_string(), true, None, None));
        Ok(outcome)
    };
    inner().unwrap_or_else(ToolOutcome::err)
}
fn hint_text(line: &str) -> &str {
    let line = line.trim();
    &line[..floor_char_boundary(line, MAX_LINE_CHARS)]
}
fn bp_lcs_128(pm: &[u128; 128], hay: &[u8], lo: usize, hi: usize) -> usize {
    let mask = (!0u128).checked_shl(lo as u32).unwrap_or(0) & (!0u128).checked_shr((128 - hi) as u32).unwrap_or(0);
    let mut s = mask;
    for &c in hay { let u = s & pm[(c & 127) as usize]; s = s.wrapping_add(u) | (s ^ u); }
    (hi - lo) - (s & mask).count_ones() as usize
}
fn line_similarity_opt(a: &str, b: &str, ascii: bool, min_score: f64, pm: Option<&[u128; 128]>) -> f64 {
    if a.is_empty() && b.is_empty() { return 1.0; }
    let (ac, bc) = if ascii { (a.len(), b.len()) } else { (char_len_fast(a), char_len_fast(b)) };
    let total = ac + bc;
    if total == 0 { return 0.0; }
    if a == b { return 1.0; }
    let pfx_b = common_prefix_len(a.as_bytes(), b.as_bytes());
    let pfx = if ascii { pfx_b } else { floor_char_boundary(a, pfx_b).min(floor_char_boundary(b, pfx_b)) };
    let (ar, br) = (&a[pfx..], &b[pfx..]);
    let sfx_b = common_suffix_len(ar.as_bytes(), br.as_bytes());
    let (a_end, b_end) = if ascii { (ar.len() - sfx_b, br.len() - sfx_b) } else { (ceil_char_boundary(ar, ar.len() - sfx_b), ceil_char_boundary(br, br.len() - sfx_b)) };
    let (am, bm) = (&ar[..a_end], &br[..b_end]);
    let outer_eq = if ascii { pfx + sfx_b } else { char_len_fast(&a[..pfx]) + char_len_fast(&ar[a_end..]) };
    let max_mid = if ascii { am.len().min(bm.len()) } else { char_len_fast(am).min(char_len_fast(bm)) };
    if (2 * (outer_eq + max_mid)) as f64 <= min_score * total as f64 { return 0.0; }
    let mid_eq = if am.is_empty() || bm.is_empty() { 0 }
    else if let Some(pm) = pm { bp_lcs_128(pm, am.as_bytes(), pfx, pfx + b_end) }
    else if ascii && am.len().min(bm.len()) <= 128 {
        let (s, l) = if am.len() <= bm.len() { (am.as_bytes(), bm.as_bytes()) } else { (bm.as_bytes(), am.as_bytes()) };
        let mut p = [0u128; 128];
        for (i, &c) in s.iter().enumerate() { p[(c & 127) as usize] |= 1u128 << i; }
        bp_lcs_128(&p, l, 0, s.len())
    } else { TextDiff::from_chars(am, bm).iter_all_changes().filter(|c| c.tag() == ChangeTag::Equal).map(|c| char_len_fast(c.value())).sum() };
    2.0 * (outer_eq + mid_eq) as f64 / total as f64
}
#[cfg(test)]
fn line_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (hint_text(a), hint_text(b));
    line_similarity_opt(a, b, a.is_ascii() && b.is_ascii(), 0.0, None)
}
fn byte_counts(text: &str) -> [u16; 256] {
    let mut c = [0u16; 256];
    for b in text.bytes() { c[usize::from(b)] = c[usize::from(b)].saturating_add(1); }
    c
}
fn char_len_fast(s: &str) -> usize { if s.is_ascii() { s.len() } else { s.chars().count() } }
#[cfg(test)]
fn similarity_ceiling(text: &str, key: &str, key_bytes: &[u16; 256]) -> f64 {
    let (mut left, mut shared) = (*key_bytes, 0usize);
    for b in text.bytes().map(usize::from) { if left[b] > 0 { left[b] -= 1; shared += 1; } }
    let total = char_len_fast(text) + char_len_fast(key);
    if total == 0 { 1.0 } else { 2.0 * shared as f64 / total as f64 }
}
fn scan_closest_line(content: &str, needle: &str, deadline: Instant, cancel: &CancelToken) -> (usize, f64, Option<usize>) {
    let key = hint_text(needle);
    let ascii = content.is_ascii() && key.is_ascii();
    let (kb, cb) = (key.as_bytes(), content.as_bytes());
    let fast_bp = ascii && kb.len() <= 128;
    let mut pm = [0u128; 128];
    if fast_bp { for (i, &c) in kb.iter().enumerate() { pm[(c & 127) as usize] |= 1u128 << i; } }
    let (key_chars, key_bytes) = if fast_bp { (kb.len(), [0u16; 256]) } else { (char_len_fast(key), byte_counts(key)) };
    let (mut best_idx, mut best_score, mut cut_at, mut off, mut i) = (0usize, 0.0f64, None, 0usize, 0usize);
    while off < cb.len() {
        let (line_end, next_off) = match memchr::memchr(b'\n', &cb[off..]) {
            Some(rel) => { let nl = off + rel; (if nl > off && cb[nl - 1] == b'\r' { nl - 1 } else { nl }, nl + 1) }
            None => (cb.len(), cb.len()),
        };
        if i > 0 && (cancel.is_cancelled() || ((i == 1 || i & 63 == 0) && Instant::now() > deadline)) { cut_at = Some(i); break; }
        let ht = hint_text(&content[off..line_end]);
        let hc = if ascii { ht.len() } else { char_len_fast(ht) };
        let total = hc + key_chars;
        if total == 0 || (2 * hc.min(key_chars)) as f64 > best_score * total as f64 {
            let pass = fast_bp || total == 0 || {
                let (mut left, mut shared) = (key_bytes, 0usize);
                for &b in ht.as_bytes() { if left[b as usize] > 0 { left[b as usize] -= 1; shared += 1; } }
                2.0 * shared as f64 > best_score * total as f64
            };
            if pass {
                let score = line_similarity_opt(ht, key, ascii, best_score, fast_bp.then_some(&pm));
                if score > best_score { (best_score, best_idx) = (score, i); }
            }
        }
        (off, i) = (next_off, i + 1);
    }
    (best_idx, best_score, cut_at)
}
const EDIT_MISS_MAX_BYTES: usize = 2_800;
const EDIT_MISS_CTX: usize = 6;
fn show_ws(s: &str) -> String {
    let lead = leading_indent(s);
    let rest = &s[lead.len()..];
    let core = rest.trim_end_matches([' ', '\t', '\r']);
    let mark = |w: &str| w.replace('\t', "→").replace(' ', "·").replace('\r', "↵");
    format!("{}{core}{}", mark(lead), mark(&rest[core.len()..]))
}
fn ws_mismatch_note(a: &str, e: &str) -> String {
    if a == e || a.trim() != e.trim() { return String::new(); }
    let (al, el) = (leading_indent(a), leading_indent(e));
    let kind = if al == el { "Trailing whitespace differs." }
        else if (al.contains('\t') && el.contains(' ')) || (el.contains('\t') && al.contains(' ')) { "Leading indentation differs (tabs vs spaces)." }
        else { "Leading indentation differs." };
    format!(" {kind} [ws expected: \"{}\" vs actual: \"{}\"]", show_ws(e), show_ws(a))
}
fn format_miss_block(actual: &[&str], start: usize, old_lines: usize, focus: usize, cap: usize) -> (String, Vec<(usize, usize)>) {
    if actual.is_empty() { return (String::new(), Vec::new()); }
    let end = (start + old_lines + EDIT_MISS_CTX).min(actual.len());
    let mut best = (String::new(), Vec::new());
    for from in [start.saturating_sub(EDIT_MISS_CTX), focus.saturating_sub(EDIT_MISS_CTX), focus.min(actual.len() - 1)] {
        let (mut block, mut spans, mut hi, mut eff_cap) = (String::new(), Vec::new(), 0usize, cap);
        for (idx, &raw) in actual.iter().enumerate().take(end.max(from + 1)).skip(from) {
            let (prev, text) = (block.len(), strip_line_ending(raw));
            let lim = if text.len() > 450 { 450 } else { MAX_LINE_CHARS };
            if text.len() > 450 { eff_cap = eff_cap.min(1_490); }
            push_numbered_line(&mut block, idx + 1, " ", text, text.len(), lim);
            if !raw.ends_with('\n') && idx + 1 == actual.len() { block.push_str("[no newline at end of file]\n"); }
            if hi > 0 && block.len() > eff_cap { block.truncate(prev); break; }
            if text.len() <= lim { merge_interval(&mut spans, idx + 1, idx + 1); }
            hi = idx + 1;
        }
        if hi > focus { return (block, spans); }
        if best.0.is_empty() && hi > from { best = (block, spans); }
    }
    best
}
fn closest_line_hint_until(content: &str, old_string: &str, deadline: Instant, cancel: &CancelToken) -> (String, Vec<(usize, usize)>) {
    let needle = old_string.lines().next().unwrap_or(old_string);
    let (mut best_idx, best_score, cut_at) = scan_closest_line(content, needle, deadline, cancel);
    if cut_at.is_none() && (hint_text(needle).len() < 8 || best_score < 0.55) && !cancel.is_cancelled() && Instant::now() <= deadline {
        if let Some((off, line)) = old_string.lines().enumerate().skip(1).filter(|(_, l)| hint_text(l).len() >= 8).max_by_key(|(_, l)| hint_text(l).len()) {
            let (ai, asc, acut) = scan_closest_line(content, line, deadline, cancel);
            if acut.is_none() && asc > best_score && asc >= 0.55 { best_idx = ai.saturating_sub(off); }
        }
    }
    let actual: Vec<&str> = content.split_inclusive('\n').collect();
    let ws = actual.get(best_idx).map_or_else(String::new, |&l| ws_mismatch_note(strip_line_ending(l), strip_line_ending(needle)));
    let scope = cut_at.map_or_else(String::new, |n| format!(" in lines 1-{n}"));
    let tail = "Read the file around that line if needed and retry with the exact text.";
    let hdr = format!("old_string not found. Closest match{scope} is at line {}:{ws}\n", best_idx + 1);
    let cap = EDIT_MISS_MAX_BYTES.saturating_sub(hdr.len() + tail.len()).max(256);
    let (block, spans) = format_miss_block(&actual, best_idx, old_string.lines().count().max(1), best_idx, cap);
    (format!("{hdr}{block}{tail}"), spans)
}
fn split_line_ending(s: &str) -> (&str, &str) {
    s.strip_suffix("\r\n").map(|b| (b, "\r\n")).or_else(|| s.strip_suffix('\n').map(|b| (b, "\n"))).unwrap_or((s, ""))
}
fn strip_line_ending(s: &str) -> &str { split_line_ending(s).0 }
fn anchored_hint(content: &str, old: &str, until: Instant, cancel: &CancelToken) -> Option<(String, Vec<(usize, usize)>)> {
    let expected: Vec<&str> = old.split_inclusive('\n').collect();
    if expected.len() < 2 || cancel.is_cancelled() || Instant::now() >= until { return None; }
    let stopped = |i: usize| i & 1023 == 0 && (cancel.is_cancelled() || Instant::now() >= until);
    let actual: Vec<&str> = content.split_inclusive('\n').collect();
    let first = expected[0];
    let first_ambig = !first.trim().is_empty() && actual.iter().enumerate().any(|(i, &l)| !stopped(i) && l.ends_with(first) && l.trim() != first.trim());
    let mut cands: Vec<(usize, &str)> = expected.iter().copied().enumerate().filter(|&(ei, e)| !e.trim().is_empty() && !(ei == 0 && first_ambig)).collect();
    cands.sort_by_key(|&(ei, exp)| (usize::from(ei != 0), std::cmp::Reverse(exp.trim().len()), ei));
    let (mut exact, mut trimmed) = (HashMap::<&str, Option<Option<usize>>>::with_capacity(cands.len()), HashMap::with_capacity(cands.len()));
    for (i, &(_, exp)) in cands.iter().enumerate() {
        if stopped(i) { return None; }
        exact.insert(strip_line_ending(exp), None);
        trimmed.insert(exp.trim(), None);
    }
    if exact.is_empty() { return None; }
    for (fi, &line) in actual.iter().enumerate() {
        if stopped(fi) { return None; }
        let (raw, t) = (strip_line_ending(line), line.trim());
        if t.is_empty() { continue; }
        for (map, key) in [(&mut exact, raw), (&mut trimmed, t)] {
            if let Some(s) = map.get_mut(key) { *s = Some(s.is_none().then_some(fi)); }
        }
    }
    let start = [(&exact, strip_line_ending as fn(&str) -> &str), (&trimmed, str::trim)].into_iter()
        .find_map(|(map, key)| cands.iter().find_map(|&(ei, exp)| map.get(key(exp)).copied().flatten().flatten()?.checked_sub(ei)))?;
    for (k, &exp) in expected.iter().enumerate() {
        if stopped(k) { return None; }
        let ln = start + k;
        let Some(&line) = actual.get(ln) else {
            return Some((format!("old_string not found. The file ends at line {ln} before the requested block ends."), Vec::new()));
        };
        if if k + 1 == expected.len() && !exp.ends_with('\n') { line.starts_with(exp) } else { line == exp } { continue; }
        let ws = ws_mismatch_note(strip_line_ending(line), strip_line_ending(exp));
        let hdr = format!("old_string not found. First difference at line {}.{ws} Current text:\n", ln + 1);
        let cap = EDIT_MISS_MAX_BYTES.saturating_sub(hdr.len()).max(256);
        let (block, spans) = format_miss_block(&actual, start, expected.len(), ln, cap);
        return Some((format!("{hdr}{block}"), spans));
    }
    None
}
fn to_crlf(text: &str) -> String { text.replace("\r\n", "\n").replace('\n', "\r\n") }
type NormLine<'a> = (&'a str, usize, usize, usize, bool);
fn normalized_lines(text: &str) -> Vec<NormLine<'_>> {
    let bytes = text.as_bytes();
    let (mut lines, mut off) = (Vec::new(), 0usize);
    for nl in memchr::memchr_iter(b'\n', bytes) {
        let end = nl + 1;
        let raw_end = if nl > off && bytes[nl - 1] == b'\r' { nl - 1 } else { nl };
        lines.push((text[off..raw_end].trim_end_matches([' ', '\t']), off, raw_end, end, true));
        off = end;
    }
    if off < bytes.len() {
        lines.push((text[off..].trim_end_matches([' ', '\t']), off, bytes.len(), bytes.len(), false));
    }
    lines
}
fn for_each_anchor_window<'a>(
    hay: &'a str, want: &[NormLine<'_>], win: &mut Vec<NormLine<'a>>, mut f: impl FnMut(&[NormLine<'a>]) -> bool,
) {
    let m = want.len();
    let Some((anchor_k, anchor_t)) = want.iter().enumerate()
        .filter_map(|(k, l)| { let t = l.0.trim_start_matches([' ', '\t']); (!t.is_empty()).then_some((k, t)) })
        .max_by_key(|&(_, t)| t.len())
    else { return };
    let (hb, last_nl) = (hay.as_bytes(), want[m - 1].4);
    for pos in memchr::memmem::find_iter(hb, anchor_t.as_bytes()) {
        let line_start = memchr::memrchr(b'\n', &hb[..pos]).map_or(0, |i| i + 1);
        if !hb[line_start..pos].iter().all(|&b| b == b' ' || b == b'\t') { continue; }
        let after = pos + anchor_t.len();
        let nl = memchr::memchr(b'\n', &hb[after..]).map(|i| after + i);
        let raw_end = match nl { Some(n) if n > line_start && hb[n - 1] == b'\r' => n - 1, Some(n) => n, None => hb.len() };
        if after > raw_end || !hb[after..raw_end].iter().all(|&b| b == b' ' || b == b'\t') { continue; }
        let (mut ws, mut ok) = (line_start, true);
        for _ in 0..anchor_k {
            if ws == 0 { ok = false; break; }
            ws = memchr::memrchr(b'\n', &hb[..ws - 1]).map_or(0, |i| i + 1);
        }
        if !ok { continue; }
        win.clear();
        let mut off = ws;
        for _ in 0..m {
            if off >= hb.len() { ok = false; break; }
            if let Some(rel) = memchr::memchr(b'\n', &hb[off..]) {
                let n = off + rel;
                let re = if n > off && hb[n - 1] == b'\r' { n - 1 } else { n };
                win.push((hay[off..re].trim_end_matches([' ', '\t']), off, re, n + 1, true));
                off = n + 1;
            } else {
                win.push((hay[off..].trim_end_matches([' ', '\t']), off, hb.len(), hb.len(), false));
                off = hb.len();
            }
        }
        if ok && (!last_nl || win[m - 1].4) && !f(win) { break; }
    }
}
fn find_unique_normalized_span(hay: &str, needle: &str) -> Option<(usize, usize)> {
    match find_lenient_anchored(hay, needle, None) { LenientHit::Norm(s, e) => Some((s, e)), _ => None }
}
fn leading_indent(line: &str) -> &str { &line[..line.bytes().take_while(|&b| b == b' ' || b == b'\t').count()] }
fn common_indent<'a>(lines: impl Iterator<Item = &'a str>) -> &'a str {
    let mut common: Option<&'a str> = None;
    for l in lines.filter(|l| !l.trim().is_empty()) {
        let lead = leading_indent(l);
        common = Some(common.map_or(lead, |cur| &cur[..cur.bytes().zip(lead.bytes()).take_while(|(a, b)| a == b).count()]));
    }
    common.unwrap_or("")
}
fn exact_indent_levels<'a>(lines: impl Iterator<Item = &'a str>, base: &str) -> Option<(String, Vec<Option<usize>>)> {
    let indents: Vec<Option<&str>> = lines.map(|l| (!l.trim().is_empty()).then(|| leading_indent(l.strip_prefix(base).unwrap_or(l)))).collect();
    let (mut has_tab, mut has_sp, mut ulen) = (false, false, 0usize);
    for ind in indents.iter().flatten().filter(|s| !s.is_empty()) {
        let (t, sp) = (ind.contains('\t'), ind.contains(' '));
        if t && sp { return None; }
        if t { has_tab = true; } else {
            has_sp = true;
            let mut b = ind.len();
            while b != 0 { (ulen, b) = (b, ulen % b); }
        }
    }
    if has_tab && has_sp { return None; }
    let unit: String = if has_tab || (ulen == 0 && base.contains('\t')) { "\t".into() }
        else if ulen > 0 { if !(2..=8).contains(&ulen) { return None; } " ".repeat(ulen) }
        else { "    ".into() };
    let byte = if unit == "\t" { b'\t' } else { b' ' };
    let levels = indents.into_iter().map(|opt| match opt {
        None => Ok(None),
        Some("") => Ok(Some(0)),
        Some(ind) if ind.bytes().all(|b| b == byte) && ind.len().is_multiple_of(unit.len()) => Ok(Some(ind.len() / unit.len())),
        _ => Err(()),
    }).collect::<Result<Vec<_>, _>>().ok()?;
    Some((unit, levels))
}
enum LenientHit<'a> {
    None,
    Norm(usize, usize),
    Indent { start: usize, end: usize, hay_base: &'a str, want_base: String, units: Option<(String, String)> },
    Ambiguous(Vec<usize>),
}
fn find_lenient_anchored<'a>(hay: &'a str, needle: &str, hint_line: Option<usize>) -> LenientHit<'a> {
    if needle.trim().is_empty() { return LenientHit::None; }
    let want = normalized_lines(needle);
    let m = want.len();
    if m == 0 { return LenientHit::None; }
    let want_base = common_indent(want.iter().map(|l| l.0));
    fn strip<'a>(s: &'a str, base: &str) -> &'a str { if s.is_empty() { "" } else { s.strip_prefix(base).unwrap_or(s) } }
    let rel_want: Vec<&str> = want.iter().map(|l| strip(l.0, want_base)).collect();
    let stripped_want: Vec<&str> = want.iter().map(|l| l.0.trim_start_matches([' ', '\t'])).collect();
    let allow_nested = want.iter().filter(|l| !l.0.trim().is_empty()).count() >= 2
        || stripped_want.iter().map(|s| s.len()).sum::<usize>() >= 16;
    let nested_spec = allow_nested.then(|| exact_indent_levels(want.iter().map(|l| l.0), want_base)).flatten();
    let last_nl = want[m - 1].4;
    let (mut norm_cnt, mut norm_span) = (0usize, (0, 0));
    let (mut diff, mut matches, mut strip_matches) = (false, Vec::new(), Vec::new());
    let mut win = Vec::with_capacity(m);
    for_each_anchor_window(hay, &want, &mut win, |w| {
        let end = if last_nl { w[m - 1].3 } else { w[m - 1].2 };
        let exact_norm = (0..m).all(|k| w[k].0 == want[k].0 && (!want[k].4 || w[k].4));
        if exact_norm { norm_cnt += 1; norm_span = (w[0].1, end); }
        let hay_base = common_indent(w.iter().map(|l| l.0));
        if (0..m).all(|k| strip(w[k].0, hay_base) == rel_want[k]) {
            diff |= hay_base != want_base;
            matches.push((w[0].1, end, hay_base));
        }
        if let Some((want_unit, want_levels)) = &nested_spec {
            if !exact_norm && (0..m).all(|k| w[k].0.trim_start_matches([' ', '\t']) == stripped_want[k] && (!want[k].4 || w[k].4)) {
                if let Some((hay_unit, hay_levels)) = exact_indent_levels(w.iter().map(|l| l.0), hay_base) {
                    if &hay_unit != want_unit && &hay_levels == want_levels {
                        strip_matches.push((w[0].1, end, hay_base, hay_unit));
                    }
                }
            }
        }
        true
    });
    if norm_cnt == 1 { return LenientHit::Norm(norm_span.0, norm_span.1); }
    let line_of = |off: usize| 1 + memchr::memchr_iter(b'\n', &hay.as_bytes()[..off]).count();
    let pick_near = |items: &mut Vec<(usize, usize, &'a str, Option<String>)>| {
        if items.len() > 1 {
            if let Some(hl) = hint_line {
                let near: Vec<_> = items.iter().filter(|(s, ..)| line_of(*s).abs_diff(hl) <= 15).cloned().collect();
                if near.len() == 1 { *items = near; }
            }
        }
    };
    let mut cands: Vec<(usize, usize, &'a str, Option<String>)> = if diff && !matches.is_empty() {
        matches.into_iter().map(|(s, e, b)| (s, e, b, None)).collect()
    } else if nested_spec.is_some() && !strip_matches.is_empty() {
        strip_matches.into_iter().map(|(s, e, b, u)| (s, e, b, Some(u))).collect()
    } else { return LenientHit::None; };
    pick_near(&mut cands);
    match cands.len() {
        1 => {
            let (start, end, hay_base, hu) = cands.pop().unwrap();
            let units = hu.zip(nested_spec.map(|(wu, _)| wu)).map(|(h, w)| (w, h));
            LenientHit::Indent { start, end, hay_base, want_base: want_base.into(), units }
        }
        _ => LenientHit::Ambiguous(cands.into_iter().map(|(s, ..)| line_of(s)).collect()),
    }
}
fn reindent_replacement(new_s: &str, want_base: &str, hay_base: &str, units: Option<&(String, String)>) -> String {
    if new_s.is_empty() || (want_base == hay_base && units.is_none_or(|(w, h)| w == h)) { return new_s.into(); }
    let all_want = new_s.split_inclusive('\n').filter(|c| !strip_line_ending(c).trim().is_empty())
        .all(|c| strip_line_ending(c).starts_with(want_base));
    let sb = if all_want { want_base } else { common_indent(new_s.split_inclusive('\n').map(strip_line_ending)) };
    let mut out = String::with_capacity(new_s.len() + hay_base.len() * 4);
    for chunk in new_s.split_inclusive('\n') {
        let (body, eol) = split_line_ending(chunk);
        if !body.trim().is_empty() {
            out.push_str(hay_base);
            let rel = body.strip_prefix(sb).unwrap_or(body);
            if let Some((wu, hu)) = units.filter(|(w, h)| w != h) {
                let ind = leading_indent(rel);
                out.push_str(&ind.replace(wu.as_str(), hu));
                out.push_str(&rel[ind.len()..]);
            } else {
                out.push_str(rel);
            }
        }
        out.push_str(eol);
    }
    out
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
        s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n'))
            .or_else(|| { let nl = s.find('\n')?; s[..nl].trim().is_empty().then_some(&s[nl + 1..]) })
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
    if changed && !n.is_empty() && !n.ends_with('\n') { o = strip_line_ending(o); }
    (changed && !o.trim().is_empty()).then(|| (o.into(), n.into()))
}
#[derive(Clone)]
struct EditOp { old_string: String, new_string: String, replace_all: bool, line: Option<usize> }
fn replacements(args: &Value) -> Result<Vec<EditOp>, String> {
    let missing = "missing required arguments: old_string and new_string";
    let edits = if args["edits"].is_null() { Vec::new() } else {
        parse_json_array(&args["edits"]).ok_or("edits must be a list of {old_string, new_string, replace_all}")?
    };
    fn field<'a>(v: &'a Value, a: &str, b: &str) -> Option<&'a Value> {
        v.get(a).filter(|x| !x.is_null()).or_else(|| v.get(b).filter(|x| !x.is_null()))
    }
    let parse = |v: &Value| -> Result<Option<EditOp>, String> {
        let (ov, nv) = (field(v, "old_string", "old"), field(v, "new_string", "new"));
        if ov.is_none() && nv.is_none() { return Ok(None); }
        let old_string = ov.and_then(Value::as_str).ok_or(missing)?.into();
        let new_string = nv.and_then(Value::as_str).ok_or(missing)?.into();
        let line = arg(v, "line", Value::as_u64).filter(|&l| l > 0).map(|l| l as usize);
        Ok(Some(EditOp { old_string, new_string, replace_all: arg(v, "replace_all", Value::as_bool).unwrap_or(false), line }))
    };
    let mut list = Vec::new();
    match parse(args)? {
        Some(op) if !edits.is_empty() && op.old_string.is_empty() && op.new_string.is_empty() => {}
        Some(op) => list.push(op),
        None if edits.is_empty() => return Err(missing.into()),
        None => {}
    }
    for (i, item) in edits.iter().enumerate() {
        list.push(parse(item).ok().flatten().ok_or_else(|| format!("edits[{i}] needs old_string and new_string"))?);
    }
    Ok(list)
}
#[derive(Default)]
enum PreparedKind { #[default] Edit, Write }
#[derive(Default)]
struct PreparedEdit {
    path: PathBuf,
    rel: String,
    file_id: Option<(u64, u64)>,
    old_perms: Option<fs::Permissions>,
    kind: PreparedKind,
    existed: bool,
    old: String,
    old_bytes: Option<Vec<u8>>,
    old_stamp: Option<[u8; 32]>,
    new: String,
    normalized_any: bool,
    noops: Vec<usize>,
    total: usize,
}
fn format_ambig_lines(lines: &[usize]) -> String {
    let nums: Vec<String> = lines.iter().take(8).map(usize::to_string).collect();
    format!("{}{}", nums.join(", "), if lines.len() > 8 { ", ..." } else { "" })
}
fn numbered_context_blocks(content: &str, match_lines: &[usize]) -> (String, Vec<(usize, usize)>) {
    let all: Vec<&str> = content.lines().collect();
    if all.is_empty() || match_lines.is_empty() { return (String::new(), Vec::new()); }
    let mut spans = Vec::new();
    for &ln in match_lines.iter().take(5) {
        merge_interval(&mut spans, ln.saturating_sub(EDIT_MISS_CTX).max(1), ln.saturating_add(EDIT_MISS_CTX).min(all.len()));
    }
    let (mut out, mut shown) = (String::new(), Vec::new());
    for (s, e) in spans {
        let hdr = format!("\n--- lines {s}-{e} ---\n");
        if !out.is_empty() && out.len() + hdr.len() > EDIT_MISS_MAX_BYTES { break; }
        out.push_str(&hdr);
        let mut last = 0usize;
        for ln in s..=e {
            let (prev, raw) = (out.len(), all[ln - 1]);
            push_numbered_line(&mut out, ln, " ", raw, raw.len(), MAX_LINE_CHARS);
            if out.len() > EDIT_MISS_MAX_BYTES { out.truncate(prev); break; }
            last = ln;
        }
        if last >= s { shown.push((s, last)); }
        if last < e { break; }
    }
    (out, shown)
}
fn try_lenient_match(
    hay: &str, (old_s, new_s): (&str, &str), (crlf, lf, mixed): (usize, usize, bool),
    label: &str, hint_line: Option<usize>, miss_spans: &mut Vec<(usize, usize)>,
) -> Result<Option<(usize, usize, String)>, String> {
    let trimmed = |o: &str, n: &str| {
        let (to, tn) = trim_boundary_blank_lines(o, n)?;
        let (s, e) = find_unique_normalized_span(hay, &to)?;
        Some((s, e, Cow::Owned(tn)))
    };
    let found: Option<(usize, usize, Cow<'_, str>)> = match find_lenient_anchored(hay, old_s, hint_line) {
        LenientHit::Norm(s, e) => Some((s, e, Cow::Borrowed(new_s))),
        LenientHit::Indent { start, end, hay_base, want_base, units } => Some((start, end, Cow::Owned(reindent_replacement(new_s, &want_base, hay_base, units.as_ref())))),
        LenientHit::Ambiguous(lines) if !mixed => {
            let (ctx, spans) = numbered_context_blocks(hay, &lines);
            for (s, e) in spans { merge_interval(miss_spans, s, e); }
            return Err(format!("{label}old_string matches {} times after indentation normalization (at lines {}); provide a longer unique string with exact indentation{ctx}", lines.len(), format_ambig_lines(&lines)));
        }
        _ => unescape_common(old_s).and_then(|u_old| {
            let u_new = (!new_s.contains('\n')).then(|| unescape_common(new_s)).flatten().unwrap_or_else(|| new_s.into());
            let mut it = hay.match_indices(&u_old);
            let exact = match (it.next(), it.next()) { (Some((a, _)), None) => Some((a, a + u_old.len())), _ => None };
            exact.or_else(|| find_unique_normalized_span(hay, &u_old))
                .map(|(s, e)| (s, e, Cow::Owned(u_new.clone())))
                .or_else(|| trimmed(&u_old, &u_new))
        }).or_else(|| trimmed(old_s, new_s)),
    };
    Ok(found.map(|(s, e, rep)| {
        let rep = if crlf > 0 && crlf * 2 > lf { to_crlf(&rep) } else if crlf == 0 && lf > 0 && rep.contains("\r\n") { rep.replace("\r\n", "\n") } else { rep.into_owned() };
        (s, e, rep)
    }))
}
fn count_line_endings(b: &[u8]) -> (usize, usize) {
    if memchr::memchr(b'\r', b).is_none() {
        return (0, memchr::memchr_iter(b'\n', b).count());
    }
    let (mut crlf, mut lf) = (0usize, 0usize);
    for i in memchr::memchr_iter(b'\n', b) {
        lf += 1;
        if i > 0 && b[i - 1] == b'\r' { crlf += 1; }
    }
    (crlf, lf)
}
fn find_exact_spans(hay: &str, needle: &str) -> (Option<usize>, usize) {
    let finder = memchr::memmem::Finder::new(needle.as_bytes());
    let mut it = finder.find_iter(hay.as_bytes());
    let first = it.next();
    (first, usize::from(first.is_some()) + it.count())
}
fn match_pos_lines(hay: &str, needle: &str, max: usize) -> Vec<(usize, usize)> {
    let (mut at, mut ln, mut out) = (0usize, 1usize, Vec::new());
    for pos in memchr::memmem::find_iter(hay.as_bytes(), needle.as_bytes()).take(max) {
        ln += memchr::memchr_iter(b'\n', &hay.as_bytes()[at..pos]).count();
        at = pos;
        out.push((pos, ln));
    }
    out
}
type EditMatch = (usize, Option<(usize, usize)>, bool);
fn resolve_edit_match(
    hay: &str, os: &mut String, ns: &mut String, (replace_all, hint_line): (bool, Option<usize>),
    (crlf, lf): (usize, usize), lbl: &str, miss_spans: &mut Vec<(usize, usize)>,
) -> Result<EditMatch, String> {
    let mixed = crlf > 0 && crlf < lf && os.contains('\n');
    let (first, mut count) = find_exact_spans(hay, os.as_str());
    let mut span = (count == 1 && !replace_all).then(|| (first.unwrap(), first.unwrap() + os.len()));
    let mut norm = false;
    if count == 0 {
        if let Some((s_old, fl, delim)) = strip_line_number_prefixes(os, None) {
            let (sf, sc) = find_exact_spans(hay, s_old.as_str());
            if sc == 1 || (replace_all && sc > 0) {
                let s_new = strip_line_number_prefixes(ns, Some((fl, delim))).map_or_else(|| ns.clone(), |(s, _, _)| s);
                if s_old != s_new {
                    (*os, *ns, count) = (s_old, s_new, sc);
                    span = (count == 1 && !replace_all).then(|| { let at = sf.unwrap(); (at, at + os.len()) });
                }
            }
        }
    }
    if count == 0 && !replace_all {
        if let Some((s, e, rep)) = try_lenient_match(hay, (os, ns), (crlf, lf, mixed), lbl, hint_line, miss_spans)? {
            if rep != hay[s..e] { (*ns, span, norm, count) = (rep, Some((s, e)), true, 1); }
        }
    }
    if count > 1 && !replace_all {
        if let Some(hl) = hint_line {
            let near: Vec<_> = match_pos_lines(hay, os, usize::MAX).into_iter().filter(|&(_, ln)| ln.abs_diff(hl) <= 15).collect();
            if near.len() == 1 { (span, count) = (Some((near[0].0, near[0].0 + os.len())), 1); }
        }
    }
    Ok((count, span, norm))
}
fn prepare_single_edit(
    root: &Path, args: &Value, allow_outside_root: bool, cancel: &CancelToken,
    prior: Option<&mut PreparedEdit>, miss_snaps: &mut Vec<ReadSnapshot>,
) -> Result<Option<PreparedEdit>, String> {
    let rel = file_path_arg(args).ok_or("missing required argument: path")?;
    let write_content = match args.get("content").filter(|v| !v.is_null()) {
        None => None,
        Some(cv) => {
            let c = cv.as_str().ok_or("content must be a string")?;
            if "old_string old new_string new edits".split(' ').any(|k| args.get(k).is_some_and(|v| !v.is_null())) {
                return Err("cannot combine content with edits or old_string for the same file".into());
            }
            Some(c)
        }
    };
    let base = if prior.is_none() {
        let path = resolve_write_path(root, rel, false, allow_outside_root)?;
        let (existed, old, old_bytes, file_id, old_perms, old_stamp) = match open_regular(&path) {
            Ok((mut file, meta)) => {
                #[cfg(unix)]
                let id = { use std::os::unix::fs::MetadataExt; Some((meta.dev(), meta.ino())) };
                #[cfg(not(unix))]
                let id = None;
                let perms = meta.permissions();
                if write_content.is_some() {
                    let mut raw = Vec::new();
                    file.read_to_end(&mut raw).map_err(|e| NotRegular::Io(e).message(rel))?;
                    (true, String::from_utf8_lossy(&raw).into_owned(), Some(raw), id, Some(perms), None)
                } else {
                    let old = read_all_sized(&mut file, meta.len()).map_err(|e| NotRegular::Io(e).message(rel))?;
                    (true, old, None, id, Some(perms), stat_cached(&path, &meta))
                }
            }
            Err(NotRegular::Io(e)) if write_content.is_some() && e.kind() == io::ErrorKind::NotFound => (false, String::new(), None, None, None, None),
            Err(other) => return Err(other.message(rel)),
        };
        Some(PreparedEdit { path, rel: rel.into(), file_id, old_perms, existed, old, old_bytes, old_stamp, ..Default::default() })
    } else { None };
    if let Some(content) = write_content {
        if let Some(prev) = prior {
            (prev.new, prev.kind, prev.normalized_any, prev.total) = (content.into(), PreparedKind::Write, false, 1);
            prev.noops.clear();
            return Ok(None);
        }
        let mut p = base.unwrap();
        (p.kind, p.new, p.total) = (PreparedKind::Write, content.into(), 1);
        return Ok(Some(p));
    }
    let (rel_s, old): (&str, &str) = match (&prior, &base) {
        (Some(p), _) => (&p.rel, &p.new),
        (_, Some(b)) => (&b.rel, &b.old),
        _ => unreachable!(),
    };
    let mut list = replacements(args)?;
    let total = list.len();
    let label = |i: usize| if total > 1 { format!("edit {} of {total}: ", i + 1) } else { Default::default() };
    let mut noops = Vec::new();
    for (i, op) in list.iter().enumerate() {
        if op.old_string.is_empty() { return Err(format!("{}old_string is empty; give the exact text to replace, or use write_file to create or replace a whole file", label(i))); }
        if op.old_string == op.new_string { noops.push(i + 1); }
    }
    if noops.len() == total { return Err(format!("{}old_string and new_string are identical", if total == 1 { "" } else { "in every edit, " })); }
    let (crlf, lf) = count_line_endings(old.as_bytes());
    if crlf > 0 && crlf == lf {
        for op in &mut list { (op.old_string, op.new_string) = (to_crlf(&op.old_string), to_crlf(&op.new_string)); }
    }
    let orig_list = (total > 1).then(|| list.clone());
    let (mut spans, mut miss_spans, mut normalized_any, mut errors, mut had_not_found, mut had_ambig) = (Vec::<(usize, usize, usize)>::new(), Vec::<(usize, usize)>::new(), false, Vec::<String>::new(), false, false);
    for (i, op) in list.iter_mut().enumerate() {
        if noops.contains(&(i + 1)) { continue; }
        let (os, ns, replace_all, hint_line) = (&mut op.old_string, &mut op.new_string, op.replace_all, op.line);
        if os == ns {
            return Err(format!("{}old_string and new_string differ only in line endings; {rel_s} uses CRLF throughout and edit_file keeps it, so use write_file to change line endings", label(i)));
        }
        let mixed = crlf > 0 && crlf < lf && os.contains('\n');
        let (count, matched_span, norm) = match resolve_edit_match(old, os, ns, (replace_all, hint_line), (crlf, lf), &label(i), &mut miss_spans) {
            Ok(r) => r,
            Err(e) => { had_ambig = true; if errors.len() < 4 { errors.push(e); } continue; }
        };
        normalized_any |= norm;
        if count > 1 && !replace_all {
            let nums: Vec<usize> = match_pos_lines(old, os, 9).into_iter().map(|(_, ln)| ln).collect();
            had_ambig = true;
            if errors.len() < 4 {
                let (ctx, csp) = numbered_context_blocks(old, &nums);
                for (s, e) in csp { merge_interval(&mut miss_spans, s, e); }
                errors.push(format!("{}old_string matches {count} times (at lines {}); provide a longer unique string or set replace_all to true{ctx}", label(i), format_ambig_lines(&nums)));
            }
            continue;
        }
        if count == 0 {
            had_not_found = true;
            if errors.len() < 4 {
                let dl = Instant::now() + DIFF_BUDGET;
                let anchored = (!mixed).then(|| anchored_hint(old, os, dl, cancel)).flatten();
                let (mut hint, span_list) = match anchored {
                    Some(h) if !cancel.is_cancelled() => h,
                    None if !cancel.is_cancelled() => closest_line_hint_until(old, os, dl, cancel),
                    _ => return Err("tool cancelled by user".into()),
                };
                if cancel.is_cancelled() { return Err("tool cancelled by user".into()); }
                for (s, e) in span_list { merge_interval(&mut miss_spans, s, e); }
                if mixed { let _ = write!(hint, " Note: {rel_s} mixes CRLF and LF line endings, which read_file does not show, so a multi-line old_string must match each line ending exactly; edit one line at a time or rewrite the file with write_file."); }
                if total > 1 { hint.push_str(" Each edit matches the file as it was before this call; nothing was written."); }
                errors.push(format!("{}{hint}", label(i)));
            }
            continue;
        }
        if let Some((s, e)) = matched_span { spans.push((s, e, i)); }
        else { spans.extend(memchr::memmem::find_iter(old.as_bytes(), os.as_bytes()).take(if replace_all { usize::MAX } else { 1 }).map(|at| (at, at + os.len(), i))); }
    }
    let new = if !errors.is_empty() {
        let seq_ok = (had_not_found && !had_ambig && !spans.is_empty()).then(|| {
            let (mut cur, mut norm, mut dummy) = (old.to_string(), false, Vec::new());
            for (i, op) in orig_list.as_ref()?.iter().enumerate() {
                if noops.contains(&(i + 1)) { continue; }
                let (mut os, mut ns) = (op.old_string.clone(), op.new_string.clone());
                let Ok((count, span, n)) = resolve_edit_match(&cur, &mut os, &mut ns, (op.replace_all, op.line), count_line_endings(cur.as_bytes()), &label(i), &mut dummy) else { return None };
                norm |= n;
                if count == 0 || (count > 1 && !op.replace_all) { return None; }
                if let Some((s, e)) = span { cur.replace_range(s..e, &ns); } else { cur = cur.replace(os.as_str(), &ns); }
            }
            Some((cur, norm))
        }).flatten();
        if let Some((seq_new, seq_norm)) = seq_ok {
            normalized_any = seq_norm;
            seq_new
        } else {
            if let Some(p) = base.filter(|b| !miss_spans.is_empty() && miss_snaps.len() < 4 && b.old.len() as u64 <= MAX_FILE_BYTES) {
                let fb = p.old.len();
                let stamp = p.old_stamp.unwrap_or_else(|| sha256_bytes(p.old.as_bytes()));
                let (lines, n_lines) = CachedLines::from_owned(p.old, true);
                miss_snaps.push(ReadSnapshot::ranged(p.path, stamp, lines, miss_spans, n_lines, fb, false));
            }
            return Err(errors.join("\n---\n"));
        }
    } else {
        spans.sort_unstable_by_key(|&(s, e, idx)| (s, e, idx));
        if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
            let (a, b) = (w[0].2.min(w[1].2) + 1, w[0].2.max(w[1].2) + 1);
            let what = if a == b { format!("matches of edit {a}") } else { format!("edits {a} and {b}") };
            return Err(format!("{what} overlap in {rel_s}; merge them into one edit. Nothing was written."));
        }
        let (mut new, mut at) = (String::with_capacity(old.len()), 0);
        for (s, e, i) in spans { new.push_str(&old[at..s]); new.push_str(&list[i].new_string); at = e; }
        new.push_str(&old[at..]);
        new
    };
    if let Some(prev) = prior {
        prev.new = new;
        prev.normalized_any |= normalized_any;
        prev.noops.extend(noops.into_iter().map(|n| n + prev.total));
        prev.total += total;
        return Ok(None);
    }
    let mut p = base.unwrap();
    (p.new, p.normalized_any, p.noops, p.total) = (new, normalized_any, noops, total);
    Ok(Some(p))
}
fn format_prepared_edit(root: &Path, edit: &PreparedEdit, skip_tier1: bool, extra_diag: Option<&str>) -> ToolOutcome {
    let verb = match edit.kind { PreparedKind::Edit => "edited", PreparedKind::Write => "wrote" };
    let mut outcome = changed_file(verb, root, &edit.path, &edit.old, &edit.new, !skip_tier1);
    if let Some(d) = extra_diag {
        if !outcome.output.contains("\n[diag:") { let _ = write!(outcome.output, "\n[diag: {d}]"); }
    }
    if edit.normalized_any {
        let first_nl = outcome.output.find('\n').unwrap_or(outcome.output.len());
        let pos = outcome.output[..first_nl].find(" · counts are an upper bound").unwrap_or(first_nl);
        outcome.output.insert_str(pos, " (matched after normalizing whitespace/CRLF)");
    }
    if !edit.noops.is_empty() {
        let n: Vec<String> = edit.noops.iter().map(usize::to_string).collect();
        let s = if n.len() == 1 { "" } else { "s" };
        let _ = write!(outcome.output, "\nedit{s} {} of {} changed nothing (old_string and new_string are identical); the others were applied", n.join(", "), edit.total);
    }
    outcome
}
fn commit_prepared_edits(root: &Path, prepared: Vec<PreparedEdit>, allow_outside_root: bool, skip_tier1: bool) -> Result<ToolOutcome, String> {
    let snap_for = |e: PreparedEdit| match e.kind {
        PreparedKind::Write => make_mutation_snapshot(e.path, e.new, true, None, None),
        PreparedKind::Edit => {
            if e.new.len() as u64 > MAX_FILE_BYTES { return None; }
            let prev = e.old_stamp.unwrap_or_else(|| sha256_bytes(e.old_bytes.as_deref().unwrap_or(e.old.as_bytes())));
            make_mutation_snapshot(e.path, e.new, false, Some(prev), None)
        }
    };
    let mut created_dirs = Vec::with_capacity(prepared.len());
    for (written, edit) in prepared.iter().enumerate() {
        let res = (|| -> Result<Vec<PathBuf>, String> {
            let dirs = if matches!(edit.kind, PreparedKind::Write) {
                if let Some(parent) = edit.path.parent().filter(|p| !p.exists()) {
                    let missing: Vec<PathBuf> = std::iter::successors(Some(parent), |p| p.parent().filter(|q| q != p)).take_while(|p| !p.exists()).map(Path::to_path_buf).collect();
                    fs::create_dir_all(parent).map_err(|e| format!("cannot create directories: {e}"))?;
                    if !allow_outside_root {
                        let pc = parent.canonicalize().map_err(|e| format!("cannot resolve path: {e}"))?;
                        let rc = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
                        if !pc.starts_with(&rc) && !scoped_temp_roots().iter().any(|d| pc.starts_with(d)) {
                            for d in &missing { let _ = fs::remove_dir(d); }
                            return Err(format!("path escapes the project root: {}", edit.path.display()));
                        }
                    }
                    missing
                } else { Vec::new() }
            } else { Vec::new() };
            let mode = create_mode_for(root, &edit.path, edit.existed || !matches!(edit.kind, PreparedKind::Write));
            if let Err(e) = write_regular(&edit.path, &edit.rel, edit.new.as_bytes(), mode) {
                for d in &dirs { let _ = fs::remove_dir(d); }
                return Err(e);
            }
            Ok(dirs)
        })();
        match res {
            Ok(dirs) => created_dirs.push(dirs),
            Err(e) if written == 0 => return Err(e),
            Err(e) => return Err(rollback_prepared_edits(&prepared[..written], &created_dirs, e)),
        }
    }
    let n_files = prepared.len();
    let is_py_path = |p: &Path| p.extension().and_then(OsStr::to_str).is_some_and(|x| x.eq_ignore_ascii_case("py"));
    let py_items: Vec<&Path> = if !skip_tier1 && n_files > 1 {
        prepared.iter().filter(|e| is_py_path(&e.path) && check_delimiter_balance("py", &e.new).is_none()).map(|e| e.path.as_path()).collect()
    } else { Vec::new() };
    let batched_py = py_items.len() >= 2;
    let py_diags = if batched_py { batch_py_tier1_checks(&py_items) } else { HashMap::new() };
    let (mut lines, mut diff_buf, mut add, mut rem, mut snaps) = (Vec::with_capacity(n_files), String::new(), 0, 0, Vec::with_capacity(n_files));
    for edit in prepared {
        let mut single = format_prepared_edit(root, &edit, skip_tier1 || (batched_py && is_py_path(&edit.path)), py_diags.get(&edit.path).map(String::as_str));
        let snap = snap_for(edit);
        if n_files == 1 {
            single.read_snapshots.extend(snap);
            return Ok(single);
        }
        lines.push(single.output);
        snaps.extend(snap);
        if let Some(d) = single.diff {
            (add, rem) = (add + d.added, rem + d.removed);
            if diff_buf.len() < 40_000 {
                if !diff_buf.is_empty() && !diff_buf.ends_with('\n') { diff_buf.push('\n'); }
                diff_buf.push_str(&d.diff);
            }
        }
    }
    Ok(ToolOutcome {
        ok: true, output: lines.join("\n"),
        diff: Some(DiffInfo { path: format!("{n_files} files"), diff: truncate(&diff_buf, 40_000), added: add, removed: rem }),
        read_snapshots: snaps, ..Default::default()
    })
}
#[cfg(test)]
fn edit_file(root: &Path, args: &Value, cancel: &CancelToken) -> ToolOutcome { edit_file_with_policy(root, args, false, cancel) }
fn edit_file_with_policy(root: &Path, args: &Value, allow_outside_root: bool, cancel: &CancelToken) -> ToolOutcome {
    let skip = verify_command(args).is_some();
    let mut miss_snaps = Vec::new();
    let res = (|| -> Result<ToolOutcome, String> {
        let entries = parse_edit_file_entries(args)?;
        let multi = entries.len() > 1;
        let (mut prepared, mut seen_paths, mut seen_ids, mut failed_paths, mut errors) = (
            Vec::<PreparedEdit>::new(), HashMap::<PathBuf, usize>::new(), HashMap::<(u64, u64), String>::new(),
            HashSet::<PathBuf>::new(), Vec::<(usize, String, String)>::new(),
        );
        for (idx, entry) in entries.iter().enumerate() {
            let resolved = multi.then(|| file_path_arg(entry).and_then(|r| resolve_write_path(root, r, false, allow_outside_root).ok())).flatten();
            if resolved.as_ref().is_some_and(|p| failed_paths.contains(p)) { continue; }
            let prior = resolved.as_ref().and_then(|p| seen_paths.get(p).copied()).map(|i| &mut prepared[i]);
            match prepare_single_edit(root, entry, allow_outside_root, cancel, prior, &mut miss_snaps) {
                Ok(Some(edit)) => {
                    if let Some(prev) = edit.file_id.and_then(|id| seen_ids.insert(id, edit.rel.clone())) {
                        return Err(format!("duplicate target in files: {prev} and {} refer to the same file; combine edits for the same file into one entry. Nothing was written.", edit.rel));
                    }
                    seen_paths.insert(edit.path.clone(), prepared.len());
                    prepared.push(edit);
                }
                Ok(None) => {}
                Err(e) => {
                    if !multi || cancel.is_cancelled() { return Err(e); }
                    if let Some(p) = resolved { failed_paths.insert(p); }
                    if errors.len() < 4 { errors.push((idx, file_path_arg(entry).unwrap_or("?").into(), e)); }
                }
            }
        }
        if !errors.is_empty() {
            let out: Vec<String> = errors.into_iter().map(|(i, r, e)| {
                let s = if e.to_ascii_lowercase().contains("nothing was written") { "" } else { " Nothing was written." };
                format!("files[{i}] ({r}): {e}{s}")
            }).collect();
            return Err(out.join("\n---\n"));
        }
        commit_prepared_edits(root, prepared, allow_outside_root, skip)
    })();
    res.unwrap_or_else(|e| ToolOutcome { ok: false, output: e, read_snapshots: miss_snaps, ..Default::default() })
}
fn rollback_prepared_edits(written: &[PreparedEdit], created_dirs: &[Vec<PathBuf>], err: String) -> String {
    let mut failed = Vec::new();
    for (p, dirs) in written.iter().zip(created_dirs).rev() {
        let bytes = p.old_bytes.as_deref().unwrap_or(p.old.as_bytes());
        let ok = if p.existed {
            if let Some(m) = fs::symlink_metadata(&p.path).ok().filter(|m| m.file_type().is_file()) {
                #[cfg(unix)]
                let perms = std::os::unix::fs::PermissionsExt::from_mode(std::os::unix::fs::PermissionsExt::mode(&m.permissions()) | 0o200);
                #[cfg(not(unix))]
                let perms = { let mut pm = m.permissions(); pm.set_readonly(false); pm };
                let _ = fs::set_permissions(&p.path, perms);
            }
            write_regular(&p.path, &p.rel, bytes, 0o666).is_ok() && p.old_perms.as_ref().is_none_or(|pm| fs::set_permissions(&p.path, pm.clone()).is_ok())
        } else { fs::remove_file(&p.path).is_ok() };
        for d in dirs { let _ = fs::remove_dir(d); }
        if !ok { failed.push(p.rel.as_str()); }
    }
    if failed.is_empty() { format!("{err}. Earlier files in this batch were restored.") }
    else { format!("{err}; rollback failed for: {}", failed.join(", ")) }
}
fn strip_line_number_prefixes(text: &str, expected: Option<(usize, &str)>) -> Option<(String, usize, &'static str)> {
    const DELIMS: [&str; 6] = [": ", "| ", " ", "\t", ":", "|"];
    let mut out = String::with_capacity(text.len());
    let (mut first_num, mut prev_num, mut delim) = (None, None::<usize>, None::<&'static str>);
    for chunk in text.split_inclusive('\n') {
        let (line, end) = split_line_ending(chunk);
        if line.is_empty() { out.push_str(end); continue; }
        let trimmed = line.trim_start_matches(' ');
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=6).contains(&digits) { return None; }
        let (num, rest) = (trimmed[..digits].parse::<usize>().ok()?, &trimmed[digits..]);
        let (d, body) = if let Some(d) = delim { (d, rest.strip_prefix(d)?) }
        else if let Some((_, want)) = expected { let &d = DELIMS.iter().find(|&&c| c == want)?; (d, rest.strip_prefix(d)?) }
        else { DELIMS.iter().find_map(|&d| rest.strip_prefix(d).map(|b| (d, b)))? };
        if expected.is_some_and(|(wf, _)| first_num.is_none() && num != wf) || prev_num.is_some_and(|p| num != p.saturating_add(1)) { return None; }
        first_num.get_or_insert(num);
        (prev_num, delim) = (Some(num), Some(d));
        out.push_str(body);
        out.push_str(end);
    }
    let (first, d) = (first_num?, delim?);
    (expected.is_some() || !out.is_empty()).then_some((out, first, d))
}
struct WalkEntry<'a> {
    #[cfg(unix)] dir: &'a Path,
    #[cfg(unix)] dfd: libc::c_int,
    #[cfg(unix)] nb: &'a [u8],
    #[cfg(unix)] c_ptr: *const libc::c_char,
    #[cfg(unix)] is_lnk: bool,
    #[cfg(not(unix))] path: &'a Path,
    #[cfg(not(unix))] entry: &'a ignore::DirEntry,
}
impl WalkEntry<'_> {
    fn matches(&self, ext: Option<&[u8]>, fm: Option<&globset::GlobMatcher>, base: &Path, name_too: bool) -> bool {
        #[cfg(unix)]
        {
            if let Some(e) = ext { return matches_ext_bytes(self.nb, e); }
            let Some(m) = fm else { return true };
            let name = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(self.nb);
            (name_too && m.is_match(Path::new(name))) || m.is_match(self.dir.strip_prefix(base).unwrap_or(self.dir).join(name))
        }
        #[cfg(not(unix))]
        {
            let name = self.path.file_name();
            if let Some(e) = ext { return name.and_then(OsStr::to_str).is_some_and(|n| matches_ext_bytes(n.as_bytes(), e)); }
            let Some(m) = fm else { return true };
            (name_too && name.is_some_and(|n| m.is_match(Path::new(n)))) || m.is_match(self.path.strip_prefix(base).unwrap_or(self.path))
        }
    }
    fn full(&self) -> PathBuf {
        #[cfg(unix)] { use std::os::unix::ffi::OsStrExt; self.dir.join(OsStr::from_bytes(self.nb)) }
        #[cfg(not(unix))] { self.path.to_path_buf() }
    }
    fn check_scope(&self, sc: &Path) -> Option<Option<PathBuf>> {
        #[cfg(unix)] {
            if !self.is_lnk { return Some(None); }
            let f = self.full();
            f.canonicalize().is_ok_and(|p| p.starts_with(sc)).then_some(Some(f))
        }
        #[cfg(not(unix))] { let _ = sc; Some(None) }
    }
    fn mtime(&self) -> (i64, i64) {
        #[cfg(unix)] {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            if unsafe { libc::fstatat(self.dfd, self.c_ptr, st.as_mut_ptr(), 0) } == 0 {
                let s = unsafe { st.assume_init() };
                #[allow(clippy::unnecessary_cast)]
                return (s.st_mtime as i64, s.st_mtime_nsec as i64);
            }
            (0, 0)
        }
        #[cfg(not(unix))] {
            self.entry.metadata().ok().and_then(|m| m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64))
        }
    }
    fn read_bounded<'b>(&self, buf: &'b mut Vec<u8>) -> Result<&'b [u8], usize> {
        #[cfg(unix)]
        let mut file = {
            let fd = unsafe { libc::openat(self.dfd, self.c_ptr, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
            if fd < 0 { return Err(4); }
            unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) }
        };
        #[cfg(not(unix))]
        let mut file = fs::File::open(self.path).map_err(|_| 4usize)?;
        buf.clear();
        file.by_ref().take(65_536).read_to_end(buf).map_err(|_| 4usize)?;
        if buf.len() >= 65_536 {
            if file.metadata().map_err(|_| 4usize)?.len() > MAX_FILE_BYTES { return Err(2); }
            file.take(MAX_FILE_BYTES - 65_536 + 1).read_to_end(buf).map_err(|_| 4usize)?;
            if buf.len() as u64 > MAX_FILE_BYTES { return Err(2); }
        }
        Ok(buf.as_slice())
    }
}
#[cfg(not(unix))]
mod unix_walk {
    use super::*;
    pub(super) fn run<S: Default + 'static, F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static, FL: Fn(S) + Send + Sync + 'static>(
        sc: &Path, walk_root: &Path, _: &Path, on_file: F, flush: FL,
    ) {
        let canon = walk_root.canonicalize().unwrap_or_else(|_| walk_root.to_path_buf());
        let in_repo = canon.ancestors().any(|d| d.join(".git").exists() || d.join(".jj").exists());
        let mut w = ignore::WalkBuilder::new(walk_root);
        w.hidden(false).require_git(false).parents(in_repo).git_ignore(true).git_exclude(in_repo).git_global(in_repo)
            .filter_entry(|e| e.file_name() != OsStr::new(".git")).max_depth(Some(24));
        w.threads(walk_threads()).build_parallel().run(|| {
            let mut buf = Vec::new();
            Box::new(move |entry| {
                if let Ok(e) = entry {
                    let is_f = e.file_type().map_or_else(|| e.path().is_file(), |t| t.is_file() || (t.is_symlink() && e.path().is_file()));
                    if is_f && (!e.path_is_symlink() || e.path().canonicalize().is_ok_and(|p| p.starts_with(sc))) {
                        let mut st = S::default();
                        on_file(&mut st, WalkEntry { path: e.path(), entry: &e }, &mut buf);
                        flush(st);
                    }
                }
                ignore::WalkState::Continue
            })
        });
    }
}
pub(crate) fn global_gitignore() -> Option<&'static Gitignore> {
    static G: OnceLock<Option<Gitignore>> = OnceLock::new();
    G.get_or_init(|| { let (g, _) = Gitignore::global(); (!g.is_empty()).then_some(g) }).as_ref()
}
#[cfg(unix)]
struct FdGuard(libc::c_int);
#[cfg(unix)]
impl Drop for FdGuard { fn drop(&mut self) { unsafe { libc::close(self.0); } } }
#[cfg(all(unix, not(target_os = "linux")))]
struct DirGuard(*mut libc::DIR);
#[cfg(all(unix, not(target_os = "linux")))]
impl Drop for DirGuard { fn drop(&mut self) { unsafe { libc::closedir(self.0); } } }
#[cfg(target_os = "linux")]
fn visit_dir_fd(fd: libc::c_int, mut cb: impl FnMut(libc::c_int, &[u8], *const libc::c_char, u8) -> bool) {
    #[repr(align(8))]
    struct Buf([u8; 8192]);
    let mut buf = Buf([0u8; 8192]);
    'outer: loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.0.as_mut_ptr(), buf.0.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            break;
        }
        if n == 0 { break; }
        let (n, mut off) = (n as usize, 0usize);
        while off + 19 < n {
            let reclen = u16::from_ne_bytes([buf.0[off + 16], buf.0[off + 17]]) as usize;
            if reclen < 20 || off + reclen > n { break; }
            let Some(nul) = memchr::memchr(0, &buf.0[off + 19..off + reclen]) else { break };
            let nb = &buf.0[off + 19..off + 19 + nul];
            let np = nb.as_ptr().cast::<libc::c_char>();
            if !cb(fd, nb, np, buf.0[off + 18]) { break 'outer; }
            off += reclen;
        }
    }
}
#[cfg(unix)]
fn visit_dir_with_fd<T>(
    dir: &Path, state: &mut T,
    mut cb: impl FnMut(&mut T, libc::c_int, &[u8], *const libc::c_char, u8) -> bool,
    on_done: impl FnOnce(&mut T, libc::c_int),
) -> Option<()> {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    #[cfg(target_os = "linux")]
    let (dfd, _guard) = {
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 { return None; }
        let g = FdGuard(fd);
        visit_dir_fd(fd, |d, nb, np, dt| cb(state, d, nb, np, dt));
        (fd, g)
    };
    #[cfg(not(target_os = "linux"))]
    let (dfd, _guard) = {
        let d = unsafe { libc::opendir(cpath.as_ptr()) };
        if d.is_null() { return None; }
        let g = DirGuard(d);
        let dfd = unsafe { libc::dirfd(d) };
        loop {
            let ent = unsafe { libc::readdir(d) };
            if ent.is_null() { break; }
            let np = unsafe { (*ent).d_name.as_ptr() };
            if !cb(state, dfd, unsafe { std::ffi::CStr::from_ptr(np) }.to_bytes(), np, unsafe { (*ent).d_type }) { break; }
        }
        (dfd, g)
    };
    on_done(state, dfd);
    Some(())
}
#[cfg(unix)]
pub(crate) fn visit_dir_raw(dir: &Path, mut cb: impl FnMut(libc::c_int, &[u8], *const libc::c_char, u8) -> bool) -> Option<()> {
    visit_dir_with_fd(dir, &mut (), |(), d, nb, np, dt| cb(d, nb, np, dt), |(), _| {})
}
pub(crate) fn par_pool_run(n: usize, work: Arc<dyn Fn() + Send + Sync>) {
    #[cfg(unix)]
    unix_walk::par_run(n, work);
    #[cfg(not(unix))]
    { let _ = n; work(); }
}
#[cfg(unix)]
mod unix_walk {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{atomic::Ordering::{AcqRel, Acquire}, Condvar};

    struct Pool { q: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>, cv: Condvar, threads: AtomicUsize }
    fn pool() -> &'static Arc<Pool> {
        static POOL: OnceLock<Arc<Pool>> = OnceLock::new();
        POOL.get_or_init(|| {
            let p = Arc::new(Pool { q: Mutex::new(Vec::with_capacity(32)), cv: Condvar::new(), threads: AtomicUsize::new(0) });
            let spawned = (0..walk_threads()).filter(|_| {
                let wp = p.clone();
                std::thread::Builder::new().name("omx-walk".into()).spawn(move || loop {
                    let task = {
                        let mut q = lock(&wp.q);
                        while q.is_empty() { q = wp.cv.wait(q).unwrap_or_else(|e| e.into_inner()); }
                        q.pop().unwrap()
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task()));
                }).is_ok()
            }).count();
            p.threads.store(spawned, Relaxed);
            p
        })
    }
    impl Pool {
        fn submit(&self, n: usize, mut mk: impl FnMut() -> Arc<dyn Fn() + Send + Sync>) {
            { let mut pq = lock(&self.q); for _ in 0..n { pq.push(mk()); } }
            if n == 1 { self.cv.notify_one(); } else { self.cv.notify_all(); }
        }
    }
    struct Barrier { pending: AtomicUsize, done: Mutex<bool>, cv: Condvar }
    impl Barrier {
        fn new(n: usize) -> Self { Self { pending: AtomicUsize::new(n), done: Mutex::new(false), cv: Condvar::new() } }
        fn dec(&self) {
            if self.pending.fetch_sub(1, AcqRel) == 1 {
                *lock(&self.done) = true;
                self.cv.notify_all();
            }
        }
        fn wait(&self) {
            if self.pending.load(Acquire) != 0 {
                let mut d = lock(&self.done);
                while !*d { d = self.cv.wait(d).unwrap_or_else(|e| e.into_inner()); }
            }
        }
    }
    struct DecGuard<'a>(&'a Barrier);
    impl Drop for DecGuard<'_> { fn drop(&mut self) { self.0.dec(); } }
    struct WorkerGuard<'a>(&'a AtomicUsize);
    impl Drop for WorkerGuard<'_> { fn drop(&mut self) { self.0.fetch_sub(1, AcqRel); } }
    pub(super) fn par_run(n: usize, work: Arc<dyn Fn() + Send + Sync>) {
        let p = pool();
        let spawn = n.saturating_sub(1).min(p.threads.load(Relaxed));
        if spawn == 0 { work(); return; }
        let bar = Arc::new(Barrier::new(spawn));
        p.submit(spawn, || { let (w, b) = (work.clone(), bar.clone()); Arc::new(move || { let _g = DecGuard(&b); w(); }) });
        work();
        bar.wait();
    }
    struct Scratch { names: Vec<u8>, ents: Vec<(u32, u32, u8)>, buf: Vec<u8> }
    thread_local! {
        static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch { names: Vec::with_capacity(4096), ents: Vec::with_capacity(128), buf: Vec::new() });
    }
    type IgLevel = (Option<Arc<Gitignore>>, Option<Arc<Gitignore>>);
    fn load_ig_pair(base: &Path, gi: bool, ig: bool) -> Option<IgLevel> {
        let load = |on: bool, n: &str| {
            on.then(|| {
                let p = base.join(n);
                p.is_file().then(|| { let (r, _) = Gitignore::new(&p); (!r.is_empty()).then(|| Arc::new(r)) }).flatten()
            }).flatten()
        };
        let (g, i) = (load(gi, ".gitignore"), load(ig, ".ignore"));
        (g.is_some() || i.is_some()).then_some((g, i))
    }
    struct IgCfg { repo_root: Option<PathBuf>, exclude: Option<Arc<Gitignore>>, global: Option<&'static Gitignore>, remap: Option<(PathBuf, PathBuf)> }
    impl IgCfg {
        fn build(scope_canon: &Path, walk_root: &Path, canon: &Path) -> (Self, Vec<IgLevel>) {
            let repo_root = canon.ancestors().find(|d| d.join(".git").exists() || d.join(".jj").exists()).map(Path::to_path_buf);
            let exclude = repo_root.as_deref().and_then(|rr| {
                let dg = rr.join(".git");
                let cd = if dg.is_dir() { dg } else { crate::notes::resolve_git_dirs(rr).map_or(dg, |(_, _, c)| c) };
                let ex = cd.join("info/exclude");
                ex.is_file().then(|| {
                    let mut gb = ignore::gitignore::GitignoreBuilder::new(rr);
                    let _ = gb.add(&ex);
                    gb.build().ok().filter(|g| !g.is_empty()).map(Arc::new)
                }).flatten()
            });
            let mut levels = Vec::new();
            let anc_top = repo_root.as_deref().unwrap_or(scope_canon);
            if let Ok(rel) = canon.strip_prefix(anc_top) {
                let mut cur = anc_top.to_path_buf();
                for comp in rel.components() {
                    levels.extend(load_ig_pair(&cur, true, true));
                    cur.push(comp);
                }
            }
            let global = repo_root.as_ref().and_then(|_| global_gitignore());
            let remap = (walk_root != canon).then(|| (walk_root.to_path_buf(), canon.to_path_buf()));
            (Self { repo_root, exclude, global, remap }, levels)
        }
        fn map_path<'a>(&self, raw: &'a Path) -> Cow<'a, Path> {
            self.remap.as_ref().and_then(|(f, t)| raw.strip_prefix(f).ok().map(|r| Cow::Owned(t.join(r)))).unwrap_or(Cow::Borrowed(raw))
        }
        fn dropped(&self, levels: &[IgLevel], raw_path: &Path, is_dir: bool) -> bool {
            let path = self.map_path(raw_path);
            let hit = |r: &Gitignore, p: &Path| { let m = r.matched(p, is_dir); (!m.is_none()).then(|| m.is_ignore()) };
            for (gi, ig) in levels.iter().rev() {
                for r in [ig, gi].into_iter().flatten() { if let Some(v) = hit(r, &path) { return v; } }
            }
            if let Some(v) = self.exclude.as_deref().and_then(|r| hit(r, &path)) { return v; }
            self.global.zip(self.repo_root.as_deref()).and_then(|(g, rr)| hit(g, path.strip_prefix(rr).unwrap_or(&path))).unwrap_or(false)
        }
    }
    struct DirWork { dir: PathBuf, depth: usize, levels: Vec<IgLevel> }
    struct Job<S, F, FL> { cfg: IgCfg, work: Mutex<Vec<DirWork>>, bar: Barrier, workers: AtomicUsize, on_file: F, flush: FL, _m: std::marker::PhantomData<fn() -> S> }
    pub(super) fn run<S: Default + 'static, F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static, FL: Fn(S) + Send + Sync + 'static>(
        scope_canon: &Path, walk_root: &Path, canon: &Path, on_file: F, flush: FL,
    ) {
        let Ok(meta) = fs::metadata(walk_root) else { return };
        if meta.is_file() {
            if let Ok(cp) = CString::new(walk_root.as_os_str().as_bytes()) {
                let mut st = S::default();
                let nb = walk_root.file_name().map_or(&b""[..], OsStr::as_bytes);
                let we = WalkEntry { dir: walk_root.parent().unwrap_or(Path::new("")), dfd: libc::AT_FDCWD, nb, c_ptr: cp.as_ptr(), is_lnk: false };
                SCRATCH.with(|sc| on_file(&mut st, we, &mut sc.borrow_mut().buf));
                flush(st);
            }
            return;
        }
        if !meta.is_dir() { return; }
        let (cfg, init_levels) = IgCfg::build(scope_canon, walk_root, canon);
        let job = Arc::new(Job {
            cfg, work: Mutex::new(vec![DirWork { dir: walk_root.to_path_buf(), depth: 0, levels: init_levels }]),
            bar: Barrier::new(1), workers: AtomicUsize::new(0), on_file, flush, _m: std::marker::PhantomData,
        });
        job.drain();
        job.bar.wait();
    }
    fn stat_ft(dfd: libc::c_int, c_ptr: *const libc::c_char, flags: libc::c_int) -> Option<libc::mode_t> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        (unsafe { libc::fstatat(dfd, c_ptr, st.as_mut_ptr(), flags) } == 0).then(|| unsafe { st.assume_init().st_mode } & libc::S_IFMT)
    }
    fn classify(dfd: libc::c_int, c_ptr: *const libc::c_char, dt: u8) -> Option<(bool, bool)> {
        match dt {
            libc::DT_REG => Some((false, false)),
            libc::DT_DIR => Some((true, false)),
            libc::DT_LNK => (stat_ft(dfd, c_ptr, 0) == Some(libc::S_IFREG)).then_some((false, true)),
            libc::DT_UNKNOWN => match stat_ft(dfd, c_ptr, libc::AT_SYMLINK_NOFOLLOW)? {
                libc::S_IFREG => Some((false, false)),
                libc::S_IFDIR => Some((true, false)),
                libc::S_IFLNK => classify(dfd, c_ptr, libc::DT_LNK),
                _ => None,
            },
            _ => None,
        }
    }
    impl<S: Default + 'static, F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static, FL: Fn(S) + Send + Sync + 'static> Job<S, F, FL> {
        fn wake_pool(self: &Arc<Self>, rem: usize) {
            let target = rem.min(pool().threads.load(Relaxed));
            if target == 0 { return; }
            let wake = loop {
                let cur = self.workers.load(Acquire);
                if cur >= target { return; }
                if self.workers.compare_exchange_weak(cur, target, AcqRel, Acquire).is_ok() { break target - cur; }
            };
            pool().submit(wake, || { let j2 = self.clone(); Arc::new(move || { let _wg = WorkerGuard(&j2.workers); j2.drain(); }) });
        }
        fn drain(self: &Arc<Self>) {
            let mut local = S::default();
            let mut cur = lock(&self.work).pop();
            while let Some(item) = cur {
                let _guard = DecGuard(&self.bar);
                let mut pushed = Vec::new();
                SCRATCH.with(|sc| {
                    let Scratch { names, ents, buf } = &mut *sc.borrow_mut();
                    names.clear(); ents.clear();
                    let mut st = (names, ents, false, false);
                    let _ = visit_dir_with_fd(
                        &item.dir,
                        &mut st,
                        |(names, ents, saw_gi, saw_ig), _, nb, _, dt| {
                            if nb != b"." && nb != b".." && nb != b".git" {
                                if nb == b".gitignore" { *saw_gi = true; } else if nb == b".ignore" { *saw_ig = true; }
                                let off = names.len() as u32;
                                names.extend_from_slice(nb); names.push(0);
                                ents.push((off, nb.len() as u32, dt));
                            }
                            true
                        },
                        |(names, ents, saw_gi, saw_ig), dfd| {
                            let mut levels = item.levels;
                            if *saw_gi || *saw_ig { levels.extend(load_ig_pair(&self.cfg.map_path(&item.dir), *saw_gi, *saw_ig)); }
                            let has_rules = !levels.is_empty() || self.cfg.exclude.is_some() || self.cfg.global.is_some();
                            let mut sp = if has_rules { item.dir.clone() } else { PathBuf::new() };
                            for &(off, len, dt) in ents.iter() {
                                let nb = &names[off as usize..(off + len) as usize];
                                let c_ptr = unsafe { names.as_ptr().add(off as usize).cast::<libc::c_char>() };
                                let Some((is_dir, is_lnk)) = classify(dfd, c_ptr, dt) else { continue };
                                if has_rules {
                                    sp.push(OsStr::from_bytes(nb));
                                    let drop_it = self.cfg.dropped(&levels, &sp, is_dir);
                                    sp.pop();
                                    if drop_it { continue; }
                                }
                                if is_dir {
                                    if item.depth + 1 < 24 {
                                        pushed.push(DirWork { dir: item.dir.join(OsStr::from_bytes(nb)), depth: item.depth + 1, levels: levels.clone() });
                                    }
                                } else {
                                    (self.on_file)(&mut local, WalkEntry { dir: &item.dir, dfd, nb, c_ptr, is_lnk }, buf);
                                }
                            }
                        },
                    );
                });
                let (k, rem, next) = {
                    let mut w = lock(&self.work);
                    let k = pushed.len();
                    if k > 0 { self.bar.pending.fetch_add(k, Relaxed); w.extend(pushed); }
                    (k, w.len(), w.pop())
                };
                if k > 0 { self.wake_pool(rem); }
                cur = next;
                if cur.is_none() { (self.flush)(std::mem::take(&mut local)); }
            }
        }
    }
}
fn glob_walk_root(root: &Path, pattern: &str) -> PathBuf {
    let lit = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    let Some(i) = pattern[..lit].rfind('/') else { return root.to_path_buf() };
    let p = Path::new(&pattern[..i]);
    if !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_))) { root.join(p) } else { root.to_path_buf() }
}
fn touches_git(rel: &Path) -> bool { rel.components().any(|c| c.as_os_str() == OsStr::new(".git")) }
pub(crate) fn normalize_pattern(mut p: &str) -> &str {
    loop { let t = p.trim_start_matches('/').trim_start_matches("./"); if t == p { return t; } p = t; }
}
fn walk_threads() -> usize { std::thread::available_parallelism().map_or(4, |n| n.get()).min(6) }
fn search_roots(root: &Path, sub: Option<&str>) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let root_canon = root.canonicalize().map_err(|e| format!("cannot resolve project root: {e}"))?;
    let (scope_canon, base) = match sub {
        Some(s) => resolve_scoped_path_with_canon(root, &root_canon, s, false, false, true)?,
        None => (root_canon.clone(), root_canon.clone()),
    };
    if base.strip_prefix(&scope_canon).is_ok_and(touches_git) { return Err(".git is excluded from search".into()); }
    Ok((root_canon, scope_canon, base))
}
fn simple_ext_glob(pat: &str) -> Option<&str> {
    let ext = pat.strip_prefix("**/").unwrap_or(pat).strip_prefix("*.")?;
    (!ext.is_empty() && !ext.contains(['*', '?', '[', ']', '{', '}', '/', '\\', '.'])).then_some(ext)
}
fn matches_ext_bytes(name: &[u8], ext: &[u8]) -> bool {
    name.len() > ext.len() && name[name.len() - ext.len() - 1] == b'.' && &name[name.len() - ext.len()..] == ext
}
fn glob_tool(root: &Path, args: &Value) -> ToolOutcome {
    let Some(pat) = args["pattern"].as_str() else { return ToolOutcome::err("missing required argument: pattern"); };
    let pattern = normalize_pattern(pat);
    if pattern.is_empty() { return ToolOutcome::err("empty glob pattern; give a pattern like \"**/*.rs\""); }
    let matcher = match globset::GlobBuilder::new(pattern).literal_separator(false).build() {
        Ok(g) => g.compile_matcher(), Err(e) => return ToolOutcome::err(format!("invalid glob: {e}")),
    };
    let fast_ext = simple_ext_glob(pattern);
    let sub = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty() && *s != ".");
    let (root_canon, scope_canon, base_root) = match search_roots(root, sub) { Ok(p) => p, Err(e) => return ToolOutcome::err(e) };
    if let Some(p) = sub.filter(|_| !base_root.is_dir()) { return ToolOutcome::err(format!("not a directory: {p}")); }
    let walk_root = glob_walk_root(&base_root, pattern);
    let walk_canon = if walk_root != base_root {
        let canon = walk_root.canonicalize().ok();
        if canon.as_ref().is_some_and(|c| !c.starts_with(&scope_canon)) { return ToolOutcome::err(format!("path escapes the project root: {pattern}")); }
        if walk_root.strip_prefix(&base_root).map_or(true, touches_git) || canon.as_deref().and_then(|c| c.strip_prefix(&scope_canon).ok()).is_some_and(touches_git) {
            return ToolOutcome::err(".git is excluded from search");
        }
        canon.unwrap_or_else(|| walk_root.clone())
    } else { walk_root.clone() };
    let merged = Arc::new(Mutex::new(Vec::new()));
    let (m_flush, has_sub, ext_b) = (merged.clone(), sub.is_some(), fast_ext.map(|s| s.as_bytes().to_vec()));
    let (base_c, rc_c, sc_c) = (base_root.clone(), root_canon.clone(), scope_canon.clone());
    unix_walk::run::<Vec<((i64, i64), String)>, _, _>(
        &scope_canon, &walk_root, &walk_canon,
        move |local, ent, _| {
            if !ent.matches(ext_b.as_deref(), Some(&matcher), &base_c, false) { return; }
            let Some(full_opt) = ent.check_scope(&sc_c) else { return };
            let full = full_opt.unwrap_or_else(|| ent.full());
            let shown = if has_sub { rel_display(&rc_c, &full) } else { full.strip_prefix(&base_c).unwrap_or(&full).to_string_lossy().into_owned() };
            local.push((ent.mtime(), shown));
        },
        move |mut local| if !local.is_empty() { lock(&m_flush).append(&mut local); },
    );
    let mut hits = std::mem::take(&mut *lock(&merged));
    if hits.len() > MAX_RESULTS { hits.select_nth_unstable_by_key(MAX_RESULTS, |h| std::cmp::Reverse(h.0)); }
    let keep = hits.len().min(MAX_RESULTS);
    hits[..keep].sort_by_key(|h| std::cmp::Reverse(h.0));
    let total = hits.len();
    let listed: Vec<String> = hits.into_iter().take(MAX_RESULTS).map(|(_, p)| p).collect();
    if listed.is_empty() { return ToolOutcome::ok("no files matched".into()); }
    let mut out = listed.join("\n");
    if total > MAX_RESULTS { let _ = write!(out, "\n… {} more matches not shown", total - MAX_RESULTS); }
    ToolOutcome::ok(out)
}
const MAX_GREP_LINE_CHARS: usize = 450;
struct GrepHit { before: Vec<(usize, String)>, line: String, after: Vec<(usize, String)> }
fn clip_match_line(line: &str, m_start: usize, m_end: usize, max_bytes: usize) -> String {
    let lead = line.len() - line.trim_start().len();
    let t = line.trim();
    if t.len() <= max_bytes { return t.into(); }
    let ms = m_start.saturating_sub(lead).min(t.len());
    let me = m_end.saturating_sub(lead).min(t.len());
    if me <= max_bytes { return format!("{}…", &t[..floor_char_boundary(t, max_bytes)]); }
    let raw = if me - ms >= max_bytes { ms.saturating_sub(32) } else { ((ms + me) / 2).saturating_sub(max_bytes / 2) };
    let lo = ceil_char_boundary(t, raw.min(t.len().saturating_sub(max_bytes)));
    let hi = floor_char_boundary(t, (lo + max_bytes).min(t.len())).max(lo);
    let (pre, suf) = (if lo > 0 { "…" } else { "" }, if hi < t.len() { "…" } else { "" });
    format!("{pre}{}{suf}", &t[lo..hi])
}
fn push_grep_hit<'a>(
    hits: &mut Vec<(usize, GrepHit)>, ln: usize, line: &str, (ms, me): (usize, usize),
    ctx: usize, all: &mut Option<Vec<&'a str>>, text: &'a str,
) {
    if hits.len() >= MAX_GREP_RESULTS { return; }
    let (before, after) = if ctx > 0 {
        let ls = all.get_or_insert_with(|| text.lines().collect());
        let i = ln - 1;
        let grab = |r: std::ops::Range<usize>| r.map(|k| (k + 1, truncate(ls[k].trim(), MAX_GREP_LINE_CHARS))).collect();
        (grab(i.saturating_sub(ctx)..i), grab((i + 1)..(i + 1 + ctx).min(ls.len())))
    } else { (Vec::new(), Vec::new()) };
    hits.push((ln, GrepHit { before, line: clip_match_line(line, ms, me, MAX_GREP_LINE_CHARS), after }));
}
fn collect_file_hits_spans(
    text: &str, context: usize, mut next_match: impl FnMut(&str, usize) -> Option<Result<(usize, usize), ()>>,
) -> Option<(usize, Vec<(usize, GrepHit)>)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() { return Some((0, Vec::new())); }
    let (mut found, mut hits, mut prev_off, mut cur_ln, mut next_min) = (0usize, Vec::new(), 0usize, 1usize, 0usize);
    let (mut all, mut checked_cr) = (None, false);
    while next_min <= bytes.len() {
        let Some(res) = next_match(text, next_min) else { break };
        let (ms, me) = res.ok()?;
        if !checked_cr {
            if memchr::memchr(b'\r', bytes).is_some() { return None; }
            checked_cr = true;
        }
        if ms == bytes.len() && bytes.ends_with(b"\n") { break; }
        let ls = memchr::memrchr(b'\n', &bytes[..ms]).map_or(0, |p| p + 1);
        cur_ln += memchr::memchr_iter(b'\n', &bytes[prev_off..ls]).count();
        prev_off = ls;
        let re = memchr::memchr(b'\n', &bytes[ms..]).map_or(bytes.len(), |p| ms + p);
        next_min = re + 1;
        found += 1;
        push_grep_hit(&mut hits, cur_ln, &text[ls..re], (ms - ls, me.min(re) - ls), context, &mut all, text);
    }
    Some((found, hits))
}
fn collect_file_hits(text: &str, re: &regex::Regex, fast_re: Option<&regex::Regex>, context: usize) -> (usize, Vec<(usize, GrepHit)>) {
    if let Some(fre) = fast_re {
        let fast = collect_file_hits_spans(text, context, |t, from| {
            fre.find_at(t, from).map(|m| if memchr::memchr(b'\n', m.as_str().as_bytes()).is_some() { Err(()) } else { Ok((m.start(), m.end())) })
        });
        if let Some(res) = fast { return res; }
    }
    let (mut found, mut hits, mut all) = (0usize, Vec::new(), None);
    for (i, line) in text.lines().enumerate() {
        if let Some(m) = re.find(line) {
            found += 1;
            push_grep_hit(&mut hits, i + 1, line, (m.start(), m.end()), context, &mut all, text);
        }
    }
    (found, hits)
}
type GrepByFile = BTreeMap<String, (PathBuf, usize, Vec<(usize, GrepHit)>, Option<String>)>;
fn enclosing_symbol(syms: &[SymbolSpan], ln: usize) -> Option<&SymbolSpan> {
    syms.iter().filter(|s| s.start <= ln && ln <= s.end).min_by_key(|s| s.end - s.start)
}
fn cached_or_read_text<'a>(path: &Path, cached: &'a Option<String>) -> Option<Cow<'a, str>> {
    match cached.as_deref() { Some(t) => Some(Cow::Borrowed(t)), None => read_small_utf8_text(path).map(|(t, _)| Cow::Owned(t)) }
}
fn render_sparse_block_grep(root: &Path, map: &GrepByFile, context: usize) -> Option<(String, Vec<ReadSnapshot>)> {
    let (mut out, mut snaps) = (String::new(), Vec::with_capacity(map.len()));
    for (rel, (path, _, file_hits, cached_text)) in map {
        let text = cached_or_read_text(path, cached_text)?;
        let all: Vec<&str> = text.lines().collect();
        let total = all.len();
        if total == 0 { continue; }
        let (stamp, syms) = (sha256_bytes(text.as_bytes()), scan_structural_symbols(&all));
        let match_map: HashMap<usize, &str> = file_hits.iter().map(|(ln, h)| (*ln, h.line.as_str())).collect();
        let mut spans = Vec::new();
        for &(ln, _) in file_hits {
            let (mut s, mut e) = match enclosing_symbol(&syms, ln) {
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
        let (mut fbuf, mut shown_spans) = (format!("{rel}:\n"), Vec::new());
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if idx > 0 { fbuf.push_str("--\n"); }
            let mut clipped = false;
            for ln in s..=e {
                let raw = all[ln - 1];
                clipped |= raw.len() > MAX_GREP_LINE_CHARS;
                match match_map.get(&ln) {
                    Some(c) if raw.len() > MAX_GREP_LINE_CHARS => { let _ = writeln!(fbuf, "{ln}: {c}"); }
                    Some(_) => push_numbered_line(&mut fbuf, ln, ": ", raw, raw.len(), MAX_GREP_LINE_CHARS),
                    None => push_numbered_line(&mut fbuf, ln, "- ", raw, raw.len(), MAX_GREP_LINE_CHARS),
                }
                if out.len() + fbuf.len() > MAX_GREP_BYTES { return None; }
            }
            if !clipped { shown_spans.push((s, e)); }
        }
        out.push_str(&fbuf);
        if shown_spans.is_empty() { continue; }
        let bytes = all.iter().map(|l| l.len() + 1).sum();
        drop(match_map);
        drop(all);
        let cached = if text.len() <= MAX_READ_CACHE_TEXT_BYTES { CachedLines::from_owned(text.into_owned(), true).0 } else { CachedLines::default() };
        snaps.push(ReadSnapshot::ranged(path.canonicalize().unwrap_or_else(|_| root.join(rel)), stamp, cached, shown_spans, total, bytes, false));
    }
    Some((out, snaps))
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
        let _ = writeln!(out, "--- {unshown_total} more matching file{} ---", pl(unshown_total));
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
        let idx = if total_files > 500 { format!(" (first {} indexed)", unshown.len()) } else { Default::default() };
        let _ = writeln!(out, "--- {unshown_total} more matching files{idx} by dir ---");
        ("dirs", dirs.into_iter().map(|(d, (f, h))| format!("{d} ({f} file{}, {h} hit{})\n", pl(f), pl(h))).collect())
    };
    let mut n = 0;
    for row in &rows {
        if out.len() + row.len() + 24 > cap { break; }
        out.push_str(row); n += 1;
    }
    if n < rows.len() { let _ = writeln!(out, "(+{} more {unit})", rows.len() - n); }
    else if unshown_total > 30 && out.len() + 48 < cap {
        let mut top = String::from("top files: ");
        for (i, &(r, c)) in unshown.iter().take(10).enumerate() {
            let item = format!("{}{r} ({c})", if i == 0 { "" } else { ", " });
            if out.len() + top.len() + item.len() + 1 > cap { break; }
            top.push_str(&item);
        }
        if top.len() > 11 { let _ = writeln!(out, "{top}"); }
    }
    out
}
struct GrepCtx {
    re: regex::Regex, ml_pf: Option<regex::Regex>, use_re_pf: bool,
    lit: Option<memchr::memmem::Finder<'static>>, fm: Option<globset::GlobMatcher>,
    ext: Option<Vec<u8>>, pat_len: usize, context: usize,
    counts: [AtomicUsize; 5], seen: Option<Mutex<HashSet<PathBuf>>>,
    ks: Mutex<(GrepByFile, BTreeMap<String, usize>)>,
}
impl GrepCtx {
    fn push_kept(kept: &mut GrepByFile, rel: String, p: PathBuf, ff: usize, mut fh: Vec<(usize, GrepHit)>, txt: Option<String>) {
        if !kept.is_empty() {
            if kept.len() == 1 { if let Some((_, _, ex, _)) = kept.values_mut().next() { ex.truncate(MAX_GREP_PER_FILE); } }
            fh.truncate(MAX_GREP_PER_FILE);
        }
        insert_top_n(kept, MAX_GREP_RESULTS, rel, (p, ff, fh, (kept.len() < GREP_SPARSE_MAX_FILES).then_some(txt).flatten()));
    }
    fn merge(&self, (local_kept, local_sum): (GrepByFile, BTreeMap<String, usize>)) {
        if local_kept.is_empty() && local_sum.is_empty() { return; }
        let (kept, summary) = &mut *lock(&self.ks);
        for (rel, ff) in local_sum { insert_top_n(summary, 500, rel, ff); }
        for (rel, (p, ff, fh, txt)) in local_kept { Self::push_kept(kept, rel, p, ff, fh, txt); }
    }
    fn scan(&self, data: &[u8], path_fn: impl FnOnce() -> PathBuf, rc: &Path, kept: &mut GrepByFile, summary: &mut BTreeMap<String, usize>) {
        if data.len() > 8_192 && memchr::memchr(0, &data[..8_192]).is_some() { self.counts[3].fetch_add(1, Relaxed); return; }
        let Ok(text) = std::str::from_utf8(data) else { self.counts[3].fetch_add(1, Relaxed); return; };
        let (ff, fh) = if let Some(finder) = &self.lit {
            let nl = self.pat_len;
            match collect_file_hits_spans(text, self.context, |t, from| {
                (from < t.len()).then(|| finder.find(&t.as_bytes()[from..]).map(|r| Ok((from + r, from + r + nl)))).flatten()
            }) {
                Some((0, _)) => return,
                Some(res) => res,
                None => collect_file_hits(text, &self.re, None, self.context),
            }
        } else {
            let pf = self.ml_pf.as_ref().or(self.use_re_pf.then_some(&self.re));
            if pf.is_some_and(|r| !r.is_match(text)) { return; }
            collect_file_hits(text, &self.re, pf, self.context)
        };
        if ff == 0 { return; }
        let path = path_fn();
        let rel = rel_display(rc, &path);
        self.counts[0].fetch_add(ff, Relaxed);
        self.counts[1].fetch_add(1, Relaxed);
        insert_top_n(summary, 500, rel.clone(), ff);
        let txt = (kept.len() < GREP_SPARSE_MAX_FILES && ff <= GREP_SPARSE_MAX_HITS).then(|| text.to_string());
        Self::push_kept(kept, rel, path, ff, fh, txt);
    }
}
fn render_dense_grep(map: &GrepByFile, summary: &BTreeMap<String, usize>, found: usize, files: usize, context: usize) -> String {
    let dense_wide = found > MAX_GREP_RESULTS && files > 20;
    let eff_ctx = if dense_wide { 0 } else if found > MAX_GREP_CONTEXT_CLAMP_HITS { context.min(1) } else { context };
    let (multi, mut out, mut shown_m, mut trunc, mut shown_f) = (files >= 2, String::new(), 0usize, false, HashSet::<&str>::new());
    'render: for (fidx, (rel, (path, ff, fh, cached_text))) in map.iter().enumerate() {
        if shown_m >= MAX_GREP_RESULTS || (dense_wide && shown_f.len() >= 25) { break; }
        let rem = MAX_GREP_RESULTS - shown_m;
        let fcap = if dense_wide { 2.min(rem) } else if multi { MAX_GREP_PER_FILE.min(rem) } else { rem };
        let budget = MAX_GREP_BYTES - usize::from(files > fidx + 1) * (MAX_GREP_BYTES / 6).min(1_200);
        let syms = cached_or_read_text(path, cached_text).map(|t| scan_structural_symbols(&t.lines().collect::<Vec<_>>())).unwrap_or_default();
        let mut lines = BTreeMap::<usize, (bool, &str)>::new();
        for (ln, hit) in &fh[..fh.len().min(fcap)] {
            for &(n, ref t) in &hit.before[hit.before.len().saturating_sub(eff_ctx)..] { lines.entry(n).or_insert((false, t)); }
            for &(n, ref t) in hit.after.iter().take(eff_ctx) { lines.entry(n).or_insert((false, t)); }
            lines.insert(*ln, (true, &hit.line));
        }
        let (mut hdr_emitted, mut prev_ln, mut fshown, mut cur_sym) = (false, None::<usize>, 0usize, None::<(usize, usize)>);
        for (ln, (is_m, txt)) in lines {
            let hdr = if !hdr_emitted { format!("{rel}:\n") } else { Default::default() };
            let sym_hdr = match enclosing_symbol(&syms, ln) {
                Some(s) if cur_sym != Some((s.start, s.end)) => { cur_sym = Some((s.start, s.end)); format!("[in {} (L{}-L{})]\n", truncate(&s.header, 80), s.start, s.end) }
                None => { cur_sym = None; String::new() }
                _ => String::new(),
            };
            let sep = if eff_ctx > 0 && sym_hdr.is_empty() && prev_ln.is_some_and(|p| ln > p + 1) { "--\n" } else { "" };
            let piece = format!("{hdr}{sym_hdr}{sep}{ln}{} {txt}\n", if is_m { ':' } else { '-' });
            if shown_m > 0 && out.len() + piece.len() > budget { trunc = true; break 'render; }
            out.push_str(&piece);
            (hdr_emitted, prev_ln) = (true, Some(ln));
            if is_m { shown_m += 1; fshown += 1; shown_f.insert(rel.as_str()); }
        }
        if multi && *ff > fshown {
            let more = format!("[+{} more in {rel}]\n", *ff - fshown);
            if shown_m > 0 && out.len() + more.len() > budget { trunc = true; break 'render; }
            out.push_str(&more);
        }
    }
    if trunc || found > MAX_GREP_RESULTS {
        out.push_str(&grep_overflow_rollup(summary, &shown_f, files, MAX_GREP_BYTES.saturating_sub(out.len()).min(1_500)));
        let s = if files == 1 { "" } else { "s" };
        let lead = if trunc { "output limit reached after" } else { "the first" };
        let tail = if trunc { "; narrow it with path, glob, or a more specific pattern" } else { ", by path; narrow it with path, glob or a more specific pattern" };
        let _ = writeln!(out, "… {lead} {shown_m} of {found} matches in {files} file{s}{tail}");
    }
    out
}
fn grep_tool(root: &Path, args: &Value) -> ToolOutcome {
    let Some(pattern) = args["pattern"].as_str() else { return ToolOutcome::err("missing required argument: pattern"); };
    let (ic, fixed) = (arg(args, "ignore_case", Value::as_bool).unwrap_or(false), arg(args, "fixed", Value::as_bool).unwrap_or(false));
    let src: Cow<'_, str> = if fixed { Cow::Owned(regex::escape(pattern)) } else { Cow::Borrowed(pattern) };
    let mk_re = |ml: bool| regex::RegexBuilder::new(&src).case_insensitive(ic).multi_line(ml).crlf(ml).size_limit(1 << 20).build();
    let re = match mk_re(false) { Ok(r) => r, Err(e) => return ToolOutcome::err(format!("invalid regex: {e}")) };
    let use_memmem = !ic && !pattern.is_empty() && !pattern.contains(['\n', '\r'])
        && (fixed || !pattern.bytes().any(|b| b"\\^$.|?*+()[]{}".contains(&b)));
    let lit = use_memmem.then(|| memchr::memmem::Finder::new(pattern.as_bytes()).into_owned());
    let simple = fixed || (!pattern.contains("\\A") && !pattern.contains("\\z") && !pattern.contains("(?"));
    let ml_pf = (!fixed && simple && pattern.contains(['^', '$'])).then(|| mk_re(true).ok()).flatten();
    let use_re_pf = simple && !(!fixed && pattern.contains(['^', '$']));
    let path_list: Vec<String> = match &args["path"] {
        Value::Array(arr) if !arr.is_empty() => arr.iter().filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(Into::into)).collect(),
        Value::String(s) if !s.trim().is_empty() => vec![s.trim().into()],
        _ => vec![".".into()],
    };
    if path_list.is_empty() { return ToolOutcome::err("empty path list"); }
    let mut roots = Vec::with_capacity(path_list.len());
    for pa in &path_list {
        match search_roots(root, Some(pa)) { Ok(p) => roots.push(p), Err(e) => return ToolOutcome::err(e) }
    }
    let (fm, fast_ext) = match args["glob"].as_str() {
        Some(g) => {
            let g = normalize_pattern(g);
            if g.is_empty() { return ToolOutcome::err("empty glob filter; give a pattern like \"*.rs\""); }
            let ext = (!g.contains('/')).then(|| simple_ext_glob(g)).flatten();
            match globset::Glob::new(g) { Ok(m) => (Some(m.compile_matcher()), ext), Err(e) => return ToolOutcome::err(format!("invalid glob: {e}")) }
        }
        None => (None, None),
    };
    let context = arg(args, "context", Value::as_u64).unwrap_or(0).min(MAX_GREP_CONTEXT as u64) as usize;
    let ctx = Arc::new(GrepCtx {
        re, ml_pf, use_re_pf, lit, fm, ext: fast_ext.map(|s| s.as_bytes().to_vec()),
        pat_len: pattern.len(), context, counts: Default::default(),
        seen: (roots.len() > 1).then(|| Mutex::new(HashSet::new())),
        ks: Mutex::new((GrepByFile::new(), BTreeMap::new())),
    });
    for (rc, sc, search_root) in &roots {
        let (rc_c, sc_c, c1, c2) = (rc.clone(), sc.clone(), ctx.clone(), ctx.clone());
        unix_walk::run::<(GrepByFile, BTreeMap<String, usize>), _, _>(
            sc, search_root, search_root,
            move |(kept, summary), ent, buf| {
                if !ent.matches(c1.ext.as_deref(), c1.fm.as_ref(), &sc_c, true) { return; }
                let Some(mut full_opt) = ent.check_scope(&sc_c) else { return };
                if let Some(sf) = &c1.seen {
                    let full = full_opt.get_or_insert_with(|| ent.full());
                    if !lock(sf).insert(full.clone()) { return; }
                }
                match ent.read_bounded(buf) {
                    Ok(data) => c1.scan(data, || full_opt.take().unwrap_or_else(|| ent.full()), &rc_c, kept, summary),
                    Err(ci) => { c1.counts[ci].fetch_add(1, Relaxed); }
                }
            },
            move |local| c2.merge(local),
        );
    }
    let [found, files, too_large, not_text, unreadable] = std::array::from_fn(|i| ctx.counts[i].load(Relaxed));
    let skipped = skipped_note(too_large, not_text, unreadable);
    let (file_hits_map, summary) = std::mem::take(&mut *lock(&ctx.ks));
    if file_hits_map.is_empty() { return ToolOutcome::ok(skipped.map_or_else(|| "no matches".into(), |n| format!("no matches\n{n}"))); }
    let add_skip = |out: &mut String| if let Some(n) = &skipped { let _ = writeln!(out, "{n}"); };
    if arg(args, "files_only", Value::as_bool).unwrap_or(false) {
        let (mut out, mut shown) = (String::new(), 0usize);
        for (rel, n) in &summary {
            let line = format!("{rel} ({n})\n");
            if shown > 0 && out.len() + line.len() > MAX_GREP_BYTES { break; }
            out.push_str(&line); shown += 1;
        }
        if files > shown { let _ = writeln!(out, "… {shown} of {files} matching files shown ({found} total matches); narrow with path or glob"); }
        add_skip(&mut out);
        return ToolOutcome::ok(out);
    }
    if found <= GREP_SPARSE_MAX_HITS && files <= GREP_SPARSE_MAX_FILES {
        if let Some((mut out, snaps)) = render_sparse_block_grep(root, &file_hits_map, context) {
            add_skip(&mut out);
            return ToolOutcome { ok: true, output: out, read_snapshots: snaps, ..Default::default() };
        }
    }
    let mut out = render_dense_grep(&file_hits_map, &summary, found, files, context);
    add_skip(&mut out);
    ToolOutcome::ok(out)
}
fn skipped_note(too_large: usize, not_text: usize, unreadable: usize) -> Option<String> {
    let files = |n: usize| if n == 1 { "1 file".into() } else { format!("{n} files") };
    let mut r = Vec::new();
    if too_large > 0 { r.push(format!("{} over {} MB", files(too_large), MAX_FILE_BYTES as f64 / 1e6)); }
    if not_text > 0 { r.push(format!("{} not UTF-8 text", files(not_text))); }
    if unreadable > 0 { r.push(format!("{} unreadable", files(unreadable))); }
    (!r.is_empty()).then(|| format!("… not searched: {}", r.join(", ")))
}
fn kept_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes { text } else { from_a_line_start(&text[ceil_char_boundary(text, text.len() - max_bytes)..]) }
}
fn kept_head(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes { text } else { to_a_line_end(&text[..floor_char_boundary(text, max_bytes)]) }
}
fn from_a_line_start(text: &str) -> &str { match text.find('\n') { Some(nl) if nl < 200 => &text[nl + 1..], _ => text } }
fn to_a_line_end(text: &str) -> &str { match text.rfind('\n') { Some(nl) if text.len() - nl <= 200 => &text[..nl + 1], _ => text } }
fn omission_marker(omitted: u64) -> String { format!("[… {omitted} bytes omitted …]\n") }
fn kept_stream(stream: &execution::CapturedStream, text: &str, share: usize) -> (String, bool) {
    let whole = !stream_was_truncated(stream);
    if whole && text.len() <= share { return (text.into(), false); }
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
        let v = chunk.valid().len();
        if sl + v >= shown { return pl + (shown - sl); }
        (pl, sl) = (pl + v, sl + v);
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
fn collapse_cr_line(line: &str) -> Cow<'_, str> {
    let (body, eol) = split_line_ending(line);
    if !body.contains('\r') { return Cow::Borrowed(line); }
    let (mut out, mut cur) = (String::new(), "");
    for seg in body.split('\r') {
        if cur.len() > CR_OVERWRITE_MAX_BYTES { out.push_str(cur); out.push('\r'); cur = seg; }
        else if !seg.is_empty() { cur = seg; }
    }
    out.push_str(cur);
    out.push_str(eol);
    Cow::Owned(out)
}
fn clean_line_piece(line: &str, ansi: bool, cr: bool) -> Cow<'_, str> {
    let s = if ansi { strip_ansi(line) } else { Cow::Borrowed(line) };
    if !cr { return s; }
    match s {
        Cow::Borrowed(b) => collapse_cr_line(b),
        Cow::Owned(o) => match collapse_cr_line(&o) { Cow::Borrowed(_) => Cow::Owned(o), Cow::Owned(c) => Cow::Owned(c) },
    }
}
fn trim_line(line: &str) -> &str { strip_line_ending(line).trim_end_matches('\r').trim() }
fn is_important_line(t: &str) -> bool {
    static KEEP: OnceLock<regex::Regex> = OnceLock::new();
    KEEP.get_or_init(|| regex::Regex::new("FAIL|ERROR|Error|error[:\\[]|warning|WARNING|Traceback|Exception|panic|assert|diff|fatal:").unwrap()).is_match(t)
}
fn is_passing_or_progress_line(line: &str) -> bool {
    let t = trim_line(line);
    if t.is_empty() || is_important_line(t) { return false; }
    let dots = t.bytes().take_while(|b| matches!(b, b'.' | b's' | b'x')).count();
    if dots >= 15 {
        let r = t[dots..].trim();
        if r.is_empty() || (r.starts_with('[') && r.ends_with("%]") && r[1..r.len() - 2].bytes().all(|b| b.is_ascii_digit() || b == b' ')) { return true; }
    }
    let dl = t.strip_prefix("Downloading ").is_some_and(|r| {
        let w = r.split_whitespace().next().unwrap_or("");
        r.starts_with("http://") || r.starts_with("https://")
            || [".whl", ".tar.gz", ".tgz", ".zip", ".tar.bz2", ".tar.xz"].iter().any(|s| w.ends_with(s))
            || (r.contains(" (") && [" B)", " kB)", " MB)", " GB)"].iter().any(|s| r.ends_with(s)))
    });
    ["✔ ", "✓ ", "PASS ", "--- PASS:", "Requirement already satisfied:"].iter().any(|p| t.starts_with(p))
        || dl
        || t.strip_prefix("Using cached ").is_some_and(|r| r.split_whitespace().next().is_some_and(|w| w.contains(['.', '-', '/'])))
        || ((t.starts_with("Unpacking ") || t.starts_with("Setting up ")) && t.contains(" (") && t.contains(')'))
        || (t.starts_with("test ") && t.ends_with(" ... ok"))
        || (t.contains("::") && (t.starts_with("PASSED ") || t.ends_with(" PASSED") || t.contains(" PASSED ")))
}
fn condense_passing_runs<'a>(text: Cow<'a, str>, prev: Vec<[usize; 4]>, map: bool) -> (Cow<'a, str>, Vec<[usize; 4]>) {
    let (s, mut out, mut spans) = (&*text, String::new(), Vec::new());
    let (mut copied, mut pos, mut run) = (0usize, 0usize, Vec::<(usize, usize)>::new());
    let push_seg = |out: &mut String, spans: &mut Vec<[usize; 4]>, seg: &str, r0, r1| {
        let c0 = out.len();
        out.push_str(seg);
        if map { spans.push([c0, out.len(), map_clean_to_raw(&prev, r0), map_clean_to_raw(&prev, r1)]); }
    };
    let flush = |out: &mut String, spans: &mut Vec<[usize; 4]>, from, to| {
        if from >= to { return; }
        if !map { out.push_str(&s[from..to]); return; }
        let mut off = from;
        for l in s[from..to].split_inclusive('\n') { push_seg(out, spans, l, off, off + l.len()); off += l.len(); }
    };
    for item in s.split_inclusive('\n').map(Some).chain([None]) {
        if let Some(l) = item { if is_passing_or_progress_line(l) { run.push((pos, pos + l.len())); pos += l.len(); continue; } }
        if run.len() >= 5 {
            let ((fs, fe), (ls, le)) = (run[0], run[run.len() - 1]);
            flush(&mut out, &mut spans, copied, fs);
            push_seg(&mut out, &mut spans, &s[fs..fe], fs, fe);
            push_seg(&mut out, &mut spans, &format!("[... {} passing/progress lines collapsed ...]\n", run.len() - 2), fe, ls);
            push_seg(&mut out, &mut spans, &s[ls..le], ls, le);
            copied = le;
        }
        run.clear();
        if let Some(l) = item { pos += l.len(); }
    }
    if copied == 0 { return (text, prev); }
    flush(&mut out, &mut spans, copied, s.len());
    (Cow::Owned(out), spans)
}
fn clean_runs(raw: &str, strip: bool, map: bool) -> (Cow<'_, str>, Vec<[usize; 4]>) {
    fn line_key(s: &str) -> &str { strip_line_ending(s).trim_end_matches('\r') }
    let bare_cr = raw.as_bytes().windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n') || raw.ends_with('\r');
    let (ansi, cr) = (strip && raw.contains('\x1b'), strip && bare_cr);
    let flush = |out: &mut String, spans: &mut Vec<[usize; 4]>, from, to| {
        if !map && !cr { out.push_str(&if ansi { strip_ansi(&raw[from..to]) } else { Cow::Borrowed(&raw[from..to]) }); return; }
        let mut r0 = from;
        for r in raw[from..to].split_inclusive('\n') {
            let c0 = out.len();
            out.push_str(&clean_line_piece(r, ansi, cr));
            if map { spans.push([c0, out.len(), r0, r0 + r.len()]); }
            r0 += r.len();
        }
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
                let _ = write!(out, "{first_clean}[repeated {} more times]{}", n - 1, if nl { "\n" } else { "" });
                if map { spans.push([c0, out.len(), run_r0, pos]); }
                copied = pos;
            }
            if let Some(c) = cleaned { (clean_len, first_clean, run_r0, n) = (c.len(), c, pos, 1); }
        }
        if let Some(r) = item { (nl, pos) = (r.ends_with('\n'), pos + r.len()); }
    }
    let (mid, mid_spans) = if copied == 0 && !(ansi || cr) { (Cow::Borrowed(raw), spans) }
    else { flush(&mut out, &mut spans, copied, raw.len()); (Cow::Owned(out), spans) };
    condense_passing_runs(mid, mid_spans, map)
}
#[cfg(test)]
fn collapse_repeated_lines(text: &str) -> Cow<'_, str> { clean_runs(text, false, false).0 }
fn clean_output(text: &str) -> Cow<'_, str> { clean_runs(text, true, false).0 }
fn captured_text(s: &execution::CapturedStream) -> String { clean_output(&String::from_utf8_lossy(&s.rendered_bytes())).into_owned() }
fn stream_was_truncated(s: &execution::CapturedStream) -> bool { s.total_bytes > s.head.len().saturating_add(s.tail.len()) as u64 }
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
fn select_failure_highlights(log_text: &str, final_preview: &str, unshrunk: &str, max_bytes: usize) -> Option<String> {
    if max_bytes <= FAILURE_HIGHLIGHTS_HEADER.len() { return None; }
    let existing: HashSet<&str> = final_preview.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut seen = HashSet::new();
    let (mut out, mut count) = (String::from(FAILURE_HIGHLIGHTS_HEADER), 0usize);
    for trimmed in unshrunk.lines().chain(log_text.lines()).map(str::trim) {
        if !is_failure_highlight_line(trimmed) || existing.contains(trimmed) { continue; }
        let disp = truncate(trimmed, 240);
        if existing.contains(disp.as_str()) || !seen.insert(disp.clone()) { continue; }
        if out.len() + disp.len() + 1 > max_bytes {
            if count == 0 {
                let cut = floor_char_boundary(&disp, max_bytes.saturating_sub(out.len() + 1));
                if cut > 0 { out.push_str(&disp[..cut]); out.push('\n'); count += 1; }
            }
            break;
        }
        out.push_str(&disp); out.push('\n'); count += 1;
    }
    (count > 0).then_some(out)
}
fn is_distill_boilerplate_line(lines: &[&str], idx: usize) -> Option<usize> {
    let line = lines[idx];
    let t = trim_line(line);
    if t.is_empty() { return None; }
    if let Some(n) = t.strip_prefix("[... ").and_then(|s| s.strip_suffix(" passing/progress lines collapsed ...]")).and_then(|s| s.parse().ok()) {
        return Some(n);
    }
    if is_important_line(t) { return None; }
    if let Some(name) = t.strip_prefix("=== RUN").map(str::trim_start).filter(|s| !s.is_empty()) {
        let pass = lines.get(idx + 1).and_then(|n| trim_line(n).strip_prefix("--- PASS:")?.split_whitespace().next());
        return (pass == Some(name)).then_some(1);
    }
    let cargo = line.starts_with(' ').then(|| t.split_once(' ')).flatten().is_some_and(|(verb, rest)| {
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
    });
    let apt = ["Get:", "Hit:", "Ign:"].iter().find_map(|p| t.strip_prefix(p)).is_some_and(|r| {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        n > 0 && r.as_bytes().get(n) == Some(&b' ')
    });
    let pip = t.strip_prefix("Collecting ").is_some_and(|r| {
        r.contains(" (from ") || r.starts_with("http://") || r.starts_with("https://")
            || r.split_whitespace().next().is_some_and(|w| w.contains(['=', '<', '>', '~', '[']))
    });
    let ok = is_passing_or_progress_line(line) || cargo || apt || pip
        || ["ok  \t", "collecting ... ", "npm http fetch ", "npm info "].iter().any(|p| t.starts_with(p));
    ok.then_some(1)
}
pub(crate) fn distill_process_text(text: &str, exit_ok: bool) -> Cow<'_, str> {
    if exit_ok && text.len() <= 2_048 { return Cow::Borrowed(text); }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (mut weights, mut non_empty, mut boiler, mut cur_run, mut max_run) = (vec![0usize; lines.len()], 0usize, 0usize, 0usize, 0usize);
    for (idx, &line) in lines.iter().enumerate() {
        if trim_line(line).is_empty() { cur_run = 0; continue; }
        if let Some(w) = is_distill_boilerplate_line(&lines, idx) {
            weights[idx] = w;
            (boiler, non_empty, cur_run) = (boiler + w, non_empty + w, cur_run + w);
            max_run = max_run.max(cur_run);
        } else {
            (non_empty, cur_run) = (non_empty + 1, 0);
        }
    }
    let distill = if exit_ok { boiler >= 10 && boiler * 2 >= non_empty }
    else { boiler >= 6 && boiler < non_empty && (max_run >= 6 || (max_run >= 4 && boiler * 3 >= non_empty)) };
    if !distill { return Cow::Borrowed(text); }
    let marker = if exit_ok { "collapsed" } else { "omitted" };
    let (mut out, mut rc, mut raw) = (String::with_capacity(text.len() / 2), 0usize, None::<&str>);
    let flush = |out: &mut String, rc: &mut usize, raw: &mut Option<&str>| {
        if *rc >= 2 { let _ = writeln!(out, "[... {} passing/build lines {marker}]", *rc); }
        else if let Some(s) = raw.take() { out.push_str(s); }
        (*rc, *raw) = (0, None);
    };
    for (&line, &w) in lines.iter().zip(&weights) {
        if w > 0 { raw = if rc == 0 { Some(line) } else { None }; rc += w; }
        else { flush(&mut out, &mut rc, &mut raw); out.push_str(line); }
    }
    flush(&mut out, &mut rc, &mut raw);
    if out.len() < text.len() && !out.trim().is_empty() { Cow::Owned(out) } else { Cow::Borrowed(text) }
}
pub(crate) fn slice_head_tail(text: &str, share: usize, failure_anchor: bool) -> (String, bool) {
    if text.len() <= share { return (text.into(), false); }
    if share < 256 { return (kept_tail(text, share).into(), false); }
    let tail_only = kept_tail(text, share);
    let tail_start = text.len().saturating_sub(tail_only.len());
    let anchor = failure_anchor.then(|| {
        let mut off = 0;
        text.split_inclusive('\n').find_map(|l| {
            let cur = off;
            off += l.len();
            (cur < tail_start && is_failure_highlight_line(l.trim())).then_some(cur)
        })
    }).flatten();
    let (head_slice, hb) = anchor.map_or((text, share / HEAD_SHARE_DIVISOR), |p| (&text[p..], share / 3));
    let head = kept_head(head_slice, hb);
    if head.is_empty() { return (tail_only.into(), false); }
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let tb = share.saturating_sub(head.len() + sep.len() + omission_marker(text.len() as u64).len());
    if tb < 64 { return (tail_only.into(), false); }
    let rem = &text[anchor.unwrap_or(0) + head.len()..];
    let tail = kept_tail(rem, tb);
    let omitted = rem.len().saturating_sub(tail.len()) as u64;
    let mid = if omitted > 0 { omission_marker(omitted) } else { Default::default() };
    (format!("{head}{sep}{mid}{tail}"), anchor.is_none())
}
pub(crate) fn render_process_output(output: &ProcessOutput, max_bytes: usize) -> (String, bool) {
    render_process_output_for(output, max_bytes, false, None)
}
fn write_ok_spill_log(data_dir: &Path, output: &ProcessOutput) -> Option<PathBuf> {
    let dir = data_dir.join("cmd-logs");
    fs::create_dir_all(&dir).ok()?;
    crate::execution::prune_spill_dir_sync(&dir);
    let path = dir.join(format!("cmd-ok-{}.log", uuid::Uuid::new_v4()));
    let (out_b, err_b) = (output.stdout.rendered_bytes(), output.stderr.rendered_bytes());
    let mut buf = Vec::with_capacity(out_b.len() + err_b.len() + 16);
    buf.extend_from_slice(&out_b);
    if !err_b.is_empty() {
        if !buf.is_empty() && !buf.ends_with(b"\n") { buf.push(b'\n'); }
        buf.extend_from_slice(b"[stderr]\n");
        buf.extend_from_slice(&err_b);
    }
    crate::sessions::write_atomic(&path, &buf).ok()?;
    Some(path)
}
fn render_process_output_for(output: &ProcessOutput, max_bytes: usize, full_preview: bool, ok_cap: Option<(usize, &Path)>) -> (String, bool) {
    let exit_ok = matches!(&output.termination, Termination::Exited(s) if s.success());
    let (rs, re) = (captured_text(&output.stdout), captured_text(&output.stderr));
    let (ds, de) = (distill_process_text(&rs, exit_ok), distill_process_text(&re, exit_ok));
    let (sd, ed) = (matches!(ds, Cow::Owned(_)), matches!(de, Cow::Owned(_)));
    let (stdout, de) = (ds.into_owned(), de.into_owned());
    let (label, stderr) = if de.trim().is_empty() { ("", String::new()) } else if stdout.is_empty() { ("[stderr]\n", de) } else { ("\n[stderr]\n", de) };
    let eff_max = if exit_ok && !full_preview { ok_cap.map_or(max_bytes, |(c, _)| max_bytes.min(c)) } else { max_bytes };
    let needs_notice = output.log_truncated || stream_was_truncated(&output.stdout) || stream_was_truncated(&output.stderr) || stdout.len() + label.len() + stderr.len() > eff_max;
    let extra_log = (needs_notice && exit_ok && !full_preview && output.log_path.is_none())
        .then(|| ok_cap.and_then(|(_, d)| write_ok_spill_log(d, output)))
        .flatten();
    let log_path = output.log_path.as_ref().or(extra_log.as_ref());
    let spill_preview = needs_notice && !output.log_truncated && log_path.is_some();
    let sc = if max_bytes <= LARGE_WINDOW_BASH_OUTPUT_BYTES { BASH_SPILL_PREVIEW_BYTES } else { max_bytes };
    let shown = if spill_preview && exit_ok && !full_preview { sc.min(max_bytes.saturating_mul(2) / 3).min(eff_max).max(1) } else { eff_max };
    let budget = shown.saturating_sub(label.len());
    let render_one = |s: &execution::CapturedStream, t: &str, dist: bool, share: usize| {
        if dist { if !stream_was_truncated(s) && t.len() <= share { (t.into(), false) } else { slice_head_tail(t, share, !exit_ok) } }
        else { kept_stream(s, t, share) }
    };
    let render_streams = |b: usize| {
        let sn = if stream_was_truncated(&output.stdout) && !sd { b } else { stdout.len() };
        let en = if stream_was_truncated(&output.stderr) && !ed { b } else { stderr.len() };
        let er = if !label.is_empty() && sn > 0 && en > 0 && sn.saturating_add(en) > b { (b / 4).min(en) } else { 0 };
        let sh = sn.min((b / 2).max(b.saturating_sub(en)).min(b.saturating_sub(er)));
        let (mut text, mut hk) = render_one(&output.stdout, &stdout, sd, sh);
        if !label.is_empty() {
            let (kept, ehk) = render_one(&output.stderr, &stderr, ed, b.saturating_sub(sh).max(er));
            text.push_str(label); text.push_str(&kept); hk |= ehk;
        }
        (text, hk)
    };
    let (mut text, mut hk) = render_streams(budget);
    let hl_budget = if exit_ok { (shown / 3).min(MAX_FAILURE_HIGHLIGHTS_BYTES) } else { (shown / 2).min(MAX_FAIL_HIGHLIGHTS_BYTES) };
    let (mut lines, mut fails) = (0usize, 0usize);
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) { lines += 1; fails += usize::from(is_failure_highlight_line(l)); }
    if (spill_preview || (!exit_ok && needs_notice && log_path.is_some())) && hl_budget > FAILURE_HIGHLIGHTS_HEADER.len() && !(fails >= 4 && fails * 2 >= lines) {
        let log_text = log_path.and_then(|p| {
            let mut raw = Vec::new();
            open_regular(p).ok()?.0.take(SPILL_SCAN_BYTES).read_to_end(&mut raw).ok()?;
            Some(clean_output(&String::from_utf8_lossy(&raw)).into_owned())
        });
        if let Some(log_text) = log_text {
            if let Some(probe) = select_failure_highlights(&log_text, &text, "", hl_budget) {
                for (reserve, cap_to_rem) in [(probe.len(), false), (hl_budget, true)] {
                    let (mut shrunk, shk) = render_streams(budget.saturating_sub(reserve));
                    let lim = if cap_to_rem { shown.saturating_sub(shrunk.len()).min(hl_budget) } else { hl_budget };
                    let Some(hl) = select_failure_highlights(&log_text, &shrunk, &text, lim) else { break };
                    if !cap_to_rem && shrunk.len() + hl.len() > shown { continue; }
                    const END: &str = " bytes omitted …]\n";
                    shrunk.insert_str(shrunk.find(END).map_or(0, |p| p + END.len()), &hl);
                    (text, hk) = (shrunk, shk);
                    break;
                }
            }
        }
    }
    if needs_notice {
        let cut = if hk { "middle" } else { "start" };
        let notice = match log_path {
            Some(p) => format!("[{cut} of output truncated; bounded output log saved to {}; tail or grep it with bash]", p.display()),
            None => format!("[{cut} of output truncated]"),
        };
        text = format!("{notice}\n{text}");
    }
    let truncated = needs_notice || sd || ed;
    if text.trim().is_empty() { ("(no output)".into(), truncated) } else { (text, truncated) }
}
pub(crate) fn bash_shell() -> &'static str {
    static SHELL: OnceLock<&'static str> = OnceLock::new();
    SHELL.get_or_init(|| {
        const SH: &[&str] = &["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash", "/run/current-system/sw/bin/bash"];
        SH.iter().copied().find(|p| Path::new(p).exists()).unwrap_or("/bin/sh")
    })
}
const COMMAND_VAR: &str = "OPENMAX_COMMAND";
const RUN_COMMAND: &str = "eval \"unset OPENMAX_COMMAND; $OPENMAX_COMMAND\"";
pub(crate) const BASH_DEFAULT_TIMEOUT_SECS: u64 = 180;
pub(crate) const BASH_MAX_TIMEOUT_SECS: u64 = 600;
const SHELL_TIMEOUT_GRACE_SECS: u64 = 10;
const SILENT_STALL_THRESHOLD: Duration = Duration::from_secs(30);
const DETACHED_EXITED_EARLY_NOTE: &str = "[openmax: detached process exited before this command returned]";
const STOPPED_DEAD_SLEEP_NOTE: &str = "[openmax: stopped sleep early — no detached background process is running]";
const DEAD_SLEEP_THRESHOLD_SECS: u64 = 30;
struct BashDeadline { secs: u64, requested: Option<u64> }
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
                i = memchr::memchr(b'\n', &b[i..]).map_or(b.len(), |n| i + n);
            }
            _ if b.get(i..i + 2) == Some(b"<<") && b.get(i + 2) != Some(&b'<') => {
                let (strip, rest) = command[i + 2..].strip_prefix('-').map_or((false, &command[i + 2..]), |r| (true, r));
                let trimmed = rest.trim_start_matches([' ', '\t']);
                let end = trimmed.find(|c: char| c.is_ascii_whitespace() || ";|&()<>".contains(c)).unwrap_or(trimmed.len());
                let delim: String = trimmed[..end].chars().filter(|&c| !matches!(c, '\'' | '"' | '\\')).collect();
                i = command.len() - trimmed.len() + end;
                if !delim.is_empty() { heredocs.push((delim, strip)); }
            }
            _ if matches!(b.get(i..i + 2), Some(b"&&" | b"||" | b";;")) => { tokens.push(&command[i..i + 2]); i += 2; }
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
            b';' | b'|' | b'&' | b'(' | b')' => { tokens.push(&command[i..i + 1]); i += 1; }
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
fn is_shell_sep(t: &str) -> bool {
    matches!(t, "\n" | ";" | ";;" | "&&" | "||" | "|" | "&" | "(" | ")" | "{" | "}" | "then" | "do" | "else")
}
fn is_shell_cond(t: &str) -> bool { matches!(t, "if" | "elif" | "while" | "until" | "!") }
fn is_cmd_sep(t: &str) -> bool { is_shell_sep(t) || is_shell_cond(t) }
fn for_each_shell_cmd(command: &str, mut f: impl FnMut(&str, &[&str], bool)) {
    let tokens = shell_tokens(command);
    let (mut at_cmd, mut cond, mut depth, mut k) = (true, false, 0usize, 0usize);
    while k < tokens.len() {
        let tok = tokens[k];
        if is_cmd_sep(tok) {
            match tok {
                "(" | "{" => depth += 1,
                ")" | "}" => depth = depth.saturating_sub(1),
                "&&" | "||" | "if" | "elif" | "while" | "until" => cond = true,
                ";" | "\n" if depth == 0 => cond = false,
                _ => {}
            }
            (at_cmd, k) = (true, k + 1);
            continue;
        }
        if at_cmd {
            if tok.contains('=') && !tok.starts_with(['-', '\'', '"']) { k += 1; continue; }
            let base = tok.rsplit('/').next().unwrap_or(tok);
            if matches!(base, "env" | "command" | "exec" | "time" | "nice" | "nohup" | "sudo" | "stdbuf") {
                k += 1;
                while k < tokens.len() && tokens[k].starts_with('-') && tokens[k] != "--" {
                    let fl = tokens[k];
                    k += 1;
                    let arg = match base {
                        "env" => matches!(fl, "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string" | "-P" | "-a"),
                        "nice" => matches!(fl, "-n" | "--adjustment"),
                        "stdbuf" => matches!(fl, "-i" | "--input" | "-o" | "--output" | "-e" | "--error"),
                        "sudo" => matches!(fl, "-u" | "-g" | "-C" | "-D" | "-p" | "-r" | "-t" | "-T" | "-h" | "-U"),
                        "exec" => fl == "-a",
                        "time" => matches!(fl, "-f" | "-o"),
                        _ => false,
                    };
                    if arg && k < tokens.len() && !is_cmd_sep(tokens[k]) { k += 1; }
                }
                if tokens.get(k) == Some(&"--") { k += 1; }
                continue;
            }
            let end = tokens[k + 1..].iter().position(|&t| is_cmd_sep(t)).map_or(tokens.len(), |p| k + 1 + p);
            f(base, &tokens[k + 1..end], cond);
            at_cmd = false;
        }
        k += 1;
    }
}
#[cfg(test)]
fn bash_deadline(args: &Value) -> BashDeadline { bash_deadline_for(args, args["command"].as_str()) }
fn bash_deadline_for(args: &Value, command: Option<&str>) -> BashDeadline {
    match arg(args, "timeout_secs", Value::as_u64).max(arg(args, "timeout", Value::as_u64)) {
        None => {
            let mut best = None::<u64>;
            if let Some(cmd) = command {
                for_each_shell_cmd(cmd, |base, a, _| {
                    if !matches!(base, "timeout" | "gtimeout") { return; }
                    let mut j = 0;
                    while let Some(&x) = a.get(j) {
                        if x == "--" { j += 1; break; }
                        j += if matches!(x, "-k" | "--kill-after" | "-s" | "--signal") { 2 } else if x.starts_with('-') { 1 } else { break };
                    }
                    if let Some(s) = a.get(j).copied().and_then(parse_coreutils_duration) { best = Some(best.map_or(s, |c| c.max(s))); }
                });
            }
            let secs = best.map_or(BASH_DEFAULT_TIMEOUT_SECS, |n| {
                BASH_DEFAULT_TIMEOUT_SECS.max(n.saturating_add(SHELL_TIMEOUT_GRACE_SECS).min(BASH_MAX_TIMEOUT_SECS))
            });
            BashDeadline { secs, requested: None }
        }
        Some(a) if a > BASH_MAX_TIMEOUT_SECS => BashDeadline { secs: BASH_MAX_TIMEOUT_SECS, requested: Some(a) },
        Some(a) => BashDeadline { secs: a.max(1), requested: None },
    }
}
fn stall_note(silent_for: Option<Duration>, had_output: bool, secs: u64, long: bool) -> String {
    if let Some(s) = silent_for.filter(|&d| d > SILENT_STALL_THRESHOLD) {
        if long { format!(" (silent stall: no output for {}s)", s.as_secs()) } else { format!(" (silent stall: {}s)", s.as_secs()) }
    } else if had_output && secs > SILENT_STALL_THRESHOLD.as_secs() {
        if long { " (active output until timeout)".into() } else { " (active output)".into() }
    } else { String::new() }
}
impl BashDeadline {
    #[cfg(test)]
    fn timed_out_heading(&self) -> String { self.timed_out_heading_for(None, false) }
    fn timed_out_heading_for(&self, silent_for: Option<Duration>, had_output: bool) -> String {
        let cap = self.requested.map_or_else(String::new, |a| format!(", the most one call may run (requested {a}s)"));
        let stall = stall_note(silent_for, had_output, self.secs, true);
        format!("command timed out after {}s{cap}{stall}; output until the kill:", self.secs)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepWake { Off, KeepExit, TrailingSleep }
fn sleep_wake_policy(command: &str) -> SleepWake {
    let tokens = shell_tokens(command);
    let prefix = |p: &str| is_cmd_sep(p) || p.contains('=') || matches!(p, "command" | "env" | "exec" | "time");
    let short_flag = |a: &str, ch: char| a.starts_with('-') && !a.starts_with("--") && a.contains(ch);
    let shell = |t: &str| matches!(t.rsplit('/').next().unwrap_or(t), "bash" | "sh" | "dash" | "zsh");
    let next_op = |mut j: usize| {
        while matches!(tokens.get(j).copied(), Some(")" | "}")) || tokens.get(j..j + 2) == Some([";", "}"].as_slice()) { j += 1; }
        tokens.get(j).copied()
    };
    fn unquote(s: &str, q: char) -> Option<&str> { s.strip_prefix(q)?.strip_suffix(q) }
    enum Block { Then, CondDo, PlainDo }
    let (mut blocks, mut depth, mut neg_d, mut trailing, mut other) = (Vec::<Block>::new(), 0usize, None::<usize>, false, false);
    for (k, &tok) in tokens.iter().enumerate() {
        let prev = k.checked_sub(1).map(|p| tokens[p]);
        let cmd_pos = prev.is_none_or(is_cmd_sep);
        match tok {
            "(" => depth += 1,
            "{" if cmd_pos => depth += 1,
            ")" | "}" => { depth = depth.saturating_sub(1); if neg_d.is_some_and(|d| depth < d) { neg_d = None; } }
            ";" | "\n" | "&&" | "||" | "&" | "then" | "do" | "else" | "elif" | "fi" | "done" if neg_d == Some(depth) => neg_d = None,
            _ => {}
        }
        if cmd_pos {
            match tok {
                "if" | "elif" => blocks.push(Block::Then),
                "while" | "until" => blocks.push(Block::CondDo),
                "for" | "select" => blocks.push(Block::PlainDo),
                "!" if neg_d.is_none() => neg_d = Some(depth),
                _ => {}
            }
        }
        if prev.is_none_or(is_shell_sep)
            && ((tok == "then" && matches!(blocks.last(), Some(Block::Then)))
                || (tok == "do" && matches!(blocks.last(), Some(Block::CondDo | Block::PlainDo))))
        {
            blocks.pop();
        }
        let in_cond = blocks.iter().any(|b| matches!(b, Block::Then | Block::CondDo)) || neg_d.is_some();
        let args = tokens[k + 1..].iter().copied().take_while(|&a| !is_shell_sep(a));
        let errexit = |o: usize, a: &str| (a == "-o" && tokens.get(k + 2 + o) == Some(&"errexit")) || short_flag(a, 'e');
        if tok == "set" && prev.is_none_or(is_shell_sep) && args.clone().take_while(|&a| a != "--").enumerate().any(|(o, a)| errexit(o, a)) {
            return SleepWake::Off;
        }
        let mut is_sleep = (tok == "sleep" || tok.ends_with("/sleep")) && prev.is_none_or(prefix);
        if shell(tok) {
            let unsafe_sh = args.clone().take_while(|&a| a != "--").enumerate().any(|(o, a)| {
                errexit(o, a) || (short_flag(a, 'c') && (a != "-c" || {
                    let inner = tokens.get(k + 2 + o).copied().and_then(|s| {
                        unquote(s, '\'').filter(|i| !i.contains('\''))
                            .or_else(|| unquote(s, '"').filter(|i| !i.contains(['"', '$', '`', '\\'])))
                    });
                    match inner.map(|i| (i, sleep_wake_policy(i))) {
                        Some((_, SleepWake::TrailingSleep)) => { is_sleep = true; false }
                        Some((i, SleepWake::KeepExit)) => { other |= i.contains("sleep"); false }
                        _ => true,
                    }
                }))
            });
            if unsafe_sh { return SleepWake::Off; }
        }
        if is_sleep {
            let j = k + 1 + args.count();
            if in_cond || prev.is_some_and(is_shell_cond) || matches!(next_op(j), Some("&&" | "||" | "|")) { return SleepWake::Off; }
            if tokens[j..].iter().all(|&t| matches!(t, ";" | "\n" | ")" | "}")) { trailing = true; } else { other = true; }
        }
    }
    if trailing && !other { SleepWake::TrailingSleep } else { SleepWake::KeepExit }
}
#[cfg(test)]
fn can_wake_sleep(command: &str) -> bool { sleep_wake_policy(command) != SleepWake::Off }
fn command_starts_detached_setsid(command: &str) -> (bool, bool) {
    let (mut found, mut uncond) = (false, false);
    for_each_shell_cmd(command, |base, args, cond| {
        if base != "setsid" { return; }
        let (mut j, mut waits) = (0, false);
        while let Some(&a) = args.get(j) {
            if a == "--" { j += 1; break; }
            if matches!(a, "--wait" | "--help" | "--version") || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(['w', 'h', 'V'])) {
                waits = true;
            }
            if a.starts_with('-') { j += 1; } else { break; }
        }
        if !waits && args.get(j).is_some() {
            found = true;
            uncond |= !cond;
        }
    });
    (found, uncond)
}
fn cap_bare_leading_sleep(command: &str) -> Option<String> {
    let b = command.as_bytes();
    let skip_hws = |i: &mut usize| while *i < b.len() && matches!(b[*i], b' ' | b'\t') { *i += 1; };
    let scan_word = |i: &mut usize| {
        let s = *i;
        while *i < b.len() && !b[*i].is_ascii_whitespace() && !b";|&()<>#".contains(&b[*i]) { *i += 1; }
        &command[s..*i]
    };
    let mut i = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    let cmd = scan_word(&mut i);
    if cmd != "sleep" && !cmd.ends_with("/sleep") { return None; }
    let ws0 = i;
    skip_hws(&mut i);
    if i == ws0 || i >= b.len() { return None; }
    let (args_start, mut args_end, mut total_secs) = (i, i, 0u64);
    while i < b.len() {
        let s = i;
        let tok = scan_word(&mut i);
        if tok.is_empty() || (tok.bytes().all(|c| c.is_ascii_digit()) && matches!(b.get(i), Some(b'<' | b'>'))) { i = s; break; }
        total_secs = total_secs.saturating_add(parse_coreutils_duration(tok)?);
        args_end = i;
        skip_hws(&mut i);
    }
    if args_end == args_start || total_secs <= DEAD_SLEEP_THRESHOLD_SECS { return None; }
    while i < b.len() {
        skip_hws(&mut i);
        if i >= b.len() || matches!(b[i], b';' | b'\n' | b'#') || matches!(b.get(i..i + 2), Some(b"&&" | b"||")) { break; }
        let fd_end = i + b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if !matches!(b.get(fd_end), Some(b'<' | b'>')) { return None; }
        i = fd_end + 1;
        if matches!(b.get(i), Some(b'<' | b'>' | b'&')) { i += 1; }
        skip_hws(&mut i);
        if scan_word(&mut i).is_empty() { return None; }
    }
    Some(format!("{}2{}", &command[..args_start], &command[args_end..]))
}
struct BashRunMeta { allow_wake_exit: bool, oom_delta: Option<u64>, stopped_dead_sleep: bool, detached_exited_early: bool }
async fn run_bash_process(
    data_dir: &Path, root: &Path, command: &str, opts: (u64, usize, IdleWatch, bool),
    mut extra_env: Vec<(std::ffi::OsString, std::ffi::OsString)>, cancel: Arc<CancelToken>, bg: &SessionBackground,
) -> (Result<ProcessOutput, ProcessError>, BashRunMeta) {
    let (secs, cap, idle_watch, allow_dead_sleep_cap) = opts;
    static SCRATCH_READY: OnceLock<()> = OnceLock::new();
    SCRATCH_READY.get_or_init(|| {
        let _ = fs::create_dir_all(std::env::temp_dir().join("openmax-scratch"));
        #[cfg(unix)]
        let _ = fs::create_dir_all(Path::new("/tmp/openmax-scratch"));
    });
    let had_tracked = !lock(&bg.detached).is_empty();
    let watched = execution::track_detached(&bg.detached, &[]);
    if watched.is_empty() && had_tracked { bg.detached_exited.store(true, Relaxed); }
    else if !watched.is_empty() { bg.detached_exited.store(false, Relaxed); }
    let capped_sleep = (allow_dead_sleep_cap && watched.is_empty() && bg.detached_exited.load(Relaxed))
        .then(|| cap_bare_leading_sleep(command)).flatten();
    if allow_dead_sleep_cap && watched.is_empty() { bg.detached_exited.store(false, Relaxed); }
    let effective = capped_sleep.as_deref().unwrap_or(command);
    extra_env.push((COMMAND_VAR.into(), effective.into()));
    let request = ProcessRequest {
        program: bash_shell().into(), args: vec!["-c".into(), RUN_COMMAND.into()], cwd: root.to_path_buf(),
        stdin: StdinMode::Null, timeout: execution::timeout_secs(secs), idle_watch,
        capture: CaptureSpec {
            head_bytes: cap / HEAD_SHARE_DIVISOR, tail_bytes: cap - cap / HEAD_SHARE_DIVISOR,
            spill_dir: Some(data_dir.join("cmd-logs")), spill_bytes_per_stream: 16 * 1024 * 1024, redraws: true,
        },
        env_allowlist: None, self_link: true, env: extra_env,
    };
    let policy = if watched.is_empty() { SleepWake::Off } else { sleep_wake_policy(command) };
    let wake = if policy != SleepWake::Off { watched } else { Default::default() };
    if OOM_KILLS.load(Relaxed) == 0 {
        if let Some((_, n)) = execution::memory_kill_counter() { let _ = OOM_KILLS.compare_exchange(0, n + 1, Relaxed, Relaxed); }
    }
    let progress = cancel.take_progress();
    let result = execution::run_process_watching(request, cancel, wake, progress).await;
    let mem_stop = result.as_ref().is_ok_and(|p| matches!(p.termination, Termination::Stuck { after_memory_kill: true, .. }));
    let (setsid_started, setsid_uncond) = cfg!(target_os = "linux").then(|| command_starts_detached_setsid(command)).unwrap_or((false, false));
    let mut detached_exited_early = false;
    if let Ok(out) = &result {
        if !out.detached_pids.is_empty() || out.woke_sleep.is_some() { execution::track_detached(&bg.detached, &out.detached_pids); }
        if !out.detached_pids.is_empty() { bg.detached_exited.store(false, Relaxed); }
        else if out.woke_sleep.is_some() { bg.detached_exited.store(true, Relaxed); }
        if setsid_started && out.detached_pids.is_empty() && out.left_running.as_ref().is_none_or(|l| l.detached.is_empty())
            && matches!(&out.termination, Termination::Exited(s) if s.success() || (setsid_uncond && s.code() != Some(127)))
        {
            detached_exited_early = true;
            bg.detached_exited.store(true, Relaxed);
        }
    }
    let oom_now = result.as_ref().ok().and_then(|o| o.oom_kills_after)
        .or_else(|| execution::memory_kill_counter().map(|(_, n)| n));
    let oom_delta = oom_now
        .map(|n| (OOM_KILLS.fetch_max(n + 1, Relaxed), n + 1))
        .filter(|&(b, n)| !mem_stop && b != 0 && b < n)
        .map(|(b, n)| n - b);
    (result, BashRunMeta { allow_wake_exit: policy == SleepWake::TrailingSleep, oom_delta, stopped_dead_sleep: capped_sleep.is_some(), detached_exited_early })
}
fn process_error_text(err: ProcessError) -> String {
    match err { ProcessError::Spawn(e) => format!("failed to spawn shell: {e}"), ProcessError::Wait(e) => format!("command failed: {e}") }
}
fn parse_cgroup_memory_max_mib(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().map(|b| b / (1024 * 1024)).filter(|&m| m > 0)
}
fn cgroup_memory_max_mib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
        *LIMIT.get_or_init(|| fs::read_to_string("/sys/fs/cgroup/memory.max").ok().as_deref().and_then(parse_cgroup_memory_max_mib))
    }
    #[cfg(not(target_os = "linux"))]
    { None }
}
fn oom_note_suffix_with_limit(oom_delta: Option<u64>, limit_mib: Option<u64>) -> String {
    oom_delta.filter(|&d| d > 0).map_or_else(String::new, |d| {
        let cap = limit_mib.map_or_else(String::new, |m| format!(" (cgroup memory.max: {m} MiB)"));
        format!("\n[openmax: since the last result, the kernel killed {d} process(es) in this cgroup for running out of memory{cap}.]")
    })
}
fn named_procs(n: &[String]) -> String {
    if n.len() > 8 { format!("{} and {} more", n[..8].join(", "), n.len() - 8) } else { n.join(", ") }
}
fn exit_ok_and_oom(output: &ProcessOutput, status: &std::process::ExitStatus, allow_wake: bool) -> (bool, Option<&'static str>) {
    let wake = allow_wake && output.woke_sleep.is_some_and(|s| {
        #[cfg(unix)]
        let sig = std::os::unix::process::ExitStatusExt::signal(status) == Some(s);
        #[cfg(not(unix))]
        let sig = false;
        status.code() == Some(128 + s) || sig
    });
    let ok = status.success() || wake;
    (ok, (!ok && !status.success() && output.oom_killed).then_some("[env: oom_killed]"))
}
fn unquote_pure_tok(t: &str) -> Option<&str> {
    let q = t.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
        .or_else(|| t.strip_prefix('"').and_then(|r| r.strip_suffix('"')));
    match q { Some(s) if !s.contains(['\'', '"']) => Some(s), None if !t.contains(['\'', '"']) => Some(t), _ => None }
}
pub(crate) fn try_promote_pure_read_bash(cmd: &str) -> Option<Value> {
    if cmd.is_empty() || cmd.contains(|c: char| ";<*?[]$`\n\r\0~(){}\\#!".contains(c)) { return None; }
    fn toks(s: &str) -> Option<Vec<&str>> { shell_tokens(s).into_iter().map(unquote_pure_tok).collect() }
    let (mut rest, mut dir_prefix) = (cmd.trim(), None::<String>);
    if let Some((head, tail)) = rest.split_once("&&") {
        if tail.contains('&') { return None; }
        let cd = toks(head)?;
        if cd.len() != 2 || cd[0] != "cd" || cd[1].is_empty() || cd[1].starts_with('-') || cd[1].contains(['|', '&', '>']) { return None; }
        (dir_prefix, rest) = (Some(cd[1].into()), tail.trim());
    } else if rest.contains('&') { return None; }
    if let Some(s) = rest.strip_suffix("2>/dev/null").filter(|s| s.ends_with([' ', '\t'])) { rest = s.trim_end(); }
    if rest.contains('>') { return None; }
    let join_path = |p: &str| match &dir_prefix {
        Some(_) if Path::new(p).is_absolute() || p.contains("..") => None,
        Some(d) => Some(Path::new(d).join(p).to_string_lossy().into_owned()),
        None => Some(p.into()),
    };
    let pos = |n: &str| (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse::<usize>().ok()).flatten().filter(|&v| v > 0);
    let lim = |mid: &[&str]| match mid {
        [] => Some(10),
        ["-n", n] => pos(n),
        [f] => pos(f.strip_prefix("-n").or_else(|| f.strip_prefix('-'))?),
        _ => None,
    }.filter(|&n| n <= MAX_READ_LINES);
    let parse_sed = |e: &str, p: String| {
        let b = e.strip_suffix('p')?;
        let (l, r) = b.split_once(',').unwrap_or((b, b));
        let (a, z) = (pos(l)?, pos(r)?);
        (z >= a && z - a < MAX_READ_LINES).then(|| json!({"path": p, "offset": a, "limit": z - a + 1}))
    };
    let cmd_slice = |s: &[&str], p: String| match s {
        ["head", m @ ..] => Some(json!({"path": p, "offset": 1, "limit": lim(m)?})),
        ["tail", m @ ..] => Some(json!({"path": p, "last_lines": lim(m)?})),
        ["sed", "-n", e] => parse_sed(e, p),
        _ => None,
    };
    if let Some((lhs, rhs)) = rest.split_once('|') {
        if rhs.contains('|') { return None; }
        let (l, r) = (toks(lhs)?, toks(rhs)?);
        let ["cat", raw_p] = l.as_slice() else { return None };
        return (!raw_p.is_empty() && !raw_p.starts_with('-')).then(|| cmd_slice(&r, join_path(raw_p)?)).flatten();
    }
    let s = toks(rest)?;
    if s.len() >= 3 && s[0] == "cat" && s.len() <= 17 && s[1..].iter().all(|p| !p.is_empty() && !p.starts_with('-')) {
        return s[1..].iter().map(|p| join_path(p).map(|p| json!({"path": p}))).collect::<Option<Vec<_>>>().map(|f| json!({"files": f}));
    }
    let raw_p = s.last().copied().filter(|p| !p.is_empty() && !p.starts_with('-'))?;
    let p = join_path(raw_p)?;
    match s.as_slice() {
        ["cat", _] | ["nl", _] | ["nl", "-ba", _] | ["nl", "-b", "a", _] => Some(json!({"path": p})),
        _ => cmd_slice(&s[..s.len() - 1], p),
    }
}
fn read_validated_promote_entry(root: &Path, entry: &Value) -> Option<(PathBuf, String, String, Option<StatStamp>)> {
    let rel = file_path_arg(entry)?;
    let path = resolve(root, rel).ok()?;
    let (txt, st) = read_small_utf8_text(&path)?;
    if txt.len() >= 12 && image_mime(&txt.as_bytes()[..12]).is_some() { return None; }
    let oob = entry["offset"].as_u64().is_some_and(|o| o > 1 && o as usize > txt.lines().count());
    if oob || txt.lines().any(|l| l.len() > MAX_LINE_CHARS) { return None; }
    Some((path, rel.to_string(), txt, st))
}
#[cfg(test)]
fn promoted_read_args(root: &Path, cmd: &str) -> Option<Value> {
    let args = try_promote_pure_read_bash(cmd)?;
    for entry in single_or_batch_entries(&args)? { read_validated_promote_entry(root, &entry)?; }
    Some(args)
}
fn promote_and_read_bash(root: &Path, args: &Value, mut caps: OutputCaps, cancel: &CancelToken) -> Option<ToolOutcome> {
    if cancel.is_cancelled() { return None; }
    caps.images = false;
    let entries = single_or_batch_entries(args)?;
    let mut loaded = Vec::with_capacity(entries.len());
    for entry in &entries {
        if cancel.is_cancelled() { return None; }
        loaded.push(Some(read_validated_promote_entry(root, entry)?));
    }
    let render_one = |item: (PathBuf, String, String, Option<StatStamp>), entry: &Value, cap: usize| {
        let (path, rel, txt, st) = item;
        let out = render_in_memory_read(path, &rel, txt, st, entry, parse_read_ranges(entry).ok().flatten().as_deref(), caps, cap);
        out.ok.then_some(out)
    };
    if entries.len() == 1 { return render_one(loaded[0].take().unwrap(), &entries[0], caps.read_bytes()); }
    render_batch_entries(&entries, None, caps, (MAX_IMAGE_DIM, MAX_IMAGE_AREA), cancel, |idx, entry, _, sh, _| {
        render_one(loaded[idx].take().unwrap(), entry, sh)
    })
}
fn extract_missing_cmd_127(text: &str) -> Option<String> {
    for line in text.lines() {
        let prefix = line.find(": command not found").map(|i| &line[..i])
            .or_else(|| line.find(": not found").map(|i| &line[..i]));
        let Some(pre) = prefix else { continue };
        let cand = pre.rsplit(':').next().unwrap_or(pre)
            .trim()
            .trim_matches(['\'', '"', '`', '\u{2018}', '\u{2019}']);
        if !cand.is_empty() && cand.len() <= 128
            && !cand.contains(['/', '\\', ' ', '\t'])
            && cand != "." && cand != ".."
            && cand.bytes().all(|b| b >= 0x20 && b != 0x7f)
        {
            return Some(cand.to_string());
        }
    }
    None
}
fn bash_exit_127_hint(root: &Path, output: &ProcessOutput, rendered: &str) -> Option<String> {
    if !matches!(&output.termination, Termination::Exited(s) if s.code() == Some(127)) { return None; }
    let err_bytes = output.stderr.rendered_bytes();
    let err_raw = String::from_utf8_lossy(&err_bytes);
    let cmd = extract_missing_cmd_127(&err_raw).or_else(|| extract_missing_cmd_127(rendered))?;
    let dirs = [
        Some((root.join(".venv/bin"), ".venv/bin")),
        Some((root.join("venv/bin"), "venv/bin")),
        Some((root.join("node_modules/.bin"), "node_modules/.bin")),
        std::env::var_os("HOME").map(|h| (PathBuf::from(h).join(".cargo/bin"), "~/.cargo/bin")),
        Some((PathBuf::from("/usr/local/bin"), "/usr/local/bin")),
    ];
    let exec = |p: &Path| fs::metadata(p).is_ok_and(|m| {
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; m.is_file() && m.permissions().mode() & 0o111 != 0 }
        #[cfg(not(unix))] { m.is_file() }
    });
    dirs.into_iter().flatten().find_map(|(d, lbl)| exec(&d.join(&cmd)).then(|| format!("[hint: found at {lbl}/{cmd}]")))
}
fn is_bash_file_dump(cmd: &str) -> bool {
    if cmd.contains('>') || cmd.contains("<<") { return false; }
    let (mut saw, mut ok) = (false, true);
    for_each_shell_cmd(cmd, |head, args, _| {
        if head == "cd" { return; }
        if !(head == "sed" && args.iter().any(|a| crate::notes::is_inplace_flag(a))) && matches!(head, "cat" | "sed" | "head" | "tail" | "nl" | "awk") {
            saw = true;
        } else { ok = false; }
    });
    saw && ok
}
async fn run_bash(
    data_dir: &Path, root: &Path, args: &Value, caps: OutputCaps, cancel: Arc<CancelToken>, bg: &SessionBackground,
) -> ToolOutcome {
    let Some(command) = args["command"].as_str() else { return ToolOutcome::err("missing required argument: command") };
    if cancel.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
    if let Some(ra) = try_promote_pure_read_bash(command) {
        let (root_o, tc) = (root.to_path_buf(), cancel.clone());
        let task = tokio::task::spawn_blocking(move || promote_and_read_bash(&root_o, &ra, caps, &tc));
        let promoted = tokio::select! {
            _ = cancel.cancelled() => return ToolOutcome::err("tool cancelled by user"),
            res = task => res.ok().flatten(),
        };
        if let Some(out) = promoted { return out; }
    }
    let deadline = bash_deadline_for(args, Some(command));
    let logs = data_dir.join("cmd-logs");
    let logs_s = logs.to_string_lossy();
    let spec = caps.explicit_output_bytes.is_some() || command.contains("openmax --spec");
    let full = spec || command.contains(".openmax/cmd-logs") || command.contains("/cmd-logs/") || (!logs_s.is_empty() && command.contains(logs_s.as_ref()));
    let eff_cmd = caps.bash_output_bytes();
    let base_icap = if caps.large_window { LARGE_WINDOW_BASH_FAIL_BYTES } else { BASH_INLINE_CAP_BYTES };
    let icap = eff_cmd.min(base_icap);
    let ocap = eff_cmd.min(BASH_OK_INLINE_CAP_BYTES);
    let cap = if spec { eff_cmd } else { icap };
    let ok_cap = (!full && cap >= icap).then_some((ocap, data_dir));
    let opts = (deadline.secs, cap, caps.idle_watch, true);
    let img_dir = crate::worker::make_image_dir(data_dir, caps.images);
    let extra_env = img_dir.path().map(|d| vec![(IMAGE_DIR_ENV.into(), d.to_path_buf().into_os_string())]).unwrap_or_default();
    let (result, meta) = run_bash_process(data_dir, root, command, opts, extra_env, cancel, bg).await;
    match result {
        Err(err) => {
            drop(img_dir);
            ToolOutcome::err(format!("{}{}", process_error_text(err), oom_note_suffix_with_limit(meta.oom_delta, cgroup_memory_max_mib())))
        }
        Ok(output) => {
            let lim = cgroup_memory_max_mib();
            let (_, _, mut out) = render_proc_core(&output, Some(&deadline), deadline.secs, cap, &bg.noted, meta.allow_wake_exit, full, ok_cap, false, (meta.oom_delta, lim));
            img_dir.take_into(&mut out, matches!(output.termination, Termination::Exited(_)));
            let tip = (out.ok && out.process_truncated && !full && is_bash_file_dump(command)).then_some("[tip: use read_file(files=[{path,ranges}]) for cached file reads]");
            let h127 = (!out.ok).then(|| bash_exit_127_hint(root, &output, &out.output)).flatten();
            let ds = (meta.stopped_dead_sleep && matches!(output.termination, Termination::Exited(_))).then_some(STOPPED_DEAD_SLEEP_NOTE);
            let de = meta.detached_exited_early.then_some(DETACHED_EXITED_EARLY_NOTE);
            let tel = long_bash_telemetry(output.elapsed, output.peak_rss_bytes, lim);
            for s in [tip, h127.as_deref(), ds, de, tel.as_deref()].into_iter().flatten() {
                out.output.push('\n');
                out.output.push_str(s);
            }
            out
        }
    }
}
const LONG_BASH_TELEMETRY_SECS: u64 = 30;
fn long_bash_telemetry(elapsed: Duration, peak_rss: Option<u64>, limit_mib: Option<u64>) -> Option<String> {
    let secs = elapsed.as_secs();
    if secs < LONG_BASH_TELEMETRY_SECS { return None; }
    let rss = peak_rss.filter(|&b| b > 0).map(|b| b as f64 / (1024.0 * 1024.0 * 1024.0));
    let lim = limit_mib.map(|m| m as f64 / 1024.0);
    Some(match (rss, lim) {
        (Some(y), Some(z)) => format!("[bash: {secs}s elapsed, peak RSS {y:.2}/{z:.2} GiB]"),
        (Some(y), None) => format!("[bash: {secs}s elapsed, peak RSS {y:.2} GiB]"),
        (None, _) => format!("[bash: {secs}s elapsed]"),
    })
}
#[allow(clippy::too_many_arguments)]
fn render_proc_core(
    output: &ProcessOutput, deadline: Option<&BashDeadline>, secs: u64, cap: usize, bg_noted: &AtomicBool,
    allow_wake: bool, full: bool, ok_cap: Option<(usize, &Path)>, verify: bool, oom_cfg: (Option<u64>, Option<u64>),
) -> (String, String, ToolOutcome) {
    let (mut ok, mut note, mut oom) = (false, None, None);
    let label = match &output.termination {
        Termination::Cancelled => {
            let body = "command cancelled by user".to_string();
            let sub = if verify { format!("cancelled\n{body}") } else { body.clone() };
            return ("cancelled".into(), body, ToolOutcome::from_killed_process(sub, output));
        }
        Termination::Exited(status) => {
            (ok, oom) = exit_ok_and_oom(output, status, allow_wake);
            note = background_and_wake_note(output, bg_noted);
            if ok { "exit 0".into() }
            else if verify { status.code().map_or_else(|| describe_exit(status), |c| format!("exit {c}")) }
            else { describe_exit(status) }
        }
        Termination::TimedOut => match deadline {
            Some(d) => d.timed_out_heading_for(output.silent_before_timeout, output.had_output),
            None => format!("timed out after {secs}s{}", stall_note(output.silent_before_timeout, output.had_output, secs, false)),
        },
        Termination::Stuck { idle, .. } if output.spam_loop.is_some() => {
            let (bytes, sample) = output.spam_loop.as_ref().unwrap();
            let d = format!("stopped after {}s: repetitive output loop (~{:.1} MiB of repeated \"{sample}\")", idle.as_secs(), *bytes as f64 / 1_048_576.0);
            if verify { d } else { format!("[openmax: {d}]") }
        }
        Termination::Stuck { idle, running, after_memory_kill } => {
            let s = idle.as_secs();
            if verify {
                let why = if *after_memory_kill { "following OOM kill".into() } else { format!("({})", named_procs(running)) };
                format!("stopped after {s}s idle {why}")
            } else {
                let r = if *after_memory_kill {
                    format!("command stopped after {s}s of inactivity following a kernel memory kill in its cgroup. Retry with less parallelism or a smaller workload.")
                } else {
                    format!("command stopped: for {s}s its processes used no CPU and read or wrote nothing, so it looked stuck.")
                };
                format!("{r} Still running then: {}. Output until the stop:", named_procs(running))
            }
        }
    };
    if !verify && !matches!(output.termination, Termination::Exited(_)) && output.oom_killed { oom = Some("[env: oom_killed]"); }
    let res = usize::from(verify) * ("\n[verify ]\n".len() + label.len()) + note.as_ref().map_or(0, |n| n.len() + 1) + oom.map_or(0, |t| t.len() + 1);
    let (mut body, trunc) = render_process_output_for(output, cap.saturating_sub(res).max(1), full || verify, ok_cap.map(|(c, d)| (c.saturating_sub(res).max(1), d)));
    for s in [note.as_deref(), oom].into_iter().flatten() { body.push('\n'); body.push_str(s); }
    let mut sub = ToolOutcome::from_process(ok, if ok { body.clone() } else { format!("{label}\n{body}") }, output, trunc);
    if oom.is_none() {
        let suf = oom_note_suffix_with_limit(oom_cfg.0, oom_cfg.1);
        if !suf.is_empty() { body.push_str(&suf); sub.output.push_str(&suf); }
    }
    (label, body, sub)
}
#[cfg(test)]
fn render_bash_result(o: &ProcessOutput, d: BashDeadline, cap: usize, bg: &AtomicBool, wake: bool) -> ToolOutcome {
    render_proc_core(o, Some(&d), d.secs, cap, bg, wake, false, None, false, (None, None)).2
}
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_bash_result_with_oom(
    o: &ProcessOutput, d: BashDeadline, cap: usize, bg: &AtomicBool, wake: bool, full: bool, ok_cap: Option<(usize, &Path)>, oom_delta: Option<u64>, limit_mib: Option<u64>,
) -> ToolOutcome {
    render_proc_core(o, Some(&d), d.secs, cap, bg, wake, full, ok_cap, false, (oom_delta, limit_mib)).2
}
fn background_and_wake_note(output: &ProcessOutput, bg_noted: &AtomicBool) -> Option<String> {
    let bg = output.left_running.as_ref().map(|l| match l.detached.is_empty() {
        false => format!("[openmax: when this command returned, the processes it left in its process group were stopped: {}. Processes they started outside the group are still running: {}.]", named_procs(&l.stopped), named_procs(&l.detached)),
        true if bg_noted.swap(true, Relaxed) => BACKGROUND_TERMINATED_AGAIN.into(),
        true => BACKGROUND_TERMINATED_NOTE.into(),
    });
    match (bg, output.woke_sleep.is_some()) {
        (Some(bg), true) => Some(format!("{bg}\n{WAKE_SLEEP_NOTE}")),
        (None, true) => Some(WAKE_SLEEP_NOTE.into()),
        (bg, false) => bg,
    }
}
pub(crate) fn exited_outcome(
    output: &ProcessOutput, _status: &std::process::ExitStatus, cap: usize, bg_noted: &AtomicBool, allow_wake: bool,
) -> ToolOutcome {
    render_proc_core(output, None, 0, cap, bg_noted, allow_wake, false, None, false, (None, None)).2
}
pub(crate) const WAKE_SLEEP_NOTE: &str = "[openmax: sleep ended early because the tracked background process(es) exited.]";
pub(crate) const BACKGROUND_TERMINATED_NOTE: &str = "[openmax: this command left running background processes, and they were terminated when it returned. Every bash or external tool call runs in its own process group and that group is cleaned up on exit, so `&`, `nohup` and `disown` do not survive the call. To keep something running, start it in a named tmux session you can inspect and reattach, or, on Linux only, detach it from the group with `setsid`.]";
#[cfg(target_os = "linux")]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; `setsid` or a named tmux session keeps one running.]";
#[cfg(not(target_os = "linux"))]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; a named tmux session keeps one running.]";
pub(crate) fn describe_exit(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(status) {
        const SIGS: &str = "1:HUP 2:INT 4:ILL 6:ABRT 8:FPE 9:KILL 11:SEGV 13:PIPE 14:ALRM 15:TERM 24:XCPU";
        let name = SIGS.split(' ')
            .find_map(|p| p.split_once(':').filter(|(n, _)| n.parse() == Ok(sig)).map(|(_, s)| format!(" (SIG{s})")))
            .unwrap_or_default();
        return format!("killed by signal {sig}{name}");
    }
    format!("exit code {}", status.code().unwrap_or(-1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strip_grep_revs(s: &str) -> &str {
        assert!(!s.contains(" [rev:"), "{s}");
        s
    }

    fn read_file(root: &Path, args: &Value) -> ToolOutcome {
        super::read_file(root, args, OutputCaps::default(), &CancelToken::default())
    }

    fn edit_file(root: &Path, args: &Value) -> ToolOutcome {
        super::edit_file(root, args, &CancelToken::default())
    }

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
        let dir = dir.canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn alpha() {}\nfn alpha_two() {}\n").unwrap();
        std::fs::write(dir.join("src/deep/b.rs"), "fn alpha_three() {}\n").unwrap();
        std::fs::write(dir.join("docs/c.md"), "alpha in prose\n").unwrap();
        dir
    }

    fn outside_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmax-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn rendered_output(
        stdout: execution::CapturedStream,
        stderr: execution::CapturedStream,
        log_path: Option<PathBuf>,
        log_truncated: bool,
    ) -> ProcessOutput {
        ProcessOutput {
            termination: Termination::Exited(std::process::ExitStatus::default()),
            stdout,
            stderr,
            log_path,
            log_truncated,
            left_running: None,
            woke_sleep: None,
            detached_pids: Vec::new(),
            oom_killed: false,
            oom_kills_after: None,
            silent_before_timeout: None,
            had_output: false,
            spam_loop: None,
            elapsed: Duration::ZERO,
            peak_rss_bytes: None,
        }
    }

    fn stream(total_bytes: u64, head: &[u8], tail: &[u8]) -> execution::CapturedStream {
        execution::CapturedStream { total_bytes, head: head.to_vec(), tail: tail.to_vec() }
    }

    fn png(width: u32, height: u32, len: usize) -> Vec<u8> {
        let mut b = [&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..], b"IHDR", &width.to_be_bytes(), &height.to_be_bytes()].concat();
        b.resize(len.max(b.len()), 7);
        b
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

    fn encode_png_rgb(img: &(u32, u32, Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, img.0, img.1);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&img.2).unwrap();
        out
    }

    fn encode_jpeg_rgb(img: &(u32, u32, Vec<u8>), quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality)
            .encode(&img.2, img.0 as u16, img.1 as u16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    #[tokio::test]
    async fn atomic_writes_pipes_inplace_mode_and_cancel_settlement() {
        // Started mutation settles before cancellation returns.
        let root = temp_project();
        let fin = root.join("finished.txt");
        let w = fin.clone();
        let (stx, srx) = tokio::sync::oneshot::channel();
        let (rtx, rrx) = std::sync::mpsc::channel();
        let task = tokio::task::spawn_blocking(move || {
            stx.send(()).unwrap();
            rrx.recv().unwrap();
            std::fs::write(w, "settled").unwrap();
            ToolOutcome::ok("written".into())
        });
        let cancel = Arc::new(CancelToken::default());
        let mut settled = tokio::spawn(finish_file_task(task, true, cancel.clone()));
        srx.await.unwrap();
        cancel.cancel();
        let early = tokio::time::timeout(Duration::from_millis(50), &mut settled).await;
        let waited = early.is_err();
        rtx.send(()).unwrap();
        let out = match early {
            Ok(r) => r.unwrap(),
            Err(_) => settled.await.unwrap(),
        };
        assert!(waited && out.ok && std::fs::read_to_string(&fin).unwrap() == "settled");

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};

            // Named pipe refused immediately with or without reader.
            let pipe = root.join("pipe");
            let cname = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cname.as_ptr(), 0o644) }, 0);
            let (dtx, drx) = std::sync::mpsc::channel();
            let tp = pipe.clone();
            std::thread::spawn(move || {
                let alone = write_regular(&tp, "pipe", b"x", 0o666).err();
                let r = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&tp).unwrap();
                let attached = write_regular(&tp, "pipe", b"x", 0o666).err();
                drop(r);
                let _ = dtx.send((alone, attached));
            });
            let (alone, attached) = drx.recv_timeout(Duration::from_secs(5)).unwrap();
            let want = Some("pipe is a named pipe, not a regular file".to_string());
            assert_eq!((alone, attached), (want.clone(), want));
            assert!(std::fs::symlink_metadata(&pipe).unwrap().file_type().is_fifo());

            // write_in_place refuses when path was renamed over.
            let linked = root.join("linked.txt");
            std::fs::write(&linked, "old\n").unwrap();
            std::fs::hard_link(&linked, root.join("alias.txt")).unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&linked).unwrap();
            let meta = f.metadata().unwrap();
            std::fs::write(root.join("other.txt"), "other\n").unwrap();
            std::fs::rename(root.join("other.txt"), &linked).unwrap();
            assert!(write_in_place(&linked, f, &meta, "linked.txt", b"new\n").is_err());
            assert_eq!(std::fs::read_to_string(root.join("alias.txt")).unwrap(), "old\n");
            assert_eq!(std::fs::read_to_string(&linked).unwrap(), "other\n");

            // Temp replacement file is created 0600 before taking target's 0640 mode.
            let sec = root.join("secret.env");
            std::fs::write(&sec, "old\n").unwrap();
            std::fs::set_permissions(&sec, std::fs::Permissions::from_mode(0o640)).unwrap();
            CREATED_MODE.with(|c| c.set(None));
            assert_eq!(write_regular(&sec, "secret.env", b"new\n", 0o666), Ok(()));
            let created = CREATED_MODE.with(|c| c.take()).unwrap();
            assert_eq!(created & 0o077, 0);
            assert_eq!(std::fs::metadata(&sec).unwrap().permissions().mode() & 0o7777, 0o640);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn confinement_symlinks_scoped_temp_and_auto_mode_unjail() {
        use crate::config::ApprovalMode;
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        use crate::registry::Registry;
        use crate::state::Core;

        let root = temp_project();
        let outside = outside_dir();
        std::fs::write(outside.join("secret.txt"), "alpha outside\n").unwrap();
        std::os::unix::fs::symlink(outside.join("planted.txt"), root.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing"), root.join("cache")).unwrap();
        std::os::unix::fs::symlink("notes.txt", root.join("relay.txt")).unwrap();
        std::os::unix::fs::symlink("notes.txt/", root.join("trail.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("vendor")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("docs/leak.txt")).unwrap();

        for p in ["notes.txt", "cache/planted.txt", "relay.txt", "src/../notes.txt", "notes.txt/", "notes.txt/.", "trail.txt"] {
            let out = write_file(&root, &json!({"path": p, "content": "x\n"}));
            assert!(!out.ok && out.output.contains("path escapes the project root"), "{p}: {}", out.output);
        }
        assert!(!outside.join("planted.txt").exists() && !outside.join("missing").exists());

        assert_eq!(grep_tool(&root, &json!({"pattern": "alpha outside"})).output, "no matches");
        assert!(!grep_tool(&root, &json!({"pattern": "alpha", "path": "vendor"})).ok);
        assert!(!glob_tool(&root, &json!({"pattern": "**/*.txt"})).output.contains("leak.txt"));
        assert!(!glob_tool(&root, &json!({"pattern": "vendor/**"})).ok);
        assert!(!list_dir(&root, &json!({"path": "vendor"})).ok);
        for p in ["docs/leak.txt", "docs/leak.txt/", "docs/leak.txt/."] {
            assert!(!read_file(&root, &json!({"path": p})).ok);
            assert!(!edit_file(&root, &json!({"path": p, "old_string": "alpha", "new_string": "b"})).ok);
        }

        // In-root symlinks keep working.
        std::os::unix::fs::symlink(root.join("src"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink("src/a.rs", root.join("a_link.rs")).unwrap();
        assert!(read_file(&root, &json!({"path": "a_link.rs"})).output.contains("alpha_two"));
        assert!(write_file(&root, &json!({"path": "alias/fresh.rs", "content": "fn f() {}\n"})).ok);
        assert!(root.join("src/fresh.rs").exists());

        // Scoped temp dirs (openmax-check / openmax-scratch) allow read/write/edit & block escapes.
        let nonce = uuid::Uuid::new_v4();
        let check_dir = std::env::temp_dir().join("openmax-check").join(format!("t-{nonce}"));
        let scratch_dir = std::env::temp_dir().join("openmax-scratch").join(format!("t-{nonce}"));
        std::fs::create_dir_all(&check_dir).unwrap();
        std::fs::create_dir_all(&scratch_dir).unwrap();
        let scr_nested = scratch_dir.join("nested/s.py");
        assert!(write_file(&root, &json!({"path": scr_nested.to_string_lossy(), "content": "x = 1\n"})).ok);
        assert!(edit_file(&root, &json!({"path": scr_nested.to_string_lossy(), "old_string": "1", "new_string": "2"})).ok);
        assert_eq!(std::fs::read_to_string(&scr_nested).unwrap(), "x = 2\n");
        let esc_link = check_dir.join("escape.txt");
        std::os::unix::fs::symlink(outside.join("secret.txt"), &esc_link).unwrap();
        assert!(!read_file(&root, &json!({"path": esc_link.to_string_lossy()})).ok);
        assert!(!write_file(&root, &json!({"path": esc_link.to_string_lossy(), "content": "x"})).ok);
        assert!(read_file(&root, &json!({"path": outside.join("secret.txt").to_string_lossy()})).ok);
        assert!(!write_file(&root, &json!({"path": outside.join("secret.txt").to_string_lossy(), "content": "x"})).ok);

        // Ask mode confines write/edit; Auto mode unjails canonical host paths while keeping .. & escaping symlinks blocked.
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, ApprovalMode::Ask).unwrap();
        core.set_project_approval_mode(&root, ApprovalMode::Ask).unwrap();
        let reg = Registry::builtin_only();
        let cache = ReadCache::with_caps(&root, OutputCaps::default());
        let cancel = Arc::new(CancelToken::default());
        let host_w = outside.join("nested/site.conf");
        let host_e = outside.join("svc.conf");
        std::fs::write(&host_e, "port = 80\n").unwrap();
        assert!(!cache.run(&reg, "write_file", &json!({"path": host_w.to_string_lossy(), "content": "a\n"}), &core, OutputCaps::default(), &cancel).await.ok);
        assert!(!cache.run(&reg, "edit_file", &json!({"path": host_e.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await.ok);

        core.set_project_approval_mode(&root, ApprovalMode::Auto).unwrap();
        assert!(cache.run(&reg, "write_file", &json!({"path": host_w.to_string_lossy(), "content": "ok\n"}), &core, OutputCaps::default(), &cancel).await.ok);
        assert!(cache.run(&reg, "edit_file", &json!({"path": host_e.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await.ok);
        assert_eq!(std::fs::read_to_string(&host_e).unwrap(), "port = 443\n");
        assert!(!cache.run(&reg, "write_file", &json!({"path": "../escaped.txt", "content": "no"}), &core, OutputCaps::default(), &cancel).await.ok);
        assert!(!cache.run(&reg, "edit_file", &json!({"path": root.join("docs/leak.txt").to_string_lossy(), "old_string": "a", "new_string": "b"}), &core, OutputCaps::default(), &cancel).await.ok);

        // Permissions deny matches both raw and canonical symlink targets.
        let denied = outside.join("denied.conf");
        let alias = outside.join("alias_denied.conf");
        std::fs::write(&denied, "s=1\n").unwrap();
        std::os::unix::fs::symlink(&denied, &alias).unwrap();
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            format!("[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = '{}'\n", regex::escape(&denied.to_string_lossy())),
        ).unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto));
        assert!(matches!(evaluate_permissions(&perms, "write_file", &json!({"path": alias.to_string_lossy(), "content": "x"})), PermissionDecision::Deny { .. }));

        let _ = std::fs::remove_dir_all(check_dir);
        let _ = std::fs::remove_dir_all(scratch_dir);
        let _ = std::fs::remove_dir_all(outside);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn global_git_excludes_apply_only_inside_a_repository() {
        const CHILD: &str = "OPENMAX_TEST_GLOBAL_EXCLUDES";
        if std::env::var_os(CHILD).is_none() {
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
            assert!(child.status.success() && stdout.contains("1 passed"), "{stdout}{}", String::from_utf8_lossy(&child.stderr));
            return;
        }
        let project = outside_dir();
        std::fs::write(project.join("notes.log"), "alpha\n").unwrap();
        assert_eq!(glob_tool(&project, &json!({"pattern": "**/*.log"})).output, "notes.log");
        assert_eq!(strip_grep_revs(&grep_tool(&project, &json!({"pattern": "alpha"})).output), "notes.log:\n1: alpha\n");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        assert_eq!(glob_tool(&project, &json!({"pattern": "**/*.log"})).output, "no files matched");
        assert_eq!(grep_tool(&project, &json!({"pattern": "alpha"})).output, "no matches");
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn glob_grep_ignore_git_exclusion_and_filters() {
        let root = temp_project();
        assert_eq!(glob_walk_root(&root, "src/**/*.rs"), root.join("src"));
        assert_eq!(glob_walk_root(&root, "../elsewhere/*.rs"), root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "alpha secret\n").unwrap();
        std::fs::write(root.join(".env"), "alpha visible\n").unwrap();
        std::fs::write(root.join(".gitignore"), "*.ignored\n").unwrap();
        std::fs::write(root.join("drop.ignored"), "alpha ignored\n").unwrap();

        let g = glob_tool(&root, &json!({"pattern": "**/*"}));
        assert!(g.output.contains(".env") && !g.output.contains(".git/") && !g.output.contains("drop.ignored"), "{}", g.output);
        let gr = grep_tool(&root, &json!({"pattern": "alpha", "glob": "*.rs"}));
        assert_eq!(
            strip_grep_revs(&gr.output).lines().collect::<Vec<_>>(),
            ["src/a.rs:", "1: fn alpha() {}", "2: fn alpha_two() {}", "src/deep/b.rs:", "1: fn alpha_three() {}"]
        );
        let fo = grep_tool(&root, &json!({"pattern": "alpha", "files_only": true}));
        assert!(fo.ok && fo.output.contains("src/a.rs") && !fo.output.contains(".git/config") && !fo.output.contains("drop.ignored"));
        assert_eq!(skipped_note(1, 2, 3).as_deref(), Some("… not searched: 1 file over 1.5 MB, 2 files not UTF-8 text, 3 files unreadable"));
        assert_eq!(skipped_note(0, 0, 0), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_matching_ladder_batch_atomicity_hardlinks_and_diagnostics() {
        let root = temp_project();

        // Empty old_string, ambiguous match, mixed endings, and overlapping batch edits fail cleanly.
        assert!(!edit_file(&root, &json!({"path": "src/a.rs", "old_string": "", "new_string": "x"})).ok);
        assert!(!edit_file(&root, &json!({"path": "src/a.rs", "old_string": "alpha", "new_string": "beta"})).ok);
        std::fs::write(root.join("src/mix.txt"), "one\r\ntwo\nthree\r\none\r\ntwo\n").unwrap();
        let mix_err = edit_file(&root, &json!({"path": "src/mix.txt", "old_string": "one\ntwo", "new_string": "1\n2"}));
        assert!(!mix_err.ok && mix_err.output.contains("mixes CRLF and LF line endings"));
        assert!(!edit_file(&root, &json!({
            "path": "src/a.rs",
            "edits": [
                {"old_string": "fn alpha() {}", "new_string": "fn one() {}"},
                {"old_string": "alpha() {}", "new_string": "two() {}"}
            ]
        })).ok);

        // Lenient replacer ladder: line-number strip + CRLF preserve, reject internal whitespace, escape-normalized, blank-line trim without mid-identifier match.
        std::fs::write(root.join("src/s2.txt"), "zero\r\nalpha\r\nbeta\r\n").unwrap();
        assert!(edit_file(&root, &json!({"path": "src/s2.txt", "old_string": "2 alpha\n3 beta", "new_string": "ALPHA\nBETA"})).ok);
        assert_eq!(std::fs::read_to_string(root.join("src/s2.txt")).unwrap(), "zero\r\nALPHA\r\nBETA\r\n");

        std::fs::write(root.join("src/s56.rs"), "fn g() { let s = \"a  b\"; }\n").unwrap();
        assert!(!edit_file(&root, &json!({"path": "src/s56.rs", "old_string": "let s = \"a b\";", "new_string": "let s = \"x\";"})).ok);

        std::fs::write(root.join("src/s7.rs"), "fn hi() {\n\tlet msg = \"ok\";\n}\n").unwrap();
        assert!(edit_file(&root, &json!({"path": "src/s7.rs", "old_string": "fn hi() {\\n\\tlet msg = \\\"ok\\\";\\n}", "new_string": "fn hi() {\n\tlet msg = \"done\\n\";\n}"})).ok);
        assert_eq!(std::fs::read_to_string(root.join("src/s7.rs")).unwrap(), "fn hi() {\n\tlet msg = \"done\\n\";\n}\n");

        std::fs::write(root.join("src/s8.rs"), "let foobar = 1;\n").unwrap();
        assert!(!edit_file(&root, &json!({"path": "src/s8.rs", "old_string": "\nfoo\n", "new_string": "baz"})).ok);

        // similarity_ceiling never undercuts line_similarity.
        let long = format!("let table = [{}];", "7, ".repeat(400));
        for (line, needle) in [("fn alpha() {}", "fn almost() {}"), ("", ""), ("naïve café", "naive cafe"), (long.as_str(), "let table = [7, 7, 8];")] {
            let key = hint_text(needle);
            assert!(similarity_ceiling(hint_text(line), key, &byte_counts(key)) >= line_similarity(line, needle));
        }

        // Hard-link duplicate target rejection & batch rollback preserving 0755 mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let la = root.join("src/link_a.txt");
            let lb = root.join("src/link_b.txt");
            std::fs::write(&la, "a = 1\nb = 2\n").unwrap();
            std::fs::hard_link(&la, &lb).unwrap();
            let dup = edit_file(&root, &json!({"files": [
                {"path": "src/link_a.txt", "old_string": "a = 1", "new_string": "a = 10"},
                {"path": "src/link_b.txt", "old_string": "b = 2", "new_string": "b = 20"}
            ]}));
            assert!(!dup.ok && dup.output.contains("refer to the same file") && std::fs::read_to_string(&la).unwrap() == "a = 1\nb = 2\n");

            let script = root.join("src/run.sh");
            let created = root.join("src/new_dir/f.txt");
            std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let batch = vec![
                PreparedEdit {
                    path: script.clone(), rel: "src/run.sh".into(), file_id: None,
                    old_perms: Some(std::fs::Permissions::from_mode(0o755)), kind: PreparedKind::Edit, existed: true,
                    old: "#!/bin/sh\necho old\n".into(), old_bytes: Some(b"#!/bin/sh\necho old\n".to_vec()), old_stamp: None,
                    new: "#!/bin/sh\necho new\n".into(), normalized_any: false, noops: Vec::new(), total: 1,
                },
                PreparedEdit {
                    path: created.clone(), rel: "src/new_dir/f.txt".into(), file_id: None,
                    old_perms: None, kind: PreparedKind::Write, existed: false,
                    old: String::new(), old_bytes: None, old_stamp: None, new: "fresh\n".into(), normalized_any: false, noops: Vec::new(), total: 1,
                },
                PreparedEdit {
                    path: root.join("src"), rel: "src".into(), file_id: None,
                    old_perms: None, kind: PreparedKind::Edit, existed: true,
                    old: String::new(), old_bytes: None, old_stamp: None, new: "x".into(), normalized_any: false, noops: Vec::new(), total: 1,
                },
            ];
            assert!(commit_prepared_edits(&root, batch, false, false).is_err());
            assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho old\n");
            assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);
            assert!(!created.exists() && !root.join("src/new_dir").exists());
        }

        // Two-tier post-edit diagnostics: zero overhead on clean edits & tools.rs self-check; [diag:] on broken files, no __pycache__.
        let self_src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools.rs")).unwrap();
        assert_eq!(check_delimiter_balance("rs", &self_src), None);
        assert!(!write_file(&root, &json!({"path": "src/ok.json", "content": "{\"a\":[1]}\n"})).output.contains("[diag:"));
        assert!(write_file(&root, &json!({"path": "src/bad.rs", "content": "fn f() { let x = (1; }\n"})).output.contains("[diag:"));
        assert!(write_file(&root, &json!({"path": "src/bad.json", "content": "{\"a\":[1,}\n"})).output.contains("[diag:"));
        assert!(write_file(&root, &json!({"path": "src/bad.toml", "content": "[broken\nk = \n"})).output.contains("[diag:"));
        assert!(write_file(&root, &json!({"path": "src/bad.py", "content": "def broken(:\n pass\n"})).output.contains("[diag:"));
        assert!(!root.join("src/__pycache__").exists());
        assert!(write_file(&root, &json!({"path": "src/bad.sh", "content": "#!/bin/sh\nif true; then\n echo x\n"})).output.contains("[diag:"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn compound_actions_enforce_permissions_and_hooks() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        let root = temp_project();
        let data = root.join("data");
        std::fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            concat!(
                "[[rules]]\neffect = \"allow\"\ntool = \"edit_file\"\narg_regex = '^src/'\n",
                "[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = '^secrets/'\n",
                "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = '^cargo test$'\n",
                "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = 'rm -rf'\n",
            ),
        ).unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto));
        assert!(matches!(evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "rm -rf /"})), PermissionDecision::Deny { .. }));
        assert_eq!(evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "echo hi"})), PermissionDecision::Default);
        assert_eq!(evaluate_permissions(&perms, "edit_file", &json!({"path": "src/a.rs", "verify": "cargo test"})), PermissionDecision::Allow);
        assert!(matches!(evaluate_permissions(&perms, "edit_file", &json!({"files": [{"path": "src/a.rs"}, {"path": "secrets/k"}]})), PermissionDecision::Deny { .. }));

        let hook = root.join(".openmax/hooks/block.sh");
        std::fs::write(&hook, "#!/bin/sh\ngrep -q 'FORBIDDEN' && { echo 'blocked' >&2; exit 2; }\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(root.join(".openmax/hooks/block.toml"), "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \".openmax/hooks/block.sh\"\n").unwrap();
        let hooks = crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let cancel = Arc::new(CancelToken::default());
        assert!(matches!(pre_tool_use_checked(&hooks, "s1", "edit_file", &json!({"path": "src/a.rs", "verify": "echo FORBIDDEN"}), &root, &cancel).await, crate::hooks::PreToolResult::Block { .. }));
        assert!(matches!(pre_tool_use_checked(&hooks, "s1", "bash", &json!({"command": "echo fine"}), &root, &cancel).await, crate::hooks::PreToolResult::Allow));
        let _ = std::fs::remove_dir_all(root);
    }

    fn configuration_doc() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
        std::fs::read_to_string(path).unwrap().split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn cap_for(max_output_bytes: Option<usize>, window: Option<usize>) -> usize {
        OutputCaps::from_settings(&crate::config::Settings { max_output_bytes, ..Default::default() }, window).command_bytes
    }

    #[test]
    fn the_output_cap_follows_its_setting_down_to_the_documented_floor() {
        let (default, floor) = (cap_for(None, None), cap_for(Some(0), None));
        let documented = format!("`max_output_bytes` (default {default} with no known window, floor {floor})");
        assert!(configuration_doc().contains(&documented), "docs/configuration.md missing: {documented}");
        for window in [None, Some(16_384), Some(1_000_000)] {
            assert_eq!(cap_for(Some(floor + 1), window), floor + 1);
            assert_eq!(cap_for(Some(floor - 1), window), floor);
        }
    }

    #[test]
    fn the_output_cap_follows_the_window_between_its_bounds() {
        let (floor, ceiling) = (cap_for(None, None), cap_for(None, Some(usize::MAX)));
        assert!(floor < ceiling);
        for (window, expected) in [(16_384, floor), (32_000, 32_000 * 3 / 8), (65_536, ceiling), (1_000_000, ceiling)] {
            assert_eq!(cap_for(None, Some(window)), expected);
        }
        let documented = format!("three eighths of a byte per token of `context_tokens`, between {floor} and {ceiling}");
        assert!(configuration_doc().contains(&documented), "docs/configuration.md missing: {documented}");
    }

    #[tokio::test]
    async fn spill_log_keeps_every_byte_and_previews_within_cap() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps { command_bytes: 4_000, images: false, idle_watch: IdleWatch::Off, ..OutputCaps::default() };
        let fits = bash_tool(&data, &root, &json!({"command": "head -c 4000 /dev/zero | tr '\\0' a"}), caps, Arc::new(CancelToken::default())).await;
        assert_eq!((fits.output.len(), fits.process_truncated), (4_000, false));

        let out = bash_tool(&data, &root, &json!({"command": "seq 1 3000"}), caps, Arc::new(CancelToken::default())).await;
        let (notice, body) = out.output.split_once('\n').unwrap();
        let log = notice.split("bounded output log saved to ").nth(1).and_then(|r| r.split(';').next()).unwrap();
        let printed: String = (1..=3000).map(|i| format!("{i}\n")).collect();
        assert_eq!(std::fs::read_to_string(log).unwrap(), printed);
        assert!(body.len() <= 4_000 * 2 / 3 && body.starts_with("1\n2\n") && body.ends_with("2999\n3000\n"));
        let (head, rest) = body.split_once("[… ").unwrap();
        let (omitted, tail) = rest.split_once(" bytes omitted …]\n").unwrap();
        assert_eq!(head.len() + omitted.parse::<usize>().unwrap() + tail.len(), printed.len());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_eof_overflow_enoent_siblings_and_images() {
        let root = temp_project();
        std::fs::write(root.join("small.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        let eof = read_file(&root, &json!({"path": "small.txt", "offset": 50}));
        assert!(eof.ok && eof.output.contains("[EOF clamp: requested line 50 > 3 total lines; showing lines 1-3]") && eof.output.contains("1 one\n"));
        for off in [json!(u64::MAX), json!(u64::MAX.to_string())] {
            assert!(read_file(&root, &json!({"path": "small.txt", "offset": off})).output.contains("[EOF clamp:"));
            assert_eq!(read_file(&root, &json!({"path": "empty.txt", "offset": off})).output, "(empty file)");
        }

        // ENOENT sibling listing: sorted, capped at 20, never leaks outside root.
        std::fs::create_dir_all(root.join("many")).unwrap();
        for i in 0..25 {
            std::fs::write(root.join(format!("many/f{i:02}.txt")), "").unwrap();
        }
        let many = read_file(&root, &json!({"path": "many/nope.txt"}));
        assert!(!many.ok && many.output.contains("f19.txt, … (+5 more)") && !many.output.contains("f20.txt"));
        let ext = outside_dir();
        std::fs::write(ext.join("secret_sib.txt"), "x").unwrap();
        let abs_miss = read_file(&root, &json!({"path": ext.join("missing.txt").to_string_lossy()}));
        assert!(!abs_miss.ok && !abs_miss.output.contains("secret_sib.txt"));

        // Image header sizing, 5 MiB / 8-image budget, and batch 768px downscale at >= 4 images.
        let gif = [&b"GIF89a"[..], &300u16.to_le_bytes(), &200u16.to_le_bytes()].concat();
        let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xFF, 0xC0, 0, 17, 8][..], &768u16.to_be_bytes(), &1024u16.to_be_bytes()].concat();
        let webp_x = [&b"RIFF\0\0\0\0WEBP"[..], b"VP8X", &[0; 4], &[0, 0, 0, 0, 0x7F, 0x07, 0, 0x37, 0x04, 0]].concat();
        assert_eq!(image_size(&png(640, 480, 0)), Some((640, 480)));
        assert_eq!(image_size(&gif), Some((300, 200)));
        assert_eq!(image_size(&jpeg), Some((1024, 768)));
        assert_eq!(image_size(&webp_x), Some((1920, 1080)));
        assert_eq!(image_size(&png(640, 480, 0)[..20]), None);
        assert_eq!(image_size(b"plain"), None);

        let on = OutputCaps { images: true, ..OutputCaps::default() };
        let small_png = encode_png_rgb(&synthetic_rgb(16, 12));
        let mut ten = Vec::new();
        for i in 1..=10 {
            let name = format!("f{i:02}.png");
            std::fs::write(root.join(&name), &small_png).unwrap();
            ten.push(json!({"path": name}));
        }
        let out10 = super::read_file(&root, &json!({"files": ten}), on, &CancelToken::default());
        assert_eq!((out10.ok, out10.images.len(), out10.output.matches("[not shown: batch image limit]").count()), (true, MAX_IMAGES, 2));

        let big_jpg = encode_jpeg_rgb(&synthetic_rgb(1600, 1200), 80);
        for i in 1..=4 {
            std::fs::write(root.join(format!("b{i}.jpg")), &big_jpg).unwrap();
        }
        let out3 = super::read_file(&root, &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}]}), on, &CancelToken::default());
        assert!(out3.images.iter().all(|i| (i.width, i.height) == (1024, 768)));
        let out4 = super::read_file(&root, &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}, {"path": "b4.jpg"}]}), on, &CancelToken::default());
        assert!(out4.images.iter().all(|i| (i.width, i.height) == (768, 576)));

        let mib = 1024 * 1024;
        for name in ["big1.png", "big2.png", "big3.png"] {
            std::fs::write(root.join(name), png(10, 10, 2 * mib)).unwrap();
        }
        let out_b = super::read_file(&root, &json!({"files": [{"path": "big1.png"}, {"path": "big2.png"}, {"path": "big3.png"}]}), on, &CancelToken::default());
        assert_eq!((out_b.images.len(), out_b.output.matches("[not shown: batch image limit]").count()), (2, 1));
        let _ = std::fs::remove_dir_all(ext);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bash_deadlines_sleep_wake_hygiene_and_stream_rendering() {
        assert_eq!(bash_deadline(&json!({})).secs, BASH_DEFAULT_TIMEOUT_SECS);
        assert_eq!(bash_deadline(&json!({"timeout_secs": 0})).secs, 1);
        let past = bash_deadline(&json!({"timeout_secs": BASH_MAX_TIMEOUT_SECS + 300}));
        assert_eq!((past.secs, past.requested), (BASH_MAX_TIMEOUT_SECS, Some(BASH_MAX_TIMEOUT_SECS + 300)));
        assert!(past.timed_out_heading().contains("the most one call may run"));
        assert!(bash_deadline(&json!({"timeout_secs": 5})).timed_out_heading().contains("after 5s;"));

        let watch = |secs| OutputCaps::from_settings(&crate::config::Settings { stuck_command_secs: secs, ..Default::default() }, None).idle_watch;
        assert_eq!(watch(None), IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(DEFAULT_STUCK_IDLE_SECS)));
        assert_eq!(watch(Some(0)), IdleWatch::Off);
        assert_eq!(watch(Some(5)), IdleWatch::AfterIdle(Duration::from_secs(MIN_STUCK_SECS)));

        for safe in ["sleep 30", "sleep 60; tail -5 log", "cd /app && sleep 90; tail -5 log", "bash -c 'sleep 30; echo ok'"] {
            assert!(can_wake_sleep(safe), "{safe}");
        }
        for bad in ["sleep 2 && pytest", "sleep 60 || echo fail", "set -e; sleep 60; tail log", "bash -ec 'sleep 30; echo ok'", "sleep 30 | cat", "if sleep 60; then echo ok; fi"] {
            assert!(!can_wake_sleep(bad), "{bad}");
        }
        assert_eq!(sleep_wake_policy("cd /app && sleep 30"), SleepWake::TrailingSleep);
        assert_eq!(sleep_wake_policy("sleep 30; echo done"), SleepWake::KeepExit);

        // ANSI strip, repeated-line collapsing, CR progress stripping, UTF-8 cut safety.
        assert_eq!(strip_ansi("\x1b[31merr\x1b[0m \x1b]0;t\x07café"), "err café");
        assert_eq!(collapse_repeated_lines("x\nx\nx\n"), "x\nx\nx\n");
        assert_eq!(collapse_repeated_lines("polling...\n".repeat(4).as_str()), "polling...\n[repeated 3 more times]\n");
        assert_eq!(clean_output("\x1b[31mwarning line\x1b[0m\n".repeat(4).as_str()), "warning line\n[repeated 3 more times]\n");
        assert_eq!((kept_head("ééééé", 5), kept_tail("ééééé", 5)), ("éé", "éé"));

        let raw = "DL 10%\rDL 100%\nwin\r\nwarm 10%\rwarm 99%\r";
        let cr_out = rendered_output(stream(raw.len() as u64, b"", raw.as_bytes()), stream(0, b"", b""), None, false);
        assert_eq!(render_process_output(&cr_out, 4_000), ("DL 100%\nwin\r\nwarm 99%".into(), false));

        let ov = rendered_output(stream(3, b"ab", b"abc"), stream(0, b"", b""), None, false);
        assert_eq!(render_process_output(&ov, 100).0, "abc");
        let both = rendered_output(stream(6, b"", b"stdout"), stream(6, b"", b"stderr"), None, false);
        assert_eq!(render_process_output(&both, 100).0, "stdout\n[stderr]\nstderr");

        #[cfg(target_os = "linux")]
        {
            let root = temp_project();
            let caps = OutputCaps { idle_watch: IdleWatch::AfterIdle(Duration::from_millis(600)), ..OutputCaps::default() };
            let stuck = bash_tool(&root.join("data"), &root, &json!({"command": "echo before; mkfifo never; cat never", "timeout_secs": 60}), caps, Arc::new(CancelToken::default())).await;
            assert!(!stuck.ok && stuck.output.contains("looked stuck") && stuck.output.contains("before"), "{}", stuck.output);
            let slept = bash_tool(&root.join("data"), &root, &json!({"command": "sleep 2; echo slept", "timeout_secs": 60}), caps, Arc::new(CancelToken::default())).await;
            assert!(slept.ok && slept.output.contains("slept"));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn apex_v8_oom_spam_loop_and_dead_sleep_regressions() {
        assert_eq!(parse_cgroup_memory_max_mib("4294967296\n"), Some(4096));
        assert_eq!(parse_cgroup_memory_max_mib("max\n"), None);
        assert!(oom_note_suffix_with_limit(Some(2), Some(4096)).contains("(cgroup memory.max: 4096 MiB)"));

        let exit0 = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).status().unwrap();
        let exit137 = std::process::Command::new("/bin/sh").args(["-c", "exit 137"]).status().unwrap();
        let dl = || BashDeadline { secs: 60, requested: None };
        let empty = || stream(0, b"", b"");

        let mut silent_oom = rendered_output(stream(10, b"tail line\n", b"tail line\n"), empty(), None, false);
        silent_oom.termination = Termination::Exited(exit0);
        silent_oom.oom_killed = true;
        let out = render_bash_result_with_oom(&silent_oom, dl(), 8192, &AtomicBool::new(false), false, false, None, Some(1), Some(4096));
        assert!(out.ok && !out.output.contains("[env: oom_killed]") && out.output.contains("killed 1 process(es)") && out.output.contains("4096 MiB"));

        let mut loud_oom = rendered_output(stream(7, b"Killed\n", b"Killed\n"), empty(), None, false);
        loud_oom.termination = Termination::Exited(exit137);
        loud_oom.oom_killed = true;
        let out2 = render_bash_result_with_oom(&loud_oom, dl(), 8192, &AtomicBool::new(false), false, false, None, Some(1), Some(4096));
        assert!(!out2.ok && out2.output.contains("[env: oom_killed]") && !out2.output.contains("since the last result"));

        let mut spam = rendered_output(stream(20, b"retrying connection\n", b"retrying connection\n"), empty(), None, false);
        spam.termination = Termination::Stuck { idle: Duration::from_secs(17), running: Vec::new(), after_memory_kill: false };
        spam.spam_loop = Some((5 * 1024 * 1024 + 512 * 1024, "retrying connection".into()));
        let rendered = render_bash_result(&spam, dl(), 8192, &AtomicBool::new(false), false);
        assert!(!rendered.ok && rendered.output.starts_with("[openmax: stopped after 17s: repetitive output loop (~5.5 MiB"));

        assert_eq!(command_starts_detached_setsid("setsid sh -c 'exit 1' </dev/null >/dev/null 2>&1 &"), (true, true));
        assert_eq!(command_starts_detached_setsid("setsid --wait true"), (false, false));
        assert_eq!(cap_bare_leading_sleep("sleep 270; tail -n 3 log").as_deref(), Some("sleep 2; tail -n 3 log"));
        assert_eq!(cap_bare_leading_sleep("sleep 30"), None);

        #[cfg(target_os = "linux")]
        {
            let root = temp_project();
            let data = root.join("data");
            let bg = SessionBackground::default();
            let cancel = Arc::new(CancelToken::default());
            let fast = execute_in_session("bash", &json!({"command": "setsid sh -c 'exit 1' </dev/null >/dev/null 2>&1 & sleep 0.2"}), &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
            assert!(fast.ok && fast.output.contains(DETACHED_EXITED_EARLY_NOTE), "{}", fast.output);
            let t0 = std::time::Instant::now();
            let dead = execute_in_session("bash", &json!({"command": "sleep 60; echo woke_after_cap"}), &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
            assert!(dead.ok && t0.elapsed() < Duration::from_secs(10) && dead.output.contains("woke_after_cap") && dead.output.contains(STOPPED_DEAD_SLEEP_NOTE));
            let fresh_bg = SessionBackground::default();
            let legit = execute_in_session("bash", &json!({"command": "sleep 35", "timeout_secs": 1}), &data, &root, OutputCaps::default(), cancel.clone(), &fresh_bg).await;
            assert!(!legit.output.contains(STOPPED_DEAD_SLEEP_NOTE));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn read_cache_stamps_batch_isolation_overlap_and_ce5_ce6_regressions() {
        let root = temp_project();
        let data = root.join("data");
        let bg = SessionBackground::default();
        let cancel = Arc::new(CancelToken::default());

        // Same-size same-mtime external edit invalidates; concurrent mod before observe never poisons; lookup_stamped recheck works.
        let same = root.join("docs/same.txt");
        std::fs::write(&same, "alpha\n").unwrap();
        let orig_mtime = std::fs::metadata(&same).unwrap().modified().unwrap();
        let same_args = json!({"path": "docs/same.txt"});
        let mut cache = ReadCache::new(&root);
        let mut r0 = read_file(&root, &same_args);
        cache.observe("read_file", &same_args, &mut r0, false);
        assert!(cache.lookup("read_file", &same_args).is_some());
        std::fs::write(&same, "omega\n").unwrap();
        std::fs::OpenOptions::new().write(true).open(&same).unwrap().set_modified(orig_mtime).unwrap();
        cache.observe("bash", &json!({"command": "printf 'omega\\n' > docs/same.txt"}), &mut ToolOutcome::ok(String::new()), true);
        assert!(cache.lookup("read_file", &same_args).is_none());

        let racy = root.join("docs/racy.txt");
        let racy_args = json!({"path": "docs/racy.txt"});
        std::fs::write(&racy, "v1\n").unwrap();
        let mut stale = read_file(&root, &racy_args);
        std::fs::write(&racy, "v2\n").unwrap();
        cache.observe("read_file", &racy_args, &mut stale, false);
        assert!(cache.lookup("read_file", &racy_args).is_none());
        let mut fresh = read_file(&root, &racy_args);
        cache.observe("read_file", &racy_args, &mut fresh, false);
        let (canon, stamp, _) = cache.lookup_stamped("read_file", &racy_args).unwrap();
        assert!(file_matches_stamp(&canon, stamp));
        std::fs::write(&racy, "v3\n").unwrap();
        assert!(!file_matches_stamp(&canon, stamp));

        // Reduced-cap batched read never poisons standalone ReadCache.
        let caps = OutputCaps { explicit_output_bytes: Some(24_000), ..OutputCaps::default() };
        let big_body: String = (1..=220).map(|i| format!("plain data row {i:03}: {}\n", "x".repeat(32))).collect();
        std::fs::write(root.join("big.txt"), &big_body).unwrap();
        for i in 1..=5 {
            std::fs::write(root.join(format!("f{i}.txt")), format!("small {i}\n")).unwrap();
        }
        let batch_args = json!({"files": [{"path": "big.txt"}, {"path": "f1.txt"}, {"path": "f2.txt"}, {"path": "f3.txt"}, {"path": "f4.txt"}, {"path": "f5.txt"}]});
        let mut bout = super::read_file(&root, &batch_args, caps, &cancel);
        assert!(bout.ok && bout.output.contains("… output limit reached at line "));
        cache.observe("read_file", &batch_args, &mut bout, false);
        assert!(cache.lookup("read_file", &json!({"path": "big.txt"})).is_none());

        // Overlap collapsing, post-edit diff, clear().
        let lines_path = root.join("docs/lines.txt");
        let lines_text: String = (1..=360).map(|i| format!("line {i:03} body\n")).collect();
        std::fs::write(&lines_path, &lines_text).unwrap();
        let mut o1 = read_file(&root, &json!({"path": "docs/lines.txt", "offset": 1, "limit": 100}));
        cache.observe("read_file", &json!({"path": "docs/lines.txt", "offset": 1, "limit": 100}), &mut o1, false);
        // CE-6c: edit unread line 101 directly adjacent to shown=[1..=100] must NOT mark L101/L102 as shown.
        let mut e1 = edit_file(&root, &json!({"path": "docs/lines.txt", "old_string": "line 101 body\n", "new_string": "LINE 101A\nLINE 101B\n"}));
        assert!(e1.ok);
        cache.observe("edit_file", &json!({"path": "docs/lines.txt"}), &mut e1, true);
        let lcanon = lines_path.canonicalize().unwrap();
        assert_eq!(cache.entries[&lcanon].shown_line_intervals, vec![(1, 100)]);
        // Part B.5: sliding-window overlap collapses cleanly.
        let mut o2 = read_file(&root, &json!({"path": "docs/lines.txt", "offset": 101, "limit": 100}));
        cache.observe("read_file", &json!({"path": "docs/lines.txt", "offset": 101, "limit": 100}), &mut o2, false);
        let mut o3 = read_file(&root, &json!({"path": "docs/lines.txt", "offset": 160, "limit": 201}));
        cache.observe("read_file", &json!({"path": "docs/lines.txt", "offset": 160, "limit": 201}), &mut o3, false);
        assert!(o3.output.contains("[lines 160-197 unchanged since earlier read]") && o3.output.contains("198 "));

        // CE-5: reached_eof from partial tail read never suppresses unranged outline.
        let mut ce5 = String::new();
        for i in 1..=185 { ce5.push_str(&format!("// hdr {i:03} padding comment text for outline sizing\n")); }
        ce5.push_str("pub fn mid_one() {}\n");
        for i in 187..=520 { ce5.push_str(&format!("// body {i:03} padding comment text for outline sizing\n")); }
        ce5.push_str("pub fn hidden_mid() {}\n");
        for i in 522..=540 { ce5.push_str(&format!("// tail {i:03} padding comment text for outline sizing\n")); }
        std::fs::write(root.join("src/ce5.rs"), &ce5).unwrap();
        for a in [json!({"path": "src/ce5.rs", "offset": 1, "limit": 180}), json!({"path": "src/ce5.rs", "offset": 525, "limit": 50})] {
            let mut o = read_file(&root, &a);
            cache.observe("read_file", &a, &mut o, false);
        }
        assert!(cache.lookup("read_file", &json!({"path": "src/ce5.rs"})).is_none());
        let mut ou = read_file(&root, &json!({"path": "src/ce5.rs"}));
        cache.observe("read_file", &json!({"path": "src/ce5.rs"}), &mut ou, false);
        assert!(ou.output.contains("hidden_mid"));

        // CE-6a & CE-6b: outlines_summary skips deleted & refreshes bash-mutated; verify mutation invalidates snapshot.
        std::fs::write(root.join("src/del.rs"), "pub fn doomed() {}\n").unwrap();
        std::fs::write(root.join("src/fmt.txt"), "alpha\nbeta\n").unwrap();
        for p in ["src/del.rs", "src/fmt.txt"] {
            let mut o = read_file(&root, &json!({"path": p}));
            cache.observe("read_file", &json!({"path": p}), &mut o, false);
        }
        std::fs::remove_file(root.join("src/del.rs")).unwrap();
        assert!(!cache.outlines_summary(4096).contains("doomed"));
        let eargs = json!({"path": "src/fmt.txt", "old_string": "beta", "new_string": "BETA", "verify": "printf 'fmt\\n' >> src/fmt.txt"});
        let mut eout = execute_in_session("edit_file", &eargs, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await;
        assert!(eout.ok && eout.read_snapshots.is_empty());
        cache.observe("edit_file", &eargs, &mut eout, true);
        assert!(cache.lookup("read_file", &json!({"path": "src/fmt.txt"})).is_none());

        cache.clear();
        assert!(cache.lookup("read_file", &json!({"path": "src/ce5.rs"})).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v8_read_cache_p3_differential_model_checker() {
        use std::collections::BTreeSet;

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn range(&mut self, hi: usize) -> usize { (self.next() as usize) % hi.max(1) }
        }

        #[derive(Clone, Default)]
        struct ShadowFile {
            disk: Option<String>,
            ctx_sha: Option<[u8; 32]>,
            shown: BTreeSet<usize>,
            outline_shown: bool,
            reached_eof: bool,
            byte_capped_starts: Vec<(usize, usize, usize)>,
            epoch_bases: Vec<(Vec<String>, BTreeSet<usize>)>,
        }
        impl ShadowFile {
            fn archive_base(&mut self) {
                if let Some(d) = self.disk.as_deref().filter(|_| self.ctx_sha.is_some() && !self.shown.is_empty()) {
                    self.epoch_bases.push((d.lines().map(str::to_string).collect(), self.shown.clone()));
                }
            }
            fn clear_epoch_coverage(&mut self) {
                self.ctx_sha = None;
                self.shown.clear();
                self.outline_shown = false;
                self.reached_eof = false;
                self.byte_capped_starts.clear();
            }
        }

        fn make_big_rs(tag: usize) -> String {
            let mut s = String::new();
            for i in 1..=185 { s.push_str(&format!("// big_{tag} hdr {i:03} padding text for size\n")); }
            s.push_str(&format!("pub fn big_mid_{tag}() {{\n    let v = {tag};\n}}\n"));
            for i in 189..=525 { s.push_str(&format!("// big_{tag} row {i:03} padding text for size\n")); }
            s.push_str(&format!("pub fn big_tail_{tag}() {{}}\n"));
            s
        }
        fn make_mid_rs(tag: usize, count: usize) -> String {
            let mut s = format!("pub fn mid_head_{tag}() {{}}\n");
            for i in 2..=count { s.push_str(&format!("let mid_{tag}_line_{i:03} = {i};\n")); }
            s
        }
        fn make_small_txt(tag: usize, count: usize) -> String {
            (1..=count).map(|i| format!("small_{tag} item {i:03}\n")).collect()
        }
        fn parse_collapsed_spans(output: &str) -> Vec<(usize, usize)> {
            let mut spans = Vec::new();
            for line in output.lines() {
                if let Some(rest) = line.strip_prefix("[lines ").and_then(|r| r.strip_suffix(" unchanged since earlier read]")) {
                    if let Some((a, b)) = rest.split_once('-') {
                        if let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>()) { spans.push((s, e)); }
                    }
                }
            }
            spans
        }

        let root = temp_project();
        let data = root.join("data");
        let bg = SessionBackground::default();
        let cancel = Arc::new(CancelToken::default());
        let files = ["src/big.rs", "src/mid.rs", "src/small.txt"];

        for seed in [0xA1E7_0001u64, 0xA1E7_0002, 0xA1E7_0003, 0xA1E7_0004] {
            let mut rng = Rng(seed);
            let mut cache = ReadCache::new(&root);
            let mut model: HashMap<&str, ShadowFile> = HashMap::new();
            let mut seq = 1usize;

            for (idx, &rel) in files.iter().enumerate() {
                let text = match idx {
                    0 => make_big_rs(seq),
                    1 => make_mid_rs(seq, 170),
                    _ => make_small_txt(seq, 25),
                };
                seq += 1;
                std::fs::write(root.join(rel), &text).unwrap();
                model.insert(rel, ShadowFile { disk: Some(text), ..Default::default() });
            }

            for step in 0..140 {
                let rel = files[rng.range(files.len())];
                let path = root.join(rel);
                let op = rng.range(100);

                // Ensure deleted files get recreated occasionally so ops stay rich.
                if model[rel].disk.is_none() && op < 45 {
                    seq += 1;
                    let text = if rel == "src/big.rs" { make_big_rs(seq) } else if rel == "src/mid.rs" { make_mid_rs(seq, 140) } else { make_small_txt(seq, 20) };
                    std::fs::write(&path, &text).unwrap();
                    let sf = model.get_mut(rel).unwrap();
                    sf.disk = Some(text);
                    sf.clear_epoch_coverage();
                }

                if op < 30 {
                    // 1. read(offset, limit)
                    let total_hint = model[rel].disk.as_deref().map_or(20, |d| d.lines().count().max(1));
                    let offset = 1 + rng.range(total_hint + 15);
                    let limit = [20, 65, 120, 220, 500][rng.range(5)];
                    let args = json!({"path": rel, "offset": offset, "limit": limit});
                    let lookup = cache.lookup("read_file", &args);
                    let sf = model.get_mut(rel).unwrap();
                    if let Some(hit) = lookup {
                        assert!(hit.ok && hit.output.starts_with(UNCHANGED_READ_PREFIX), "seed={seed} step={step}");
                        let disk = sf.disk.as_deref().expect("lookup must never hit deleted file");
                        assert_eq!(sf.ctx_sha, Some(sha256_bytes(disk.as_bytes())), "stale lookup hit! seed={seed} step={step} {rel}");
                        let total = disk.lines().count();
                        if total > 0 && offset <= total {
                            let req_end = offset.saturating_add(limit).saturating_sub(1).min(total);
                            let all_shown = (offset..=req_end).all(|l| sf.shown.contains(&l));
                            let byte_cap_ok = sf.byte_capped_starts.iter().any(|&(s, e, cap)| s == offset && (limit >= cap || req_end >= e));
                            assert!(all_shown || byte_cap_ok, "lookup hit without full coverage: seed={seed} step={step} {rel} {offset}..={req_end}");
                        } else if total > 0 {
                            assert!(sf.reached_eof, "past-EOF lookup hit without reached_eof: seed={seed} step={step} {rel}");
                        }
                    } else {
                        let mut out = read_file(&root, &args);
                        let raw_snap = out.read_snapshots.first().cloned();
                        cache.observe("read_file", &args, &mut out, false);
                        if out.ok {
                            let disk = sf.disk.as_deref().expect("read_file succeeded on deleted file");
                            let disk_sha = sha256_bytes(disk.as_bytes());
                            let disk_lines: Vec<&str> = disk.lines().collect();
                            for (cs, ce) in parse_collapsed_spans(&out.output) {
                                if sf.ctx_sha == Some(disk_sha) {
                                    for ln in cs..=ce {
                                        assert!(sf.shown.contains(&ln), "collapsed unread line {ln}: seed={seed} step={step} {rel}");
                                    }
                                } else {
                                    for ln in cs..=ce {
                                        let want = disk_lines[ln - 1];
                                        assert!(
                                            sf.epoch_bases.iter().any(|(bl, bs)| bs.iter().any(|&i| bl.get(i - 1).map(String::as_str) == Some(want))),
                                            "post-edit collapsed line {ln} never shown in epoch: seed={seed} step={step} {rel}"
                                        );
                                    }
                                }
                            }
                            if sf.ctx_sha != Some(disk_sha) {
                                sf.archive_base();
                                sf.clear_epoch_coverage();
                                sf.ctx_sha = Some(disk_sha);
                            }
                            if let Some(snap) = raw_snap {
                                for &(s, e) in &snap.shown_spans { for ln in s..=e { sf.shown.insert(ln); } }
                                if snap.reached_eof || (snap.total_lines > 0 && (1..=snap.total_lines).all(|l| sf.shown.contains(&l)) && !snap.byte_capped) {
                                    sf.reached_eof = true;
                                }
                                if snap.byte_capped {
                                    if let Some(&(s, e)) = snap.shown_spans.first() {
                                        sf.byte_capped_starts.push((s, e, limit));
                                    }
                                }
                            }
                        }
                    }
                } else if op < 50 {
                    // 2. read(unranged) — directly verifies CE-5!
                    let args = json!({"path": rel});
                    let lookup = cache.lookup("read_file", &args);
                    let sf = model.get_mut(rel).unwrap();
                    if let Some(hit) = lookup {
                        assert!(hit.ok && hit.output.starts_with(UNCHANGED_READ_PREFIX));
                        let disk = sf.disk.as_deref().expect("unranged lookup hit deleted file");
                        assert_eq!(sf.ctx_sha, Some(sha256_bytes(disk.as_bytes())), "stale unranged lookup: seed={seed} step={step} {rel}");
                        let lines: Vec<&str> = disk.lines().collect();
                        let total = lines.len();
                        let outline_eligible = total > DEFAULT_READ_LINES.min(UNRANGED_OUTLINE_LINES)
                            && disk.len() > MAX_READ_BYTES.min(UNRANGED_OUTLINE_BYTES)
                            && scan_structural_symbols(&lines).iter().any(|s| s.start > OUTLINE_HEAD_LINES);
                        if outline_eligible {
                            assert!(
                                sf.outline_shown || (1..=total).all(|l| sf.shown.contains(&l)),
                                "CE-5 VIOLATION: unranged lookup suppressed outline without full coverage! seed={seed} step={step} {rel}"
                            );
                        } else if total > 0 {
                            let need_end = total.min(DEFAULT_READ_LINES);
                            let all_shown = (1..=need_end).all(|l| sf.shown.contains(&l));
                            let byte_cap_ok = sf.byte_capped_starts.iter().any(|&(s, e, cap)| s == 1 && (DEFAULT_READ_LINES >= cap || need_end >= e));
                            assert!(all_shown || byte_cap_ok, "unranged lookup hit without 1..={need_end}: seed={seed} step={step} {rel}");
                        }
                    } else {
                        let mut out = read_file(&root, &args);
                        let raw_snap = out.read_snapshots.first().cloned();
                        let raw_outlined = raw_snap.as_ref().is_some_and(|s| s.outlined_unranged);
                        cache.observe("read_file", &args, &mut out, false);
                        if out.ok {
                            let disk = sf.disk.as_deref().expect("unranged read succeeded on deleted file");
                            let disk_sha = sha256_bytes(disk.as_bytes());
                            let total = disk.lines().count();
                            if raw_outlined && !sf.outline_shown && !(1..=total).all(|l| sf.shown.contains(&l)) {
                                assert!(!out.output.starts_with(UNCHANGED_READ_PREFIX), "CE-5 VIOLATION in observe: seed={seed} step={step} {rel}");
                            }
                            if sf.ctx_sha != Some(disk_sha) {
                                sf.archive_base();
                                sf.clear_epoch_coverage();
                                sf.ctx_sha = Some(disk_sha);
                            }
                            if let Some(snap) = raw_snap {
                                for &(s, e) in &snap.shown_spans { for ln in s..=e { sf.shown.insert(ln); } }
                                if snap.outlined_full { sf.outline_shown = true; }
                                if snap.reached_eof || (snap.total_lines > 0 && (1..=snap.total_lines).all(|l| sf.shown.contains(&l)) && !snap.byte_capped) {
                                    sf.reached_eof = true;
                                }
                                if snap.byte_capped {
                                    if let Some(&(s, e)) = snap.shown_spans.first() {
                                        sf.byte_capped_starts.push((s, e, DEFAULT_READ_LINES));
                                    }
                                }
                            }
                        }
                    }
                } else if op < 72 {
                    // 3. edit_file (single, replace_all, or with verify that mutates disk — verifies CE-6b & CE-6c!)
                    let Some(old_disk) = model[rel].disk.clone() else { continue };
                    let old_lines: Vec<String> = old_disk.lines().map(str::to_string).collect();
                    if old_lines.is_empty() { continue; }
                    seq += 1;
                    // Bias target toward unread boundary adjacent to shown lines to stress CE-6c.
                    let pick_idx = if let Some(&max_s) = model[rel].shown.iter().next_back().filter(|&&m| m < old_lines.len() && rng.range(2) == 0) {
                        max_s // 0-based index of (max_s + 1), directly adjacent unread line!
                    } else {
                        rng.range(old_lines.len())
                    };
                    let old_line = old_lines[pick_idx].clone();
                    let new_line = if rng.range(3) == 0 {
                        format!("{old_line}\n// inserted_{seq}")
                    } else {
                        format!("// edited_{seq}_L{}", pick_idx + 1)
                    };
                    let verify_mutates = rng.range(5) == 0;
                    let replace_all = rng.range(4) == 0;
                    let mut args = json!({
                        "path": rel,
                        "old_string": format!("{old_line}\n"),
                        "new_string": format!("{new_line}\n"),
                        "replace_all": replace_all,
                    });
                    if verify_mutates {
                        args["verify"] = json!(format!("printf '// verify_fmt_{seq}\\n' >> {rel}"));
                    }
                    let mut out = if verify_mutates {
                        execute_in_session("edit_file", &args, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await
                    } else {
                        edit_file(&root, &args)
                    };
                    cache.observe("edit_file", &args, &mut out, true);
                    let sf = model.get_mut(rel).unwrap();
                    if out.ok {
                        let new_disk = std::fs::read_to_string(&path).unwrap();
                        if verify_mutates {
                            assert!(
                                cache.lookup("read_file", &json!({"path": rel})).is_none(),
                                "CE-6b VIOLATION: edit_file with mutating verify must invalidate ReadCache! seed={seed} step={step} {rel}"
                            );
                            sf.archive_base();
                            sf.disk = Some(new_disk);
                            sf.clear_epoch_coverage();
                        } else {
                            let new_lines: Vec<String> = new_disk.lines().map(str::to_string).collect();
                            let old_sha = sha256_bytes(old_disk.as_bytes());
                            let new_sha = sha256_bytes(new_disk.as_bytes());
                            if sf.ctx_sha == Some(old_sha) {
                                sf.archive_base();
                                // Exact ground-truth shifted shown lines: never mark unread adjacent lines as shown!
                                let mut next_shown = BTreeSet::new();
                                let old_refs: Vec<&str> = old_lines.iter().map(String::as_str).collect();
                                let new_refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
                                let diff = TextDiff::from_slices(&old_refs, &new_refs);
                                for dop in diff.ops() {
                                    let (or, nr) = (dop.old_range(), dop.new_range());
                                    if dop.tag() == DiffTag::Equal {
                                        for k in 0..(or.end - or.start) {
                                            if sf.shown.contains(&(or.start + k + 1)) {
                                                next_shown.insert(nr.start + k + 1);
                                            }
                                        }
                                    } else if !nr.is_empty() {
                                        let inside = if or.is_empty() {
                                            // Pure insertion strictly inside a contiguous shown interval: both flanking lines shown!
                                            or.start > 0 && sf.shown.contains(&or.start) && sf.shown.contains(&(or.start + 1))
                                        } else {
                                            (or.start + 1..=or.end).any(|l| sf.shown.contains(&l))
                                        };
                                        if inside {
                                            for ln in (nr.start + 1)..=nr.end { next_shown.insert(ln); }
                                        }
                                    }
                                }
                                let canon = path.canonicalize().unwrap();
                                if let Some(entry) = cache.entries.get(&canon) {
                                    for &(a, b) in &entry.shown_line_intervals {
                                        for ln in a..=b {
                                            assert!(
                                                next_shown.contains(&ln),
                                                "CE-6c VIOLATION: ReadCache marked unread line {ln} as shown after edit! seed={seed} step={step} {rel} cache={:?} truth={:?}",
                                                entry.shown_line_intervals, next_shown
                                            );
                                        }
                                    }
                                }
                                sf.shown = next_shown;
                                sf.ctx_sha = Some(new_sha);
                                sf.outline_shown = false;
                                sf.byte_capped_starts.clear();
                                sf.reached_eof = sf.reached_eof && !new_lines.is_empty() && sf.shown.contains(&new_lines.len());
                            } else {
                                sf.clear_epoch_coverage();
                            }
                            sf.disk = Some(new_disk);
                        }
                    } else {
                        sf.archive_base();
                        sf.clear_epoch_coverage();
                    }
                } else if op < 82 {
                    // 4. write_file (clean or with mutating verify — verifies CE-6b!)
                    seq += 1;
                    let content = if rel == "src/big.rs" {
                        make_big_rs(seq)
                    } else if rel == "src/mid.rs" {
                        make_mid_rs(seq, 120 + rng.range(60))
                    } else {
                        make_small_txt(seq, 15 + rng.range(30))
                    };
                    let verify_mutates = rng.range(3) == 0;
                    let mut args = json!({"path": rel, "content": content});
                    if verify_mutates {
                        args["verify"] = json!(format!("printf '// write_verify_{seq}\\n' >> {rel}"));
                    }
                    let mut out = if verify_mutates {
                        execute_in_session("write_file", &args, &data, &root, OutputCaps::default(), cancel.clone(), &bg).await
                    } else {
                        write_file(&root, &args)
                    };
                    cache.observe("write_file", &args, &mut out, true);
                    assert!(out.ok, "{}", out.output);
                    let new_disk = std::fs::read_to_string(&path).unwrap();
                    let sf = model.get_mut(rel).unwrap();
                    if verify_mutates {
                        assert!(
                            cache.lookup("read_file", &json!({"path": rel})).is_none(),
                            "CE-6b VIOLATION: write_file with mutating verify must invalidate ReadCache! seed={seed} step={step} {rel}"
                        );
                        sf.disk = Some(new_disk);
                        sf.clear_epoch_coverage();
                    } else {
                        let total = new_disk.lines().count();
                        sf.ctx_sha = Some(sha256_bytes(new_disk.as_bytes()));
                        sf.disk = Some(new_disk);
                        sf.shown = (1..=total).collect();
                        sf.outline_shown = false;
                        sf.reached_eof = true;
                        sf.byte_capped_starts.clear();
                        sf.epoch_bases.clear();
                    }
                } else if op < 90 {
                    // 5. bash_mutate
                    seq += 1;
                    let new_disk = if rel == "src/big.rs" {
                        make_big_rs(seq)
                    } else if rel == "src/mid.rs" {
                        make_mid_rs(seq, 130 + rng.range(40))
                    } else {
                        make_small_txt(seq, 10 + rng.range(20))
                    };
                    std::fs::write(&path, &new_disk).unwrap();
                    let mut bash_ok = ToolOutcome::ok("mutated\n".into());
                    cache.observe("bash", &json!({"command": format!("true > {rel}")}), &mut bash_ok, true);
                    let sf = model.get_mut(rel).unwrap();
                    sf.archive_base();
                    sf.disk = Some(new_disk);
                    sf.clear_epoch_coverage();
                } else if op < 95 {
                    // 6. bash_delete
                    if model[rel].disk.is_some() {
                        let _ = std::fs::remove_file(&path);
                        let mut bash_ok = ToolOutcome::ok(String::new());
                        cache.observe("bash", &json!({"command": format!("rm -f {rel}")}), &mut bash_ok, true);
                        let sf = model.get_mut(rel).unwrap();
                        sf.disk = None;
                        sf.clear_epoch_coverage();
                        sf.epoch_bases.clear();
                        assert!(cache.lookup("read_file", &json!({"path": rel})).is_none());
                    }
                } else {
                    // 7. mark_epoch_archived
                    cache.mark_epoch_archived();
                    for sf in model.values_mut() {
                        sf.clear_epoch_coverage();
                        sf.epoch_bases.clear();
                    }
                }

                // CE-6a invariant checked after EVERY single step:
                let summary = cache.outlines_summary(8192);
                for (&f_rel, sf) in &model {
                    let prefix = format!("- {f_rel}");
                    let line = summary.lines().find(|l| l.starts_with(&prefix) && l[prefix.len()..].starts_with([' ', '(', ':', '\n']).then_some(()).is_some() || l == &prefix);
                    match &sf.disk {
                        None => assert!(line.is_none(), "CE-6a VIOLATION: deleted file {f_rel} appeared in outlines_summary! seed={seed} step={step}\n{summary}"),
                        Some(disk) => if let Some(sline) = line {
                            let ls: Vec<&str> = disk.lines().collect();
                            if !ls.is_empty() {
                                let expect_len = format!("({}L)", ls.len());
                                assert!(sline.contains(&expect_len), "CE-6a VIOLATION: stale line count for {f_rel} (want {expect_len}): {sline}");
                            }
                            let fresh_syms = scan_structural_symbols(&ls);
                            if let Some((_, rest)) = sline.split_once("): ") {
                                for sym in fresh_syms.iter().take(4) {
                                    let head = truncate(&sym.header, 48);
                                    assert!(rest.contains(&*head), "CE-6a VIOLATION: stale symbol in outlines_summary for {f_rel}: want {head:?} in {sline}");
                                }
                            }
                        },
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bash_asymmetric_ok_3k_cap_spills_file_dump_tip_and_detached_exited_resets() {
        let root = temp_project();
        let data = root.join("data");
        // 1200 * 30 B = 36,000 B (> 32 KiB large-window ok cap); 900 * 30 B = 27,000 B (inline on large-window 32 KiB); 300 * 30 B = 9,000 B (> 8 KiB default).
        let big: String = (1..=1200).map(|i| format!("line_{i:04}_payload_for_testing\n")).collect();
        let med27: String = (1..=900).map(|i| format!("line_{i:04}_payload_for_testing\n")).collect();
        let med: String = (1..=300).map(|i| format!("line_{i:04}_payload_for_testing\n")).collect();
        std::fs::write(root.join("big.txt"), &big).unwrap();
        std::fs::write(root.join("med27.txt"), &med27).unwrap();
        std::fs::write(root.join("med.txt"), &med).unwrap();
        let caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let small_caps = OutputCaps::default();
        let bg = SessionBackground::default();
        // Passing 36 KiB file dump on large_window spills & previews (~10 KiB), saves exact log, and appends read_file tip.
        let ok = run_bash(&data, &root, &json!({"command": "cd . && /bin/cat big.txt"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(ok.ok && ok.process_truncated && ok.output.len() < 11_500, "got len={}", ok.output.len());
        let log_path = ok.output.split("bounded output log saved to ").nth(1).and_then(|r| r.split(';').next()).unwrap();
        assert!(std::fs::read_to_string(log_path).unwrap() == big);
        assert!(ok.output.contains("use read_file(files=[{path,ranges}])"));
        // 27 KiB and 9 KiB now spill on large_window (6 KiB exit-0 cap), while 4 KiB stays inline; 9 KiB also spills on default window.
        let small4: String = (1..=120).map(|i| format!("line_{i:04}_payload_for_testing\n")).collect();
        std::fs::write(root.join("small4.txt"), &small4).unwrap();
        let before_logs = std::fs::read_dir(data.join("cmd-logs")).unwrap().count();
        let sm4_lw = run_bash(&data, &root, &json!({"command": "cd . && /bin/cat small4.txt"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(sm4_lw.ok && !sm4_lw.process_truncated && sm4_lw.output.len() >= 3_600);
        assert_eq!(std::fs::read_dir(data.join("cmd-logs")).unwrap().count(), before_logs);
        let med27_lw = run_bash(&data, &root, &json!({"command": "cd . && /bin/cat med27.txt"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(med27_lw.ok && med27_lw.process_truncated && med27_lw.output.len() < 7_000, "med27_lw len={}", med27_lw.output.len());
        let med_lw = run_bash(&data, &root, &json!({"command": "cd . && /bin/cat med.txt"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(med_lw.ok && med_lw.process_truncated && med_lw.output.len() < 7_000, "med_lw len={}", med_lw.output.len());
        let med_def = run_bash(&data, &root, &json!({"command": "cd . && /bin/cat med.txt"}), small_caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(med_def.ok && med_def.process_truncated && med_def.output.len() < 6_500, "med_def len={}", med_def.output.len());
        // Failing 9 KiB command on large_window keeps full output untruncated.
        let fail = run_bash(&data, &root, &json!({"command": "cat med.txt; exit 1"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(!fail.ok && !fail.process_truncated && fail.output.len() >= 9_000, "fail len={}", fail.output.len());
        // is_bash_file_dump rejects writes/in-place edits and accepts prefixed read-only dumps.
        assert!(is_bash_file_dump("cd /app && env LANG=C sed -n '1,200p' a.rs"));
        assert!(!is_bash_file_dump("cat <<'EOF' > run.py\nprint(1)\nEOF\npython3 run.py"));
        assert!(!is_bash_file_dump("sed -i 's/a/b/' a.py && pytest -v"));
        // Non-sleep command clears stale detached_exited so a later sleep is not truncated.
        bg.detached_exited.store(true, Relaxed);
        let _ = run_bash(&data, &root, &json!({"command": "echo move on"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(!bg.detached_exited.load(Relaxed));
        // write_ok_spill_log prunes expired cmd-ok-*.log entries via prune_spill_dir_sync (combined stdout+stderr > 32 KiB cap).
        let expired = data.join("cmd-logs").join("cmd-ok-expired.log");
        std::fs::write(&expired, "old").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
        std::fs::File::options().write(true).open(&expired).unwrap().set_modified(old_time).unwrap();
        let _ = run_bash(&data, &root, &json!({"command": "cd . && head -n 600 big.txt && head -n 600 big.txt >&2"}), caps, Arc::new(CancelToken::default()), &bg).await;
        assert!(!expired.exists(), "expired cmd-ok log must be pruned on write_ok_spill_log");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v10_aci_large_window_edit_shims_limit_zero_and_scratch_search() {
        let root = temp_project();
        // 1. Large-window 1-turn read fidelity (900L/36KiB full in large_window (1000L/48KiB), outline in small; 1260L/52KiB outlines in both).
        let mk_mod = |funcs: usize| {
            (1..=funcs).map(|i| {
                let body: String = (1..=28).map(|j| format!("    let value_slot_{j:02} = {i} + {j} + 1000;\n")).collect();
                format!("pub fn fn_{i:03}() -> usize {{\n{body}    {i}\n}}\n")
            }).collect::<String>()
        };
        let f900 = mk_mod(30); // 900 lines, ~36 KiB, 30 symbols
        let f1380 = mk_mod(46); // 1380 lines, ~51 KiB, 46 symbols
        std::fs::write(root.join("med.rs"), &f900).unwrap();
        std::fs::write(root.join("big.rs"), &f1380).unwrap();
        let small_caps = OutputCaps::default();
        let large_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(256_000));
        assert!(large_caps.large_window && !small_caps.large_window);
        let cancel = CancelToken::default();
        let r_small = super::read_file(&root, &json!({"path": "med.rs"}), small_caps, &cancel);
        assert!(r_small.ok && r_small.output.contains("--- outline (lines "), "small should outline: {}", &r_small.output[..200.min(r_small.output.len())]);
        let mut lcache = ReadCache::with_caps(&root, large_caps);
        let med_args = json!({"path": "med.rs"});
        let mut r_large = super::read_file(&root, &med_args, large_caps, &cancel);
        assert!(r_large.ok && r_large.output.contains("--- outline (lines ") && r_large.output.contains("pub fn fn_030()"), "large should outline 900L/36KiB (>800L/32KiB) with head + outline");
        lcache.observe("read_file", &med_args, &mut r_large, false);
        let r_large_dup = lcache.lookup("read_file", &med_args).unwrap();
        assert!(r_large_dup.ok && r_large_dup.output.contains("[unchanged: med.rs"));
        let r_1380 = super::read_file(&root, &json!({"path": "big.rs"}), large_caps, &cancel);
        assert!(r_1380.ok && r_1380.output.contains("--- outline (lines ") && r_1380.output.contains("pub fn fn_046()"), "large_window outlines 1380L/51KiB");
        let r_1380_win = super::read_file(&root, &json!({"path": "big.rs", "offset": 1, "limit": 1500}), large_caps, &cancel);
        assert!(r_1380_win.ok && !r_1380_win.output.contains("--- outline (lines ") && r_1380_win.output.contains("pub fn fn_046()"), "explicit window returns full 1380L verbatim");

        // 2. Exposed schema parameters & tight schema budget.
        let schemas = tool_schemas();
        let serialized = serde_json::to_string(schemas).unwrap();
        assert!(serialized.len() <= 2_650, "tool_schemas exceeded 2650B: {}", serialized.len());
        let by_name = |n: &str| schemas.as_array().unwrap().iter().find(|t| t["function"]["name"] == n).unwrap()["function"]["parameters"].clone();
        assert!(by_name("write_file")["properties"]["verify"].is_object());
        assert!(by_name("write_file")["properties"]["timeout_secs"].is_object());
        assert!(by_name("read_file")["properties"]["last_lines"].is_object());
        assert!(by_name("edit_file")["properties"]["replace_all"].is_object());
        assert!(by_name("edit_file")["properties"]["edits"]["items"]["properties"]["replace_all"].is_object());
        assert!(by_name("edit_file")["properties"]["timeout_secs"].is_object());
        assert!(by_name("glob")["properties"]["path"].is_object());
        assert!(by_name("grep")["properties"]["files_only"].is_object());
        assert!(by_name("grep")["properties"]["ignore_case"].is_object());
        assert!(by_name("grep")["properties"]["fixed"].is_object());
        assert_eq!(by_name("bash")["required"], json!(["command"]));

        // 3. All 4 forgiving edit_file.files[] parser shims.
        std::fs::write(root.join("s1.rs"), "alpha beta\n").unwrap();
        // (a) Dummy empty files entry ignored when top-level path + old_string/new_string present.
        let e1 = edit_file(&root, &json!({"path": "s1.rs", "old_string": "alpha", "new_string": "ALPHA", "files": [{"path": "", "edits": []}]}));
        assert!(e1.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "ALPHA beta\n", "{}", e1.output);
        // (b) Empty "content": "" inside files[] ignored when edits/old_string present, while content:"" alone still writes empty & non-empty content+edits errors.
        let e2 = edit_file(&root, &json!({"files": [{"path": "s1.rs", "content": "", "edits": [{"old_string": "beta", "new_string": "BETA"}]}]}));
        assert!(e2.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "ALPHA BETA\n", "{}", e2.output);
        let e2_err = edit_file(&root, &json!({"files": [{"path": "s1.rs", "content": "x", "edits": [{"old_string": "ALPHA", "new_string": "a"}]}]}));
        assert!(!e2_err.ok && e2_err.output.contains("cannot combine content"));
        std::fs::write(root.join("empty_me.txt"), "nonempty").unwrap();
        let e2_empty = edit_file(&root, &json!({"files": [{"path": "empty_me.txt", "content": ""}]}));
        assert!(e2_empty.ok && std::fs::read_to_string(root.join("empty_me.txt")).unwrap().is_empty());
        // (c) 1-entry files:[{path}] hoists top-level old_string/new_string.
        let e3 = edit_file(&root, &json!({"old_string": "ALPHA", "new_string": "GAMMA", "files": [{"path": "s1.rs"}]}));
        assert!(e3.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "GAMMA BETA\n", "{}", e3.output);
        // (d) Identical top-level + files[0] deduplicated (applied once, not failing on 2nd apply!).
        let e4 = edit_file(&root, &json!({"path": "s1.rs", "old_string": "GAMMA", "new_string": "DELTA", "files": [{"path": "s1.rs", "old_string": "GAMMA", "new_string": "DELTA"}]}));
        assert!(e4.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "DELTA BETA\n", "{}", e4.output);

        // 4. read_file(limit=0) returns default lines instead of 0 lines (direct & through ReadCache).
        std::fs::write(root.join("ten.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let mut r0c = ReadCache::new(&root);
        let r0_args = json!({"path": "ten.txt", "offset": 1, "limit": 0});
        let mut r0 = super::read_file(&root, &r0_args, small_caps, &cancel);
        assert!(r0.ok && r0.output.contains("1 l1") && r0.output.contains("5 l5"), "{}", r0.output);
        r0c.observe("read_file", &r0_args, &mut r0, false);
        let r0_dup = r0c.lookup("read_file", &r0_args).unwrap();
        assert!(r0_dup.ok && r0_dup.output.contains("[unchanged: ten.txt"), "{}", r0_dup.output);

        // 5. /tmp/openmax-scratch works in list_dir, glob, grep while /tmp, /etc, and escaping symlinks stay blocked!
        let scratch_base = std::env::temp_dir().join("openmax-scratch");
        let sub = scratch_base.join(format!("v10-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("probe.py"), "MAGIC_SCRATCH_NEEDLE = 42\n").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hosts", sub.join("escape.txt"));
        let l_root = list_dir(&root, &json!({"path": scratch_base.display().to_string()}));
        assert!(l_root.ok && l_root.output.contains(sub.file_name().unwrap().to_str().unwrap()), "{}", l_root.output);
        let l_sub = list_dir(&root, &json!({"path": sub.display().to_string()}));
        assert!(l_sub.ok && l_sub.output.contains("probe.py"), "{}", l_sub.output);
        let g_sub = glob_tool(&root, &json!({"path": sub.display().to_string(), "pattern": "**/*.py"}));
        assert!(g_sub.ok && g_sub.output.contains("probe.py"), "{}", g_sub.output);
        let gr_sub = grep_tool(&root, &json!({"path": sub.display().to_string(), "pattern": "MAGIC_SCRATCH_NEEDLE"}));
        assert!(gr_sub.ok && gr_sub.output.contains("MAGIC_SCRATCH_NEEDLE"), "{}", gr_sub.output);
        // Symlink escaping /tmp/openmax-scratch must NOT be matched by glob/grep.
        let gr_esc = grep_tool(&root, &json!({"path": sub.display().to_string(), "pattern": "localhost"}));
        assert!(gr_esc.ok && !gr_esc.output.contains("escape.txt"), "{}", gr_esc.output);
        // /tmp and /etc remain strictly rejected.
        assert!(!list_dir(&root, &json!({"path": "/tmp"})).ok);
        assert!(!glob_tool(&root, &json!({"path": "/etc", "pattern": "*"})).ok);
        assert!(!grep_tool(&root, &json!({"path": "/etc", "pattern": "root"})).ok);
        let _ = std::fs::remove_dir_all(&sub);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v11_tools_promotion_ro_bash_grep_edit_and_batch() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());

        // 1. try_promote_pure_read_bash: positive + injection/metachar/outside-root/binary negative cases.
        assert_eq!(try_promote_pure_read_bash("cat src/a.rs"), Some(json!({"path": "src/a.rs"})));
        assert_eq!(try_promote_pure_read_bash("nl src/a.rs"), Some(json!({"path": "src/a.rs"})));
        assert_eq!(try_promote_pure_read_bash("nl -ba src/a.rs"), Some(json!({"path": "src/a.rs"})));
        assert_eq!(try_promote_pure_read_bash("nl -b a src/a.rs"), Some(json!({"path": "src/a.rs"})));
        assert_eq!(try_promote_pure_read_bash("head src/a.rs"), Some(json!({"path": "src/a.rs", "offset": 1, "limit": 10})));
        assert_eq!(try_promote_pure_read_bash("head -n 25 src/a.rs"), Some(json!({"path": "src/a.rs", "offset": 1, "limit": 25})));
        assert_eq!(try_promote_pure_read_bash("head -25 src/a.rs"), Some(json!({"path": "src/a.rs", "offset": 1, "limit": 25})));
        assert_eq!(try_promote_pure_read_bash("tail src/a.rs"), Some(json!({"path": "src/a.rs", "last_lines": 10})));
        assert_eq!(try_promote_pure_read_bash("tail -n 30 src/a.rs"), Some(json!({"path": "src/a.rs", "last_lines": 30})));
        assert_eq!(try_promote_pure_read_bash("tail -30 src/a.rs"), Some(json!({"path": "src/a.rs", "last_lines": 30})));
        assert_eq!(try_promote_pure_read_bash("sed -n '10,40p' src/a.rs"), Some(json!({"path": "src/a.rs", "offset": 10, "limit": 31})));
        assert_eq!(try_promote_pure_read_bash("sed -n '12p' src/a.rs"), Some(json!({"path": "src/a.rs", "offset": 12, "limit": 1})));
        assert_eq!(try_promote_pure_read_bash("cat 'dir/my file.txt'"), Some(json!({"path": "dir/my file.txt"})));
        assert_eq!(try_promote_pure_read_bash("cat a b"), Some(json!({"files": [{"path": "a"}, {"path": "b"}]})));
        assert_eq!(try_promote_pure_read_bash("cd src && cat a.rs deep/b.rs"), Some(json!({"files": [{"path": "src/a.rs"}, {"path": "src/deep/b.rs"}]})));
        for bad in [
            "", "cat a | grep x", "cat a; id", "cat a && id", "cat a || id", "cat a > out", "cat < a",
            "cat *.rs", "cat a?.rs", "cat [a].rs", "cat $HOME/a", "cat $(id)", "cat `id`", "cat a\nid",
            "cat -n a b", "cat -", "head -c 10 a", "head -n 0 a", "tail -f a", "tail -n +5 a",
            "sed -n '1w out' a", "sed -n '40,10p' a", "sed -i 's/a/b/' a", "cat ~/a",
        ] {
            assert_eq!(try_promote_pure_read_bash(bad), None, "must not promote: {bad}");
        }
        // Outside-root, symlink escape, binary NUL, PNG image, dir, missing file must NOT promote.
        std::fs::write(root.join("bin.dat"), b"abc\0def").unwrap();
        std::fs::write(root.join("img.png"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hosts", root.join("esc.txt"));
        for no_p in ["cat /etc/hosts", "cat ../outside", "cat esc.txt", "cat bin.dat", "cat img.png", "cat src", "cat missing.txt"] {
            assert_eq!(promoted_read_args(&root, no_p), None, "must not resolve-promote: {no_p}");
        }
        // Out-of-range sed must fall back to shell (empty output), never read_file EOF tail fallback!
        std::fs::write(root.join("short3.txt"), "a\nb\nc\n").unwrap();
        assert!(promoted_read_args(&root, "sed -n '3p' short3.txt").is_some());
        assert_eq!(promoted_read_args(&root, "sed -n '10p' short3.txt"), None);
        let sed_oob = bash_tool(&data, &root, &json!({"command": "sed -n '10p' short3.txt"}), OutputCaps::default(), cancel.clone()).await;
        assert!(sed_oob.ok && sed_oob.output.trim() == "(no output)", "out-of-range sed must stay empty: {}", sed_oob.output);
        // End-to-end promotion inside run_bash + ReadCache dedup + post-edit diff collapse!
        let big_body: String = (1..=220).map(|i| format!("line_{i:03} = value_{i:03} // padding text for 10kb file\n")).collect();
        assert!(big_body.len() > 10_000);
        std::fs::write(root.join("big.txt"), &big_body).unwrap();
        let mut rcache = ReadCache::new(&root);
        let cat_args = json!({"command": "cat big.txt"});
        let mut out1 = bash_tool(&data, &root, &cat_args, OutputCaps::default(), cancel.clone()).await;
        assert!(out1.ok && !out1.process_truncated && out1.output.contains("1 line_001") && out1.output.contains("220 line_220"), "{}", out1.output);
        assert_eq!(out1.read_snapshots.len(), 1);
        rcache.observe("bash", &cat_args, &mut out1, true);
        let hit_bash = rcache.lookup("bash", &cat_args).expect("promoted bash repeat hits ReadCache");
        assert!(hit_bash.ok && hit_bash.output.contains("[unchanged: big.txt"), "{}", hit_bash.output);
        let hit_rf = rcache.lookup("read_file", &json!({"path": "big.txt"})).expect("read_file shares ReadCache with promoted bash");
        assert!(hit_rf.ok && hit_rf.output.contains("[unchanged: big.txt"), "{}", hit_rf.output);
        // Edit 1 line via edit_file -> promoted bash knows exact post-edit state and dedups!
        let mut ed = edit_file(&root, &json!({"path": "big.txt", "old_string": "line_110 = value_110", "new_string": "line_110 = CHANGED_110"}));
        assert!(ed.ok, "{}", ed.output);
        rcache.observe("edit_file", &json!({"path": "big.txt"}), &mut ed, true);
        let mut out2 = bash_tool(&data, &root, &cat_args, OutputCaps::default(), cancel.clone()).await;
        rcache.observe("bash", &cat_args, &mut out2, true);
        assert!(out2.ok && out2.output.contains("[unchanged: big.txt"), "{}", out2.output);
        // External 1-line change on disk -> promoted bash re-read collapses unchanged spans!
        let ext_body = big_body.replace("line_110 = value_110", "line_110 = EXTERNAL_110");
        std::fs::write(root.join("big.txt"), &ext_body).unwrap();
        let mut out3 = bash_tool(&data, &root, &cat_args, OutputCaps::default(), cancel.clone()).await;
        rcache.observe("bash", &cat_args, &mut out3, true);
        assert!(out3.ok && out3.output.contains("EXTERNAL_110") && out3.output.contains("unchanged"), "{}", out3.output);

        // 2. batch::is_safe_parallel_ro_bash: strict allowlist positive + negative cases.
        for ok_cmd in [
            "ls -la", "stat src/a.rs", "cat src/a.rs", "head -n 20 src/a.rs", "tail -n 20 src/a.rs",
            "wc -l src/a.rs", "pwd", "file src/a.rs", "which sh", "find src -type f",
            "rg alpha src", "grep -rn alpha src", "git diff HEAD", "git log -n 5",
            "git show HEAD", "git rev-parse HEAD", "git branch --list", "git branch --list -a",
            "ls src && wc -l src/a.rs | head -n 5",
        ] {
            assert!(crate::batch::is_safe_parallel_ro_bash(ok_cmd), "should be parallel-safe RO: {ok_cmd}");
        }
        for unsafe_cmd in [
            "", "sed -n 1w out.txt src/a.rs", "sed -i s/a/b/ src/a.rs", "git -c core.pager=sh log",
            "git diff --ext-diff", "git diff --textconv", "git diff --output=x", "git diff -o x",
            "git branch new_br", "git branch -D old_br", "find . -exec rm {} +", "find . -delete",
            "find . -ok rm {} ;", "find . -fprint x", "rg --pre sh foo", "rg --pre=sh foo",
            "tail -f src/a.rs", "tail -F src/a.rs", "tail --follow src/a.rs",
            "cat \"$HOME\"", "echo hi > out", "cat < src/a.rs", "ls $(id)", "ls `id`",
            "cat <(ls)", "ls &", "ls || pwd", "ls\npwd", "cat src/a.rs | tee out", "rm src/a.rs",
        ] {
            assert!(!crate::batch::is_safe_parallel_ro_bash(unsafe_cmd), "must NOT be parallel-safe RO: {unsafe_cmd}");
        }

        // 3. read_file.last_lines (normal, > total, empty, streaming > MAX_FILE_BYTES, ReadCache).
        let hundred: String = (1..=100).map(|i| format!("row_{i:03}\n")).collect();
        std::fs::write(root.join("hundred.txt"), &hundred).unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        let tl = read_file(&root, &json!({"path": "hundred.txt", "last_lines": 10}));
        assert!(tl.ok && tl.output.contains("91 row_091") && tl.output.contains("100 row_100") && !tl.output.contains("90 row_090") && !tl.output.contains("[EOF clamp:"), "{}", tl.output);
        let tl_all = read_file(&root, &json!({"path": "hundred.txt", "last_lines": 500}));
        assert!(tl_all.ok && tl_all.output.contains("1 row_001") && tl_all.output.contains("100 row_100"), "{}", tl_all.output);
        assert_eq!(read_file(&root, &json!({"path": "empty.txt", "last_lines": 10})).output, "(empty file)");
        let mut lrc = ReadCache::new(&root);
        let mut half = read_file(&root, &json!({"path": "hundred.txt", "offset": 1, "limit": 50}));
        lrc.observe("read_file", &json!({"path": "hundred.txt", "offset": 1, "limit": 50}), &mut half, false);
        assert!(lrc.lookup("read_file", &json!({"path": "hundred.txt", "last_lines": 90})).is_none(), "unread EOF must not hit cache");
        let mut full = read_file(&root, &json!({"path": "hundred.txt"}));
        lrc.observe("read_file", &json!({"path": "hundred.txt"}), &mut full, false);
        assert!(lrc.lookup("read_file", &json!({"path": "hundred.txt", "last_lines": 90})).is_some());
        assert!(lrc.lookup("read_file", &json!({"path": "hundred.txt", "last_lines": 80})).is_none(), "narrow <=80L & <=4KiB last_lines bypasses cache");
        assert!(lrc.lookup("read_file", &json!({"path": "hundred.txt", "last_lines": 10})).is_none(), "narrow last_lines bypasses cache");
        let mut big_buf = String::with_capacity(1_600_000);
        for i in 0..16_000 { big_buf.push_str(&format!("pad_{i:05}_{}\n", "z".repeat(86))); }
        big_buf.push_str("TAIL_ONE\nTAIL_TWO\n");
        std::fs::write(root.join("huge.txt"), &big_buf).unwrap();
        let tl_huge = read_file(&root, &json!({"path": "huge.txt", "last_lines": 2}));
        assert!(tl_huge.ok && tl_huge.output.contains("TAIL_ONE") && tl_huge.output.contains("TAIL_TWO") && !tl_huge.output.contains("[EOF clamp:"), "{}", tl_huge.output);

        // 4. grep match-centered 450-char clipping past col 300 (sparse + dense), ignore_case, fixed, glob.path.
        let long_line = format!("{}FAR_NEEDLE_TOKEN{}", "a".repeat(1200), "b".repeat(1200));
        std::fs::write(root.join("src/min1.js"), format!("{long_line}\n")).unwrap();
        let g_sparse = grep_tool(&root, &json!({"pattern": "FAR_NEEDLE_TOKEN", "path": "src"}));
        assert!(g_sparse.ok && g_sparse.output.contains("FAR_NEEDLE_TOKEN") && g_sparse.output.contains("…"), "sparse clip: {}", g_sparse.output);
        let dense_body: String = (0..8).map(|i| format!("{}FAR_NEEDLE_TOKEN_{i}{}\n", "c".repeat(1200), "d".repeat(1200))).collect();
        std::fs::write(root.join("src/min2.js"), &dense_body).unwrap();
        let g_dense = grep_tool(&root, &json!({"pattern": "FAR_NEEDLE_TOKEN", "path": "src"}));
        assert!(g_dense.ok && g_dense.output.contains("FAR_NEEDLE_TOKEN_7") && g_dense.output.contains("…"), "dense clip: {}", g_dense.output);
        std::fs::write(root.join("src/case.txt"), "Hello MixedCase\nfoo(bar)[0]+\nfoobar00\n").unwrap();
        assert_eq!(grep_tool(&root, &json!({"pattern": "mixedcase", "path": "src/case.txt"})).output, "no matches");
        assert!(grep_tool(&root, &json!({"pattern": "mixedcase", "path": "src/case.txt", "ignore_case": true})).output.contains("MixedCase"));
        let g_fix = grep_tool(&root, &json!({"pattern": "foo(bar)[0]+", "path": "src/case.txt", "fixed": true}));
        assert!(g_fix.ok && g_fix.output.contains("foo(bar)[0]+") && !g_fix.output.contains("foobar00"), "{}", g_fix.output);
        let gl = glob_tool(&root, &json!({"pattern": "*.rs", "path": "src/deep"}));
        assert!(gl.ok && gl.output.contains("src/deep/b.rs") && !gl.output.contains("src/a.rs"), "{}", gl.output);

        // 5. edit_file: duplicate-path sequential auto-merge (incl. atomic failure), mismatch ±4-line context, skip tier-1 when verify=, write_file.timeout_secs.
        std::fs::write(root.join("dup.rs"), "fn f() { let a = 1; let b = 2; }\n").unwrap();
        let dm = edit_file(&root, &json!({"files": [
            {"path": "dup.rs", "old_string": "let a = 1;", "new_string": "let a = 10;"},
            {"path": "./dup.rs", "old_string": "let a = 10; let b = 2;", "new_string": "let a = 10; let b = 20;"},
        ]}));
        assert!(dm.ok && std::fs::read_to_string(root.join("dup.rs")).unwrap() == "fn f() { let a = 10; let b = 20; }\n", "{}", dm.output);
        let dm_fail = edit_file(&root, &json!({"files": [
            {"path": "dup.rs", "old_string": "let a = 10;", "new_string": "let a = 99;"},
            {"path": "dup.rs", "old_string": "NONEXISTENT", "new_string": "x"},
        ]}));
        assert!(!dm_fail.ok && std::fs::read_to_string(root.join("dup.rs")).unwrap() == "fn f() { let a = 10; let b = 20; }\n");
        let multi_txt: String = (1..=30).map(|i| if matches!(i, 5 | 15 | 25) { "    DUP_TARGET()\n".into() } else { format!("    ctx_line_{i:02}\n") }).collect();
        std::fs::write(root.join("multi.rs"), &multi_txt).unwrap();
        let mm = edit_file(&root, &json!({"path": "multi.rs", "old_string": "DUP_TARGET()", "new_string": "X"}));
        assert!(!mm.ok && mm.output.contains("--- lines 1-30 ---") && mm.output.contains("5     DUP_TARGET()") && mm.output.contains("15     DUP_TARGET()") && mm.output.contains("25     DUP_TARGET()"), "{}", mm.output);
        let nf = edit_file(&root, &json!({"path": "multi.rs", "old_string": "ctx_line_13_typo", "new_string": "X"}));
        assert!(!nf.ok && nf.output.contains("10 ") && nf.output.contains("16 "), "{}", nf.output);
        // Skip tier-1 python compile check when verify= is set (while running it when verify= is absent).
        std::fs::write(root.join("bad.py"), "x = 1\n").unwrap();
        let no_v = edit_file(&root, &json!({"path": "bad.py", "old_string": "x = 1", "new_string": "def :\n    pass"}));
        assert!(no_v.ok && no_v.output.contains("[diag:"), "expected tier1 diag without verify: {}", no_v.output);
        std::fs::write(root.join("bad.py"), "x = 1\n").unwrap();
        let with_v = execute("edit_file", &json!({"path": "bad.py", "old_string": "x = 1", "new_string": "def :\n    pass", "verify": "true"}), &data, &root, OutputCaps::default(), cancel.clone()).await;
        assert!(with_v.ok && !with_v.output.contains("[diag:") && with_v.output.contains("[verify exit 0]"), "{}", with_v.output);
        let wt = execute("write_file", &json!({"path": "t.txt", "content": "ok\n", "verify": "sleep 5", "timeout_secs": 1}), &data, &root, OutputCaps::default(), cancel.clone()).await;
        assert!(wt.ok && wt.output.contains("[verify timed out after 1s"), "{}", wt.output);

        // 6. Parallel read_file_batch deterministic order & unpunished 96 KiB / 32 KiB caps + StatStamp check.
        let mut batch_files = Vec::new();
        for i in 0..6 {
            let name = format!("b_{i}.txt");
            let body = format!("MARKER_{i}\n{}", "q".repeat(120) + "\n").repeat(120); // ~15.5 KiB each (> old 12 KiB batch file cap!)
            std::fs::write(root.join(&name), &body).unwrap();
            batch_files.push(json!({"path": name}));
        }
        let br = read_file(&root, &json!({"files": batch_files}));
        assert!(br.ok, "{}", br.output);
        let mut last_pos = 0;
        for i in 0..6 {
            let hdr = format!("=== b_{i}.txt ===");
            let pos = br.output.find(&hdr).expect("missing batch header");
            assert!(pos >= last_pos, "batch order must be deterministic");
            last_pos = pos;
            assert!(br.output.contains(&format!("MARKER_{i}")));
        }
        assert!(br.output.len() > 60_000, "96 KiB batch cap must keep ~6x15 KiB files: {}", br.output.len());
        // Verify StatStamp invalidates immediately on same-second same-size external overwrite.
        let st_path = root.join("stamp_test.txt");
        std::fs::write(&st_path, "aaaa\n").unwrap();
        let s1 = sha256_bytes(b"aaaa\n");
        assert!(file_matches_stamp(&st_path, s1));
        std::fs::write(&st_path, "bbbb\n").unwrap();
        assert!(!file_matches_stamp(&st_path, s1));
        assert!(file_matches_stamp(&st_path, sha256_bytes(b"bbbb\n")));

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v12_turn_density_tools_and_read_cache_invariants() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());

        // 1. ReadCache 2nd-ask anti-boomerang bypass (<=2 rounds) + 20-round staleness decay.
        let body: String = (1..=80).map(|i| format!("row_{i:03} = {i}\n")).collect();
        std::fs::write(root.join("rc.txt"), &body).unwrap();
        let mut rc = ReadCache::new(&root);
        let args = json!({"path": "rc.txt"});
        let mut r1 = super::read_file(&root, &args, OutputCaps::default(), &cancel);
        rc.observe("read_file", &args, &mut r1, false);
        rc.next_round();
        let mut stub = rc.lookup("read_file", &args).expect("round 1 hits stub");
        assert!(stub.output.starts_with(UNCHANGED_READ_PREFIX));
        rc.observe("read_file", &args, &mut stub, false);
        rc.next_round();
        assert!(rc.lookup("read_file", &args).is_none(), "round 2 immediate re-ask after stub must bypass boomerang");
        let mut r2 = super::read_file(&root, &args, OutputCaps::default(), &cancel);
        rc.observe("read_file", &args, &mut r2, false);
        assert!(r2.output.contains("1 row_001"));
        for _ in 0..20 { rc.next_round(); }
        assert!(rc.lookup("read_file", &args).is_none(), "20+ rounds later must decay and deliver fresh content");

        // 2. edit_file: line hint disambiguation, multi-hunk error aggregation, sequential dependent edits[], batched .py tier-1.
        let dup_lines: String = (1..=60).map(|i| if matches!(i, 5 | 45) { "    target_call()\n".into() } else { format!("    pad_{i:02}()\n") }).collect();
        std::fs::write(root.join("hint.rs"), &dup_lines).unwrap();
        let h_ok = edit_file(&root, &json!({"path": "hint.rs", "edits": [{"old_string": "    target_call()", "new_string": "    replaced_call()", "line": 44}]}));
        assert!(h_ok.ok, "{}", h_ok.output);
        let after_hint = std::fs::read_to_string(root.join("hint.rs")).unwrap();
        assert!(after_hint.lines().nth(4).unwrap() == "    target_call()" && after_hint.lines().nth(44).unwrap() == "    replaced_call()");
        let multi_err = edit_file(&root, &json!({"path": "hint.rs", "edits": [
            {"old_string": "MISSING_ONE", "new_string": "A"},
            {"old_string": "MISSING_TWO", "new_string": "B"},
        ]}));
        assert!(!multi_err.ok && multi_err.output.contains("edit 1 of 2") && multi_err.output.contains("edit 2 of 2"), "{}", multi_err.output);
        std::fs::write(root.join("seq.rs"), "let a = 1; let b = 2;\n").unwrap();
        let seq_ok = edit_file(&root, &json!({"path": "seq.rs", "edits": [
            {"old_string": "let a = 1;", "new_string": "let a = 10;"},
            {"old_string": "let a = 10; let b = 2;", "new_string": "let a = 10; let b = 20;"},
        ]}));
        assert!(seq_ok.ok && std::fs::read_to_string(root.join("seq.rs")).unwrap() == "let a = 10; let b = 20;\n", "{}", seq_ok.output);
        std::fs::write(root.join("p1.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("p2.py"), "y = 2\n").unwrap();
        let batch_py = edit_file(&root, &json!({"files": [
            {"path": "p1.py", "old_string": "x = 1", "new_string": "x = 2"},
            {"path": "p2.py", "old_string": "y = 2", "new_string": "def :\n    pass"},
        ]}));
        assert!(batch_py.ok && batch_py.output.contains("[diag:") && !batch_py.output.lines().next().unwrap().contains("[diag:"), "{}", batch_py.output);

        // 3. list_dir optional path & depth=2; grep path: string[] & sparse MAX_GREP_LINE_CHARS clip.
        let ld_def = list_dir(&root, &json!({}));
        assert!(ld_def.ok && ld_def.output.contains("src/"), "{}", ld_def.output);
        let ld_tree = list_dir(&root, &json!({"path": "src", "depth": 2}));
        assert!(ld_tree.ok && ld_tree.output.contains("deep/") && ld_tree.output.contains("  b.rs"), "{}", ld_tree.output);
        std::fs::create_dir_all(root.join("extra")).unwrap();
        std::fs::write(root.join("extra/k.rs"), "MULTI_PATH_SENTINEL = 1\n").unwrap();
        let gp_arr = grep_tool(&root, &json!({"pattern": "MULTI_PATH_SENTINEL", "path": ["src", "extra"]}));
        assert!(gp_arr.ok && gp_arr.output.contains("extra/k.rs"), "{}", gp_arr.output);

        // 4. try_promote_pure_read_bash: cd &&, 2>/dev/null, cat | head/tail/sed.
        assert_eq!(try_promote_pure_read_bash("cd src && cat a.rs"), Some(json!({"path": "src/a.rs"})));
        assert_eq!(try_promote_pure_read_bash("cd src && head -n 20 a.rs 2>/dev/null"), Some(json!({"path": "src/a.rs", "offset": 1, "limit": 20})));
        assert_eq!(try_promote_pure_read_bash("cat src/a.rs | tail -n 15"), Some(json!({"path": "src/a.rs", "last_lines": 15})));
        assert_eq!(try_promote_pure_read_bash("cat src/a.rs | sed -n '2,8p'"), Some(json!({"path": "src/a.rs", "offset": 2, "limit": 7})));
        assert_eq!(try_promote_pure_read_bash("cd .. && cat /etc/passwd"), None, "cd + absolute path must not bypass cd validation");
        assert_eq!(promoted_read_args(&root, "cd .. && cat /etc/passwd"), None, "resolve jail must still reject escaped cd path");

        // 5. run_bash OPENMAX_IMAGE_DIR attaches generated PNG when caps.images == true.
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";
        let img_caps = OutputCaps { images: true, ..OutputCaps::default() };
        let img_cmd = format!("python3 -c \"import base64,os; open(os.path.join(os.environ['OPENMAX_IMAGE_DIR'],'dot.png'),'wb').write(base64.b64decode('{png_b64}'))\"");
        let img_out = bash_tool(&data, &root, &json!({"command": img_cmd}), img_caps, cancel.clone()).await;
        assert!(img_out.ok && img_out.images.len() == 1 && img_out.images[0].mime == "image/png", "bash OPENMAX_IMAGE_DIR failed: {}", img_out.output);

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v12_builder3_warm_diag_edits_caps_hints_cwd_and_simd() {
        let root = temp_project();
        let data = temp_project();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();

        // 1. Warm worker::syntax_check routing inside spawn_blocking (execute_in_session) for .py single + batch & .js.
        std::fs::write(root.join("w1.py"), "def ok():\n    return 1\n").unwrap();
        std::fs::write(root.join("w2.py"), "x = 1\n").unwrap();
        let py_bad = execute_in_session(
            "edit_file", &json!({"path": "w1.py", "old_string": "return 1", "new_string": "return ("}),
            &data, &root, OutputCaps::default(), cancel.clone(), &bg,
        ).await;
        assert!(py_bad.ok && py_bad.output.contains("[diag:"), "warm py diag missing: {}", py_bad.output);
        let py_fix = execute_in_session(
            "edit_file", &json!({"path": "w1.py", "old_string": "return (", "new_string": "return 2"}),
            &data, &root, OutputCaps::default(), cancel.clone(), &bg,
        ).await;
        assert!(py_fix.ok && !py_fix.output.contains("[diag:"), "fixed py should have no diag: {}", py_fix.output);
        let py_batch = execute_in_session(
            "edit_file", &json!({"files": [
                {"path": "w1.py", "old_string": "return 2", "new_string": "return 3"},
                {"path": "w2.py", "old_string": "x = 1", "new_string": "def broken(:\n    pass"},
            ]}),
            &data, &root, OutputCaps::default(), cancel.clone(), &bg,
        ).await;
        assert!(py_batch.ok && py_batch.output.contains("[diag:") && !py_batch.output.lines().next().unwrap().contains("[diag:"), "{}", py_batch.output);
        if std::process::Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success()) {
            std::fs::write(root.join("w.mjs"), "export const a = 1;\n").unwrap();
            let js_bad = execute_in_session(
                "edit_file", &json!({"path": "w.mjs", "old_string": "export const a = 1;", "new_string": "export const a = (;" }),
                &data, &root, OutputCaps::default(), cancel.clone(), &bg,
            ).await;
            assert!(js_bad.ok && js_bad.output.contains("[diag:"), "warm js diag missing: {}", js_bad.output);
        }

        // 2. Nested tab-vs-spaces & indent-width matching in edit_file + short-string false-match guard.
        let tab_go = "func run() {\n\tif ready {\n\t\tdoWork(1)\n\t\tdoWork(2)\n\t}\n}\n";
        std::fs::write(root.join("main.go"), tab_go).unwrap();
        let tab_ed = edit_file(&root, &json!({
            "path": "main.go",
            "old_string": "    if ready {\n        doWork(1)\n        doWork(2)\n    }",
            "new_string": "    if ready {\n        doWork(10)\n        if extra {\n            doWork(20)\n        }\n    }",
        }));
        assert!(tab_ed.ok, "tab-vs-spaces edit failed: {}", tab_ed.output);
        assert_eq!(
            std::fs::read_to_string(root.join("main.go")).unwrap(),
            "func run() {\n\tif ready {\n\t\tdoWork(10)\n\t\tif extra {\n\t\t\tdoWork(20)\n\t\t}\n\t}\n}\n"
        );
        let two_sp = "fn f() {\n  if a {\n    step1();\n    step2();\n  }\n}\n";
        std::fs::write(root.join("two.rs"), two_sp).unwrap();
        let two_ed = edit_file(&root, &json!({
            "path": "two.rs",
            "old_string": "    if a {\n        step1();\n        step2();\n    }",
            "new_string": "    if a {\n        step1();\n        step3();\n    }",
        }));
        assert!(two_ed.ok, "2-space vs 4-space edit failed: {}", two_ed.output);
        assert_eq!(
            std::fs::read_to_string(root.join("two.rs")).unwrap(),
            "fn f() {\n  if a {\n    step1();\n    step3();\n  }\n}\n"
        );
        // Short 1-line (< 16 trimmed chars) must NOT match across mismatched tabs/spaces if stripped fallback is gated.
        std::fs::write(root.join("short.go"), "\t\tx := 1\n").unwrap();
        let short_no = edit_file(&root, &json!({"path": "short.go", "old_string": "    x := 1", "new_string": "    x := 2"}));
        // Note: 1-line `x := 1` matches pass 1 common-base strip (relative indent 0) as intended; test 1-line with interior diff fails.
        assert!(short_no.ok);
        std::fs::write(root.join("short2.go"), "func a() {\n\t\tx()\n}\n").unwrap();
        let short_guard = edit_file(&root, &json!({"path": "short2.go", "old_string": "  y()", "new_string": "  z()"}));
        assert!(!short_guard.ok);

        // 3. Partial-success commit for disjoint multi-file edit_file(files=[...]) + single-file atomicity.
        std::fs::write(root.join("p_ok1.rs"), "const A: i32 = 1;\n").unwrap();
        std::fs::write(root.join("p_ok2.rs"), "const B: i32 = 2;\n").unwrap();
        std::fs::write(root.join("p_bad.rs"), "const C: i32 = 3;\nconst D: i32 = 4;\n").unwrap();
        let mut rcache = ReadCache::new(&root);
        for f in ["p_ok1.rs", "p_ok2.rs", "p_bad.rs"] {
            let mut ro = read_file(&root, &json!({"path": f}));
            rcache.observe("read_file", &json!({"path": f}), &mut ro, false);
        }
        let batch_args = json!({"files": [
            {"path": "p_ok1.rs", "old_string": "const A: i32 = 1;", "new_string": "const A: i32 = 11;"},
            {"path": "p_bad.rs", "old_string": "const C: i32 = 999;", "new_string": "const C: i32 = 33;"},
            {"path": "p_ok2.rs", "old_string": "const B: i32 = 2;", "new_string": "const B: i32 = 22;"},
        ]});
        let atomic_multi = edit_file(&root, &batch_args);
        assert!(!atomic_multi.ok, "multi-file batch with error must report ok=false");
        assert!(atomic_multi.output.contains("p_bad.rs") && atomic_multi.output.contains("Closest match"), "{}", atomic_multi.output);
        assert_eq!(std::fs::read_to_string(root.join("p_ok1.rs")).unwrap(), "const A: i32 = 1;\n", "atomic rollback preserves p_ok1.rs");
        assert_eq!(std::fs::read_to_string(root.join("p_ok2.rs")).unwrap(), "const B: i32 = 2;\n", "atomic rollback preserves p_ok2.rs");
        assert_eq!(std::fs::read_to_string(root.join("p_bad.rs")).unwrap(), "const C: i32 = 3;\nconst D: i32 = 4;\n");
        assert_eq!(atomic_multi.read_snapshots.len(), 1);
        assert!(atomic_multi.read_snapshots[0].is_ranged && atomic_multi.read_snapshots[0].path.ends_with("p_bad.rs"));
        // H4: mismatched control-flow indentation MUST NOT match silently!
        std::fs::write(root.join("ctrl.py"), "def process(items):\n    for x in items:\n        if x > 0:\n            total += x\n        return total\n").unwrap();
        let bad_indent = edit_file(&root, &json!({
            "path": "ctrl.py",
            "old_string": "if x > 0:\n    total += x\n    return total",
            "new_string": "if x > 0:\n    total += x * 2\n    return total"
        }));
        assert!(!bad_indent.ok, "must refuse control-flow-corrupting indent mismatch: {}", bad_indent.output);
        let _ = rcache;
        // Single-file duplicate-path batch remains strictly atomic!
        std::fs::write(root.join("atomic_one.rs"), "let x = 1;\nlet y = 2;\n").unwrap();
        let atomic_fail = edit_file(&root, &json!({"files": [
            {"path": "atomic_one.rs", "old_string": "let x = 1;", "new_string": "let x = 9;"},
            {"path": "atomic_one.rs", "old_string": "MISSING", "new_string": "NOPE"},
        ]}));
        assert!(!atomic_fail.ok && !atomic_fail.output.contains("applied"));
        assert_eq!(std::fs::read_to_string(root.join("atomic_one.rs")).unwrap(), "let x = 1;\nlet y = 2;\n");

        // 4. large_window 32 KiB bash cap, 24 KiB verify cap, and 25% stderr reserve.
        let lw_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let sm_caps = OutputCaps::default();
        assert_eq!(lw_caps.bash_output_bytes(), 32 * 1024);
        assert_eq!(lw_caps.verify_output_bytes(), 24 * 1024);
        assert_eq!(sm_caps.verify_output_bytes(), 8 * 1024);
        let stderr_res = run_bash(
            &data, &root,
            &json!({"command": "python3 -c 'import sys; print(\"S\"*40000); sys.stderr.write(\"Traceback (most recent call last):\\n\" + \"  frame\\n\"*15 + \"ValueError: UNIQUE_STDERR_SENTINEL\\n\"); sys.exit(1)'"}),
            sm_caps, cancel.clone(), &bg,
        ).await;
        assert!(!stderr_res.ok && stderr_res.output.contains("UNIQUE_STDERR_SENTINEL"), "stderr drowned out: {}", stderr_res.output);
        std::fs::write(root.join("vtest.txt"), "before\n").unwrap();
        let v_lw = execute_in_session(
            "edit_file", &json!({"path": "vtest.txt", "old_string": "before", "new_string": "after", "verify": "python3 -c 'print(\"V\"*16000)'"}),
            &data, &root, lw_caps, cancel.clone(), &bg,
        ).await;
        assert!(v_lw.ok && v_lw.output.len() >= 16_000 && !v_lw.output.contains("bytes omitted"), "16KiB verify should stay inline on large_window: len={}", v_lw.output.len());
        let v_sm = execute_in_session(
            "edit_file", &json!({"path": "vtest.txt", "old_string": "after", "new_string": "again", "verify": "python3 -c 'print(\"V\"*16000)'"}),
            &data, &root, sm_caps, cancel.clone(), &bg,
        ).await;
        assert!(v_sm.ok && v_sm.output.len() < 10_000, "16KiB verify should truncate on small window: len={}", v_sm.output.len());

        // 5. Multi-file cat a b promotion + ReadCache dedup.
        let f1_body: String = (1..=120).map(|i| format!("f1_line_{i:03}_padding_text_for_cache\n")).collect();
        let f2_body: String = (1..=120).map(|i| format!("f2_line_{i:03}_padding_text_for_cache\n")).collect();
        std::fs::write(root.join("cat_a.rs"), &f1_body).unwrap();
        std::fs::write(root.join("cat_b.rs"), &f2_body).unwrap();
        let mut cat_rc = ReadCache::new(&root);
        let cat2_args = json!({"command": "cat cat_a.rs cat_b.rs"});
        let mut cat2 = run_bash(&data, &root, &cat2_args, sm_caps, cancel.clone(), &bg).await;
        assert!(cat2.ok && cat2.read_snapshots.len() == 2 && cat2.output.contains("f1_line_001") && cat2.output.contains("f2_line_120"), "{}", cat2.output);
        cat_rc.observe("bash", &cat2_args, &mut cat2, true);
        let cat2_hit = cat_rc.lookup("bash", &cat2_args).expect("multi-file promoted cat hits ReadCache");
        assert!(cat2_hit.ok && cat2_hit.output.contains("[unchanged: cat_a.rs") && cat2_hit.output.contains("[unchanged: cat_b.rs"), "{}", cat2_hit.output);

        // 6. read_file ENOENT closest sibling 'did you mean:'.
        std::fs::create_dir_all(root.join("hints")).unwrap();
        for f in ["helper.rs", "helpers.rs", "handler.rs", "unrelated_xyz.rs"] {
            std::fs::write(root.join("hints").join(f), "x\n").unwrap();
        }
        let enoent = read_file(&root, &json!({"path": "hints/hlper.rs"}));
        assert!(!enoent.ok && enoent.output.contains("did you mean:") && enoent.output.contains("helper.rs"), "{}", enoent.output);
        let enoent_far = read_file(&root, &json!({"path": "hints/qqq_zzz_999.py"}));
        assert!(!enoent_far.ok && !enoent_far.output.contains("did you mean:"), "{}", enoent_far.output);

        // 7. bash exit 127 hint (.venv/bin & node_modules/.bin).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(root.join(".venv/bin")).unwrap();
            let venv_bin = root.join(".venv/bin/omx_fake_pytool");
            std::fs::write(&venv_bin, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&venv_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let e127_py = run_bash(&data, &root, &json!({"command": "omx_fake_pytool --version"}), sm_caps, cancel.clone(), &bg).await;
            assert!(!e127_py.ok && e127_py.output.contains("[hint: found at .venv/bin/omx_fake_pytool]"), "{}", e127_py.output);

            std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
            let nm_bin = root.join("node_modules/.bin/omx_fake_jstool");
            std::fs::write(&nm_bin, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&nm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let e127_js = run_bash(&data, &root, &json!({"command": "omx_fake_jstool"}), sm_caps, cancel.clone(), &bg).await;
            assert!(!e127_js.ok && e127_js.output.contains("[hint: found at node_modules/.bin/omx_fake_jstool]"), "{}", e127_js.output);
        }

        // 8. ReadCache <=80 lines AND <=4096 bytes slice returns lines directly; >4096 B or >80L returns stub.
        let thin_100: String = (1..=100).map(|i| format!("r{i:03}\n")).collect();
        let wide_60: String = (1..=60).map(|i| format!("row_{i:02}_{}\n", "W".repeat(90))).collect(); // ~5940 B
        std::fs::write(root.join("thin100.txt"), &thin_100).unwrap();
        std::fs::write(root.join("wide60.txt"), &wide_60).unwrap();
        let mut nrc = ReadCache::new(&root);
        let mut r_thin = read_file(&root, &json!({"path": "thin100.txt"}));
        nrc.observe("read_file", &json!({"path": "thin100.txt"}), &mut r_thin, false);
        assert!(nrc.lookup("read_file", &json!({"path": "thin100.txt", "offset": 1, "limit": 80})).is_none(), "<=80L & <=4KiB slice must return lines directly");
        assert!(nrc.lookup("read_file", &json!({"path": "thin100.txt", "offset": 1, "limit": 85})).is_some(), ">80L slice must return [unchanged:] stub");
        let mut r_wide = read_file(&root, &json!({"path": "wide60.txt"}));
        nrc.observe("read_file", &json!({"path": "wide60.txt"}), &mut r_wide, false);
        assert!(nrc.lookup("read_file", &json!({"path": "wide60.txt", "offset": 1, "limit": 50})).is_some(), "50L > 4KiB slice must still return [unchanged:] stub");
        assert!(nrc.lookup("read_file", &json!({"path": "wide60.txt", "offset": 1, "limit": 20})).is_none(), "20L <= 4KiB slice must return lines directly");

        // 9. SIMD memmem fixed grep (LF + CRLF + context + files_only).
        std::fs::write(root.join("simd_lf.txt"), "alpha\nbeta [fixed]+\ngamma\n").unwrap();
        std::fs::write(root.join("simd_crlf.txt"), "alpha\r\nbeta [fixed]+\r\ngamma\r\n").unwrap();
        let g_lf = grep_tool(&root, &json!({"pattern": "[fixed]+", "path": "simd_lf.txt", "fixed": true, "context": 1}));
        assert!(g_lf.ok && g_lf.output.contains("alpha") && g_lf.output.contains("beta [fixed]+") && g_lf.output.contains("gamma"), "{}", g_lf.output);
        let g_crlf = grep_tool(&root, &json!({"pattern": "[fixed]+", "path": "simd_crlf.txt", "fixed": true}));
        assert!(g_crlf.ok && g_crlf.output.contains("beta [fixed]+"), "{}", g_crlf.output);
        let g_fo = grep_tool(&root, &json!({"pattern": "[fixed]+", "path": ".", "fixed": true, "files_only": true}));
        assert!(g_fo.ok && g_fo.output.contains("simd_lf.txt") && g_fo.output.contains("simd_crlf.txt"), "{}", g_fo.output);

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v13_bash_auto_context_stale_stub_fix_and_hft_hot_paths() {
        let root = temp_project();
        let data = outside_dir();
        let outside = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();
        let caps = OutputCaps::default();

        // 1. bash failure-site auto-context: Python traceback, Rust/compiler frames, ReadCache dedup,
        //    outside-root/URL/binary/oversized safety, 2-frame limit & 1,600 B cap, exit-0 zero overhead.
        let py_src: String = (1..=40)
            .map(|i| if i == 25 { "    return 1 / 0  # PY_BOOM_LINE\n".into() } else { format!("    x_{i} = {i}\n") })
            .collect();
        let py_full = format!("def boom():\n{py_src}boom()\n");
        std::fs::write(root.join("boom.py"), &py_full).unwrap();
        let mut rc = ReadCache::new(&root);
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let reg = crate::registry::Registry::build(&data, &root);

        let py_cmd = json!({"command": "python3 boom.py"});
        let mut py_out = rc.run(&reg, "bash", &py_cmd, &core, caps, &cancel).await;
        assert!(!py_out.ok);
        assert!(py_out.output.contains("[error context: boom.py:26]"), "missing py error context: {}", py_out.output);
        assert!(py_out.output.contains("26     return 1 / 0  # PY_BOOM_LINE"), "missing numbered boom line: {}", py_out.output);
        assert!(py_out.output.contains("[error context: boom.py:42]"), "missing caller frame context: {}", py_out.output);
        assert_eq!(py_out.read_snapshots.len(), 2, "expected 2 ReadSnapshots pushed (innermost + caller)");
        rc.observe("bash", &py_cmd, &mut py_out, true);

        // Repeat failing bash while ReadCache is fresh: must dedup and NOT re-append error context.
        let py_out2 = rc.run(&reg, "bash", &py_cmd, &core, caps, &cancel).await;
        assert!(!py_out2.ok);
        assert!(!py_out2.output.contains("[error context:"), "fresh ReadCache range must dedup: {}", py_out2.output);
        assert!(py_out2.read_snapshots.is_empty());

        // Rust/compiler multi-frame (<path>:<line>:<col>), max 2 frames, ignoring URLs, non-existent,
        // outside-root, binary, and oversized files.
        let rs_a: String = (1..=60).map(|i| format!("fn a_{i}() {{ let v = {i}; }}\n")).collect();
        let rs_b: String = (1..=60).map(|i| format!("fn b_{i}() {{ let w = {i}; }}\n")).collect();
        let rs_c: String = (1..=60).map(|i| format!("fn c_{i}() {{ let z = {i}; }}\n")).collect();
        std::fs::write(root.join("src/foo.rs"), &rs_a).unwrap();
        std::fs::write(root.join("src/bar.rs"), &rs_b).unwrap();
        std::fs::write(root.join("src/baz.rs"), &rs_c).unwrap();
        std::fs::write(root.join("bin.dat"), b"hello\0world\nline2\n").unwrap();
        std::fs::write(root.join("huge.rs"), "a\n".repeat(800_000)).unwrap();
        let out_file = outside.join("secret.py");
        std::fs::write(&out_file, "SECRET_OUTSIDE = 1\nSECRET_OUTSIDE = 2\n").unwrap();

        let err_msg = format!(
            "see http://localhost:8080/src/foo.rs:10 and https://example.com:443\n\
             File \"{}\", line 1, in leak\n\
             {}:2: error\n\
             missing_file.rs:5:1: error\n\
             bin.dat:1:1: error\n\
             huge.rs:10:1: error\n\
              --> src/foo.rs:42:5\n\
              --> src/bar.rs:15:3\n\
              --> src/baz.rs:20:1\n",
            out_file.display(),
            out_file.display()
        );
        let mut fake_fail = ToolOutcome::err(err_msg);
        rc.append_bash_error_context(&mut fake_fail, &data, false, None, &cancel).await;
        assert!(fake_fail.output.contains("[failure summary: 3 distinct errors across 3 files]"), "{}", fake_fail.output);
        assert!(fake_fail.output.contains("[error context: src/foo.rs:42]"), "{}", fake_fail.output);
        assert!(fake_fail.output.contains("42 fn a_42()"), "{}", fake_fail.output);
        assert!(fake_fail.output.contains("[error context: src/bar.rs:15]"), "{}", fake_fail.output);
        assert!(fake_fail.output.contains("15 fn b_15()"), "{}", fake_fail.output);
        assert!(fake_fail.output.contains("[error context: src/baz.rs:20]"), "{}", fake_fail.output);
        assert!(!fake_fail.output.contains("SECRET_OUTSIDE"), "outside-root file leaked: {}", fake_fail.output);
        assert!(!fake_fail.output.contains("bin.dat") || !fake_fail.output.contains("[error context: bin.dat"), "binary file included");
        assert!(!fake_fail.output.contains("[error context: huge.rs"), "oversized file included");
        assert_eq!(fake_fail.read_snapshots.len(), 3);

        // Small-window 2.4 KiB context + 1.2 KiB summary cap honored even with wide lines (and failing line itself is still included).
        let wide_src: String = (1..=30).map(|i| format!("let wide_{i:02} = \"{}\";\n", "X".repeat(220))).collect();
        std::fs::write(root.join("wide_err.rs"), &wide_src).unwrap();
        let base_err = "error at wide_err.rs:15:1\nerror at src/baz.rs:20:1\n";
        let mut cap_out = ToolOutcome::err(base_err);
        rc.append_bash_error_context(&mut cap_out, &data, false, None, &cancel).await;
        let appended_len = cap_out.output.len() - base_err.len();
        assert!(appended_len > 0 && appended_len <= BASH_ERR_CTX_MAX_BYTES_SMALL + BASH_ERR_SUMMARY_MAX_BYTES, "appended_len={appended_len}");
        assert!(cap_out.output.contains("15 let wide_15"), "failing line must be shown: {}", cap_out.output);

        // Exit-0 bash command must NOT append error context.
        let ok_cmd = json!({"command": "echo 'src/baz.rs:20:1'"});
        let ok_out = rc.run(&reg, "bash", &ok_cmd, &core, caps, &cancel).await;
        assert!(ok_out.ok && !ok_out.output.contains("[error context:"), "{}", ok_out.output);

        // 2. ReadCache stale-stub & partial-collapse regression (DEV12 video-processing T103->T109->T110).
        let vid_src: String = (1..=320).map(|i| format!("def step_{i:03}(): return {i}  # video pipeline body padding\n")).collect();
        std::fs::write(root.join("video.py"), &vid_src).unwrap();
        let mut vrc = ReadCache::new(&root);
        // T103: read lines 1..=200.
        for _ in 0..103 { vrc.next_round(); }
        let r103_args = json!({"path": "video.py", "offset": 1, "limit": 200});
        let mut r103 = read_file(&root, &r103_args);
        vrc.observe("read_file", &r103_args, &mut r103, false);
        assert!(r103.output.contains("1 def step_001"));
        // T109 (+6 rounds): ranges spanning already-seen [1, 120] and unseen [201, 260] -> collapses [1, 120].
        for _ in 0..6 { vrc.next_round(); }
        let r109_args = json!({"path": "video.py", "ranges": [[1, 120], [201, 260]]});
        assert!(vrc.lookup("read_file", &r109_args).is_none());
        let mut r109 = read_file(&root, &r109_args);
        vrc.observe("read_file", &r109_args, &mut r109, false);
        assert!(r109.output.contains(UNCHANGED_READ_PREFIX) && r109.output.contains("201 def step_201"), "T109 should collapse [1,120]: {}", r109.output);
        // T110 (+1 round): re-requesting [1, 120] (with or without another range) must bypass BOTH full-stub AND partial-collapse!
        vrc.next_round();
        let r110_args = json!({"path": "video.py", "ranges": [[1, 120], [261, 310]]});
        assert!(vrc.lookup("read_file", &r110_args).is_none(), "T110 must bypass full-stub");
        let mut r110 = read_file(&root, &r110_args);
        vrc.observe("read_file", &r110_args, &mut r110, false);
        assert!(!r110.output.contains(UNCHANGED_READ_PREFIX) && !r110.output.contains("unchanged"), "T110 must bypass partial-collapse: {}", r110.output);
        assert!(r110.output.contains("1 def step_001") && r110.output.contains("120 def step_120") && r110.output.contains("310 def step_310"));

        // Exact 15-round staleness boundary (14 rounds still stubs; 15 rounds decays & bypasses both stub and post-edit collapse).
        let stale_args = json!({"path": "video.py", "offset": 1, "limit": 120});
        for _ in 0..14 { vrc.next_round(); }
        assert!(vrc.lookup("read_file", &stale_args).is_some(), "14 rounds must still hit cache");
        vrc.next_round();
        assert!(vrc.lookup("read_file", &stale_args).is_none(), "15 rounds must decay");
        // Even if edited externally (!same), >=15 rounds stale must NOT partial-collapse!
        std::fs::write(root.join("video.py"), vid_src.replace("step_050", "step_050_edited")).unwrap();
        let mut r_post = read_file(&root, &stale_args);
        vrc.observe("read_file", &stale_args, &mut r_post, false);
        assert!(!r_post.output.contains("unchanged"), "stale !same read must bypass partial-collapse: {}", r_post.output);
        assert!(r_post.output.contains("1 def step_001") && r_post.output.contains("50 def step_050_edited"));

        // 3. HFT cached promoted bash metadata validation (zero disk read on hit, OOB/NUL/long-line/changed fallback).
        let promo_src: String = (1..=120).map(|i| format!("promo_line_{i:03}_padding_body_for_read_cache\n")).collect();
        std::fs::write(root.join("promo.txt"), &promo_src).unwrap();
        let mut prc = ReadCache::new(&root);
        let p_args = json!({"command": "cat promo.txt"});
        let mut p1 = run_bash(&data, &root, &p_args, caps, cancel.clone(), &bg).await;
        assert!(p1.ok && p1.read_snapshots.len() == 1);
        prc.observe("bash", &p_args, &mut p1, true);
        assert!(prc.lookup("bash", &p_args).is_some(), "cached promoted bash hits ReadCache");
        assert!(prc.lookup("bash", &json!({"command": "sed -n '500p' promo.txt"})).is_none(), "OOB sed must not promote from cache");
        std::fs::write(root.join("promo.txt"), format!("{promo_src}extra\n")).unwrap();
        assert!(prc.lookup("bash", &p_args).is_none(), "changed file must miss cache");

        // NUL byte or >MAX_LINE_CHARS file read via read_file must NOT be promoted via cached bash lookup.
        let long_line_txt = format!("{}\n{}", "L".repeat(MAX_LINE_CHARS + 50), "ok\n".repeat(90));
        std::fs::write(root.join("longline.txt"), &long_line_txt).unwrap();
        let mut rl = read_file(&root, &json!({"path": "longline.txt"}));
        prc.observe("read_file", &json!({"path": "longline.txt"}), &mut rl, false);
        assert!(prc.lookup("bash", &json!({"command": "cat longline.txt"})).is_none(), ">MAX_LINE_CHARS file must not promote from cache");

        // 4. Large-file (>1.5 MB) SIMD stream_window & stream_ranges exactness (including no trailing newline).
        let big_n = 25_000usize;
        let mut big_buf = String::with_capacity(big_n * 70);
        for i in 1..=big_n {
            let nl = if i == big_n { "" } else { "\n" };
            let _ = write!(big_buf, "line_{i:06}_{}{nl}", "z".repeat(55));
        }
        assert!(big_buf.len() as u64 > MAX_FILE_BYTES);
        std::fs::write(root.join("large_stream.txt"), &big_buf).unwrap();
        let sw_mid = read_file(&root, &json!({"path": "large_stream.txt", "offset": 12_345, "limit": 3}));
        assert!(sw_mid.ok && sw_mid.output.contains("12345 line_012345_") && sw_mid.output.contains("12347 line_012347_") && sw_mid.output.contains(&format!("file has {big_n} lines")), "{}", sw_mid.output);
        let sw_tail = read_file(&root, &json!({"path": "large_stream.txt", "last_lines": 2}));
        assert!(sw_tail.ok && sw_tail.output.contains("24999 line_024999_") && sw_tail.output.contains("25000 line_025000_"), "{}", sw_tail.output);
        let sw_ranges = read_file(&root, &json!({"path": "large_stream.txt", "ranges": [[100, 101], [24_999, 25_000]]}));
        assert!(sw_ranges.ok && sw_ranges.output.contains("100 line_000100_") && sw_ranges.output.contains("25000 line_025000_"), "{}", sw_ranges.output);
        let sw_eof = read_file(&root, &json!({"path": "large_stream.txt", "ranges": [[30_000, 30_005]]}));
        assert!(sw_eof.ok && sw_eof.output.contains("[EOF clamp:") && sw_eof.output.contains("25000 line_025000_"), "{}", sw_eof.output);

        // 5. bash_shell() cached OnceLock stability.
        let sh1 = bash_shell();
        let sh2 = bash_shell();
        assert_eq!(sh1, sh2);
        assert!(Path::new(sh1).exists());

        // 6. Blind Challenger C1 (permissions deny/ask & skip_err_ctx), H1 (usize::MAX overflow), H2 (stale interval non-resurrection).
        std::fs::write(root.join("secret.py"), "API_SECRET = 'top-secret-12345'\n").unwrap();
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(root.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"deny\"\ntools = [\"read_file\"]\narg_regex = \"secret[.]py\"\n").unwrap();
        let perms = TurnPermissions::new(crate::permissions::Permissions::discover(&root, &data));
        let leak_cmd = json!({"command": "printf 'secret.py:1:1: err\\n'; exit 1"});
        let denied_out = rc.run_checked(&reg, "bash", &leak_cmd, &core, caps, &cancel, Some(&perms), false).await;
        assert!(!denied_out.output.contains("top-secret-12345"), "C1: denied file must never leak in bash error context: {}", denied_out.output);
        let hooked_out = rc.run_checked(&reg, "bash", &json!({"command": "printf 'boom.py:26:1: err\\n'; exit 1"}), &core, caps, &cancel, None, true).await;
        assert!(!hooked_out.output.contains("[error context:"), "C1: active hooks must skip bash error context");
        let ovf_cmd = json!({"command": format!("printf 'boom.py:{}:1: err\\n'; exit 1", usize::MAX)});
        let ovf_out = rc.run_checked(&reg, "bash", &ovf_cmd, &core, caps, &cancel, None, false).await;
        assert!(!ovf_out.ok && !ovf_out.output.contains("[error context:"), "H1: usize::MAX line must not panic or inject");

        let h2_src: String = (1..=200).map(|i| format!("line_{i:03}_padding_body_for_h2_stale_test\n")).collect();
        std::fs::write(root.join("h2.py"), &h2_src).unwrap();
        let mut h2rc = ReadCache::new(&root);
        let mut h2_full = read_file(&root, &json!({"path": "h2.py"}));
        h2rc.observe("read_file", &json!({"path": "h2.py"}), &mut h2_full, false);
        for _ in 0..16 { h2rc.next_round(); }
        let mut h2_part = read_file(&root, &json!({"path": "h2.py", "offset": 1, "limit": 20}));
        h2rc.observe("read_file", &json!({"path": "h2.py", "offset": 1, "limit": 20}), &mut h2_part, false);
        assert!(h2rc.lookup("read_file", &json!({"path": "h2.py", "offset": 51, "limit": 100})).is_none(), "H2: stale lines 51-150 must not be resurrected by partial read");

        let _ = std::fs::remove_dir_all(outside);
        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v14a_code_intelligence_and_single_round_fix_engine() {
        let root = std::env::temp_dir().join(format!("omx-v14a-tools-{}", uuid::Uuid::new_v4()));
        let data = std::env::temp_dir().join(format!("omx-v14a-data-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = crate::state::Core::new(data.clone()).unwrap();
        let reg = crate::registry::Registry::default();
        let bg = SessionBackground::default();
        let cancel = Arc::new(CancelToken::default());
        let lw_caps = OutputCaps { large_window: true, ..Default::default() };
        let fmt_syms = |v: &[SymbolSpan]| v.iter().map(|s| format!("L{}-{}:{}", s.start, s.end, s.header)).collect::<Vec<_>>();

        // 1. Universal large-file structural outlining (large_window = (800, 32_768), 250L head + <=3.5 KiB outline,
        //    plus explicit ranged/windowed reads returning verbatim text and appending remainder outline when capped).
        assert_eq!(lw_caps.outline_limits(64_000), (800, 32_768));
        let mut big_rs = String::new();
        for i in 0..90 {
            let _ = writeln!(big_rs, "pub(crate) fn stage_{i:02}(x: usize) -> usize {{");
            for j in 0..9 { let _ = writeln!(big_rs, "    let v_{j} = x + {i} + {j}; // filler padding for 32KiB threshold"); }
            big_rs.push_str("    x\n}\n");
        }
        assert!(big_rs.lines().count() > 800 && big_rs.len() > 32_768);
        std::fs::write(root.join("src/big.rs"), &big_rs).unwrap();
        let r_unranged = read_file_for_test(&root, &json!({"path": "src/big.rs"}), lw_caps, &cancel);
        assert!(r_unranged.ok && r_unranged.output.contains("250 ") && !r_unranged.output.contains("\n251 "));
        let ol_idx = r_unranged.output.find("--- outline (lines 251-").expect("large_window unranged must outline");
        assert!(r_unranged.output.len() - ol_idx <= OUTLINE_MAX_BYTES + 160, "outline must stay <= ~3.5 KiB");
        assert!(r_unranged.output[ol_idx..].contains("pub(crate) fn stage_30("), "{}", &r_unranged.output[ol_idx..]);
        let r_explicit = read_file_for_test(&root, &json!({"path": "src/big.rs", "ranges": [[300, 330]]}), lw_caps, &cancel);
        assert!(r_explicit.ok && r_explicit.output.contains("300 ") && r_explicit.output.contains("330 ") && !r_explicit.output.contains("--- outline (lines "));
        let cap_caps = OutputCaps { large_window: true, explicit_output_bytes: Some(4_096), ..Default::default() };
        let r_capped = read_file_for_test(&root, &json!({"path": "src/big.rs", "ranges": [[1, 900]]}), cap_caps, &cancel);
        assert!(r_capped.ok && r_capped.output.contains("… output limit reached") && r_capped.output.contains("--- outline (lines "), "{}", r_capped.output);

        // 1b. Multi-language scan_structural_symbols: Rust (pub(crate), macro_rules!, multi-line generic), Python decorated,
        //     TS/JS class methods (async, get/set), C/C++, and Go receiver methods.
        let rust_src = "\
pub(crate) fn helper() -> u32 {\n    1\n}\n\
macro_rules! make_it {\n    () => { 1 };\n}\n\
pub(super) async fn multi_line_generic<\n    T: Clone,\n    U: Send,\n>(\n    a: T,\n    b: U,\n) -> usize\nwhere\n    T: Default,\n{\n    42\n}\n";
        let rs_syms = scan_structural_symbols(&rust_src.lines().collect::<Vec<_>>());
        assert!(rs_syms.iter().any(|s| s.header.contains("pub(crate) fn helper")));
        assert!(rs_syms.iter().any(|s| s.header.contains("macro_rules! make_it")));
        assert!(rs_syms.iter().any(|s| s.header.contains("multi_line_generic") && s.start == 7 && s.end == 18), "{:?}", fmt_syms(&rs_syms));

        let py_src = "@dataclass\nclass Engine:\n    x: int = 1\n\n    @cache\n    def compute(self, n):\n        return n + self.x\n";
        let py_syms = scan_structural_symbols(&py_src.lines().collect::<Vec<_>>());
        assert!(py_syms.iter().any(|s| s.start == 1 && s.header.contains("class Engine")), "{:?}", fmt_syms(&py_syms));
        assert!(py_syms.iter().any(|s| s.start == 5 && s.header.contains("def compute")), "{:?}", fmt_syms(&py_syms));

        let ts_src = "export class Svc {\n  async fetchData(id: string) {\n    return id;\n  }\n  get count() {\n    return 1;\n  }\n  set count(v: number) {\n    void v;\n  }\n}\n";
        let ts_syms = scan_structural_symbols(&ts_src.lines().collect::<Vec<_>>());
        assert!(ts_syms.iter().any(|s| s.header.contains("async fetchData")), "{:?}", fmt_syms(&ts_syms));
        assert!(ts_syms.iter().any(|s| s.header.contains("get count")), "{:?}", fmt_syms(&ts_syms));
        assert!(ts_syms.iter().any(|s| s.header.contains("set count")), "{:?}", fmt_syms(&ts_syms));

        let cpp_src = "int main(int argc, char** argv) {\n    return argc;\n}\nvoid Engine::run() const {\n    return;\n}\n";
        let cpp_syms = scan_structural_symbols(&cpp_src.lines().collect::<Vec<_>>());
        assert!(cpp_syms.iter().any(|s| s.header.contains("int main(")), "{:?}", fmt_syms(&cpp_syms));
        assert!(cpp_syms.iter().any(|s| s.header.contains("Engine::run()")), "{:?}", fmt_syms(&cpp_syms));

        let go_src = "func (s *Srv) Handle(w int) {\n    _ = w\n}\n";
        let go_syms = scan_structural_symbols(&go_src.lines().collect::<Vec<_>>());
        assert!(go_syms.iter().any(|s| s.header.contains("func (s *Srv) Handle")), "{:?}", fmt_syms(&go_syms));

        // 2. Enclosing-symbol grep + expanded sparse auto-body (10 hits / 6 files) + ReadCache population.
        for i in 1..=5 {
            let extra = if i <= 3 { "\n    let second = SPARSE_NEEDLE + 1;" } else { "" };
            std::fs::write(
                root.join(format!("src/g{i}.rs")),
                format!("fn worker_{i}() {{\n    let first = SPARSE_NEEDLE;{extra}\n    let tail = first + 2;\n}}\n"),
            ).unwrap();
        }
        let mut grc = ReadCache::with_caps(&root, lw_caps);
        let g_sparse_args = json!({"pattern": "SPARSE_NEEDLE", "path": "src"});
        let mut g_sparse = grep_tool(&root, &g_sparse_args); // 8 hits across 5 files
        assert!(g_sparse.ok && g_sparse.read_snapshots.len() == 5, "8 hits/5 files must use sparse auto-body: {}", g_sparse.output);
        assert!(g_sparse.output.contains("let tail = first + 2;"), "sparse must include full enclosing fn body");
        grc.observe("grep", &g_sparse_args, &mut g_sparse, false);
        assert!(grc.lookup("read_file", &json!({"path": "src/g1.rs"})).is_some(), "sparse grep must populate ReadCache");

        let dense_body: String = (1..=6).map(|k| format!("fn alpha_{k}() {{\n    let x = DENSE_TOK;\n}}\n")).collect();
        std::fs::write(root.join("src/dense1.rs"), &dense_body).unwrap();
        std::fs::write(root.join("src/dense2.rs"), &dense_body).unwrap();
        let g_dense = grep_tool(&root, &json!({"pattern": "DENSE_TOK", "path": "src"})); // 12 hits across 2 files
        assert!(g_dense.ok && g_dense.read_snapshots.is_empty());
        assert!(g_dense.output.contains("[in fn alpha_1() { (L1-L3)]"), "dense grep must group under enclosing symbol: {}", g_dense.output);

        // 3. Multi-file compiler/test failure clustering + edit_file/write_file verify auto-context + spilled log scan.
        let mk_lines = |tag: &str| -> String { (1..=40).map(|i| format!("// {tag} line {i:02} filler\n")).collect() };
        std::fs::write(root.join("src/a.rs"), mk_lines("rust_a")).unwrap();
        std::fs::write(root.join("src/b.ts"), mk_lines("ts_b")).unwrap();
        std::fs::write(root.join("src/c.py"), mk_lines("py_c")).unwrap();
        std::fs::write(root.join("src/d.go"), mk_lines("go_d")).unwrap();
        std::fs::write(root.join("src/e.cpp"), mk_lines("cpp_e")).unwrap();
        std::fs::write(root.join("tests/test_c.py"), "def test_boom():\n    assert False  # py_test_marker\n").unwrap();
        std::fs::write(root.join("tests/test_extra.rs"), mk_lines("extra_test")).unwrap();
        let multi_cmd = json!({"command": concat!(
            "printf 'error[E0308]: mismatched types\\n --> src/a.rs:15:5\\n",
            "src/b.ts(20,3): error TS2322: Type string is not assignable\\n",
            "  File \"src/c.py\", line 18, in run\\n",
            "src/d.go:22:4: undefined: nope\\n",
            "src/e.cpp:19:2: error: missing semicolon\\n",
            "FAILED tests/test_c.py::test_boom\\n",
            "--- FAIL: TestRun (0.00s)\\n",
            "tests/test_extra.rs:10:1: extra\\n'; exit 1"
        )});
        let mut frc = ReadCache::with_caps(&root, lw_caps);
        let mut multi_out = frc.run_checked(&reg, "bash", &multi_cmd, &core, lw_caps, &cancel, None, false).await;
        assert!(!multi_out.ok);
        assert!(multi_out.output.contains("[failure summary: "), "{}", multi_out.output);
        let ctx_cnt = multi_out.output.matches("[error context: ").count();
        assert_eq!(ctx_cnt, 5, "must attach up to 5 distinct workspace files: {}", multi_out.output);
        // src/ prioritized + first failing test guaranteed slot; ±12 radius around line 15 includes lines 3 and 27.
        assert!(multi_out.output.contains("[error context: src/a.rs:15]") && multi_out.output.contains("3 // rust_a line 03") && multi_out.output.contains("27 // rust_a line 27"));
        assert!(multi_out.output.contains("[error context: src/b.ts:20]"));
        assert!(multi_out.output.contains("[error context: tests/test_c.py:1]") && multi_out.output.contains("py_test_marker"));
        assert!(multi_out.output.contains("- FAIL TestRun"));
        assert!(multi_out.read_snapshots.len() == 5);
        // Observe snapshots into ReadCache -> immediate re-run skips already-fresh context spans!
        frc.observe("bash", &multi_cmd, &mut multi_out, true);
        let second_out = frc.run_checked(&reg, "bash", &multi_cmd, &core, lw_caps, &cancel, None, false).await;
        assert!(!second_out.output.contains("[error context: src/a.rs:15]"), "fresh ReadCache spans must be skipped");

        // Spilled log scan: error frame hidden in middle of 40 KiB output must be recovered from disk spill!
        let spill_rc = ReadCache::with_caps(&root, lw_caps);
        let spill_cmd = json!({"command": "python3 -c 'print(\"X\"*80 + \"\\n\", end=\"\") for _ in range(300)' 2>/dev/null; \
            for i in $(seq 1 260); do printf 'filler_head_%04d %060d\\n' \"$i\" 0; done; \
            printf 'src/b.ts(25,3): error TS2322: spilled_middle_error\\n'; \
            for i in $(seq 1 260); do printf 'filler_tail_%04d %060d\\n' \"$i\" 0; done; exit 1"});
        let spill_out = spill_rc.run_checked(&reg, "bash", &spill_cmd, &core, lw_caps, &cancel, None, false).await;
        assert!(!spill_out.ok && spill_out.spill_log.is_some());
        assert!(spill_out.output.contains("[error context: src/b.ts:25]"), "spilled log frame must be recovered: {}", spill_out.output);

        // edit_file.verify and write_file.verify auto-context (and permissions / skip_err_ctx gating).
        let vrc = ReadCache::with_caps(&root, lw_caps);
        std::fs::write(root.join("src/ver.rs"), "fn ok() -> i32 { 1 }\n").unwrap();
        let ev_args = json!({
            "path": "src/ver.rs", "old_string": "fn ok() -> i32 { 1 }", "new_string": "fn ok() -> i32 { 2 }",
            "verify": "printf 'src/d.go:22:4: verify_boom\\n'; exit 1"
        });
        let ev_out = vrc.run_checked(&reg, "edit_file", &ev_args, &core, lw_caps, &cancel, None, false).await;
        assert!(ev_out.ok && ev_out.output.contains("[error context: src/d.go:22]"), "edit_file.verify must attach auto-context: {}", ev_out.output);
        let wv_args = json!({
            "path": "src/ver2.rs", "content": "fn two() {}\n",
            "verify": "printf 'src/e.cpp:19:2: error: write_verify_boom\\n'; exit 1"
        });
        let wv_out = vrc.run_checked(&reg, "write_file", &wv_args, &core, lw_caps, &cancel, None, false).await;
        assert!(wv_out.ok && wv_out.output.contains("[error context: src/e.cpp:19]"), "write_file.verify must attach auto-context: {}", wv_out.output);
        let wv_hooked = vrc.run_checked(&reg, "write_file", &wv_args, &core, lw_caps, &cancel, None, true).await;
        assert!(!wv_hooked.output.contains("[error context:"), "skip_err_ctx must block verify auto-context");

        // 4. 100%-first-retry edit_file recovery (start-6..end+6 <=2800B, ws markers, 5x+-6 ambiguous, ReadCache snap)
        //    + edit-aware ReadCache delta (whole-file stub, ranged reads always verbatim).
        let mut ed_src = String::new();
        for i in 1..=30 { let _ = writeln!(ed_src, "    let line_{i:02} = {i};"); }
        std::fs::write(root.join("src/ed.rs"), &ed_src).unwrap();
        let mut erc = ReadCache::with_caps(&root, lw_caps);
        let miss = edit_file(&root, &json!({
            "path": "src/ed.rs",
            "old_string": "    let line_15 = 15;\n    let line_16 = WRONG;\n    let line_17 = 17;",
            "new_string": "    let line_15 = 15;\n    let line_16 = 99;\n    let line_17 = 17;"
        }));
        assert!(!miss.ok && miss.output.len() <= EDIT_MISS_MAX_BYTES + 200);
        assert!(miss.output.contains("9     let line_09 = 9;") && miss.output.contains("23     let line_23 = 23;"), "must emit start-6..end+6: {}", miss.output);
        assert_eq!(miss.read_snapshots.len(), 1, "edit miss must emit ReadSnapshot");

        // Whitespace-only mismatch shows visible markers (→ / ·).
        std::fs::write(root.join("src/ws.rs"), "fn ws() {\n\tlet a = 1;\n\tlet b = 2;\n}\n").unwrap();
        let ws_miss = edit_file(&root, &json!({
            "path": "src/ws.rs",
            "old_string": "fn ws() {\n    let a = 1;\n  \tlet b = 2;\n}",
            "new_string": "fn ws() {\n    let a = 9;\n}"
        }));
        assert!(!ws_miss.ok && ws_miss.output.contains('→') && ws_miss.output.contains('·'), "ws mismatch must emit markers: {}", ws_miss.output);

        // Ambiguous match shows up to 5 matches x +-6 lines.
        let mut amb = String::new();
        for k in 1..=6 {
            for j in 1..=8 { let _ = writeln!(amb, "// block {k} pad {j}"); }
            amb.push_str("DUP_TARGET_LINE\n");
            for j in 1..=8 { let _ = writeln!(amb, "// block {k} after {j}"); }
        }
        std::fs::write(root.join("src/amb.rs"), &amb).unwrap();
        let amb_err = edit_file(&root, &json!({"path": "src/amb.rs", "old_string": "DUP_TARGET_LINE", "new_string": "OK"}));
        assert!(!amb_err.ok && amb_err.output.contains("6 times"));
        assert_eq!(amb_err.output.matches("DUP_TARGET_LINE").count(), 5, "must show 5 ambiguous matches: {}", amb_err.output);
        assert!(amb_err.output.contains("// block 1 pad 3") && amb_err.output.contains("// block 1 after 6"), "ambiguous context must be +-6: {}", amb_err.output);

        // Multi-file files[] miss attaches recovery snapshots for up to 4 files.
        for i in 1..=5 { std::fs::write(root.join(format!("src/mf{i}.rs")), format!("fn f{i}() {{\n    let v = {i};\n}}\n")).unwrap(); }
        let mf_err = edit_file(&root, &json!({
            "files": (1..=5).map(|i| json!({"path": format!("src/mf{i}.rs"), "old_string": format!("let v = {};", i + 99), "new_string": "let v = 0;"})).collect::<Vec<_>>()
        }));
        assert!(!mf_err.ok && mf_err.read_snapshots.len() == 4, "files[] miss must emit up to 4 snapshots, got {}", mf_err.read_snapshots.len());

        // Edit-aware ReadCache delta: after read -> edit_file, immediate unranged read returns compact edit confirmation,
        // while explicit ranges/offset/last_lines ALWAYS serve verbatim edited lines!
        let mut ed_read = read_file_for_test(&root, &json!({"path": "src/ed.rs"}), lw_caps, &cancel);
        erc.observe("read_file", &json!({"path": "src/ed.rs"}), &mut ed_read, false);
        let ed_ok_args = json!({"path": "src/ed.rs", "old_string": "    let line_15 = 15;", "new_string": "    let line_15 = 1500;"});
        let mut ed_ok = edit_file(&root, &ed_ok_args);
        assert!(ed_ok.ok);
        erc.observe("edit_file", &ed_ok_args, &mut ed_ok, true);
        let whole_hit = erc.lookup("read_file", &json!({"path": "src/ed.rs"})).expect("unranged read after edit must stub");
        assert!(whole_hit.output.contains("unchanged since your edit; pass ranges to inspect specific lines"), "{}", whole_hit.output);
        assert!(erc.lookup("read_file", &json!({"path": "src/ed.rs", "ranges": [[10, 20]]})).is_none(), "ranged read after edit must bypass stub");
        assert!(erc.lookup("read_file", &json!({"path": "src/ed.rs", "offset": 10, "limit": 10})).is_none(), "offset/limit after edit must bypass stub");
        assert!(erc.lookup("read_file", &json!({"path": "src/ed.rs", "last_lines": 10})).is_none(), "last_lines after edit must bypass stub");
        let mut ranged_after = read_file_for_test(&root, &json!({"path": "src/ed.rs", "ranges": [[1, 30]]}), lw_caps, &cancel);
        erc.observe("read_file", &json!({"path": "src/ed.rs", "ranges": [[1, 30]]}), &mut ranged_after, false);
        assert!(ranged_after.output.contains("15     let line_15 = 1500;") && !ranged_after.output.contains(UNCHANGED_READ_PREFIX), "ranged read after edit must return verbatim edited lines: {}", ranged_after.output);

        // 5. Exit-0 6 KiB bash inline cap on large_window + 16 KiB fail cap + long_bash_telemetry + write_file auto-0755.
        let ok_mid = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 150); do printf 'ok_mid_%04d %060d\\n' \"$i\" 0; done; echo 'test result: ok. 42 passed'"}), lw_caps, cancel.clone(), &bg).await;
        assert!(ok_mid.ok && ok_mid.output.len() <= BASH_OK_INLINE_CAP_BYTES + 256, "exit-0 11KiB large_window must cap <=6KiB, got {}B", ok_mid.output.len());
        assert!(ok_mid.output.contains("test result: ok. 42 passed") && ok_mid.output.contains("cmd-ok-"), "{}", ok_mid.output);
        let ok_big = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 350); do printf 'ok_line_%04d %060d\\n' \"$i\" 0; done; echo 'test result: ok. 42 passed'"}), lw_caps, cancel.clone(), &bg).await;
        assert!(ok_big.ok && ok_big.output.len() <= BASH_OK_INLINE_CAP_BYTES + 256, "exit-0 25KiB large_window must cap <=6KiB, got {}B", ok_big.output.len());
        assert!(ok_big.output.contains("test result: ok. 42 passed") && ok_big.output.contains("bounded output log saved to"), "{}", ok_big.output);
        let fail_big = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 350); do printf 'fail_line_%04d %060d\\n' \"$i\" 0; done; exit 1"}), lw_caps, cancel.clone(), &bg).await;
        assert!(!fail_big.ok && fail_big.output.len() > BASH_OK_INLINE_CAP_BYTES + 1_000 && fail_big.output.len() <= LARGE_WINDOW_BASH_FAIL_BYTES + 1_024, "fail output got {}B", fail_big.output.len());

        assert_eq!(long_bash_telemetry(Duration::from_secs(29), Some(1024), None), None);
        let tel_lim = long_bash_telemetry(Duration::from_secs(42), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64), Some(4096)).unwrap();
        assert_eq!(tel_lim, "[bash: 42s elapsed, peak RSS 1.50/4.00 GiB]");
        let tel_nolim = long_bash_telemetry(Duration::from_secs(42), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64), None).unwrap();
        assert_eq!(tel_nolim, "[bash: 42s elapsed, peak RSS 1.50 GiB]");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _um = TEST_UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write_file(&root, &json!({"path": ".openmax/tools/mytool", "content": "echo hi\n"}));
            let _ = write_file(&root, &json!({"path": ".openmax/hooks/h.sh", "content": "echo hook\n"}));
            let _ = write_file(&root, &json!({"path": ".openmax/tools/m.toml", "content": "name = \"m\"\n"}));
            let _ = write_file(&root, &json!({"path": "scripts/run.py", "content": "#!/usr/bin/env python3\nprint(1)\n"}));
            let _ = write_file(&root, &json!({"path": "src/plain.txt", "content": "hello\n"}));
            let cur_umask = unsafe { let u = libc::umask(0o022); libc::umask(u); u } as u32;
            let want_exec = 0o777 & !cur_umask;
            assert_eq!(std::fs::metadata(root.join(".openmax/tools/mytool")).unwrap().permissions().mode() & 0o777, want_exec);
            assert_eq!(std::fs::metadata(root.join(".openmax/hooks/h.sh")).unwrap().permissions().mode() & 0o777, want_exec);
            assert_eq!(std::fs::metadata(root.join(".openmax/tools/m.toml")).unwrap().permissions().mode() & 0o111, 0);
            assert_eq!(std::fs::metadata(root.join("scripts/run.py")).unwrap().permissions().mode() & 0o111, 0);
            assert_eq!(std::fs::metadata(root.join("src/plain.txt")).unwrap().permissions().mode() & 0o111, 0);
            // Pre-existing file keeps its existing mode even when overwritten with shebang.
            std::fs::write(root.join("src/existing.sh"), "plain\n").unwrap();
            std::fs::set_permissions(root.join("src/existing.sh"), std::fs::Permissions::from_mode(0o644)).unwrap();
            let _ = write_file(&root, &json!({"path": "src/existing.sh", "content": "#!/bin/sh\necho hi\n"}));
            assert_eq!(std::fs::metadata(root.join("src/existing.sh")).unwrap().permissions().mode() & 0o777, 0o644);
        }

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    static TEST_UMASK_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn apex_v14a_h1_hardening_regressions() {
        let root = temp_project();
        let data = outside_dir();
        let outside = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let lw_caps = OutputCaps { large_window: true, ..Default::default() };

        // C1: Spoofed spill log text ("bounded output log saved to /etc/passwd;") and arbitrary/symlink spill_log MUST NOT be read.
        std::fs::write(root.join("src/target.rs"), "fn l1() {}\nfn l2() {}\nfn l3() {}\nfn l4() {}\nfn l5() { /* TARGET_MARKER */ }\n").unwrap();
        let fake_spill = outside.join("spoof.log");
        std::fs::write(&fake_spill, "src/target.rs:5:1: error: SPOOFED_FROM_DISK\n").unwrap();
        let rc_c1 = ReadCache::with_caps(&root, lw_caps);
        let mut spoof_etc = ToolOutcome::err("bounded output log saved to /etc/passwd; tail it\n");
        rc_c1.append_bash_error_context(&mut spoof_etc, &data, true, None, &cancel).await;
        assert!(!spoof_etc.output.contains("[failure summary:") && !spoof_etc.output.contains("[error context:"), "spoofed /etc/passwd must not be scanned: {}", spoof_etc.output);
        let mut spoof_txt = ToolOutcome::err(format!("bounded output log saved to {}; tail it\n", fake_spill.display()));
        rc_c1.append_bash_error_context(&mut spoof_txt, &data, true, None, &cancel).await;
        assert!(!spoof_txt.output.contains("TARGET_MARKER") && !spoof_txt.output.contains("[error context:"), "spoofed output text path must not be read: {}", spoof_txt.output);
        let mut spoof_field = ToolOutcome { ok: false, output: "failed\n".into(), spill_log: Some(fake_spill.clone()), ..Default::default() };
        rc_c1.append_bash_error_context(&mut spoof_field, &data, true, None, &cancel).await;
        assert!(!spoof_field.output.contains("TARGET_MARKER"), "out-of-cmd-logs spill_log must be rejected: {}", spoof_field.output);
        let cmd_logs = data.join("cmd-logs");
        std::fs::create_dir_all(&cmd_logs).unwrap();
        #[cfg(unix)]
        {
            let link_spill = cmd_logs.join("evil-link.log");
            std::os::unix::fs::symlink(&fake_spill, &link_spill).unwrap();
            let mut spoof_link = ToolOutcome { ok: false, output: "failed\n".into(), spill_log: Some(link_spill), ..Default::default() };
            rc_c1.append_bash_error_context(&mut spoof_link, &data, true, None, &cancel).await;
            assert!(!spoof_link.output.contains("TARGET_MARKER"), "symlink inside cmd-logs must be rejected: {}", spoof_link.output);
        }
        let legit_spill = cmd_logs.join("cmd-legit.log");
        std::fs::write(&legit_spill, "src/target.rs:5:1: error: LEGIT_SPILL\n").unwrap();
        let mut ok_spill = ToolOutcome { ok: false, output: "failed\n".into(), spill_log: Some(legit_spill), ..Default::default() };
        rc_c1.append_bash_error_context(&mut ok_spill, &data, true, None, &cancel).await;
        assert!(ok_spill.output.contains("[error context: src/target.rs:5]") && ok_spill.output.contains("TARGET_MARKER"), "legit cmd-logs spill must still work: {}", ok_spill.output);

        // H3: Failed edit_file invalidates ReadCache BEFORE applying miss_snaps, and omits clipped (>450B) lines from miss_spans.
        let mut h3_src = String::new();
        for i in 1..=30 { let _ = writeln!(h3_src, "    let h3_{i:02} = {i};"); }
        std::fs::write(root.join("src/h3.rs"), &h3_src).unwrap();
        let mut rc_h3 = ReadCache::with_caps(&root, lw_caps);
        let mut r_h3 = read_file_for_test(&root, &json!({"path": "src/h3.rs"}), lw_caps, &cancel);
        rc_h3.observe("read_file", &json!({"path": "src/h3.rs"}), &mut r_h3, false);
        assert!(rc_h3.lookup("read_file", &json!({"path": "src/h3.rs"})).is_some());
        let h3_fail_args = json!({"path": "src/h3.rs", "old_string": "    let h3_15 = 15;\n    let h3_16 = WRONG;\n", "new_string": "x\n"});
        let mut h3_fail = edit_file(&root, &h3_fail_args);
        assert!(!h3_fail.ok && !h3_fail.read_snapshots.is_empty());
        rc_h3.observe("edit_file", &h3_fail_args, &mut h3_fail, true);
        assert!(rc_h3.lookup("read_file", &json!({"path": "src/h3.rs"})).is_none(), "unranged recovery read_file after failed edit must NOT stub");
        let mut r_h3_rec = read_file_for_test(&root, &json!({"path": "src/h3.rs"}), lw_caps, &cancel);
        rc_h3.observe("read_file", &json!({"path": "src/h3.rs"}), &mut r_h3_rec, false);
        assert!(r_h3_rec.output.contains("1     let h3_01 = 1;") && r_h3_rec.output.contains("30     let h3_30 = 30;") && !r_h3_rec.output.contains(UNCHANGED_READ_PREFIX), "recovery read must return full file: {}", r_h3_rec.output);

        // H3b: Small file with a >450-byte line clipped by format_miss_block omits clipped line from miss_spans so unranged read_file returns full unclipped line.
        let wide_val = "W".repeat(520);
        let h3_wide = format!("let a = 1;\nlet b = 2;\nlet wide = \"{wide_val}\";\nlet d = 4;\nlet e = 5;\n");
        std::fs::write(root.join("src/h3_wide.rs"), &h3_wide).unwrap();
        let h3w_args = json!({"path": "src/h3_wide.rs", "old_string": "let wide = \"NOPE\";", "new_string": "let wide = \"OK\";"});
        let mut h3w_fail = edit_file(&root, &h3w_args);
        assert!(!h3w_fail.ok && h3w_fail.output.contains("[line clipped;"));
        if let Some(snap) = h3w_fail.read_snapshots.first() {
            assert!(!intervals_contain(&snap.shown_spans, 3), "clipped line 3 must be omitted from miss_spans: {:?}", snap.shown_spans);
        }
        rc_h3.observe("edit_file", &h3w_args, &mut h3w_fail, true);
        assert!(rc_h3.lookup("read_file", &json!({"path": "src/h3_wide.rs"})).is_none(), "clipped miss_snap must not stub unranged recovery read_file");
        let r_h3w = read_file_for_test(&root, &json!({"path": "src/h3_wide.rs"}), lw_caps, &cancel);
        assert!(r_h3w.output.contains(&wide_val), "recovery read_file must return unclipped line");

        // H4: 0o200 pre-existing file not upgraded + umask respected + non-root .openmax/tools/ & manifests excluded.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _um = TEST_UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::fs::create_dir_all(root.join(".openmax/tools")).unwrap();
            let wo = root.join(".openmax/tools/wo_script");
            std::fs::write(&wo, "old\n").unwrap();
            std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o200)).unwrap();
            let _ = write_file(&root, &json!({"path": ".openmax/tools/wo_script", "content": "#!/bin/sh\necho pwn\n"}));
            assert_eq!(std::fs::metadata(&wo).unwrap().permissions().mode() & 0o777, 0o200, "pre-existing 0o200 file must never be upgraded");
            let _ = std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o644));

            struct UmaskGuard(libc::mode_t);
            impl Drop for UmaskGuard { fn drop(&mut self) { unsafe { libc::umask(self.0); } } }
            let _ug = UmaskGuard(unsafe { libc::umask(0o077) });
            assert!(write_file(&root, &json!({"path": ".openmax/tools/umask_tool", "content": "echo ok\n"})).ok);
            assert!(write_file(&root, &json!({"path": ".openmax/hooks/umask_hook.sh", "content": "echo ok\n"})).ok);
            assert!(edit_file(&root, &json!({"path": ".openmax/tools/umask_edit_tool", "content": "echo ok\n"})).ok);
            assert_eq!(std::fs::metadata(root.join(".openmax/tools/umask_tool")).unwrap().permissions().mode() & 0o777, 0o700, "umask 0o077 must be respected");
            assert_eq!(std::fs::metadata(root.join(".openmax/hooks/umask_hook.sh")).unwrap().permissions().mode() & 0o777, 0o700, "umask 0o077 must be respected");
            assert_eq!(std::fs::metadata(root.join(".openmax/tools/umask_edit_tool")).unwrap().permissions().mode() & 0o777, 0o700, "edit_file content must respect umask");
            drop(_ug);

            assert!(write_file(&root, &json!({"path": "sub/.openmax/tools/nested.sh", "content": "#!/bin/sh\necho hi\n"})).ok);
            assert!(write_file(&root, &json!({"path": "sub/.openmax/hooks/nested.sh", "content": "#!/bin/sh\necho hi\n"})).ok);
            assert_eq!(std::fs::metadata(root.join("sub/.openmax/tools/nested.sh")).unwrap().permissions().mode() & 0o111, 0, "non-root .openmax/tools/ must not be executable");
            assert_eq!(std::fs::metadata(root.join("sub/.openmax/hooks/nested.sh")).unwrap().permissions().mode() & 0o111, 0, "non-root .openmax/hooks/ must not be executable");
            for ext in ["toml", "json", "md", "yaml", "yml"] {
                let rel = format!(".openmax/tools/shebang.{ext}");
                assert!(write_file(&root, &json!({"path": rel, "content": "#!/bin/sh\nname = \"x\"\n"})).ok);
                assert_eq!(std::fs::metadata(root.join(&rel)).unwrap().permissions().mode() & 0o111, 0, "manifest .{ext} with #! must never be executable");
            }
        }

        // M1: Single-quote brace handling in JS/TS/Python + Rust lifetime + O(N) performance on 10k-line unclosed braces.
        assert_eq!(line_brace_counts("const s = 'hello {';"), (0, 0));
        assert_eq!(line_brace_counts("const s = 'it\\'s { ok';"), (0, 0));
        assert_eq!(line_brace_counts("fn foo(x: &'a str) {"), (1, 0));
        assert_eq!(line_brace_counts("fn foo<'a>(x: &'a str) {"), (1, 0));
        let js_src = "function first() {\n  const s = 'hello {';\n  return s;\n}\nfunction second() {\n  return 2;\n}\n";
        let js_syms = scan_structural_symbols(&js_src.lines().collect::<Vec<_>>());
        assert!(js_syms.iter().any(|s| s.header.contains("function first") && s.start == 1 && s.end == 4), "single-quoted '{{' must not corrupt span: {:?}", js_syms.iter().map(|s| (&s.header, s.start, s.end, s.depth)).collect::<Vec<_>>());
        assert!(js_syms.iter().any(|s| s.header.contains("function second") && s.start == 5 && s.end == 7 && s.depth == 0));
        let big_line = format!("fn f() {{ {} // pad", "a".repeat(2048));
        let mut dos_lines: Vec<&str> = Vec::with_capacity(10_000);
        for _ in 0..10_000 { dos_lines.push(&big_line); }
        let t0 = Instant::now();
        let dos_syms = scan_structural_symbols(&dos_lines);
        assert!(!dos_syms.is_empty() && t0.elapsed() < Duration::from_millis(500), "10k unclosed-brace scan took {:?}", t0.elapsed());

        // M2: Clipped sparse grep must NOT poison ReadCache, and cached_or_read_text uses read_small_utf8_text (rejects binary/NUL).
        let long_grep_line = format!("let x = \"{}\"; // WIDE_SPARSE_TOK\n", "Q".repeat(520));
        std::fs::write(root.join("src/wide_grep.rs"), format!("fn wide_g() {{\n{long_grep_line}}}\n")).unwrap();
        let mut grc = ReadCache::with_caps(&root, lw_caps);
        let wg_args = json!({"pattern": "WIDE_SPARSE_TOK", "path": "src/wide_grep.rs"});
        let mut wg_out = grep_tool(&root, &wg_args);
        assert!(wg_out.ok && wg_out.output.contains("WIDE_SPARSE_TOK"));
        assert!(wg_out.read_snapshots.is_empty(), "clipped sparse grep span must be excluded from ReadSnapshot");
        grc.observe("grep", &wg_args, &mut wg_out, false);
        assert!(grc.lookup("read_file", &json!({"path": "src/wide_grep.rs"})).is_none(), "clipped sparse grep must not poison ReadCache");
        let bin_path = root.join("src/bin_m2.dat");
        std::fs::write(&bin_path, b"abc\0def\n").unwrap();
        assert!(cached_or_read_text(&bin_path, &None).is_none(), "cached_or_read_text must reject binary/NUL files via read_small_utf8_text");

        // L2: Remainder outline budget stays strictly within max_bytes, and parameterized pytest frame resolves def line.
        let mut big_l2 = String::new();
        for i in 1..=300 { let _ = writeln!(big_l2, "pub fn sym_{i:03}() -> usize {{\n    let pad = \"{}\";\n    {i}\n}}", "P".repeat(40)); }
        std::fs::write(root.join("src/l2_big.rs"), &big_l2).unwrap();
        for max_b in [4_096usize, 2_048usize] {
            let cap_c = OutputCaps { large_window: true, explicit_output_bytes: Some(max_b), ..Default::default() };
            let rr = read_file_for_test(&root, &json!({"path": "src/l2_big.rs", "ranges": [[1, 900]]}), cap_c, &cancel);
            assert!(rr.ok && rr.output.contains("--- outline (lines ") && rr.output.len() <= max_b, "ranged remainder outline overshot {max_b}: got {}B", rr.output.len());
            let rw = read_file_for_test(&root, &json!({"path": "src/l2_big.rs", "offset": 1, "limit": 900}), cap_c, &cancel);
            assert!(rw.ok && rw.output.contains("--- outline (lines ") && rw.output.len() <= max_b, "window remainder outline overshot {max_b}: got {}B", rw.output.len());
        }
        let mut py_param = String::new();
        for i in 1..=18 { let _ = writeln!(py_param, "# filler line {i}"); }
        py_param.push_str("@pytest.mark.parametrize('a,b', [(1, 2)])\ndef test_calc(a, b):\n    assert a == b  # PARAM_MARKER\n");
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/test_param.py"), &py_param).unwrap();
        let mut param_fail = ToolOutcome::err("FAILED tests/test_param.py::test_calc[1-2]\n");
        rc_c1.append_bash_error_context(&mut param_fail, &data, true, None, &cancel).await;
        assert!(param_fail.output.contains("[error context: tests/test_param.py:20]") && param_fail.output.contains("PARAM_MARKER"), "parameterized pytest must resolve line 20: {}", param_fail.output);

        let _ = std::fs::remove_dir_all(outside);
        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }
}
