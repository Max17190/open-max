use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessOutput};
use crate::execution::{ProcessRequest, StdinMode, Termination};
use crate::hooks::{HookFailure, Hooks, PreToolResult};
use crate::lock;
use crate::permissions::{PermissionDecision, TurnPermissions};
use crate::shell::{has_sub, has_tok, is_inplace_flag, shell_words, split_shell_segments, ShellOp};
use crate::state::{CancelToken, Core};
use crate::text::{ceil_char_boundary, floor_char_boundary};
use crate::util::{base64_decoded_len, edit_distance, plural, truncate_bytes};
pub(crate) use crate::util::{sha256_bytes, StatStamp};
use crate::{
    client::truncate, config::ApprovalMode, registry::Registry, types::Image, worker::WorkerKind,
};
use ignore::gitignore::Gitignore;
use memchr::{memchr, memchr2, memchr3, memchr_iter, memmem, memrchr};
use serde_json::{json, Value};
use similar::{ChangeTag, DiffTag, TextDiff};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{borrow::Cow, cmp::Reverse, ffi::OsStr, fmt::Write as _, fs};
fn count_nl(b: &[u8]) -> usize {
    memchr_iter(b'\n', b).count()
}
fn canon_or(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}
fn arg_bool(args: &Value, k: &str) -> bool {
    arg(args, k, Value::as_bool).unwrap_or(false)
}
fn arg_u64(args: &Value, k: &str) -> Option<u64> {
    arg(args, k, Value::as_u64)
}
fn arg_pos(args: &Value, k: &str) -> Option<u64> {
    arg_u64(args, k).filter(|&n| n > 0)
}
fn str_nonempty(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn merge_intervals(dst: &mut Vec<(usize, usize)>, src: &[(usize, usize)]) {
    for &(s, e) in src {
        merge_interval(dst, s, e);
    }
}
fn next_line_bounds(b: &[u8], off: usize) -> Option<(usize, usize, bool)> {
    (off < b.len()).then(|| match memchr(b'\n', &b[off..]) {
        Some(r) => {
            let n = off + r;
            (
                if n > off && b[n - 1] == b'\r' {
                    n - 1
                } else {
                    n
                },
                n + 1,
                true,
            )
        }
        None => (b.len(), b.len(), false),
    })
}
fn ext_is_any(path: &Path, exts: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| exts.split('|').any(|x| e.eq_ignore_ascii_case(x)))
}
const MAX_RESULTS: usize = 200;
const MAX_GREP_RESULTS: usize = 100;
const MAX_GREP_PER_FILE: usize = 16;
const MAX_GREP_BYTES: usize = 24 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
const LARGE_WINDOW_BASH_OUTPUT_BYTES: usize = 40 * 1024;
const LARGE_WINDOW_BASH_FAIL_BYTES: usize = 40 * 1024;
const BASH_OK_INLINE_CAP_BYTES: usize = 6 * 1024;
const LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES: usize = 36 * 1024;
const HEAD_SHARE_DIVISOR: usize = 4;
const DEFAULT_READ_LINES: usize = 500;
const UNRANGED_OUTLINE_LINES: usize = 450;
const UNRANGED_OUTLINE_BYTES: usize = 16_384;
const MAX_READ_LINES: usize = 1_500;
const OUTLINE_HEAD_LINES: usize = 250;
const LARGE_WINDOW_OUTLINE_HEAD_LINES: usize = 500;
const OUTLINE_MAX_BYTES: usize = 3_584;
const GREP_SPARSE_MAX_HITS: usize = 10;
const GREP_SPARSE_MAX_FILES: usize = 6;
const GREP_BLOCK_MAX_LINES: usize = 35;
const MAX_READ_BYTES: usize = 16_384;
const EOF_CLAMP_TAIL_LINES: usize = 100;
const DEFAULT_STUCK_IDLE_SECS: u64 = 180;
const MIN_STUCK_SECS: u64 = 30;
const MAX_LINE_CHARS: usize = 2_000;
const SMALL_FILE_LINE_CHARS: usize = 8_192;
const MAX_FILE_BYTES: u64 = 1_500_000;
pub(crate) const UNCHANGED_READ_PREFIX: &str = "[unchanged: ";
const READ_CACHE_NARROW_LINES: usize = 80;
const READ_CACHE_NARROW_BYTES: usize = 4_096;
const READ_CACHE_OVERLAP_CONTEXT: usize = 3;
const READ_CACHE_DIFF_CONTEXT: usize = 5;
const MAX_READ_CACHE_TEXT_BYTES: usize = 8 * 1024 * 1024;
#[derive(Clone, Copy)]
pub struct OutputCaps {
    pub command_bytes: usize,
    pub(crate) explicit_output_bytes: Option<usize>,
    pub(crate) large_window: bool,
    pub(crate) prompt_scaled: bool,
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
            prompt_scaled: false,
            allow_outside_root: false,
            images: false,
            idle_watch: IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(
                DEFAULT_STUCK_IDLE_SECS,
            )),
        }
    }
}
impl OutputCaps {
    pub fn from_settings(settings: &crate::config::Settings, window_tokens: Option<usize>) -> Self {
        let explicit_output_bytes = settings.max_output_bytes.map(|b| b.max(1_000));
        let large_window = window_tokens.is_some_and(|t| t >= 128_000);
        let command_bytes = match (explicit_output_bytes, window_tokens) {
            (Some(b), _) => b,
            (None, Some(t)) => (t.saturating_mul(3) / 8).clamp(MAX_OUTPUT_BYTES, 24 * 1024),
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
            prompt_scaled: false,
            allow_outside_root: false,
            images: settings.image_input == Some(true),
            idle_watch,
        }
    }
    pub(crate) fn scaled_for_prompt(
        self,
        used_real: usize,
        context_tokens: usize,
        tariff_cliff: Option<usize>,
    ) -> Self {
        if self.explicit_output_bytes.is_some() {
            return self;
        }
        let (t1, t2, t3) = match tariff_cliff {
            Some(c) => (
                c.saturating_sub(172_000),
                c.saturating_sub(112_000),
                c.saturating_sub(52_000),
            ),
            None if context_tokens >= 400_000 => (
                context_tokens / 2,
                context_tokens.saturating_mul(65) / 100,
                context_tokens.saturating_mul(4) / 5,
            ),
            None => (100_000, 160_000, 220_000),
        };
        let cap = if used_real < t1 {
            return self;
        } else if used_real < t2 {
            20_480
        } else if used_real < t3 {
            14_336
        } else {
            10_240
        };
        Self {
            command_bytes: self.command_bytes.min(cap),
            prompt_scaled: true,
            ..self
        }
    }
    fn cap_pair(self, big: usize, small: usize) -> usize {
        let cap = if self.large_window { big } else { small };
        self.explicit_output_bytes.map_or(cap, |b| b.min(cap))
    }
    fn cliff_cap(self, b: usize, tight: usize) -> usize {
        if self.prompt_scaled && self.command_bytes <= 10_240 { b.min(tight) } else { b }
    }
    pub(crate) fn read_bytes(self) -> usize {
        self.cliff_cap(self.cap_pair(64 * 1024, MAX_READ_BYTES), 32 * 1024)
    }
    pub(crate) fn batch_read_bytes(self) -> usize {
        self.cliff_cap(self.cap_pair(128 * 1024, 96 * 1024), 64 * 1024)
    }
    pub(crate) fn default_read_lines(self) -> usize {
        [DEFAULT_READ_LINES, 1_500][usize::from(self.large_window)]
    }
    pub(crate) fn outline_limits(self, max: usize) -> (usize, usize) {
        let (ol, ob) = [
            (UNRANGED_OUTLINE_LINES, UNRANGED_OUTLINE_BYTES),
            (1_500, 48 * 1024),
        ][usize::from(self.large_window)];
        (self.default_read_lines().min(ol), max.min(ob))
    }
    pub(crate) fn outline_head_lines(self) -> usize {
        [OUTLINE_HEAD_LINES, LARGE_WINDOW_OUTLINE_HEAD_LINES][usize::from(self.large_window)]
    }
    pub(crate) fn bash_output_bytes(self) -> usize {
        match self.explicit_output_bytes {
            Some(b) => b,
            None if self.large_window && !self.prompt_scaled => {
                LARGE_WINDOW_BASH_OUTPUT_BYTES.max(self.command_bytes)
            }
            None => self.command_bytes,
        }
    }
    pub(crate) fn verify_output_bytes(self) -> usize {
        self.cap_pair(24 * 1024, 8 * 1024)
            .min(self.bash_output_bytes())
    }
}
#[derive(Clone, serde::Serialize)]
pub struct DiffInfo {
    pub path: String,
    pub diff: String,
    pub added: usize,
    pub removed: usize,
}
type Span = (usize, usize);
type Spans = Vec<Span>;
type Res<T> = Result<T, String>;
type Out = ToolOutcome;
type Tok = Arc<CancelToken>;
type PathPair = (PathBuf, PathBuf);
type LineSpans = (String, Vec<(u32, u32)>);
#[derive(Clone, Default)]
struct CachedLines(Option<Arc<LineSpans>>);
impl CachedLines {
    fn from_owned(text: String, cap: bool) -> (Self, usize) {
        let b = text.as_bytes();
        if b.is_empty() {
            return (Self(None), 0);
        }
        let (mut spans, mut s) = (Vec::with_capacity((b.len() / 40).max(16)), 0usize);
        for nl in memchr_iter(b'\n', b) {
            spans.push((
                s as u32,
                if nl > s && b[nl - 1] == b'\r' {
                    nl - 1
                } else {
                    nl
                } as u32,
            ));
            s = nl + 1;
        }
        if s < b.len() {
            spans.push((s as u32, b.len() as u32));
        }
        let n = spans.len();
        if b.len() > u32::MAX as usize
            || (cap && n.saturating_mul(8).saturating_add(b.len()) > MAX_READ_CACHE_TEXT_BYTES)
        {
            return (Self(None), n);
        }
        (Self(Some(Arc::new((text, spans)))), n)
    }
    fn into_cached(self) -> Self {
        Self(self.0.filter(|x| {
            x.1.len().saturating_mul(8).saturating_add(x.0.len()) <= MAX_READ_CACHE_TEXT_BYTES
        }))
    }
    fn bash_promotable(&self) -> bool {
        self.0.as_deref().is_some_and(|(t, sp)| {
            t.len() as u64 <= MAX_FILE_BYTES
                && memchr(0, t.as_bytes()).is_none()
                && !(t.len() >= 12 && image_mime(&t.as_bytes()[..12]).is_some())
                && sp.iter().all(|&(s, e)| (e - s) as usize <= MAX_LINE_CHARS)
        })
    }
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |x| x.1.len())
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, i: usize) -> &str {
        let (t, sp) = self.0.as_deref().unwrap();
        &t[sp[i].0 as usize..sp[i].1 as usize]
    }
    fn str_refs(&self) -> Vec<&str> {
        self.0.as_deref().map_or_else(Vec::new, |(t, sp)| {
            sp.iter()
                .map(|&(s, e)| &t[s as usize..e as usize])
                .collect()
        })
    }
    fn slice_bytes(&self, lo: usize, hi: usize) -> usize {
        self.0.as_deref().map_or(0, |(_, sp)| {
            sp[lo..hi].iter().map(|&(s, e)| (e - s) as usize + 1).sum()
        })
    }
    fn mem_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |x| {
            x.0.capacity()
                .saturating_add(x.1.capacity().saturating_mul(8))
        })
    }
}
#[derive(Clone, Default)]
pub(crate) struct ReadSnapshot {
    pub(crate) path: PathBuf,
    pub(crate) stamp: [u8; 32],
    fd_stamp: Option<StatStamp>,
    from_mutation: bool,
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
    fn ranged(
        (path, stamp): (PathBuf, [u8; 32]),
        ls: CachedLines,
        sp: Spans,
        (tot, fb, bc): (usize, usize, bool),
    ) -> Self {
        let reached_eof = tot == 0 || (!bc && intervals_contain(&sp, tot));
        Self {
            path,
            stamp,
            lines: ls,
            shown_spans: sp,
            total_lines: tot,
            file_bytes: fb,
            reached_eof,
            byte_capped: bc,
            is_ranged: true,
            is_explicit_window: true,
            ..Default::default()
        }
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
    pub(crate) py_sh: Vec<(String, bool, bool)>,
    pub(crate) spill_log: Option<PathBuf>,
}
impl ToolOutcome {
    pub(crate) fn ok(output: String) -> Self {
        Self {
            ok: true,
            output,
            ..Self::default()
        }
    }
    pub(crate) fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
            ..Self::default()
        }
    }
    pub(crate) fn from_killed_process(output: impl Into<String>, p: &ProcessOutput) -> Self {
        Self::from_process(
            false,
            output.into(),
            p,
            p.stdout.total_bytes.saturating_add(p.stderr.total_bytes) > 0,
        )
    }
    pub(crate) fn from_process(
        ok: bool,
        output: String,
        p: &ProcessOutput,
        truncated: bool,
    ) -> Self {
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
pub fn is_mutating(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file" | "bash" | "py")
}
pub const TOOL_NAMES: &[&str] = &[
    "list_dir",
    "read_file",
    "write_file",
    "edit_file",
    "glob",
    "grep",
    "bash",
    "py",
];
fn with_key(v: &Value, k: &str, val: Value) -> Value {
    let mut c = v.clone();
    if let Some(m) = c.as_object_mut() {
        m.insert(k.into(), val);
    }
    c
}
fn strip_json_trailing_commas(s: &str) -> String {
    let (b, mut out, mut st, mut esc) = (s.as_bytes(), Vec::with_capacity(s.len()), false, false);
    for (i, &c) in b.iter().enumerate() {
        if st {
            (st, esc) = if esc { (true, false) } else { (c != b'"', c == b'\\') };
        } else if c == b'"' {
            st = true;
        } else if c == b',' && b[i + 1..].iter().find(|x| !x.is_ascii_whitespace()).is_some_and(|x| matches!(x, b'}' | b']')) {
            continue;
        }
        out.push(c);
    }
    String::from_utf8(out).unwrap_or_else(|_| s.into())
}
fn try_parse_json_object(s: &str) -> Option<Value> {
    let t = s.trim();
    let body = t.strip_prefix("```").and_then(|r| r.split_once('\n'))
        .filter(|(i, _)| matches!(i.trim(), "" | "json" | "JSON"))
        .and_then(|(_, b)| b.trim_end().strip_suffix("```")).map_or(t, str::trim);
    let ok_obj = |x: &str| serde_json::from_str::<Value>(x).ok().filter(Value::is_object);
    ok_obj(body).or_else(|| { let c = strip_json_trailing_commas(body); (c != body).then(|| ok_obj(&c)).flatten() })
}
pub(crate) fn parse_tool_args(raw: &str) -> Result<Value, serde_json::Error> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::String(inner)) => {
            Ok(try_parse_json_object(&inner).unwrap_or(Value::String(inner)))
        }
        Ok(v) => Ok(v),
        Err(orig) => try_parse_json_object(raw).ok_or(orig),
    }
}
pub(crate) fn repair_tool_call<'a>(name: &'a str, args: &mut Value) -> Cow<'a, str> {
    const KEYS: &str = "file_path=path|filepath=path|filename=path|file=path|dir=path|directory=path|oldText=old_string|old_text=old_string|old=old_string|newText=new_string|new_text=new_string|new=new_string|replaceAll=replace_all|cmd=command|timeout=timeout_secs";
    let canonical = match name {
        "shell" | "exec" | "exec_command" | "run_shell_command" => "bash",
        "read" => "read_file",
        "edit" => "edit_file",
        "write" => "write_file",
        "python" | "python3" | "run_python" | "execute_python" => "py",
        _ => name,
    };
    if !TOOL_NAMES.contains(&canonical) {
        return Cow::Borrowed(canonical);
    }
    fn fix(tool: &str, v: &mut Value) {
        let Some(m) = v.as_object_mut() else { return };
        m.retain(|_, v| !v.is_null());
        let mv = |m: &mut serde_json::Map<String, Value>, a: &str, c: &str| {
            if !m.contains_key(c) {
                if let Some(val) = m.remove(a) {
                    m.insert(c.into(), val);
                }
            }
        };
        for pair in KEYS.split('|') {
            let (a, c) = pair.split_once('=').unwrap();
            mv(m, a, c);
        }
        if tool == "py" {
            for a in ["script", "source"] {
                mv(m, a, "code");
            }
        }
        if tool == "bash" {
            if m.get("command").is_some_and(Value::is_array) {
                mv(m, "command", "commands");
            }
            if m.contains_key("commands")
                && m.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.trim().is_empty())
            {
                m.remove("command");
            }
        }
        if !m.contains_key("timeout_secs") {
            if let Some((k, ms)) = ["timeoutMs", "timeout_ms"]
                .into_iter()
                .find_map(|k| m.get(k).and_then(parse_usize_value).map(|ms| (k, ms)))
            {
                m.remove(k);
                m.insert("timeout_secs".into(), json!(ms.div_ceil(1000).max(1)));
            }
        }
        for (k, val) in m.iter_mut() {
            let Some(s) = val.as_str().map(str::trim) else {
                continue;
            };
            let next = if has_tok("edits|files|ranges|commands", k) {
                serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(|p| p.is_array() || p.is_object())
            } else if has_tok("offset|limit|line|timeout_secs|last_lines|depth|context", k) {
                s.parse::<i64>().ok().map(Into::into)
            } else if has_tok("replace_all|reset|files_only|ignore_case|fixed", k) {
                s.to_ascii_lowercase().parse::<bool>().ok().map(Into::into)
            } else {
                None
            };
            if let Some(n) = next {
                *val = n;
            }
        }
        for k in ["edits", "files"] {
            if let Some(a) = m.get_mut(k).and_then(Value::as_array_mut) {
                a.iter_mut().for_each(|x| fix(tool, x));
            }
        }
    }
    fix(canonical, args);
    Cow::Borrowed(canonical)
}
pub fn verify_command(args: &Value) -> Option<&str> {
    str_nonempty(&args["verify"])
}
pub fn parse_bash_commands(args: &Value) -> Result<Vec<String>, String> {
    if str_nonempty(&args["command"]).is_some() {
        return Ok(vec![args["command"].as_str().unwrap().into()]);
    }
    let cmds: Vec<String> = args["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(Into::into)
        .collect();
    if cmds.is_empty() {
        Err("missing required argument: command".into())
    } else {
        Ok(cmds)
    }
}
fn parse_usize_value(v: &Value) -> Option<usize> {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .or_else(|| v.as_str()?.trim().parse().ok())
}
pub(crate) fn parse_json_array(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str(s).ok(),
        _ => None,
    }
}
pub(crate) fn parse_read_ranges(args: &Value) -> Result<Option<Spans>, String> {
    if args["ranges"].is_null() {
        return Ok(None);
    }
    let bad = "ranges must be a non-empty list of [start, end] line pairs";
    let items = parse_json_array(&args["ranges"])
        .filter(|a| !a.is_empty())
        .ok_or(bad)?;
    let raw: Spans = if items.len().is_multiple_of(2)
        && items.iter().all(|v| parse_usize_value(v).is_some())
    {
        items
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[a, b]| (parse_usize_value(a).unwrap(), parse_usize_value(b).unwrap()))
            .collect()
    } else {
        items.iter().enumerate().map(|(i, item)| {
            match item {
                Value::Array(a) if a.len() == 2 => parse_usize_value(&a[0]).zip(parse_usize_value(&a[1])),
                Value::Array(a) if a.len() == 1 => parse_usize_value(&a[0]).map(|n| (n, n)),
                Value::Object(_) => item.get("start").or_else(|| item.get("start_line")).and_then(parse_usize_value)
                    .zip(item.get("end").or_else(|| item.get("end_line")).and_then(parse_usize_value)),
                _ => None,
            }.ok_or_else(|| format!("ranges[{i}] must be [start, end] or {{start, end}} with 1-based line numbers"))
        }).collect::<Result<_, _>>()?
    };
    let mut out = Vec::with_capacity(raw.len());
    for (i, (rs, re)) in raw.into_iter().enumerate() {
        let (s, e) = (rs.max(1), re.max(1));
        if e < s {
            return Err(format!("ranges[{i}] end ({re}) is before start ({rs})"));
        }
        out.push((s, e));
    }
    Ok(Some(out))
}
fn with_canonical_path_key(args: &Value) -> Value {
    if str_nonempty(&args["path"]).is_some() {
        return args.clone();
    }
    match args["file"].as_str().filter(|p| !p.trim().is_empty()) {
        Some(f) => with_key(args, "path", f.into()),
        None => args.clone(),
    }
}
fn parse_batch_entries(
    args: &Value,
    allow_str: bool,
    bad: &str,
    item_err: &str,
) -> Res<Vec<Value>> {
    if args["files"].is_null() {
        return Ok(vec![args.clone()]);
    }
    let items = parse_json_array(&args["files"]).ok_or(bad)?;
    let mut es: Vec<Value> = file_path_arg(args)
        .map(|_| args.clone())
        .into_iter()
        .collect();
    for (i, item) in items.into_iter().enumerate() {
        match item {
            Value::Object(_) => es.push(item),
            Value::String(s) if allow_str && !s.trim().is_empty() => es.push(json!({"path": s})),
            _ => return Err(format!("files[{i}] {item_err}")),
        }
    }
    if es.is_empty() {
        return Err(bad.into());
    }
    Ok(es)
}
fn parse_edit_file_entries(args: &Value) -> Res<Vec<Value>> {
    let ops = |v: &Value| {
        parse_json_array(&v["edits"]).is_some_and(|a| !a.is_empty())
            || "old_string|old|new_string|new"
                .split('|')
                .any(|k| v[k].as_str().is_some_and(|s| !s.is_empty()))
    };
    let blank = |v: &Value| {
        !ops(v)
            && matches!(v["content"].as_str(), None | Some(""))
            && (v["content"].is_null() || v["content"].is_string())
    };
    let clean = |v: &mut Value| {
        if ops(v) && v["content"].as_str() == Some("") {
            if let Some(m) = v.as_object_mut() {
                m.remove("content");
            }
        }
    };
    let mut es = parse_batch_entries(args, false, "files must be a non-empty list of {path, old_string, new_string} or {path, edits|content} objects", "must be an object with path and old_string/new_string, edits, or content")?;
    es.iter_mut().for_each(clean);
    let (has_top, top_p) = (ops(args) || !args["content"].is_null(), file_path_arg(args));
    if top_p.is_some() && es.len() > 1 {
        let top = es.remove(0);
        if has_top {
            es.retain(|e| file_path_arg(e).is_some() || !blank(e));
        }
        let k = |v: &Value| {
            json!([
                file_path_arg(v).map(str::trim),
                parse_json_array(&v["edits"]),
                v["old_string"].as_str().or(v["old"].as_str()),
                v["new_string"].as_str().or(v["new"].as_str()),
                arg_bool(v, "replace_all"),
                v["content"].as_str()
            ])
        };
        if es.first().is_some_and(|e| {
            k(&top) == k(e)
                || (has_top && top_p.map(str::trim) == file_path_arg(e).map(str::trim) && blank(e))
        }) {
            es.remove(0);
        }
        es.insert(0, top);
    } else if top_p.is_none()
        && es.len() == 1
        && file_path_arg(&es[0]).is_some()
        && blank(&es[0])
        && has_top
    {
        if let (Some(dst), Some(src)) = (es[0].as_object_mut(), args.as_object()) {
            for k in "edits|old_string|old|new_string|new|replace_all|content".split('|') {
                if let Some(v) = src.get(k).filter(|v| !v.is_null()) {
                    dst.insert(k.into(), v.clone());
                }
            }
        }
        clean(&mut es[0]);
    }
    Ok(es)
}
fn single_or_batch_entries(args: &Value) -> Option<Vec<Value>> {
    if args["files"].is_null() {
        Some(vec![args.clone()])
    } else {
        parse_read_file_entries(args).ok()
    }
}
fn parse_read_file_entries(args: &Value) -> Res<Vec<Value>> {
    parse_batch_entries(
        args,
        true,
        "files must be a non-empty list of {path, symbol?, offset?, limit?, ranges?} objects",
        "must be an object with path",
    )
}
fn target_paths(args: &Value, allow_str: bool) -> Vec<String> {
    let mut paths: Vec<String> = file_path_arg(args).map(Into::into).into_iter().collect();
    for i in parse_json_array(&args["files"]).into_iter().flatten() {
        if let Some(p) = file_path_arg(&i).or_else(|| {
            allow_str
                .then(|| str_nonempty(&i).and_then(|_| i.as_str()))
                .flatten()
        }) {
            paths.push(p.into());
        }
    }
    paths
}
pub(crate) fn edit_target_paths(args: &Value) -> Vec<String> {
    if let Some(patch) = str_nonempty(&args["patch"]) {
        if let Ok(ops) = parse_patch(patch, file_path_arg(args)) {
            let mut out = Vec::new();
            let mut push = |p: String| {
                if !out.contains(&p) {
                    out.push(p);
                }
            };
            for op in ops {
                match op {
                    PatchOp::Add { path, .. } | PatchOp::Delete { path, .. } => push(path),
                    PatchOp::Update { path, move_to, .. } => {
                        push(path);
                        if let Some(dst) = move_to {
                            push(dst);
                        }
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    target_paths(args, false)
}
pub(crate) fn read_target_paths(args: &Value) -> Vec<String> {
    target_paths(args, true)
}
pub(crate) fn bash_commands_for_notes(args: &Value) -> Vec<String> {
    parse_bash_commands(args).unwrap_or_default()
}
pub(crate) fn ran_shell_command(name: &str, args: &Value) -> bool {
    match name {
        "bash" => parse_bash_commands(args).is_ok(),
        "py" => str_nonempty(&args["code"]).is_some(),
        "edit_file" | "write_file" => verify_command(args).is_some(),
        _ => false,
    }
}
fn combine_permission(a: PermissionDecision, b: PermissionDecision) -> PermissionDecision {
    let rank = |d: &PermissionDecision| match d {
        PermissionDecision::Deny { .. } => 3u8,
        PermissionDecision::Ask => 2,
        PermissionDecision::Default => 1,
        PermissionDecision::Allow => 0,
    };
    if rank(&b) > rank(&a) {
        b
    } else {
        a
    }
}
fn tool_check_targets<'a>(
    name: &'a str,
    args: &'a Value,
) -> (Vec<(&'a str, Value, bool)>, Option<&'a str>) {
    let (mut primary, mut verify) = (Vec::new(), None);
    let push_ew = |dst: &mut Vec<(&'a str, Value, bool)>, p: String| {
        let v = json!({"path": p});
        dst.push(("edit_file", v.clone(), false));
        dst.push(("write_file", v, true));
    };
    match name {
        "read_file" => {
            for e in parse_read_file_entries(args).unwrap_or_else(|_| vec![args.clone()]) {
                primary.push(("read_file", with_canonical_path_key(&e), false));
            }
        }
        "edit_file" => {
            if let Some(patch) = str_nonempty(&args["patch"]) {
                for op in parse_patch(patch, file_path_arg(args)).into_iter().flatten() {
                    match op {
                        PatchOp::Add { path, .. } | PatchOp::Delete { path, .. } => push_ew(&mut primary, path),
                        PatchOp::Update { path, move_to, .. } => {
                            if let Some(dst) = move_to {
                                push_ew(&mut primary, path);
                                push_ew(&mut primary, dst);
                            } else {
                                primary.push(("edit_file", json!({"path": path}), false));
                            }
                        }
                    }
                }
            } else {
                for e in parse_edit_file_entries(args).unwrap_or_else(|_| vec![args.clone()]) {
                    let norm = with_canonical_path_key(&e);
                    primary.push(("edit_file", norm.clone(), false));
                    let creates = !e["content"].is_null()
                        || e["old_string"].as_str().or(e["old"].as_str()) == Some("")
                        || replacements(&e)
                            .is_ok_and(|ops| matches!(ops.as_slice(), [op] if op.old_string.is_empty()));
                    if creates {
                        primary.push(("write_file", norm, true));
                    }
                }
            }
            verify = verify_command(args);
        }
        "bash" if !args["commands"].is_null() => {
            for c in parse_bash_commands(args).unwrap_or_default() {
                primary.push(("bash", json!({"command": c}), false));
            }
        }
        "write_file" => {
            primary.push(("write_file", with_canonical_path_key(args), false));
            verify = verify_command(args);
        }
        "grep" => {
            for p in args["path"].as_array().into_iter().flatten() {
                primary.push(("grep", with_key(args, "path", p.clone()), false));
            }
        }
        _ => {}
    }
    if primary.is_empty() {
        primary.push((name, args.clone(), false));
    }
    (primary, verify)
}
pub fn evaluate_permissions(
    permissions: &TurnPermissions,
    name: &str,
    args: &Value,
) -> PermissionDecision {
    let (primary, verify) = tool_check_targets(name, args);
    let mut dec: Option<PermissionDecision> = None;
    for (tool, val, secondary) in primary {
        let mut d = permissions.evaluate(tool, &val);
        if has_tok("read_file|edit_file|write_file|list_dir|grep|glob", tool) {
            if let Some(rel) = val["path"].as_str().filter(|s| !s.trim().is_empty()) {
                let raw = Path::new(rel.trim());
                if raw.is_absolute() && !raw.components().any(|c| matches!(c, Component::ParentDir))
                {
                    if let Ok((canon, _)) = canonical_target(raw.to_path_buf()) {
                        let cs = canon.to_string_lossy();
                        if cs != rel {
                            d = combine_permission(
                                d,
                                permissions.evaluate(
                                    tool,
                                    &with_key(&val, "path", cs.into_owned().into()),
                                ),
                            );
                        }
                    }
                }
            }
        }
        if secondary && !matches!(d, PermissionDecision::Deny { .. } | PermissionDecision::Ask) {
            continue;
        }
        dec = Some(dec.map_or(d.clone(), |cur| combine_permission(cur, d)));
    }
    let mut dec = dec.unwrap_or(PermissionDecision::Default);
    if let Some(v) = verify {
        dec = combine_permission(dec, permissions.evaluate("bash", &json!({"command": v})));
    }
    dec
}
pub(crate) async fn pre_tool_use_checked(
    h: &Hooks,
    sid: &str,
    n: &str,
    a: &Value,
    cwd: &Path,
    c: &Tok,
) -> PreToolResult {
    let (primary, verify) = tool_check_targets(n, a);
    for (tool, val, _) in primary {
        let res = h.pre_tool_use(sid, tool, &val, cwd, c).await;
        if !matches!(res, PreToolResult::Allow) {
            return res;
        }
    }
    match verify {
        Some(v) => {
            h.pre_tool_use(sid, "bash", &json!({"command": v}), cwd, c)
                .await
        }
        None => PreToolResult::Allow,
    }
}
pub(crate) async fn post_tool_use_checked(
    h: &Hooks,
    sid: &str,
    n: &str,
    a: &Value,
    cwd: &Path,
    o: &Out,
    c: &Tok,
) -> Vec<HookFailure> {
    let mut fails = h.post_tool_use(sid, n, a, cwd, o, c).await;
    for (cmd, sub) in &o.shell_sub_outcomes {
        fails.extend(
            h.post_tool_use(sid, "bash", &json!({"command": cmd}), cwd, sub, c)
                .await,
        );
    }
    fails
}
pub fn summarize_call(name: &str, args: &Value) -> String {
    let with_v = |b: String| {
        verify_command(args).map_or_else(|| b.clone(), |v| format!("{b} && verify: {v}"))
    };
    let join = |ps: Vec<String>| {
        if !ps.is_empty() {
            ps.join(", ")
        } else {
            "?".into()
        }
    };
    match name {
        "bash" => args["command"]
            .as_str()
            .map(str::to_string)
            .or_else(|| parse_bash_commands(args).ok().map(|v| v.join(" && ")))
            .unwrap_or_else(|| "?".into()),
        "py" => crate::text::one_line(args["code"].as_str().unwrap_or("?")),
        "write_file" => with_v(file_path_arg(args).unwrap_or("?").into()),
        "edit_file" => with_v(join(edit_target_paths(args))),
        "read_file" => join(read_target_paths(args)),
        "list_dir" => args["path"].as_str().unwrap_or(".").into(),
        "glob" | "grep" => args["pattern"].as_str().unwrap_or("?").into(),
        _ => String::new(),
    }
}
#[cfg(target_os = "linux")]
pub(crate) const BASH_DESCRIPTION: &str = "shell; chain && or commands[]; 180..600s; bg: setsid";
#[cfg(not(target_os = "linux"))]
pub(crate) const BASH_DESCRIPTION: &str = "shell; chain && or commands[]; 180..600s; bg: tmux";
pub static IMAGE_INPUT: AtomicBool = AtomicBool::new(false);
pub(crate) const READ_FILE_DESCRIPTION: &str = "1-based; batch files[]";
pub(crate) const READ_FILE_IMAGE_DESCRIPTION: &str =
    "read text (1-based) or view images (png/jpg/webp/gif); batch files[]";
pub(crate) const APPROVAL_DETAIL_KEYS: &[&str] = &[
    "path",
    "files",
    "patch",
    "command",
    "commands",
    "code",
    "verify",
    "old_string",
    "new_string",
    "edits",
    "content",
    "pattern",
    "glob",
];
pub fn tool_schemas() -> &'static Value {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        const RAW: &str = r#"[{"type":"function","function":{"name":"list_dir","description":"dir tree","parameters":{"type":"object","properties":{"path":{"type":"string"},"depth":{"type":"integer"}}}}},{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{"path":{"type":"string"},"symbol":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"},"last_lines":{"type":"integer"},"ranges":{"type":"array","items":{"type":"array","items":{"type":"integer"}}},"files":{"type":"array","items":{"type":"object","properties":{"path":{"type":"string"},"symbol":{"type":"string"},"ranges":{"type":"array","items":{"type":"array","items":{"type":"integer"}}},"offset":{"type":"integer"},"limit":{"type":"integer"},"last_lines":{"type":"integer"}}}}}}}},{"type":"function","function":{"name":"write_file","description":"write file; prefer edit_file","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"},"verify":{"type":"string"},"timeout_secs":{"type":"integer"}},"required":["path","content"]}}},{"type":"function","function":{"name":"edit_file","description":"patch file(s): old_string/new_string, edits[], files[], or unified/Begin-Patch patch; optional verify","parameters":{"type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"},"line":{"type":"integer"},"edits":{"type":"array","items":{"type":"object","properties":{"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"},"line":{"type":"integer"}}}},"files":{"type":"array","items":{"type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"},"line":{"type":"integer"}}}},"line":{"type":"integer"},"replace_all":{"type":"boolean"},"content":{"type":"string"}}}},"patch":{"type":"string"},"verify":{"type":"string"},"timeout_secs":{"type":"integer"}}}}},{"type":"function","function":{"name":"glob","description":"find paths by glob","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}}},{"type":"function","function":{"name":"grep","description":"search file contents","parameters":{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":"string"},"context":{"type":"integer"},"files_only":{"type":"boolean"},"ignore_case":{"type":"boolean"},"fixed":{"type":"boolean"}},"required":["pattern"]}}},{"type":"function","function":{"name":"bash","parameters":{"type":"object","properties":{"command":{"type":"string"},"commands":{"type":"array","items":{"type":"string"}},"timeout_secs":{"type":"integer"}}}}},{"type":"function","function":{"name":"py","description":"persistent py3 REPL (rd/rg/sh/par/patch/Path/re/json kept); combine search+read+patch+check in 1 turn","parameters":{"type":"object","properties":{"code":{"type":"string"},"reset":{"type":"boolean"},"timeout_secs":{"type":"integer"}},"required":["code"]}}}]"#;
        let mut v: Value = serde_json::from_str(RAW).unwrap();
        v[1]["function"]["description"] = Value::String(READ_FILE_DESCRIPTION.into());
        v[6]["function"]["description"] = Value::String(BASH_DESCRIPTION.into());
        v
    })
}
fn check_not_dir(raw: &Path, canon: &Path, names_dir: bool, rel: &str) -> Result<(), String> {
    if fs::metadata(raw).is_err_and(|e| e.kind() == io::ErrorKind::NotADirectory)
        || (names_dir && !canon.is_dir())
    {
        return Err(format!("not a directory: {rel}"));
    }
    Ok(())
}
pub(crate) fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve project root: {e}"))?;
    resolve_with_canon(root, &root_canon, rel)
}
fn ends_with_sep(p: &Path) -> bool {
    let b = p.as_os_str().as_encoded_bytes();
    b.strip_suffix(b".")
        .unwrap_or(b)
        .last()
        .is_some_and(|&c| std::path::is_separator(char::from(c)))
}
pub(crate) fn resolve_with_canon(
    root: &Path,
    root_canon: &Path,
    rel: &str,
) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() || rel == "." {
        return Ok(root_canon.to_path_buf());
    }
    #[cfg(target_os = "linux")]
    if !rel.contains(['/', '\\']) && rel != ".." {
        let p = root_canon.join(rel);
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
            return Ok(p);
        }
    }
    let joined = root.join(rel);
    if !ends_with_sep(&joined) {
        if let Ok(canon) = joined.canonicalize() {
            if !canon.starts_with(root_canon) {
                return Err(format!("path escapes the project root: {rel}"));
            }
            #[cfg(not(target_os = "linux"))]
            check_not_dir(&joined, &canon, false, rel)?;
            return Ok(canon);
        }
    }
    let (canon, names_dir) = canonical_target(joined.clone())?;
    if !canon.starts_with(root_canon) {
        return Err(format!("path escapes the project root: {rel}"));
    }
    check_not_dir(&joined, &canon, names_dir, rel)?;
    Ok(canon)
}
fn scoped_temp_roots() -> Arc<[PathBuf]> {
    type TempRootCache = (Option<std::ffi::OsString>, Arc<[PathBuf]>);
    static CACHE: OnceLock<Mutex<TempRootCache>> = OnceLock::new();
    let key = std::env::var_os("TMPDIR");
    let mut g = lock(CACHE.get_or_init(|| Mutex::new((None, Arc::from([])))));
    if !g.1.is_empty() && g.0 == key {
        return Arc::clone(&g.1);
    }
    let mut bases = Vec::with_capacity(4);
    for dir in [
        Some(std::env::temp_dir()),
        #[cfg(unix)]
        Some(PathBuf::from("/tmp")),
    ]
    .into_iter()
    .flatten()
    {
        for b in [dir.clone(), dir.canonicalize().unwrap_or(dir)] {
            if !bases.contains(&b) {
                bases.push(b);
            }
        }
    }
    let roots: Arc<[PathBuf]> = bases
        .into_iter()
        .flat_map(|b| [b.join("openmax-check"), b.join("openmax-scratch")])
        .collect::<Vec<_>>()
        .into();
    *g = (key, Arc::clone(&roots));
    roots
}
fn scratch_root_metadata_ok(m: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.file_type().is_dir() && m.uid() == unsafe { libc::geteuid() } && (m.mode() & 0o022) == 0
    }
    #[cfg(not(unix))]
    {
        m.file_type().is_dir()
    }
}
fn ensure_safe_scratch_root(ar: &Path) -> Res<()> {
    let m = match fs::symlink_metadata(ar) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                if let Some(p) = ar.parent() {
                    fs::create_dir_all(p).map_err(|e| format!("cannot create directories: {e}"))?;
                }
                match fs::DirBuilder::new().mode(0o700).create(ar) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(format!("cannot create directories: {e}")),
                }
            }
            #[cfg(not(unix))]
            fs::create_dir_all(ar).map_err(|e| format!("cannot create directories: {e}"))?;
            fs::symlink_metadata(ar).map_err(|e| format!("cannot stat scratch directory: {e}"))?
        }
        Err(e) => return Err(format!("cannot stat scratch directory: {e}")),
    };
    if !scratch_root_metadata_ok(&m) {
        return Err(format!(
            "unsafe scratch directory (must be an owned non-group/world-writable directory): {}",
            ar.display()
        ));
    }
    Ok(())
}
pub(crate) fn resolve_read_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    resolve_write_path(root, rel, false, true)
}
fn resolve_write_path(root: &Path, rel: &str, wr: bool, out: bool) -> Res<PathBuf> {
    resolve_scoped_path(root, rel, (wr, out, false)).map(|(_, p)| p)
}
fn resolve_scoped_path(root: &Path, rel: &str, f: (bool, bool, bool)) -> Res<PathPair> {
    let rc = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve project root: {e}"))?;
    resolve_scoped_path_with_canon((root, &rc), rel, f)
}
fn resolve_scoped_path_with_canon(
    (root, rc): (&Path, &Path),
    rel: &str,
    (wr, out, dir): (bool, bool, bool),
) -> Res<PathPair> {
    let err = match resolve_with_canon(root, rc, rel) {
        Ok(c) => return Ok((rc.to_path_buf(), c)),
        Err(e) => e,
    };
    let trimmed = rel.trim();
    let raw = Path::new(trimmed);
    let has_parent = |p: &Path| p.components().any(|c| matches!(c, Component::ParentDir));
    if !raw.is_absolute() || has_parent(raw) {
        return Err(err);
    }
    let (canon, names_dir) = canonical_target(raw.to_path_buf())?;
    if has_parent(&canon) {
        return Err(err);
    }
    let allowed = scoped_temp_roots();
    let scoped = !out
        || raw.starts_with(root)
        || raw.starts_with(rc)
        || allowed.iter().any(|d| raw.starts_with(d));
    let ar = if scoped {
        if dir && !allowed.iter().any(|d| raw.starts_with(d)) {
            return Err(err);
        }
        Some(
            allowed
                .iter()
                .find(|d| canon.starts_with(d) && (dir || canon != **d))
                .ok_or_else(|| err.clone())?,
        )
    } else {
        None
    };
    check_not_dir(raw, &canon, names_dir, trimmed)?;
    if let (true, Some(ar)) = (wr, ar) {
        ensure_safe_scratch_root(ar)?;
        if let Some(parent) = canon.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create directories: {e}"))?;
            }
            if !parent
                .canonicalize()
                .map_err(|e| format!("cannot resolve path: {e}"))?
                .starts_with(ar)
            {
                return Err(err);
            }
        }
    }
    Ok((ar.cloned().unwrap_or_else(|| rc.to_path_buf()), canon))
}
fn canonical_target(mut path: PathBuf) -> Result<(PathBuf, bool), String> {
    let mut names_dir = false;
    for _ in 0..40 {
        names_dir |= ends_with_sep(&path);
        let (mut probe, mut tail): (PathBuf, Vec<_>) = (path.components().collect(), Vec::new());
        while probe.symlink_metadata().is_err() {
            let (Some(name), Some(parent)) = (probe.file_name(), probe.parent()) else {
                return Err("invalid path".into());
            };
            tail.push(name.to_os_string());
            probe = parent.to_path_buf();
        }
        let mut canon = match probe.canonicalize() {
            Ok(c) => c,
            Err(_) if probe.is_symlink() => {
                let target =
                    fs::read_link(&probe).map_err(|e| format!("cannot resolve path: {e}"))?;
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
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}
pub(crate) fn arg<T: std::str::FromStr>(
    args: &Value,
    key: &str,
    native: fn(&Value) -> Option<T>,
) -> Option<T> {
    let v = &args[key];
    native(v).or_else(|| v.as_str()?.trim().to_ascii_lowercase().parse().ok())
}
fn file_path_arg(args: &Value) -> Option<&str> {
    args["path"]
        .as_str()
        .or_else(|| args["file"].as_str())
        .filter(|p| !p.trim().is_empty())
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
    if s == e {
        format!("line {s}")
    } else {
        format!("lines {s}-{e}")
    }
}
fn spans_line_count(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|&(s, e)| e.saturating_sub(s).saturating_add(1))
        .sum()
}
fn merge_interval(intervals: &mut Spans, start: usize, end: usize) {
    if start == 0 || end < start {
        return;
    }
    intervals.push((start, end));
    intervals.sort_unstable();
    let mut merged: Spans = Vec::with_capacity(intervals.len());
    for (a, b) in intervals.drain(..) {
        match merged.last_mut() {
            Some((_, le)) if a <= le.saturating_add(1) => *le = (*le).max(b),
            _ => merged.push((a, b)),
        }
    }
    *intervals = merged;
}
fn intervals_contain(iv: &[Span], line: usize) -> bool {
    iv.iter().any(|&(a, b)| a <= line && line <= b)
}
fn covering_interval(iv: &[Span], s: usize, e: usize) -> Option<Span> {
    iv.iter().copied().find(|&(a, b)| a <= s && e <= b)
}
fn collapse_unchanged_overlap(
    ls: &CachedLines,
    shown: &[Span],
    (s, e): Span,
    tr: Option<&str>,
) -> Option<String> {
    let len = e.saturating_sub(s) + 1;
    let ov: usize = shown
        .iter()
        .map(|&(a, b)| {
            let (lo, hi) = (a.max(s), b.min(e));
            usize::from(lo <= hi) * (hi.saturating_sub(lo) + 1)
        })
        .sum();
    if s == 0 || e < s || e > ls.len() || (ov < 15 && ov * 4 < len) {
        return None;
    }
    let (mut keep, mut any) = (vec![false; len], false);
    for i in 0..len {
        if !intervals_contain(shown, s + i) {
            any = true;
            let lo = i.saturating_sub(READ_CACHE_OVERLAP_CONTEXT);
            keep[lo..=(i + READ_CACHE_OVERLAP_CONTEXT).min(len - 1)].fill(true);
        }
    }
    any.then(|| render_collapsed_window(ls, s, &keep, (20, " unchanged since earlier read"), tr))
        .flatten()
}
fn prune_post_edit_bases(bases: &mut Vec<PostEditBase>, shown: &[Span], clear_all: bool) {
    if clear_all {
        bases.clear();
        return;
    }
    for (_, bs) in bases.iter_mut() {
        for &(rs, re) in shown {
            *bs = bs
                .iter()
                .flat_map(|&(a, b)| {
                    if re < a || rs > b {
                        [Some((a, b)), None]
                    } else {
                        [(a < rs).then(|| (a, rs - 1)), (b > re).then(|| (re + 1, b))]
                    }
                })
                .flatten()
                .collect();
        }
    }
    bases.retain(|(bl, bs)| !bl.is_empty() && !bs.is_empty());
}
fn push_post_edit_base(bases: &mut Vec<PostEditBase>, lines: CachedLines, shown: Spans) {
    if lines.is_empty() || shown.is_empty() {
        return;
    }
    prune_post_edit_bases(bases, &shown, false);
    bases.insert(0, (lines, shown));
    bases.truncate(3);
}
fn collapse_post_edit_diff(
    bases: &[PostEditBaseRef<'_>],
    new_l: &CachedLines,
    (s, e): Span,
    tr: Option<&str>,
) -> Option<String> {
    let (span_len, n) = (e.saturating_sub(s) + 1, new_l.len());
    if s == 0 || e < s || e > n || bases.is_empty() {
        return None;
    }
    let (new_refs, dl) = (new_l.str_refs(), Instant::now() + DIFF_BUDGET);
    let (mut matched, mut claimed, mut changed) = (vec![false; n], vec![false; n], vec![false; n]);
    for &(old_l, old_s) in bases {
        if old_l.is_empty() || old_s.is_empty() {
            continue;
        }
        let orefs = old_l.str_refs();
        let diff = TextDiff::configure()
            .deadline(dl)
            .diff_slices(&orefs, &new_refs);
        if Instant::now() > dl {
            return None;
        }
        let prev = claimed.clone();
        for op in diff.ops() {
            let (or, nr) = (op.old_range(), op.new_range());
            match op.tag() {
                DiffTag::Equal => {
                    for (oi, ni) in or.zip(nr) {
                        if !prev[ni] && intervals_contain(old_s, oi + 1) {
                            claimed[ni] = true;
                            matched[ni] = true;
                        }
                    }
                }
                DiffTag::Insert | DiffTag::Replace => {
                    for ni in nr {
                        if !prev[ni] {
                            claimed[ni] = true;
                            changed[ni] = true;
                        }
                    }
                }
                DiffTag::Delete => {
                    for p in [Some(nr.start), nr.start.checked_sub(1)]
                        .into_iter()
                        .flatten()
                    {
                        if p < n && !prev[p] {
                            changed[p] = true;
                        }
                    }
                }
            }
        }
    }
    let s0 = s - 1;
    if !changed.iter().any(|&c| c) || (s0..e).filter(|&i| matched[i]).count() * 2 < span_len {
        return None;
    }
    let mut keep: Vec<bool> = (s0..e).map(|i| !matched[i]).collect();
    for (idx, _) in changed.iter().enumerate().filter(|&(_, &c)| c) {
        let lo = idx.saturating_sub(READ_CACHE_DIFF_CONTEXT).max(s0);
        let hi = (idx + READ_CACHE_DIFF_CONTEXT).min(n - 1).min(e - 1);
        if lo <= hi {
            keep[lo - s0..=hi - s0].fill(true);
        }
    }
    render_collapsed_window(new_l, s, &keep, (12, " unchanged"), tr)
}
fn render_collapsed_window(
    ls: &CachedLines,
    start: usize,
    keep: &[bool],
    (min_c, suf): (usize, &str),
    tr: Option<&str>,
) -> Option<String> {
    let (mut out, mut collapsed, mut i) = (String::new(), false, 0);
    let push = |out: &mut String, idx: usize| {
        let l = ls.get(start + idx - 1);
        push_numbered_line(out, start + idx, " ", l, l.len(), MAX_LINE_CHARS);
    };
    while i < keep.len() {
        if keep[i] {
            push(&mut out, i);
            i += 1;
            continue;
        }
        let rs = i;
        while i < keep.len() && !keep[i] {
            i += 1;
        }
        if i - rs > min_c {
            let _ = writeln!(out, "[lines {}-{}{suf}]", start + rs, start + i - 1);
            collapsed = true;
        } else {
            for k in rs..i {
                push(&mut out, k);
            }
        }
    }
    if !collapsed {
        return None;
    }
    if let Some(t) = tr {
        let _ = writeln!(out, "{t}");
    }
    Some(out)
}
fn normalize_read_ranges(raw: &[Span], total: usize) -> Spans {
    let mut iv = Vec::with_capacity(raw.len());
    for &(s, e) in raw {
        if s <= total && total > 0 {
            merge_interval(&mut iv, s.max(1), e.min(total));
        }
    }
    iv
}
impl CachedFile {
    fn slice_bytes(&self, s: usize, e: usize) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let (lo, hi) = (
            s.saturating_sub(1).min(self.lines.len()),
            e.min(self.lines.len()),
        );
        Some(if lo >= hi {
            0
        } else {
            self.lines.slice_bytes(lo, hi)
        })
    }
    fn slice_is_narrow(&self, s: usize, e: usize, req: usize) -> bool {
        req <= READ_CACHE_NARROW_LINES
            && self
                .slice_bytes(s, e)
                .is_none_or(|b| b <= READ_CACHE_NARROW_BYTES)
    }
    fn ranges_are_narrow(&self, raw: &[Span]) -> bool {
        if spans_line_count(raw) > READ_CACHE_NARROW_LINES {
            return false;
        }
        let bytes: usize = normalize_read_ranges(raw, self.total_lines)
            .into_iter()
            .filter_map(|(s, e)| self.slice_bytes(s, e))
            .sum();
        self.lines.is_empty() || bytes <= READ_CACHE_NARROW_BYTES
    }
    fn active_empty(&self) -> Option<bool> {
        (self.in_context && self.sha256.is_some()).then_some(self.total_lines == 0)
    }
    fn covered_full(&self) -> bool {
        self.total_lines == 0
            || covering_interval(&self.shown_line_intervals, 1, self.total_lines).is_some()
    }
    fn eof_tail_label(&self, tail: usize) -> Option<String> {
        if !self.reached_eof || self.total_lines == 0 {
            return None;
        }
        let s = eof_clamp_tail_start(self.total_lines, tail);
        if self.slice_is_narrow(s, self.total_lines, self.total_lines - s + 1) {
            return None;
        }
        let (a, b) = covering_interval(&self.shown_line_intervals, s, self.total_lines)?;
        Some(format!(
            "{}, EOF at line {}",
            format_line_range(a, b),
            self.total_lines
        ))
    }
    fn covered_range(&self, off: usize, req_end: usize, lim: usize) -> Option<String> {
        if self.active_empty()? {
            return Some("empty".into());
        }
        let iv = &self.shown_line_intervals;
        let span = if self.reached_eof {
            (off <= self.total_lines)
                .then(|| covering_interval(iv, off, req_end.min(self.total_lines)))
                .flatten()
        } else {
            covering_interval(iv, off, req_end).or_else(|| {
                self.byte_capped_starts
                    .iter()
                    .find(|&&(s, e, c)| s == off && (lim >= c || req_end >= e))
                    .map(|&(s, e, _)| (s, e))
            })
        };
        span.map(|(a, b)| format_line_range(a, b))
    }
    fn covered_ranges(&self, raw: &[Span]) -> Option<String> {
        if self.active_empty()? {
            return Some("empty".into());
        }
        let spans = normalize_read_ranges(raw, self.total_lines);
        if spans.is_empty() {
            return None;
        }
        let mut labels = Vec::with_capacity(spans.len());
        for (s, e) in spans {
            let (a, b) = covering_interval(&self.shown_line_intervals, s, e)?;
            let l = format_line_range(a, b);
            if !labels.contains(&l) {
                labels.push(l);
            }
        }
        Some(labels.join(", "))
    }
    fn covered_unranged(&self, def_lines: usize, ol_lines: usize) -> Option<String> {
        if self.active_empty()? {
            return Some("empty".into());
        }
        if self.outlined_head_end > 0 {
            return Some(format!("lines 1-{} + outline", self.outlined_head_end));
        }
        if self.total_lines > ol_lines && self.has_outline_symbols && !self.covered_full() {
            return None;
        }
        self.covered_range(1, def_lines, def_lines)
    }
    fn set_lines(&mut self, lines: CachedLines) {
        if !lines.is_empty() {
            self.outline_spans = None;
            self.lines = lines;
        }
    }
    fn record_shown(&mut self, spans: &[Span], capped: bool) {
        merge_intervals(&mut self.shown_line_intervals, spans);
        let full = self.covered_full();
        self.reached_eof |= !capped && full;
        prune_post_edit_bases(&mut self.post_edit_bases, spans, full);
    }
    fn update_has_outline(
        &mut self,
        outlined: bool,
        (tot, fb): Span,
        (ol, ob, head_lines): (usize, usize, usize),
    ) {
        if outlined {
            self.has_outline_symbols = true;
            return;
        }
        if tot <= ol || fb.max(self.lines.slice_bytes(0, self.lines.len())) <= ob {
            self.has_outline_symbols = false;
            return;
        }
        let spans = self.outline_spans.get_or_insert_with(|| {
            if self.lines.is_empty() {
                Vec::new()
            } else {
                scan_structural_symbols(&self.lines.str_refs())
            }
        });
        self.has_outline_symbols = spans.iter().any(|s| s.start > head_lines);
    }
    fn take_bases(&mut self, push_cur: bool) -> Vec<PostEditBase> {
        let mut bases = std::mem::take(&mut self.post_edit_bases);
        if push_cur {
            push_post_edit_base(
                &mut bases,
                std::mem::take(&mut self.lines),
                std::mem::take(&mut self.shown_line_intervals),
            );
        }
        bases
    }
    fn text_bytes(&self) -> usize {
        self.lines.mem_bytes().saturating_add(
            self.post_edit_bases
                .iter()
                .map(|(l, iv)| l.mem_bytes() + iv.capacity() * 16)
                .sum(),
        )
    }
}
const READ_CACHE_STALE_ROUNDS: u64 = 4;
const BASH_ERR_CTX_MAX_FILES: usize = 5;
const BASH_ERR_CTX_RADIUS: usize = 12;
const BASH_ERR_CTX_MAX_BYTES_SMALL: usize = 2_400;
const BASH_ERR_SUMMARY_MAX_BYTES: usize = 1_200;
pub(crate) struct ReadCache {
    root: PathBuf,
    root_canon: PathBuf,
    default_read_lines: usize,
    outline_lines: usize,
    outline_bytes: usize,
    outline_head_lines: usize,
    seq: u64,
    round: u64,
    entries: HashMap<PathBuf, CachedFile>,
}
fn read_line_limit(args: &Value, default_lines: usize) -> usize {
    arg_pos(args, "limit").map_or(default_lines, |l| l.min(MAX_READ_LINES as u64) as usize)
}
pub(crate) fn raw_fd_stamp(m: &fs::Metadata) -> Option<StatStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.file_type().is_file().then(|| StatStamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}
pub(crate) fn stat_stamp(m: &fs::Metadata) -> Option<StatStamp> {
    StatStamp::from_metadata(m)
}
type StatMap = HashMap<PathBuf, (StatStamp, [u8; 32])>;
static STAT_CACHE: OnceLock<Mutex<StatMap>> = OnceLock::new();
fn cache_stat(path: &Path, st: Option<StatStamp>, sha: [u8; 32]) {
    let mut g = lock(STAT_CACHE.get_or_init(Default::default));
    let Some(s) = st else {
        g.remove(path);
        return;
    };
    if g.len() >= 512 && !g.contains_key(path) {
        if let Some(k) = g.keys().next().cloned() {
            g.remove(&k);
        }
    }
    g.insert(path.to_path_buf(), (s, sha));
}
fn read_small_from_open(
    path: &Path,
    f: &mut fs::File,
    m: &fs::Metadata,
) -> Option<(Vec<u8>, [u8; 32])> {
    let raw = read_bytes_bounded(f, m.len(), MAX_FILE_BYTES)
        .ok()
        .filter(|b| b.len() as u64 <= MAX_FILE_BYTES)?;
    let sha = sha256_bytes(&raw);
    cache_stat(
        path,
        stat_stamp(m).filter(|b| f.metadata().ok().as_ref().and_then(stat_stamp) == Some(*b)),
        sha,
    );
    Some((raw, sha))
}
fn stat_cached(path: &Path, meta: &fs::Metadata) -> Option<[u8; 32]> {
    let cur = stat_stamp(meta)?;
    lock(STAT_CACHE.get_or_init(Default::default))
        .get(path)
        .filter(|&&(st, _)| st == cur)
        .map(|&(_, s)| s)
}
pub(crate) fn cached_file_sha256(path: &Path, meta: &fs::Metadata) -> Option<[u8; 32]> {
    if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    stat_cached(path, meta).or_else(|| {
        let (mut f, m) = open_regular(path)
            .ok()
            .filter(|(_, m)| m.len() <= MAX_FILE_BYTES)?;
        Some(read_small_from_open(path, &mut f, &m)?.1)
    })
}
pub(crate) fn file_matches_stamp(path: &Path, stamp: [u8; 32]) -> bool {
    fs::metadata(path)
        .ok()
        .and_then(|m| cached_file_sha256(path, &m))
        == Some(stamp)
}
fn snap_matches_disk(snap: &ReadSnapshot) -> bool {
    if let Some(exp) = snap.fd_stamp {
        let Ok(m) = fs::metadata(&snap.path) else {
            return false;
        };
        if raw_fd_stamp(&m) != Some(exp) {
            return false;
        }
        if snap.from_mutation || stat_stamp(&m) == Some(exp) {
            return true;
        }
    }
    file_matches_stamp(&snap.path, snap.stamp)
}
pub(crate) fn parse_read_span(output: &str) -> Option<(usize, usize, bool, bool)> {
    if output == "(empty file)" {
        return Some((1, 0, true, false));
    }
    let (mut first, mut last, mut capped, mut more) = (None, None, false, false);
    for l in output.lines() {
        if let Some(n) = l.split_once(' ').and_then(|(n, _)| n.parse().ok()) {
            first.get_or_insert(n);
            last = Some(n);
        } else if l.starts_with("… output limit reached at line ") {
            capped = true;
        } else if l.starts_with("… ") && l.contains(" more lines (") {
            more = true;
        }
    }
    Some((first?, last?, !capped && !more, capped))
}
pub(crate) type StampedReadHit = (Vec<(PathBuf, [u8; 32])>, Out);
fn make_mutation_snapshot(
    path: PathBuf,
    text: String,
    from_write: bool,
    prev: Option<[u8; 32]>,
) -> Option<ReadSnapshot> {
    let fb = text.len();
    if fb as u64 > MAX_FILE_BYTES || memchr(0, text.as_bytes()).is_some() {
        return None;
    }
    let stamp = sha256_bytes(text.as_bytes());
    let fd_stamp = fs::metadata(&path).ok().as_ref().and_then(raw_fd_stamp);
    let (lines, total_lines) = CachedLines::from_owned(text, true);
    Some(ReadSnapshot {
        path,
        stamp,
        fd_stamp,
        from_mutation: true,
        lines,
        total_lines,
        file_bytes: fb,
        reached_eof: true,
        from_write,
        prev_stamp: prev,
        ..Default::default()
    })
}
fn shift_shown_after_edit(
    old: &CachedLines,
    shown: &[Span],
    eof: bool,
    new: &CachedLines,
) -> Option<(Spans, bool)> {
    let n = new.len();
    if n == 0 {
        return Some((Vec::new(), true));
    }
    if eof && !old.is_empty() && covering_interval(shown, 1, old.len()).is_some() {
        return Some((vec![(1, n)], true));
    }
    let (orefs, nrefs, dl) = (old.str_refs(), new.str_refs(), Instant::now() + DIFF_BUDGET);
    let diff = TextDiff::configure()
        .deadline(dl)
        .diff_slices(&orefs, &nrefs);
    if Instant::now() > dl {
        return None;
    }
    let mut out = Vec::new();
    for op in diff.ops() {
        let (or, nr) = (op.old_range(), op.new_range());
        if op.tag() == DiffTag::Equal {
            for &(a, b) in shown {
                let (lo, hi) = (a.saturating_sub(1).max(or.start), b.min(or.end));
                if lo < hi {
                    merge_interval(
                        &mut out,
                        nr.start + (lo - or.start) + 1,
                        nr.start + (hi - or.start),
                    );
                }
            }
        } else if !nr.is_empty()
            && shown.iter().any(|&(a, b)| {
                let s0 = a.saturating_sub(1);
                if or.is_empty() {
                    s0 < or.start && or.start < b
                } else {
                    s0 < or.end && b > or.start
                }
            })
        {
            merge_interval(&mut out, nr.start + 1, nr.end);
        }
    }
    Some((out.clone(), eof && intervals_contain(&out, n)))
}
fn read_small_utf8_text(path: &Path) -> Option<(String, [u8; 32])> {
    let (mut f, m) = open_regular(path)
        .ok()
        .filter(|(_, m)| m.len() <= MAX_FILE_BYTES)?;
    let (raw, sha) = read_small_from_open(path, &mut f, &m)?;
    memchr(0, &raw)
        .is_none()
        .then(|| String::from_utf8(raw).ok().map(|t| (t, sha)))
        .flatten()
}
fn parse_pos_prefix(s: &str) -> Option<(usize, &str)> {
    let d = s.bytes().take_while(u8::is_ascii_digit).count();
    Some((s[..d].parse::<usize>().ok().filter(|&n| n >= 1)?, &s[d..]))
}
fn parse_colon_frame(tok: &str) -> Option<(&str, usize)> {
    let t = tok.trim_matches(|c: char| "()[]'\"`,;<>:".contains(c));
    if t.len() < 3 || t.contains("://") {
        return None;
    }
    for (i, _) in t.match_indices(':') {
        let (p, rest) = (&t[..i], &t[i + 1..]);
        let win = cfg!(windows)
            && p.as_bytes().get(1) == Some(&b':')
            && p.as_bytes()[0].is_ascii_alphabetic()
            && !p[2..].contains(':');
        if p.is_empty()
            || p.starts_with('-')
            || p.bytes().all(|b| b.is_ascii_digit())
            || (p.contains(':') && !win)
        {
            continue;
        }
        let Some((ln, tail)) = parse_pos_prefix(rest) else {
            continue;
        };
        let ok = tail.is_empty()
            || tail.strip_prefix(':').is_some_and(|c| {
                let cd = c.bytes().take_while(u8::is_ascii_digit).count();
                cd > 0 && matches!(c.as_bytes().get(cd), None | Some(b':'))
            });
        if ok {
            return Some((p, ln));
        }
    }
    None
}
fn any_pfx(s: &str, ps: &str) -> bool {
    ps.split('|').any(|p| s.starts_with(p))
}
fn any_sfx(s: &str, ss: &str) -> bool {
    ss.split('|').any(|p| s.ends_with(p))
}
fn path_priority(rel: &str) -> u8 {
    let is_t = rel
        .rsplit('/')
        .next()
        .is_some_and(|f| f.starts_with("test_"))
        || has_sub(rel, "tests/|test/|/tests/|/test/|.test.|.spec.")
        || any_sfx(rel, "_test.go|_test.rs|_test.py");
    if is_t {
        2
    } else if any_pfx(rel, "src/|crates/|lib/|pkg/|app/") || rel.contains("/src/") {
        0
    } else {
        1
    }
}
#[derive(Default)]
struct FailureParsed {
    frames: Vec<(String, usize, String, Option<String>)>,
    go_fails: Vec<(String, Option<String>)>,
    pkg_dirs: Vec<String>,
}
fn parse_failure_frames(text: &str, out: &mut FailureParsed) {
    fn paren(tok: &str) -> Option<(&str, usize)> {
        let (p, r) = tok.trim_matches(|c: char| "[]'\"`,;<>:".contains(c)).split_once('(')?;
        let (ls, cs) = r.split_once(')')?.0.split_once(',')?;
        let ok = !p.is_empty() && !p.starts_with('-') && !p.contains("://") && !cs.is_empty() && cs.bytes().all(|b| b.is_ascii_digit());
        ok.then(|| ls.parse().ok().filter(|&n| n >= 1).map(|n| (p, n))).flatten()
    }
    let (mut py, mut rs_err, mut cur_pkg, mut go_mark) = (Vec::new(), None, None::<String>, out.frames.len());
    let push_pkg = |out: &mut FailureParsed, cur: &mut Option<String>, raw: &str, keep: bool| {
        let p = raw.trim().trim_matches(['\'', '"', '`']).trim_end_matches('/');
        if p.is_empty() {
            return;
        }
        if out.pkg_dirs.len() < 16 && !out.pkg_dirs.iter().any(|x| x == p) {
            out.pkg_dirs.push(p.into());
        }
        *cur = keep.then(|| p.into());
    };
    for t in text.lines().map(str::trim).filter(|t| !t.is_empty()) {
        if let Some((_, a)) = t.split_once("Entering directory ") {
            let d = a.trim().trim_start_matches(['\'', '`', '"']).split(['\'', '"']).next().unwrap_or("");
            push_pkg(out, &mut cur_pkg, d, true);
        } else if t.contains("Leaving directory ") {
            cur_pkg = None;
        } else if let Some(pkg) = t.strip_prefix("FAIL\t").and_then(|r| r.split_whitespace().next()) {
            push_pkg(out, &mut cur_pkg, pkg, false);
            out.go_fails.iter_mut().for_each(|(_, ph)| { ph.get_or_insert_with(|| pkg.into()); });
            out.frames[go_mark..].iter_mut().for_each(|f| { f.3.get_or_insert_with(|| pkg.into()); });
            go_mark = out.frames.len();
        } else if let Some(tok) = t.strip_prefix("# ").filter(|r| r.split_whitespace().count() <= 2)
            .and_then(|r| r.split_whitespace().next())
            .filter(|tok| tok.contains('/') && !tok.contains("://") && !tok.contains(':'))
        {
            push_pkg(out, &mut cur_pkg, tok, true);
        } else if let Some(tok) = t.strip_prefix("FAIL ").and_then(|r| r.split_whitespace().next())
            .filter(|tok| tok.contains('/') && !tok.contains("://") && !tok.starts_with('-') && parse_colon_frame(tok).is_none())
        {
            let d = Path::new(tok).parent().and_then(Path::to_str).filter(|s| !s.is_empty()).unwrap_or(tok);
            push_pkg(out, &mut cur_pkg, d, true);
        } else {
            if any_pfx(t, "error[|error:") {
                rs_err = Some(truncate(t, 120));
            }
            if let Some((p, ln)) = t.strip_prefix("--> ").and_then(|r| parse_colon_frame(r.split_whitespace().next()?)) {
                out.frames.push((p.into(), ln, rs_err.take().unwrap_or_default(), cur_pkg.clone()));
            } else if let Some((p, r)) = t.split_once("File \"").and_then(|(_, a)| a.split_once("\", line ")) {
                if let Some((ln, _)) = parse_pos_prefix(r) {
                    py.push((p.into(), ln, String::new(), cur_pkg.clone()));
                }
            } else if let Some((fp, r)) = t.strip_prefix("FAILED ").and_then(|s| s.split_once("::")) {
                let tn = r.split_whitespace().next().unwrap_or("").rsplit("::").next().unwrap_or("");
                if !fp.is_empty() && !tn.is_empty() {
                    out.frames.push((fp.into(), 0, tn.into(), cur_pkg.clone()));
                }
            } else if let Some(tn) = t.strip_prefix("--- FAIL:").and_then(|r| r.split_whitespace().next()) {
                out.go_fails.push((tn.into(), cur_pkg.clone()));
            } else if let Some((p, ln)) = t.split_whitespace().find_map(paren) {
                let m = t.split_once("):").map_or("", |(_, m)| m.trim());
                out.frames.push((p.into(), ln, truncate(m, 120), cur_pkg.clone()));
            } else if let Some((w, p, ln)) = t.split_whitespace().find_map(|w| parse_colon_frame(w).map(|(p, l)| (w, p, l))) {
                let m = t.split_once(w).map_or("", |(_, m)| m.trim().trim_start_matches(':').trim());
                out.frames.push((p.into(), ln, truncate(m, 120), cur_pkg.clone()));
            }
        }
    }
    if !py.is_empty() {
        py.reverse();
        out.frames.splice(0..0, py);
    }
}
fn resolve_pkg_dir(rc: &Path, hint: &str) -> Option<PathBuf> {
    let h = hint
        .trim()
        .trim_matches(['\'', '"', '`'])
        .trim_end_matches('/');
    if h.is_empty() {
        return None;
    }
    if Path::new(h).is_absolute() {
        return Path::new(h)
            .canonicalize()
            .ok()
            .filter(|c| c.starts_with(rc) && c.is_dir());
    }
    let mut cur = h.strip_prefix("./").unwrap_or(h);
    loop {
        let cand = rc.join(cur);
        if !cur.is_empty() && cand.is_dir() {
            if let Some(c) = cand.canonicalize().ok().filter(|c| c.starts_with(rc)) {
                return Some(c);
            }
        }
        cur = cur.split_once('/')?.1;
    }
}
fn is_skip_scan_dir(name: &[u8]) -> bool {
    matches!(
        name,
        b".git"
            | b"node_modules"
            | b"target"
            | b"dist"
            | b"build"
            | b"__pycache__"
            | b".venv"
            | b"venv"
            | b".next"
            | b".cache"
            | b".openmax"
            | b"vendor"
    )
}
#[cfg(unix)]
fn stat_ft(
    dfd: libc::c_int,
    c_ptr: *const libc::c_char,
    flags: libc::c_int,
) -> Option<libc::mode_t> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    (unsafe { libc::fstatat(dfd, c_ptr, st.as_mut_ptr(), flags) } == 0)
        .then(|| unsafe { st.assume_init().st_mode } & libc::S_IFMT)
}
fn walk_bfs_bounded(
    rc: &Path,
    budget: Duration,
    max_depth: usize,
    skip_ent: impl Fn(&[u8]) -> bool,
    allow_p: impl Fn(&Path, bool) -> bool,
    mut on_file: impl FnMut(&Path, &dyn Fn() -> Option<fs::File>) -> bool,
) {
    let (dl, mut stop) = (Instant::now() + budget, false);
    let mut q = std::collections::VecDeque::from([(rc.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = q.pop_front() {
        if stop || Instant::now() >= dl {
            break;
        }
        #[cfg(unix)]
        let _ = visit_dir_raw(&dir, |dfd, nb, np, dt| {
            if nb == b"." || nb == b".." || is_skip_scan_dir(nb) || skip_ent(nb) {
                return true;
            }
            let is_dir = match dt {
                libc::DT_DIR => true,
                libc::DT_REG => false,
                libc::DT_UNKNOWN => match stat_ft(dfd, np, libc::AT_SYMLINK_NOFOLLOW) {
                    Some(libc::S_IFDIR) => true,
                    Some(libc::S_IFREG) => false,
                    _ => return true,
                },
                _ => return true,
            };
            let full = dir.join(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(nb));
            if !allow_p(&full, is_dir) {
                return true;
            }
            if is_dir {
                if depth < max_depth {
                    q.push_back((full, depth + 1));
                }
                return true;
            }
            let open = || {
                let fd = unsafe {
                    libc::openat(
                        dfd,
                        np,
                        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    )
                };
                if fd < 0 {
                    return None;
                }
                let f = unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
                f.metadata().is_ok_and(|m| m.is_file()).then_some(f)
            };
            stop = !on_file(&full, &open);
            !stop
        });
        #[cfg(not(unix))]
        for ent in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = ent.file_name();
            if is_skip_scan_dir(name.as_encoded_bytes()) || skip_ent(name.as_encoded_bytes()) {
                continue;
            }
            let (full, Ok(ft)) = (ent.path(), ent.file_type()) else {
                continue;
            };
            let is_dir = ft.is_dir();
            if (!is_dir && !ft.is_file()) || !allow_p(&full, is_dir) {
                continue;
            }
            if is_dir {
                if depth < max_depth {
                    q.push_back((full, depth + 1));
                }
            } else if !on_file(&full, &|| fs::File::open(&full).ok()) {
                stop = true;
                break;
            }
        }
    }
}
fn bounded_workspace_files(rc: &Path, budget: Duration, max_files: usize) -> Vec<String> {
    let (dl, mut out) = (Instant::now() + budget, Vec::new());
    walk_bfs_bounded(
        rc,
        budget,
        10,
        |_| false,
        |_, _| true,
        |full, _| {
            if out.len() >= max_files || (out.len() & 31 == 0 && Instant::now() >= dl) {
                return false;
            }
            out.push(rel_display(rc, full));
            true
        },
    );
    out
}
type FreshMap = HashMap<PathBuf, ([u8; 32], usize, Spans)>;
pub(crate) fn extract_spill_log_path(text: &str) -> Option<&str> {
    text.split("bounded output log saved to ")
        .nth(1)?
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
fn read_spill_capped(file: fs::File) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    file.take(512 * 1024).read_to_end(&mut buf).ok()?;
    (!buf.is_empty()).then_some(buf)
}
fn build_failure_context(
    sources: Vec<(String, Option<PathBuf>)>,
    (root, rc, sdir): (PathBuf, PathBuf, PathBuf),
    perms: Option<TurnPermissions>,
    fresh: FreshMap,
    cap: usize,
    cancel: Tok,
) -> (String, Vec<ReadSnapshot>) {
    let allow = |p: &str| {
        perms.as_ref().is_none_or(|pm| {
            matches!(
                evaluate_permissions(pm, "read_file", &json!({"path": p})),
                PermissionDecision::Allow | PermissionDecision::Default
            )
        })
    };
    let sdir = sdir.canonicalize().ok();
    let (mut parsed, mut spilled) = (FailureParsed::default(), false);
    for (txt, spill) in sources {
        parse_failure_frames(&txt, &mut parsed);
        if let Some(b) = spill
            .filter(|sp| sdir.is_some() && fs::symlink_metadata(sp).is_ok_and(|m| m.file_type().is_file()))
            .and_then(|sp| sp.canonicalize().ok())
            .filter(|c| c.parent() == sdir.as_deref())
            .and_then(|c| read_spill_capped(open_regular(&c).ok()?.0))
        {
            spilled = true;
            parse_failure_frames(&strip_ansi(&String::from_utf8_lossy(&b)), &mut parsed);
        }
    }
    let resolved_pkgs: Vec<_> = parsed.pkg_dirs.iter().filter_map(|h| resolve_pkg_dir(&rc, h)).collect();
    let mut ws_idx: Option<Vec<String>> = None;
    fn get_ws<'a>(rc: &Path, ws: &'a mut Option<Vec<String>>) -> &'a [String] {
        ws.get_or_insert_with(|| bounded_workspace_files(rc, Duration::from_micros(1_500), 2_000))
    }
    type Loaded = Option<([u8; 32], usize, CachedLines)>;
    let mut fcache: HashMap<PathBuf, Loaded> = HashMap::new();
    let load_file = |fc: &mut HashMap<PathBuf, Loaded>, c: &PathBuf| -> Option<usize> {
        fc.entry(c.clone())
            .or_insert_with(|| {
                let (text, stamp) = read_small_utf8_text(c).filter(|(t, _)| !t.is_empty())?;
                let fb = text.len();
                let (ls, tot) = CachedLines::from_owned(text, false);
                (!ls.is_empty() && tot > 0).then_some((stamp, fb, ls))
            })
            .as_ref()
            .map(|(_, _, ls)| ls.len())
    };
    let try_p = |base: &Path, rel: &str| {
        resolve_with_canon(base, &rc, rel).ok().filter(|c| c != &rc && c.is_file())
    };
    let resolve_cand = |raw: &str, pkg: Option<&Path>, ws: &mut Option<Vec<String>>| -> Option<PathBuf> {
        let ppar = pkg.and_then(Path::parent).filter(|p| p.starts_with(&rc));
        let found = [Some(root.as_path()), pkg, ppar]
            .into_iter()
            .flatten()
            .chain(resolved_pkgs.iter().map(PathBuf::as_path))
            .find_map(|b| try_p(b, raw));
        let jr = found.as_deref().map_or_else(|| raw.to_string(), |c| rel_display(&rc, c));
        if let Some((stem, _)) = jr.strip_prefix("./").unwrap_or(&jr).rsplit_once('.').filter(|&(_, e)| has_tok("js|mjs|cjs", e)) {
            if let Some(base) = ["dist/", "build/", "lib/"].into_iter().find_map(|p| {
                stem.strip_prefix(p)
                    .map(|r| format!("src/{r}"))
                    .or_else(|| stem.split_once(&format!("/{p}")).map(|(a, b)| format!("{a}/src/{b}")))
            }) {
                for r in [format!("{base}.ts"), format!("{base}.tsx")] {
                    if let Some(ts) = try_p(&root, &r).or_else(|| pkg.and_then(|d| try_p(d, &r))) {
                        return Some(ts);
                    }
                }
            }
        }
        if found.is_some() {
            return found;
        }
        let clean = raw.trim().strip_prefix("./").unwrap_or(raw.trim());
        if clean.is_empty() || Path::new(clean).is_absolute() {
            return None;
        }
        let sfx = format!("/{clean}");
        let mut hits: Vec<_> = get_ws(&rc, ws).iter().filter(|r| r.as_str() == clean || r.ends_with(&sfx)).collect();
        if hits.len() > 1 {
            if let Some(pr) = pkg.and_then(|p| p.strip_prefix(&rc).ok()).and_then(Path::to_str).filter(|s| !s.is_empty()) {
                let pfx = format!("{pr}/");
                let narrow: Vec<_> = hits.iter().copied().filter(|r| r.starts_with(&pfx)).collect();
                if narrow.len() == 1 {
                    hits = narrow;
                }
            }
        }
        (hits.len() == 1).then(|| try_p(&root, hits[0])).flatten()
    };
    let (mut by_path, mut files, mut seen) = (HashMap::new(), Vec::<(PathBuf, String, Vec<(usize, String)>)>::new(), HashSet::new());
    let mut record = |c: PathBuf, rel: String, ln: usize, msg: String| -> usize {
        let fi = *by_path.entry(c.clone()).or_insert_with(|| {
            files.push((c, rel, Vec::new()));
            files.len() - 1
        });
        if seen.insert((fi, ln)) {
            files[fi].2.push((ln, msg));
        } else if !msg.is_empty() {
            if let Some(e) = files[fi].2.iter_mut().find(|(l, m)| *l == ln && m.is_empty()) {
                e.1 = msg;
            }
        }
        seen.len()
    };
    let mut n_seen = 0usize;
    for (raw, mut line, mut msg, pkg_hint) in parsed.frames {
        if cancel.is_cancelled() || n_seen >= 128 || !allow(&raw) {
            continue;
        }
        let pkg = pkg_hint.as_deref().and_then(|h| resolve_pkg_dir(&rc, h));
        let Some(c) = resolve_cand(&raw, pkg.as_deref(), &mut ws_idx) else {
            continue;
        };
        let rel = rel_display(&rc, &c);
        if c == rc || !allow(&rel) {
            continue;
        }
        let Some(n_lines) = load_file(&mut fcache, &c) else {
            continue;
        };
        if line == 0 {
            let ls = &fcache[&c].as_ref().unwrap().2;
            let pat = format!("def {}", msg.split('[').next().unwrap_or(&msg));
            line = (0..ls.len()).find(|&i| pat.len() > 4 && ls.get(i).contains(&pat)).map_or(1, |i| i + 1);
            msg = format!("FAILED {rel}::{msg}");
        }
        if n_lines >= line {
            n_seen = record(c, rel, line, msg);
        }
    }
    let mut inlined_go = HashSet::new();
    for (tn, pkg_hint) in parsed.go_fails.iter().take(4) {
        if cancel.is_cancelled() || n_seen >= 128 {
            break;
        }
        let base = tn.split('/').next().unwrap_or(tn);
        if base.is_empty() {
            continue;
        }
        let pat = format!("func {base}(");
        let mut sdirs: Vec<_> = pkg_hint.as_deref().and_then(|h| resolve_pkg_dir(&rc, h)).into_iter().collect();
        for pd in &resolved_pkgs {
            if !sdirs.contains(pd) {
                sdirs.push(pd.clone());
            }
        }
        if sdirs.is_empty() {
            sdirs.push(rc.clone());
        }
        let mut cands = Vec::new();
        for p in sdirs.iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).map(|e| e.path()) {
            if p.file_name().and_then(OsStr::to_str).is_some_and(|n| n.ends_with("_test.go")) && p.is_file() {
                if let Some(c) = p.canonicalize().ok().filter(|c| c.starts_with(&rc) && !cands.contains(c)) {
                    cands.push(c);
                }
            }
        }
        if cands.is_empty() {
            for c in get_ws(&rc, &mut ws_idx).iter().filter(|r| r.ends_with("_test.go")).filter_map(|r| try_p(&root, r)) {
                if !cands.contains(&c) {
                    cands.push(c);
                }
            }
        }
        for cand in cands {
            let rel = rel_display(&rc, &cand);
            if !allow(&rel) || load_file(&mut fcache, &cand).is_none() {
                continue;
            }
            let ls = &fcache[&cand].as_ref().unwrap().2;
            if let Some(ln) = (0..ls.len()).find(|&i| ls.get(i).contains(&pat)).map(|i| i + 1) {
                n_seen = record(cand, rel, ln, format!("FAIL {tn}"));
                inlined_go.insert(tn.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return (String::new(), Vec::new());
    }
    files.sort_by_key(|(_, rel, _)| path_priority(rel));
    if let Some(i) = files.iter().position(|(_, r, _)| path_priority(r) == 2).filter(|&i| i >= BASH_ERR_CTX_MAX_FILES) {
        let t = files.remove(i);
        files.insert(BASH_ERR_CTX_MAX_FILES - 1, t);
    }
    let (mut ctx, mut emitted, mut snaps) = (String::new(), Vec::new(), Vec::new());
    let (mut shown_f, mut n_shown) = (vec![false; files.len()], 0);
    for pass in 0..2 {
        for (fi, (p, rel, es)) in files.iter().enumerate() {
            if cancel.is_cancelled() || ctx.len() >= cap || (pass == 0 && n_shown >= BASH_ERR_CTX_MAX_FILES) {
                break;
            }
            let Some((st, fb, ls)) = (pass == 0 || shown_f[fi]).then(|| fcache.get(p)?.as_ref()).flatten() else {
                continue;
            };
            let slice = if pass == 0 { &es[..es.len().min(1)] } else { &es[1.min(es.len())..] };
            for &(ln, _) in slice {
                if cancel.is_cancelled() || ctx.len() >= cap {
                    break;
                }
                let (s0, end) = (ln.saturating_sub(BASH_ERR_CTX_RADIUS).max(1), ln.saturating_add(BASH_ERR_CTX_RADIUS).min(ls.len()));
                if emitted.iter().any(|&(q, a, b)| q == fi && a <= ln && ln <= b)
                    || fresh.get(p).is_some_and(|(sha, tot, sp)| sha == st && *tot >= ln && covering_interval(sp, s0, end.min(*tot)).is_some())
                {
                    continue;
                }
                let hdr = format!("\n[error context: {rel}:{ln}]\n");
                let rem = cap.saturating_sub(ctx.len() + hdr.len());
                for from in [s0, ln] {
                    let (blk, sp, _) = emit_in_memory_ranges(ls, &[(from, end)], rem, BASH_ERR_CTX_RADIUS * 2 + 1, false);
                    let Some(&(a, hi)) = sp.first().filter(|&&(_, hi)| hi >= ln) else {
                        continue;
                    };
                    ctx.push_str(&hdr);
                    ctx.push_str(&blk);
                    emitted.push((fi, a, hi));
                    if !std::mem::replace(&mut shown_f[fi], true) {
                        n_shown += 1;
                    }
                    snaps.push(ReadSnapshot::ranged((p.clone(), *st), ls.clone().into_cached(), vec![(a, hi)], (ls.len(), *fb, false)));
                    break;
                }
            }
        }
    }
    let mut out = String::new();
    if (n_seen >= 2 || files.len() >= 2 || spilled) && (!ctx.is_empty() || spilled || files.len() >= 2) {
        let _ = writeln!(out, "\n[failure summary: {n_seen} distinct errors across {} files]", files.len());
        let rows = files
            .iter()
            .flat_map(|(_, r, es)| {
                es.iter().map(move |(l, m)| {
                    if m.is_empty() { format!("- {r}:{l}\n") } else { format!("- {r}:{l}: {m}\n") }
                })
            })
            .chain(parsed.go_fails.into_iter().filter(|(g, _)| !inlined_go.contains(g)).take(4).map(|(g, _)| format!("- FAIL {g}\n")));
        for row in rows {
            if out.len() + row.len() > BASH_ERR_SUMMARY_MAX_BYTES {
                break;
            }
            out.push_str(&row);
        }
    }
    out.push_str(&ctx);
    (out, snaps)
}
impl ReadCache {
    #[cfg(test)]
    pub(crate) fn new(root: &Path) -> Self {
        Self::with_caps(root, OutputCaps::default())
    }
    pub(crate) fn with_caps(root: &Path, caps: OutputCaps) -> Self {
        let (outline_lines, outline_bytes) = caps.outline_limits(caps.read_bytes());
        Self {
            root: root.to_path_buf(),
            root_canon: crate::state::canonical_root(root),
            default_read_lines: caps.default_read_lines(),
            outline_lines,
            outline_bytes,
            outline_head_lines: caps.outline_head_lines(),
            seq: 0,
            round: 0,
            entries: HashMap::new(),
        }
    }
    pub(crate) fn next_round(&mut self) {
        self.round = self.round.saturating_add(1);
    }
    fn bump_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
    fn touch_stub(&mut self, canon: &Path) {
        let (seq, round) = (self.bump_seq(), self.round);
        if let Some(e) = self.entries.get_mut(canon) {
            e.last_access_seq = seq;
            if e.last_shown_round < round {
                e.last_stubbed_round = Some(round);
            }
        }
    }
    fn stub_bypassed(&self, e: &CachedFile) -> bool {
        self.round.saturating_sub(e.last_shown_round) >= READ_CACHE_STALE_ROUNDS
            || e.last_stubbed_round
                .is_some_and(|r| r < self.round && self.round - r <= 2)
    }
    fn stub_msg(&self, canon: &Path, range: &str) -> String {
        format!(
            "{UNCHANGED_READ_PREFIX}{} ({range}) is already in context above; edit directly or pass a different offset/limit]",
            rel_display(&self.root_canon, canon)
        )
    }
    fn batch_stub(&self, canon: &Path) -> String {
        format!(
            "{UNCHANGED_READ_PREFIX}{}]",
            rel_display(&self.root_canon, canon)
        )
    }
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
    #[cfg(test)]
    pub(crate) fn mark_epoch_archived(&mut self) {
        self.mark_epoch_archived_keeping(&HashSet::new());
    }
    pub(crate) fn mark_epoch_archived_keeping(&mut self, keep: &HashSet<PathBuf>) {
        for (p, e) in &mut self.entries {
            e.post_edit_bases.clear();
            e.seen_requests.clear();
            if keep.contains(p) {
                continue;
            }
            (e.in_context, e.from_edit, e.reached_eof) = (false, false, false);
            (
                e.last_shown_round,
                e.last_stubbed_round,
                e.outlined_head_end,
            ) = (0, None, 0);
            e.shown_line_intervals.clear();
            e.byte_capped_starts.clear();
        }
    }
    pub(crate) fn outline_snapshot(&self) -> ReadOutlineSnapshot {
        let mut rows: Vec<_> = self
            .entries
            .iter()
            .map(|(p, e)| {
                let spans = e.outline_spans.clone().unwrap_or_else(|| {
                    if e.lines.is_empty() {
                        Vec::new()
                    } else {
                        scan_structural_symbols(&e.lines.str_refs())
                    }
                });
                OutlineRow {
                    rel: rel_display(&self.root_canon, p),
                    path: p.clone(),
                    sha: e.sha256,
                    lines: e.total_lines,
                    spans,
                    edited: e.edited,
                    seq: e.last_access_seq,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            (b.edited, b.seq)
                .cmp(&(a.edited, a.seq))
                .then_with(|| a.rel.cmp(&b.rel))
        });
        ReadOutlineSnapshot { rows }
    }
    #[cfg(test)]
    pub(crate) fn outlines_summary(&self, max_bytes: usize) -> String {
        self.outline_snapshot().summarize(max_bytes)
    }
    #[cfg(test)]
    pub(crate) fn debug_all_archived_clean(&self) -> bool {
        self.entries
            .values()
            .all(|e| e.post_edit_bases.is_empty() && e.seen_requests.is_empty())
    }
    #[cfg(test)]
    pub(crate) fn debug_entry_in_context(&self, path: &Path) -> bool {
        self.entries
            .get(&canon_or(path))
            .is_some_and(|e| e.in_context)
    }
    fn resolve_read(&self, rel: &str) -> Res<PathBuf> {
        resolve_scoped_path_with_canon((&self.root, &self.root_canon), rel, (false, true, false))
            .map(|(_, p)| p)
    }
    fn apply_mutation_snapshot(&mut self, snap: ReadSnapshot) {
        let (seq, round, canon) = (self.bump_seq(), self.round, canon_or(&snap.path));
        let e = self.entries.entry(canon.clone()).or_default();
        let shown_round = if snap.from_write {
            round
        } else {
            e.last_shown_round
        };
        let (bases, shifted) = if snap.from_write {
            let iv = if snap.total_lines > 0 {
                vec![(1, snap.total_lines)]
            } else {
                Vec::new()
            };
            (Vec::new(), Some((iv, true)))
        } else {
            let mut b = std::mem::take(&mut e.post_edit_bases);
            let old_l = std::mem::take(&mut e.lines);
            let old_s = std::mem::take(&mut e.shown_line_intervals);
            let ok = e.in_context
                && snap.prev_stamp.is_some_and(|p| e.sha256 == Some(p))
                && (!old_l.is_empty() || e.total_lines == 0)
                && (snap.total_lines == 0 || !snap.lines.is_empty());
            let res = ok
                .then(|| shift_shown_after_edit(&old_l, &old_s, e.reached_eof, &snap.lines))
                .flatten();
            push_post_edit_base(&mut b, old_l, old_s);
            (b, res)
        };
        *e = CachedFile::default();
        (e.edited, e.last_access_seq, e.last_shown_round) = (true, seq, shown_round);
        (e.total_lines, e.post_edit_bases) = (snap.total_lines, bases);
        if let Some((shown, eof)) = shifted {
            (e.sha256, e.in_context, e.from_edit) = (Some(snap.stamp), true, !snap.from_write);
            (e.reached_eof, e.shown_line_intervals) = (eof, shown);
            e.set_lines(snap.lines);
            e.update_has_outline(
                false,
                (snap.total_lines, snap.file_bytes),
                (
                    self.outline_lines,
                    self.outline_bytes,
                    self.outline_head_lines,
                ),
            );
        } else {
            e.outline_spans = Some(scan_structural_symbols(&snap.lines.str_refs()));
        }
        self.enforce_memory_cap(&canon);
    }
    fn enforce_memory_cap(&mut self, keep_path: &Path) {
        let mut total: usize = self.entries.values().map(CachedFile::text_bytes).sum();
        if total <= MAX_READ_CACHE_TEXT_BYTES {
            return;
        }
        for (p, e) in &mut self.entries {
            if p != keep_path && total > MAX_READ_CACHE_TEXT_BYTES {
                total = total.saturating_sub(e.text_bytes());
                (e.lines, e.post_edit_bases) = (CachedLines::default(), Vec::new());
            }
        }
        if total > MAX_READ_CACHE_TEXT_BYTES {
            if let Some(e) = self.entries.get_mut(keep_path) {
                let b = e.text_bytes();
                e.post_edit_bases.clear();
                if total.saturating_sub(b - e.text_bytes()) > MAX_READ_CACHE_TEXT_BYTES {
                    e.lines = CachedLines::default();
                }
            }
        }
    }
    fn lookup_single_stamped(&self, args: &Value) -> Option<(PathBuf, [u8; 32], Out)> {
        let canon = self.resolve_read(file_path_arg(args)?).ok()?;
        let e = self.entries.get(&canon)?;
        if !e.in_context || self.stub_bypassed(e) {
            return None;
        }
        let expected = e.sha256?;
        let (off_a, lim_a) = (arg_u64(args, "offset"), arg_pos(args, "limit"));
        let (ll_a, sym_q) = (arg_pos(args, "last_lines"), str_nonempty(&args["symbol"]));
        let unranged = args["ranges"].is_null()
            && sym_q.is_none()
            && ll_a.is_none()
            && off_a.is_none()
            && lim_a.is_none();
        if e.from_edit {
            return None;
        }
        let range = if unranged {
            if is_lock_or_minified(&canon) {
                e.covered_range(
                    1,
                    LOCKFILE_PREVIEW_LINES.min(e.total_lines),
                    LOCKFILE_PREVIEW_LINES,
                )?
            } else {
                e.covered_unranged(self.default_read_lines, self.outline_lines)?
            }
        } else if !args["ranges"].is_null() {
            let rs = parse_read_ranges(args).ok()??;
            if e.ranges_are_narrow(&rs) {
                return None;
            }
            e.covered_ranges(&rs).or_else(|| {
                normalize_read_ranges(&rs, e.total_lines)
                    .is_empty()
                    .then(|| e.eof_tail_label(EOF_CLAMP_TAIL_LINES))
                    .flatten()
            })?
        } else if let Some(q) = sym_q {
            if e.lines.is_empty() {
                return None;
            }
            let refs = e.lines.str_refs();
            let owned;
            let syms = match e.outline_spans.as_deref() {
                Some(s) => s,
                None => {
                    owned = scan_structural_symbols(&refs);
                    &owned
                }
            };
            let SymbolResolve::Unique(rs) = resolve_symbol_in_lines(&refs, syms, q) else {
                return None;
            };
            if e.ranges_are_narrow(&rs) {
                return None;
            }
            e.covered_ranges(&rs)?
        } else if let Some(ll) = ll_a {
            let lim = ll.min(MAX_READ_LINES as u64) as usize;
            let s = eof_clamp_tail_start(e.total_lines, lim);
            if !e.reached_eof || e.slice_is_narrow(s, e.total_lines, lim) {
                return None;
            }
            if e.total_lines == 0 {
                "empty".into()
            } else {
                e.covered_range(s, e.total_lines, lim)?
            }
        } else {
            let off = off_a.unwrap_or(1).max(1) as usize;
            let lim = read_line_limit(args, self.default_read_lines);
            let req_end = off.saturating_add(lim) - 1;
            if e.slice_is_narrow(off, req_end, lim) {
                return None;
            }
            let tail = lim_a.map_or(EOF_CLAMP_TAIL_LINES, |_| lim);
            e.covered_range(off, req_end, lim).or_else(|| {
                (off > e.total_lines)
                    .then(|| e.eof_tail_label(tail))
                    .flatten()
            })?
        };
        if !file_matches_stamp(&canon, expected) {
            return None;
        }
        Some((
            canon.clone(),
            expected,
            Out::ok(self.stub_msg(&canon, &range)),
        ))
    }
    #[cfg(test)]
    pub(crate) fn lookup_stamped(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<(PathBuf, [u8; 32], Out)> {
        let es = (name == "read_file")
            .then(|| single_or_batch_entries(args))
            .flatten()?;
        (es.len() == 1)
            .then(|| self.lookup_single_stamped(&es[0]))
            .flatten()
    }
    pub(crate) fn lookup_stamped_all(&self, name: &str, args: &Value) -> Option<StampedReadHit> {
        let entries = match name {
            "read_file" => single_or_batch_entries(args)?,
            "bash" => {
                let es = single_or_batch_entries(&try_promote_pure_read_bash(
                    args["command"].as_str()?,
                )?)?;
                for ce in &es {
                    let canon =
                        resolve_with_canon(&self.root, &self.root_canon, file_path_arg(ce)?)
                            .ok()?;
                    let e = self.entries.get(&canon)?;
                    if !e.in_context || self.stub_bypassed(e) {
                        return None;
                    }
                    if e.total_lines > 0
                        && (e.lines.len() != e.total_lines || !e.lines.bash_promotable())
                    {
                        return None;
                    }
                    if ce["offset"]
                        .as_u64()
                        .is_some_and(|o| o > 1 && o as usize > e.total_lines)
                    {
                        return None;
                    }
                }
                es
            }
            _ => return None,
        };
        if entries.len() == 1 {
            let (c, s, out) = self.lookup_single_stamped(&entries[0])?;
            return Some((vec![(c, s)], out));
        }
        let (mut stamps, mut parts) = (
            Vec::with_capacity(entries.len()),
            Vec::with_capacity(entries.len()),
        );
        for e in &entries {
            let (c, s, _) = self.lookup_single_stamped(e)?;
            parts.push(format!(
                "=== {} ===\n{}",
                file_path_arg(e).unwrap_or("?"),
                self.batch_stub(&c)
            ));
            stamps.push((c, s));
        }
        Some((stamps, Out::ok(parts.join("\n"))))
    }
    pub(crate) fn lookup(&self, name: &str, args: &Value) -> Option<Out> {
        self.lookup_stamped_all(name, args).map(|(_, o)| o)
    }
    pub(crate) fn has_cached_read_target(&self, args: &Value) -> bool {
        !self.entries.is_empty()
            && read_target_paths(args).into_iter().any(|r| {
                self.resolve_read(&r)
                    .ok()
                    .is_some_and(|c| self.entries.get(&c).is_some_and(|e| e.in_context))
            })
    }
    #[cfg(test)]
    pub(crate) async fn run(
        &self,
        r: &Registry,
        n: &str,
        a: &Value,
        c: &Core,
        caps: OutputCaps,
        k: &Tok,
    ) -> Out {
        self.run_checked(r, n, a, c, caps, k, None, false).await
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_checked(
        &self,
        reg: &Registry,
        n: &str,
        a: &Value,
        c: &Core,
        caps: OutputCaps,
        k: &Tok,
        p: Option<&TurnPermissions>,
        skip: bool,
    ) -> Out {
        if let Some(cached) = self.lookup(n, a) {
            return cached;
        }
        let caps = OutputCaps {
            allow_outside_root: c.approval_mode_canonical(&self.root_canon) == ApprovalMode::Auto,
            ..caps
        };
        if n == "read_file" && !a["files"].is_null() {
            if let Some(entries) = parse_read_file_entries(a).ok().filter(|e| e.len() > 1) {
                let stubs: Vec<_> = entries
                    .iter()
                    .map(|e| {
                        self.lookup_single_stamped(e)
                            .map(|(c, _, _)| self.batch_stub(&c))
                    })
                    .collect();
                if stubs.iter().any(Option::is_some) {
                    if k.is_cancelled() {
                        return Out::err("tool cancelled by user");
                    }
                    let (root, tc) = (self.root.clone(), k.clone());
                    let task = tokio::task::spawn_blocking(move || {
                        read_file_batch(&root, &entries, Some(&stubs), caps, &tc)
                    });
                    return finish_file_task(task, false, k.clone()).await;
                }
            }
        }
        let mut out = reg
            .execute(n, a, &c.data_dir, &self.root, caps, k.clone())
            .await;
        if !skip
            && !k.is_cancelled()
            && ((matches!(n, "bash" | "py") && !out.ok)
                || (n == "py" && out.output.contains("[exit "))
                || out.shell_sub_outcomes.iter().any(|(_, s)| !s.ok))
        {
            self.append_bash_error_context(&mut out, &c.data_dir, caps.large_window, p, k)
                .await;
        }
        out
    }
    pub(crate) async fn append_bash_error_context(
        &self,
        out: &mut Out,
        data: &Path,
        lw: bool,
        p: Option<&TurnPermissions>,
        k: &Tok,
    ) {
        let mut srcs: Vec<_> = out
            .shell_sub_outcomes
            .iter()
            .filter(|(_, s)| !s.ok)
            .map(|(_, s)| (s.output.clone(), s.spill_log.clone()))
            .collect();
        if !out.ok || (srcs.is_empty() && out.output.contains("[exit ")) {
            let txt = if out.ok && !out.output.trim_end().contains('\n') && out.output.contains("\\n") {
                out.output.replace("\\n", "\n").replace("\\\"", "\"")
            } else {
                out.output.clone()
            };
            srcs.insert(0, (txt, out.spill_log.clone()));
        }
        if srcs.is_empty() {
            return;
        }
        let cap = if lw {
            4_096
        } else {
            BASH_ERR_CTX_MAX_BYTES_SMALL
        };
        let fresh: FreshMap = self
            .entries
            .iter()
            .filter(|(_, e)| e.in_context && !self.stub_bypassed(e))
            .filter_map(|(p, e)| {
                e.sha256.map(|s| {
                    (
                        p.clone(),
                        (s, e.total_lines, e.shown_line_intervals.clone()),
                    )
                })
            })
            .collect();
        let paths = (
            self.root.clone(),
            self.root_canon.clone(),
            data.join("cmd-logs"),
        );
        let (perms, cancel) = (p.cloned(), k.clone());
        let Ok((app, snaps)) = tokio::task::spawn_blocking(move || {
            build_failure_context(srcs, paths, perms, fresh, cap, cancel)
        })
        .await
        else {
            return;
        };
        out.output.push_str(&app);
        out.read_snapshots.extend(snaps);
    }
    fn apply_read_snapshot(&mut self, snap: ReadSnapshot, keep_bases: bool) {
        let (seq, round, canon, stamp) = (self.bump_seq(), self.round, snap.path, snap.stamp);
        let (s0, e0) = snap.shown_spans.first().copied().unwrap_or((1, 0));
        let limit = snap.req_window.map_or(self.default_read_lines, |(_, l)| l);
        let e = self.entries.entry(canon.clone()).or_default();
        let stale =
            e.in_context && round.saturating_sub(e.last_shown_round) >= READ_CACHE_STALE_ROUNDS;
        let reset = e.sha256 != Some(stamp) || stale;
        if reset {
            let bases = if keep_bases && snap.total_lines > 0 && !stale {
                e.take_bases(e.in_context)
            } else {
                Vec::new()
            };
            let edited = e.edited;
            *e = CachedFile::default();
            (e.sha256, e.edited, e.post_edit_bases) = (Some(stamp), edited, bases);
        }
        (e.in_context, e.last_access_seq) = (true, seq);
        if keep_bases || e.shown_line_intervals.is_empty() {
            (e.last_shown_round, e.last_stubbed_round) = (round, None);
        }
        if keep_bases {
            e.from_edit = false;
        }
        if e.lines.is_empty() {
            e.set_lines(snap.lines);
        }
        (e.total_lines, e.reached_eof) = (
            e.total_lines.max(snap.total_lines),
            e.reached_eof || snap.reached_eof,
        );
        if reset || keep_bases {
            e.update_has_outline(
                snap.outlined_full || e.has_outline_symbols,
                (e.total_lines, snap.file_bytes),
                (
                    self.outline_lines,
                    self.outline_bytes,
                    self.outline_head_lines,
                ),
            );
            if snap.outlined_full {
                (e.outlined_head_end, e.has_outline_symbols) = (e.outlined_head_end.max(e0), true);
            }
        }
        if snap.total_lines > 0 {
            e.record_shown(&snap.shown_spans, snap.byte_capped);
            if keep_bases && !snap.is_ranged && snap.byte_capped && e0 >= s0 {
                e.byte_capped_starts.push((s0, e0, limit));
            }
        }
        if keep_bases && !snap.is_ranged && !snap.outlined_unranged {
            if let Some(req) = snap.req_window.filter(|r| !e.seen_requests.contains(r)) {
                e.seen_requests.push(req);
            }
        }
        self.enforce_memory_cap(&canon);
    }
    fn collapse_snapshot(
        &self,
        snap: &ReadSnapshot,
        out: &mut String,
        same: Option<&[Span]>,
        bases: &[PostEditBaseRef<'_>],
        tr: Option<&str>,
    ) -> bool {
        if out.starts_with("[EOF clamp:")
            || out.contains("\n--- outline (lines ")
            || snap.outlined_unranged
            || snap.total_lines == 0
            || snap.lines.is_empty()
        {
            return false;
        }
        let one = |s, e, t| {
            same.and_then(|sh| collapse_unchanged_overlap(&snap.lines, sh, (s, e), t))
                .or_else(|| collapse_post_edit_diff(bases, &snap.lines, (s, e), t))
        };
        if !snap.is_ranged {
            let (s0, e0) = snap.shown_spans.first().copied().unwrap_or((1, 0));
            if e0 >= s0 && e0 - s0 + 1 > READ_CACHE_NARROW_LINES {
                if let Some(v) = one(s0, e0, tr).filter(|v| v.len() < out.len()) {
                    *out = v;
                    return true;
                }
            }
            return false;
        }
        if spans_line_count(&snap.shown_spans) <= READ_CACHE_NARROW_LINES {
            return false;
        }
        let (mut rebuilt, mut any) = (String::new(), false);
        for &(s, e) in &snap.shown_spans {
            if let Some((a, b)) = same.and_then(|sh| covering_interval(sh, s, e)) {
                let _ = writeln!(
                    rebuilt,
                    "{UNCHANGED_READ_PREFIX}{} ({}) already in context above]",
                    rel_display(&self.root_canon, &snap.path),
                    format_line_range(a, b)
                );
                any = true;
            } else if let Some(view) = one(s, e, None) {
                let _ = write!(rebuilt, "--- lines {s}-{e} ---\n{view}");
                any = true;
            } else {
                let _ = writeln!(rebuilt, "--- lines {s}-{e} ---");
                for ln in s..=e {
                    let l = snap.lines.get(ln - 1);
                    push_numbered_line(&mut rebuilt, ln, " ", l, l.len(), MAX_LINE_CHARS);
                }
            }
        }
        if let Some(t) = tr {
            let _ = writeln!(rebuilt, "{t}");
        }
        if any && rebuilt.len() < out.len() {
            *out = rebuilt;
            return true;
        }
        false
    }
    fn observe_snapshot(&mut self, snap: ReadSnapshot, output: &mut String) -> bool {
        if !snap_matches_disk(&snap) {
            self.entries.remove(&snap.path);
            return false;
        }
        let trailer = output
            .lines()
            .rfind(|l| l.starts_with("… "))
            .map(str::to_string);
        let (off, lim) = snap.req_window.unwrap_or((1, self.default_read_lines));
        let (req_end, eof_c) = (
            off.saturating_add(lim) - 1,
            output.starts_with("[EOF clamp:"),
        );
        let (mut modified, mut stub_hit) = (false, None);
        if let Some(e) = self
            .entries
            .get(&snap.path)
            .filter(|e| !self.stub_bypassed(e))
        {
            let same = e.sha256 == Some(snap.stamp);
            let mut bases: Vec<PostEditBaseRef<'_>> = e
                .post_edit_bases
                .iter()
                .map(|(l, s)| (l, s.as_slice()))
                .collect();
            if !same && e.in_context && !e.lines.is_empty() && !e.shown_line_intervals.is_empty() {
                bases.insert(0, (&e.lines, &e.shown_line_intervals));
            }
            if !same {
                if !bases.is_empty() {
                    modified =
                        self.collapse_snapshot(&snap, output, None, &bases, trailer.as_deref());
                }
            } else if e.in_context && !e.from_edit {
                let wide_eof = e.reached_eof && !e.ranges_are_narrow(&snap.shown_spans);
                let eof_lbl = |r: String| {
                    if eof_c {
                        format!("{r}, EOF at line {}", e.total_lines)
                    } else {
                        r
                    }
                };
                let hit = if snap.is_ranged {
                    (!e.ranges_are_narrow(&snap.shown_spans) && (!eof_c || wide_eof))
                        .then(|| {
                            e.covered_ranges(&snap.shown_spans).map(|r| {
                                let f = snap.total_lines == 0 && !eof_c && r == "empty";
                                (eof_lbl(r), f)
                            })
                        })
                        .flatten()
                } else if snap.outlined_unranged {
                    e.covered_unranged(self.default_read_lines, self.outline_lines)
                        .map(|r| (r, false))
                } else if snap.is_explicit_window && e.slice_is_narrow(off, req_end, lim) {
                    None
                } else if !eof_c {
                    e.covered_range(off, req_end, lim).map(|r| {
                        (
                            r.clone(),
                            e.seen_requests.contains(&(off, lim))
                                || (snap.total_lines == 0 && r == "empty"),
                        )
                    })
                } else if wide_eof {
                    e.covered_ranges(&snap.shown_spans)
                        .map(|r| (eof_lbl(r), false))
                } else {
                    None
                };
                if let Some((lbl, force)) = hit {
                    let stub = if snap.batch_span.is_some() {
                        self.batch_stub(&snap.path)
                    } else {
                        self.stub_msg(&snap.path, &lbl)
                    };
                    if force || output.len() > stub.len() {
                        stub_hit = Some(stub);
                    }
                }
                if stub_hit.is_none()
                    && (!snap.is_ranged || !eof_c)
                    && !snap.outlined_unranged
                {
                    modified = self.collapse_snapshot(
                        &snap,
                        output,
                        Some(&e.shown_line_intervals),
                        &bases,
                        trailer.as_deref(),
                    );
                }
            }
        }
        if let Some(stub) = stub_hit {
            self.touch_stub(&snap.path);
            *output = stub;
            return true;
        }
        let mod_meta = modified.then(|| {
            (
                snap.path.clone(),
                self.entries.get(&snap.path).map(|e| e.last_shown_round),
            )
        });
        self.apply_read_snapshot(snap, true);
        if let Some((p, prev)) = mod_meta {
            if let Some(e) = self.entries.get_mut(&p) {
                if let Some(r) = prev {
                    e.last_shown_round = r;
                }
                if e.last_shown_round < self.round {
                    e.last_stubbed_round = Some(self.round);
                }
            }
        }
        modified
    }
    fn ingest_snaps(&mut self, outcome: &mut Out) {
        for snap in std::mem::take(&mut outcome.read_snapshots) {
            if snap_matches_disk(&snap) {
                self.apply_read_snapshot(snap, false);
            }
        }
    }
    pub(crate) fn observe(&mut self, name: &str, args: &Value, outcome: &mut Out, is_mut: bool) {
        let rd_paths = || match name {
            "read_file" => read_target_paths(args),
            _ => args["command"]
                .as_str()
                .and_then(try_promote_pure_read_bash)
                .map_or_else(Vec::new, |ra| read_target_paths(&ra)),
        };
        match (name, outcome.ok) {
            ("read_file" | "bash", true) if outcome.output.starts_with(UNCHANGED_READ_PREFIX) => {
                for rel in rd_paths() {
                    if let Ok(c) = self.resolve_read(&rel) {
                        self.touch_stub(&c);
                    }
                }
            }
            ("read_file" | "bash", true) => {
                if name == "bash"
                    && args["command"]
                        .as_str()
                        .and_then(try_promote_pure_read_bash)
                        .is_none()
                {
                    self.ingest_snaps(outcome);
                    return;
                }
                let is_batch = outcome.output.starts_with("=== ")
                    && ((name == "read_file" && !args["files"].is_null())
                        || (name == "bash" && !outcome.read_snapshots.is_empty()));
                if is_batch {
                    let (mut edits, mut seen) = (Vec::new(), HashSet::new());
                    for snap in std::mem::take(&mut outcome.read_snapshots) {
                        seen.insert(snap.path.clone());
                        let Some((s, e)) = snap
                            .batch_span
                            .filter(|&(s, e)| s <= e && e <= outcome.output.len())
                        else {
                            if snap_matches_disk(&snap) {
                                self.apply_read_snapshot(snap, true);
                            } else {
                                self.entries.remove(&snap.path);
                            }
                            continue;
                        };
                        let mut body = outcome.output[s..e].to_string();
                        if self.observe_snapshot(snap, &mut body) {
                            if !body.ends_with('\n') {
                                body.push('\n');
                            }
                            edits.push((s, e, body));
                        }
                    }
                    for rel in rd_paths() {
                        if let Ok(c) = self.resolve_read(&rel) {
                            if !seen.contains(&c) && outcome.output.contains(&self.batch_stub(&c)) {
                                self.touch_stub(&c);
                            }
                        }
                    }
                    for (s, e, rep) in edits.into_iter().rev() {
                        outcome.output.replace_range(s..e, &rep);
                    }
                } else if let Some(snap) = outcome
                    .read_snapshots
                    .pop()
                    .filter(|_| outcome.images.is_empty())
                {
                    self.observe_snapshot(snap, &mut outcome.output);
                }
            }
            ("grep", true) | ("bash", false) | ("py", _) => self.ingest_snaps(outcome),
            ("write_file", true) | ("edit_file", _) => {
                let paths = edit_target_paths(args);
                let resolved: Vec<PathBuf> = paths
                    .iter()
                    .filter_map(|r| self.resolve_read(r).ok())
                    .collect();
                if !outcome.ok {
                    for c in &resolved {
                        if let Some(e) = self.entries.get_mut(c) {
                            e.post_edit_bases = e.take_bases(e.in_context);
                            (e.in_context, e.from_edit, e.sha256) = (false, false, None);
                        }
                    }
                }
                let mut handled = HashSet::new();
                for snap in std::mem::take(&mut outcome.read_snapshots) {
                    if !snap_matches_disk(&snap) {
                        continue;
                    }
                    if snap.is_ranged || !snap.shown_spans.is_empty() {
                        self.apply_read_snapshot(snap, false);
                    } else {
                        handled.insert(snap.path.clone());
                        self.apply_mutation_snapshot(snap);
                    }
                }
                if !outcome.ok {
                    return;
                }
                if handled.is_empty() && paths.is_empty() {
                    self.entries.clear();
                    return;
                }
                for c in resolved.into_iter().filter(|c| !handled.contains(c)) {
                    if !c.exists() {
                        self.entries.remove(&c);
                        continue;
                    }
                    let (seq, disk) = (self.bump_seq(), read_small_utf8_text(&c).map(|(t, _)| t));
                    let e = self.entries.entry(c).or_default();
                    let (bases, shown_round) = (e.take_bases(true), e.last_shown_round);
                    let (ospans, total) = match disk.as_deref() {
                        Some(t) => {
                            let ls: Vec<&str> = t.lines().collect();
                            (Some(scan_structural_symbols(&ls)), ls.len())
                        }
                        None => (e.outline_spans.take(), e.total_lines),
                    };
                    *e = CachedFile::default();
                    (e.outline_spans, e.total_lines, e.post_edit_bases) = (ospans, total, bases);
                    (e.edited, e.last_access_seq, e.last_shown_round) = (true, seq, shown_round);
                }
            }
            ("read_file", false) => {
                for rel in read_target_paths(args) {
                    if let Ok(c) = self.resolve_read(&rel) {
                        if self
                            .entries
                            .get(&c)
                            .is_some_and(|e| e.sha256.is_none_or(|s| !file_matches_stamp(&c, s)))
                        {
                            self.entries.remove(&c);
                        }
                    }
                }
            }
            ("grep" | "write_file", false) => {}
            _ if is_mut => self.entries.clear(),
            _ => {}
        }
    }
}
struct OutlineRow {
    rel: String,
    path: PathBuf,
    sha: Option<[u8; 32]>,
    lines: usize,
    spans: Vec<SymbolSpan>,
    edited: bool,
    seq: u64,
}
pub(crate) struct ReadOutlineSnapshot {
    rows: Vec<OutlineRow>,
}
impl ReadOutlineSnapshot {
    pub(crate) fn summarize(self, max_bytes: usize) -> String {
        if max_bytes == 0 || self.rows.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for OutlineRow {
            rel,
            path,
            sha,
            lines,
            spans,
            edited,
            ..
        } in self.rows
        {
            let Ok((mut file, meta)) = open_regular(&path) else {
                continue;
            };
            let (total, refreshed) = if meta.len() > MAX_FILE_BYTES {
                if sha.is_some() {
                    (0, Some(Vec::new()))
                } else {
                    (lines, None)
                }
            } else if sha.is_some() && stat_cached(&path, &meta) == sha {
                (lines, None)
            } else {
                match read_small_from_open(&path, &mut file, &meta) {
                    Some((_, cur)) if sha == Some(cur) => (lines, None),
                    Some((raw, _)) if memchr(0, &raw).is_none() => String::from_utf8(raw)
                        .ok()
                        .map_or((0, Some(Vec::new())), |t| {
                            let ls: Vec<&str> = t.lines().collect();
                            (ls.len(), Some(scan_structural_symbols(&ls)))
                        }),
                    _ => (0, Some(Vec::new())),
                }
            };
            let syms: Vec<_> = refreshed
                .as_deref()
                .unwrap_or(&spans)
                .iter()
                .take(if edited { 6 } else { 4 })
                .map(|s| {
                    let end = if s.end > s.start {
                        format!("-{}", s.end)
                    } else {
                        String::new()
                    };
                    format!("{} [L{}{end}]", truncate(&s.header, 48), s.start)
                })
                .collect();
            let mut line = format!("- {rel}");
            if edited {
                line.push_str(" [edited]");
            }
            if total > 0 {
                let _ = write!(line, " ({total}L)");
            }
            if !syms.is_empty() {
                let _ = write!(line, ": {}", syms.join(", "));
            }
            line.push('\n');
            if out.len() + line.len() > max_bytes {
                let avail = max_bytes.saturating_sub(out.len());
                if avail >= 8 {
                    out.push_str(truncate_bytes(&line, avail - '…'.len_utf8()).trim_end());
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
    pub(crate) py: tokio::sync::Mutex<Option<crate::worker::PyReplWorker>>,
}
pub async fn execute(n: &str, a: &Value, d: &Path, r: &Path, c: OutputCaps, k: Tok) -> Out {
    execute_in_session(n, a, d, r, c, k, &SessionBackground::default()).await
}
fn spawn_file_tool(
    name: String,
    args: Value,
    root: PathBuf,
    caps: OutputCaps,
    cancel: Tok,
    readonly: bool,
) -> tokio::task::JoinHandle<Out> {
    tokio::task::spawn_blocking(move || {
        let _guard = BlockingToolGuard(IN_BLOCKING_TOOL.with(|c| c.replace(true)));
        match name.as_str() {
            "list_dir" => list_dir(&root, &args),
            "read_file" => read_file(&root, &args, caps, &cancel),
            "glob" => glob_tool(&root, &args),
            "grep" => grep_tool(&root, &args),
            "write_file" if !readonly => {
                write_file_with_policy(&root, &args, caps.allow_outside_root)
            }
            "edit_file" if !readonly => {
                edit_file_with_policy(&root, &args, caps.allow_outside_root, &cancel)
            }
            other if readonly => Out::err(format!("not a readonly builtin tool: {other}")),
            other => Out::err(format!(
                "unknown tool: {other}; the available tools are {}",
                TOOL_NAMES.join(", ")
            )),
        }
    })
}
pub(crate) async fn execute_readonly(
    name: String,
    args: Value,
    root: PathBuf,
    caps: OutputCaps,
    cancel: Tok,
) -> Out {
    if cancel.is_cancelled() {
        return Out::err("tool cancelled by user");
    }
    finish_file_task(
        spawn_file_tool(name, args, root, caps, cancel.clone(), true),
        false,
        cancel,
    )
    .await
}
thread_local! {
    static IN_BLOCKING_TOOL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
struct BlockingToolGuard(bool);
impl Drop for BlockingToolGuard {
    fn drop(&mut self) {
        IN_BLOCKING_TOOL.with(|c| c.set(self.0));
    }
}
static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
pub(crate) async fn execute_in_session(
    n: &str,
    a: &Value,
    d: &Path,
    r: &Path,
    caps: OutputCaps,
    k: Tok,
    bg: &SessionBackground,
) -> Out {
    if n == "bash" {
        return run_bash(d, r, a, caps, k, bg).await;
    }
    if n == "py" {
        let reset = arg_bool(a, "reset");
        let code = match a["code"].as_str() {
            Some(c) => c,
            None if reset => "",
            _ => return Out::err("missing required argument: code"),
        };
        let secs = arg_u64(a, "timeout_secs")
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BASH_MAX_TIMEOUT_SECS);
        return crate::worker::call_py(&bg.py, (code, reset, secs), (d, r), caps, k).await;
    }
    if k.is_cancelled() {
        return Out::err("tool cancelled by user");
    }
    let verify = matches!(n, "write_file" | "edit_file")
        .then(|| verify_command(a).map(str::to_string))
        .flatten();
    let touches_perms = verify.is_some() && {
        let targets: Vec<_> = [
            r.canonicalize().ok().map(|r| r.join(".openmax")),
            d.canonicalize().ok(),
        ]
        .into_iter()
        .flatten()
        .flat_map(|x| [x.join("permissions.toml"), x.join("permissions.json")])
        .collect();
        edit_target_paths(a).into_iter().any(|rel| {
            resolve_write_path(r, &rel, false, caps.allow_outside_root).is_ok_and(|p| {
                targets.iter().any(|t| {
                    p == canon_or(t)
                        || (cfg!(unix)
                            && fs::metadata(&p)
                                .ok()
                                .zip(fs::metadata(t).ok())
                                .is_some_and(|(a, b)| same_file(&a, &b)))
                })
            })
        })
    };
    let task = spawn_file_tool(
        n.into(),
        a.clone(),
        r.to_path_buf(),
        caps,
        k.clone(),
        false,
    );
    let mut outcome = finish_file_task(task, is_mutating(n), k.clone()).await;
    if let Some(vcmd) = verify.filter(|_| outcome.ok) {
        if touches_perms {
            outcome.output.push_str("\n[verify skipped: editing permissions config requires a separate bash call so updated rules apply]");
        } else if k.is_cancelled() {
            outcome.output.push_str("\n[verify cancelled]");
        } else {
            let dl = bash_deadline_for(a, Some(&vcmd));
            let vcap = caps.verify_output_bytes();
            let opts = (
                dl.secs,
                caps.bash_output_bytes().max(vcap.saturating_mul(2)),
                caps.idle_watch,
                false,
                !dl.explicit,
            );
            let (res, meta) = run_bash_process((d, r), &vcmd, opts, Vec::new(), (k, bg)).await;
            match res {
                Err(err) => {
                    let msg = process_error_text(err);
                    outcome
                        .shell_sub_outcomes
                        .push((vcmd, Out::err(msg.clone())));
                    let _ = write!(outcome.output, "\n[verify error]\n{msg}");
                }
                Ok(output) => {
                    let cfg = (None, dl.secs, vcap, meta.allow_wake_exit, true, true);
                    let oom = (meta.oom_delta, cgroup_memory_max_mib());
                    let (label, body, sub) = render_proc_core(&output, cfg, &bg.noted, None, oom);
                    (outcome.process_bytes, outcome.process_truncated) =
                        (sub.process_bytes, sub.process_truncated);
                    outcome.shell_sub_outcomes.push((vcmd, sub));
                    let _ = write!(outcome.output, "\n[verify {label}]\n{body}");
                }
            }
            outcome.read_snapshots.retain_mut(|s| {
                if !file_matches_stamp(&s.path, s.stamp) {
                    return false;
                }
                s.fd_stamp = fs::metadata(&s.path).ok().as_ref().and_then(raw_fd_stamp);
                s.from_mutation = true;
                true
            });
        }
    }
    outcome
}
async fn finish_file_task(
    task: tokio::task::JoinHandle<ToolOutcome>,
    mutating: bool,
    cancel: Arc<CancelToken>,
) -> ToolOutcome {
    let map = |r: Result<ToolOutcome, tokio::task::JoinError>| {
        r.unwrap_or_else(|e| ToolOutcome::err(format!("tool execution failed: {e}")))
    };
    if mutating {
        return map(task.await);
    }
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
        if matches!(name.as_str(), ".git" | "node_modules" | ".DS_Store") {
            continue;
        }
        let is_dir = entry.file_type().ok().map_or_else(
            || entry.path().is_dir(),
            |ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()),
        );
        if is_dir {
            dirs.push(format!("{name}/"));
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    dirs.extend(files);
    Ok((dirs, max_scan.is_some() && iter.next().is_some()))
}
fn list_dir_recursive(
    (dir, sc): (&Path, &Path),
    (d, md): Span,
    out: &mut String,
    (sh, om): (&mut usize, &mut usize),
) -> io::Result<()> {
    let (entries, _) = sorted_dir_entries(dir, None)?;
    let pad = "  ".repeat(d);
    for (idx, entry) in entries.iter().enumerate() {
        let line_len = usize::from(*sh > 0) + pad.len() + entry.len();
        if *sh >= 200 || (*sh > 0 && out.len() + line_len > 8 * 1024) {
            *om += entries.len() - idx;
            break;
        }
        if *sh > 0 {
            out.push('\n');
        }
        out.push_str(&pad);
        out.push_str(entry);
        *sh += 1;
        if d + 1 < md {
            if let Some(sub) = entry.strip_suffix('/') {
                let child = dir.join(sub);
                if child.canonicalize().is_ok_and(|c| c.starts_with(sc)) {
                    let _ = list_dir_recursive((&child, sc), (d + 1, md), out, (sh, om));
                }
            }
        }
    }
    Ok(())
}
fn list_dir(root: &Path, args: &Value) -> ToolOutcome {
    let rel = str_nonempty(&args["path"]).unwrap_or(".");
    let depth = arg_u64(args, "depth").unwrap_or(1).clamp(1, 3) as usize;
    let (sc, dir) = match resolve_scoped_path(root, rel, (false, false, true)) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e),
    };
    let (mut out, mut shown, mut omitted) = (String::new(), 0usize, 0usize);
    if let Err(e) = list_dir_recursive(
        (&dir, &sc),
        (0, depth),
        &mut out,
        (&mut shown, &mut omitted),
    ) {
        return ToolOutcome::err(format!("cannot list {rel}: {e}"));
    }
    if shown == 0 {
        return ToolOutcome::ok("(empty directory)".into());
    }
    if omitted > 0 {
        let _ = write!(
            out,
            "\n… {omitted} more entries not shown (use glob to find specific files)"
        );
    }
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
fn jpeg_scan<'a>(b: &'a [u8], mut f: impl FnMut(u8, &'a [u8]) -> Option<bool>) -> bool {
    let mut i = 2;
    while b.get(i) == Some(&0xFF) {
        while b.get(i + 1) == Some(&0xFF) {
            i += 1;
        }
        let Some(&m) = b.get(i + 1) else { break };
        if m == 0xD9 {
            break;
        }
        let body = if matches!(m, 0x00 | 0x01 | 0xD0..=0xD8) {
            i += 2;
            &[][..]
        } else if m == 0xDA {
            &b[i + 2..]
        } else {
            let Some(&[x, y]) = b.get(i + 2..i + 4) else {
                break;
            };
            let n = usize::from(u16::from_be_bytes([x, y]));
            if n < 2 {
                break;
            }
            let s = &b[i + 4..(i + 2 + n).min(b.len())];
            i += 2 + n;
            s
        };
        if let Some(hit) = f(m, body) {
            return hit;
        }
        if m == 0xDA {
            break;
        }
    }
    false
}
pub fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be = |s: &[u8], i, n| {
        s.get(i..i + n)
            .map(|x| x.iter().fold(0u32, |a, &v| a << 8 | u32::from(v)))
    };
    let le = |i, n| {
        b.get(i..i + n)
            .map(|x| x.iter().rev().fold(0u32, |a, &v| a << 8 | u32::from(v)))
    };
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
pub(crate) const IMAGE_BUDGET: u64 = 5 * 1024 * 1024;
const MAX_IMAGES: usize = 8;
pub(crate) const MAX_IMAGE_DIM: u32 = 1024;
pub(crate) const MAX_IMAGE_AREA: u64 = 786_432;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const IMAGE_DIR_ENV: &str = "OPENMAX_IMAGE_DIR";
fn px_area(w: u32, h: u32) -> u64 {
    w as u64 * h as u64
}
#[cold]
#[inline(never)]
pub(crate) fn downscale_image(
    mime: &str,
    bytes: &[u8],
    (w0, h0): (u32, u32),
    (budget, max_d, max_a): (u64, u32, u64),
) -> Option<(&'static str, Vec<u8>, [u32; 4])> {
    let need = |w: u32, h: u32| {
        let a = px_area(w, h);
        w > 0
            && h > 0
            && a <= MAX_IMAGE_PIXELS
            && (w.max(h) > max_d || a > max_a || bytes.len() as u64 > budget)
    };
    if !need(w0, h0) {
        return None;
    }
    let (raw, sw, sh, ch, orient) = match mime {
        "image/jpeg" => {
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().ok()?;
            let info = dec.info()?;
            let (sw, sh) = (info.width as u32, info.height as u32);
            if !need(sw, sh) {
                return None;
            }
            let pix = dec.decode().ok()?;
            let rgb = match info.pixel_format {
                jpeg_decoder::PixelFormat::RGB24 => pix,
                jpeg_decoder::PixelFormat::L8 => pix.iter().flat_map(|&g| [g, g, g]).collect(),
                _ => return None,
            };
            let mut t = &[][..];
            jpeg_scan(bytes, |m, body| {
                (m == 0xE1)
                    .then(|| body.strip_prefix(b"Exif\0\0"))
                    .flatten()
                    .map(|ex| {
                        t = ex;
                        true
                    })
            });
            let le = t.starts_with(b"II");
            let u = |o, k| -> Option<u32> {
                (0..k).try_fold(0, |v, i| {
                    Some(v << 8 | *t.get(o + if le { k - 1 - i } else { i })? as u32)
                })
            };
            let ifd = if (le || t.starts_with(b"MM")) && u(2, 2) == Some(42) {
                u(4, 4).unwrap_or(0) as usize
            } else {
                0
            };
            let n = if (8..t.len()).contains(&ifd) {
                u(ifd, 2).unwrap_or(0) as usize
            } else {
                0
            };
            let ori = (0..n.min(t.len() / 12))
                .find_map(|k| {
                    let e = ifd + 2 + k * 12;
                    u(e + 8, 2).filter(|v| u(e, 2) == Some(0x0112) && (1..=8).contains(v))
                })
                .unwrap_or(1);
            (rgb, sw, sh, 3usize, ori)
        }
        "image/png" => {
            let mut dec = png::Decoder::new(io::Cursor::new(bytes));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut r = dec.read_info().ok()?;
            let (sw, sh) = (r.info().width, r.info().height);
            if !need(sw, sh) {
                return None;
            }
            let mut buf = vec![0u8; r.output_buffer_size()];
            let fr = r.next_frame(&mut buf).ok()?;
            r.finish().ok()?;
            buf.truncate(fr.buffer_size());
            let (buf, ch) = match fr.color_type {
                png::ColorType::Rgb => (buf, 3),
                png::ColorType::Rgba => (buf, 4),
                png::ColorType::Grayscale => (buf.iter().flat_map(|&g| [g, g, g]).collect(), 3),
                png::ColorType::GrayscaleAlpha => (
                    buf.as_chunks::<2>()
                        .0
                        .iter()
                        .flat_map(|&[g, a]| [g, g, g, a])
                        .collect(),
                    4,
                ),
                _ => return None,
            };
            (buf, sw, sh, ch, 1)
        }
        _ => return None,
    };
    if raw.len() < sw as usize * sh as usize * ch {
        return None;
    }
    let (ew, eh) = if orient >= 5 { (sh, sw) } else { (sw, sh) };
    let sc = (max_d as f64 / ew.max(eh) as f64)
        .min((max_a as f64 / px_area(ew, eh) as f64).sqrt())
        .min(1.0);
    let nw = ((ew as f64 * sc + 1e-9).floor() as u32).clamp(1, max_d);
    let nh = ((eh as f64 * sc + 1e-9).floor() as u32).clamp(1, max_d);
    let dst = if nw == ew && nh == eh && orient == 1 {
        raw
    } else {
        let mut dst = vec![0u8; nw as usize * nh as usize * ch];
        let sp = |o: u32, s: u32, d: u32| {
            let a = (o as u64 * s as u64 / d as u64) as u32;
            a..(((o + 1) as u64 * s as u64 / d as u64) as u32)
                .max(a + 1)
                .min(s)
        };
        for oy in 0..nh {
            let rys = sp(oy, eh, nh);
            for ox in 0..nw {
                let (rxs, mut s, mut n) = (sp(ox, ew, nw), [0u64; 4], 0u64);
                for ry in rys.clone() {
                    for rx in rxs.clone() {
                        let (a, b) = if orient >= 5 { (ry, rx) } else { (rx, ry) };
                        let sx = if matches!(orient, 2 | 3 | 7 | 8) { sw - 1 - a } else { a };
                        let sy = if matches!(orient, 3 | 4 | 6 | 7) { sh - 1 - b } else { b };
                        let p = (sy as usize * sw as usize + sx as usize) * ch;
                        let w = if ch == 4 { raw[p + 3] as u64 } else { 1 };
                        for c in 0..3 {
                            s[c] += raw[p + c] as u64 * w;
                        }
                        (s[3], n) = (s[3] + w, n + 1);
                    }
                }
                let o = (oy as usize * nw as usize + ox as usize) * ch;
                if ch == 4 {
                    dst[o + 3] = ((s[3] + n / 2) / n) as u8;
                }
                for c in 0..3 {
                    if let Some(v) = (s[c] + s[3] / 2).checked_div(s[3]) {
                        dst[o + c] = v as u8;
                    }
                }
            }
        }
        dst
    };
    let pix = &dst[..nw as usize * nh as usize * ch];
    let enc_jpg = || -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for q in [85, 65] {
            out.clear();
            jpeg_encoder::Encoder::new(&mut out, q)
                .encode(pix, nw as u16, nh as u16, jpeg_encoder::ColorType::Rgb)
                .ok()?;
            if out.len() as u64 <= budget {
                break;
            }
        }
        Some(out)
    };
    let (om, out) = if mime == "image/jpeg" {
        ("image/jpeg", enc_jpg()?)
    } else {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, nw, nh);
        enc.set_color(if ch == 4 {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(pix).ok()?;
        match (ch == 3 && out.len() as u64 > budget)
            .then(enc_jpg)
            .flatten()
        {
            Some(jpg) if jpg.len() < out.len() => ("image/jpeg", jpg),
            _ => ("image/png", out),
        }
    };
    Some((om, out, [nw, nh, ew, eh]))
}
#[cold]
#[inline(never)]
pub(crate) fn validate_image_payload(mime: &str, bytes: &[u8]) -> Res<()> {
    let bad = |k, e: &dyn std::fmt::Display| format!("corrupt or truncated {k}: {e}");
    match mime {
        "image/png" => {
            let mut r = png::Decoder::new(io::Cursor::new(bytes))
                .read_info()
                .map_err(|e| bad("PNG", &e))?;
            if px_area(r.info().width, r.info().height) > MAX_IMAGE_PIXELS {
                return Ok(());
            }
            while r
                .next_interlaced_row()
                .map_err(|e| bad("PNG", &e))?
                .is_some()
            {}
            r.finish().map_err(|e| bad("PNG", &e))
        }
        "image/jpeg" => {
            let ok = jpeg_scan(bytes, |m, body| {
                (m == 0xDA).then(|| {
                    let mut i = body
                        .get(..2)
                        .map_or(body.len(), |s| u16::from_be_bytes([s[0], s[1]]) as usize);
                    while let Some(rel) = body.get(i..).and_then(|s| memchr(0xFF, s)) {
                        i += rel;
                        while body.get(i + 1) == Some(&0xFF) {
                            i += 1;
                        }
                        if body.get(i + 1) == Some(&0xD9) {
                            return true;
                        }
                        i += 2;
                    }
                    false
                })
            });
            if !ok {
                return Err(bad("JPEG", &"missing start of scan or EOI marker"));
            }
            let mut dec = jpeg_decoder::Decoder::new(bytes);
            dec.read_info().map_err(|e| bad("JPEG", &e))?;
            if dec
                .info()
                .is_some_and(|i| px_area(i.width as u32, i.height as u32) > MAX_IMAGE_PIXELS)
            {
                return Ok(());
            }
            dec.decode().map(|_| ()).map_err(|e| bad("JPEG", &e))
        }
        _ => Ok(()),
    }
}
fn img_omitted(name: &str, len: u64, why: impl std::fmt::Display) -> String {
    format!("[image {name} ({len} bytes) not shown: {why}]")
}
const IMG_TOO_BIG: &str = "over the 25 MiB source limit for an image";
#[cold]
#[inline(never)]
pub(crate) fn prepare_single_image_bytes(
    name: &str,
    mut bytes: Vec<u8>,
    orig: &mut Option<(u32, u32)>,
    (left, md, ma): (u64, u32, u64),
) -> Res<Image> {
    use base64::Engine;
    let mut len = bytes.len() as u64;
    if len > MAX_IMAGE_FILE_BYTES {
        return Err(img_omitted(name, len, IMG_TOO_BIG));
    }
    let why = match (image_mime(&bytes), image_size(&bytes)) {
        (None, _) => "not a PNG, JPEG, GIF or WebP image".into(),
        (Some(mime), None) => format!("{mime} whose header gives no size"),
        (Some(mut mime), Some((mut w, mut h))) => {
            let mut valid = false;
            if let Some((om, b, [nw, nh, ow, oh])) =
                downscale_image(mime, &bytes, (w, h), (left.min(350 * 1024), md, ma))
            {
                valid = true;
                let resized = (nw, nh) != (ow, oh);
                if (b.len() as u64 <= left && (resized || b.len() < bytes.len()))
                    || (len > left && b.len() < bytes.len())
                {
                    (mime, len, bytes, w, h) = (om, b.len() as u64, b, nw, nh);
                    if resized {
                        *orig = Some((ow, oh));
                    }
                }
            }
            if !valid {
                validate_image_payload(mime, &bytes).map_err(|e| img_omitted(name, len, e))?;
            }
            if len > left {
                format!("over the 5 MiB of images one call shows, {left} bytes of it left")
            } else {
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return Ok(Image {
                    mime: mime.into(),
                    data,
                    width: w,
                    height: h,
                    label: (!name.is_empty()).then(|| name.into()),
                });
            }
        }
    };
    Err(img_omitted(name, len, why))
}
#[cold]
#[inline(never)]
pub(crate) fn prepare_images(
    files: &[(String, PathBuf)],
    orig: &mut Option<(u32, u32)>,
) -> (Vec<Image>, Vec<String>) {
    let (mut images, mut omitted, mut spent) = (Vec::new(), Vec::new(), 0u64);
    for (name, path) in files {
        if images.len() == MAX_IMAGES {
            let len = fs::symlink_metadata(path).map_or(0, |m| m.len());
            omitted.push(img_omitted(
                name,
                len,
                format!("one call shows at most {MAX_IMAGES} images"),
            ));
            continue;
        }
        let (file, meta) = match open_regular(path) {
            Ok(fm) => fm,
            Err(NotRegular::Io(e)) => {
                omitted.push(img_omitted(name, 0, format!("unreadable: {e}")));
                continue;
            }
            Err(_) => {
                omitted.push(format!("[image {name} not shown: not a regular file]"));
                continue;
            }
        };
        let len = meta.len();
        if len > MAX_IMAGE_FILE_BYTES {
            omitted.push(img_omitted(name, len, IMG_TOO_BIG));
            continue;
        }
        let mut bytes = Vec::with_capacity(len as usize);
        match file.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut bytes) {
            Err(e) => omitted.push(img_omitted(name, len, format!("unreadable: {e}"))),
            Ok(_) => match prepare_single_image_bytes(
                name,
                bytes,
                orig,
                (IMAGE_BUDGET - spent, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
            ) {
                Ok(img) => {
                    spent += base64_decoded_len(&img.data) as u64;
                    images.push(img);
                }
                Err(msg) => omitted.push(msg),
            },
        }
    }
    (images, omitted)
}
pub(crate) fn take_tool_images(dir: &Path) -> (Vec<Image>, Vec<String>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    entries.sort();
    let (files, links): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(_, p)| p.symlink_metadata().is_ok_and(|m| m.is_file()));
    let (images, mut omitted) = prepare_images(&files, &mut None);
    omitted.extend(
        links
            .iter()
            .map(|(n, _)| format!("[image {n} not shown: not a regular file]")),
    );
    let _ = fs::remove_dir_all(dir);
    (images, omitted)
}
#[derive(Clone)]
pub(crate) struct SymbolSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) depth: usize,
    pub(crate) header: String,
}
fn is_symbol_decl(t: &str, indent: usize) -> bool {
    const IND12: &str = "fn |func |function |pub |pub(|public |private |protected |async fn |async def |async function |abstract |unsafe fn |class |const fn |enum |export |extern |mod |macro_rules!|struct |trait |type |impl |impl<|interface |def |namespace ";
    let Some(&b) = t.as_bytes().first() else {
        return false;
    };
    b"fpaucesmtidnlv".contains(&b)
        && ((indent <= 12 && any_pfx(t, IND12))
            || (indent == 0 && any_pfx(t, "const |static |let |var ")))
}
fn is_non_func_kw(w: &str) -> bool {
    has_tok("if|else|for|while|switch|catch|try|do|with|return|throw|new|yield|await|typeof|delete|case|default|match|loop|unsafe|move|where|goto|sizeof|use|import|from|package|let|const|var|mut|break|continue|assert", w)
}
fn scan_slice(line: &str) -> &str {
    truncate_bytes(line, 512)
}
fn trim_scan(line: &str) -> &str {
    scan_slice(line).trim()
}
fn is_brace_func_decl(lines: &[&str], idx: usize, pre: usize, indent: usize) -> bool {
    let t = trim_scan(lines[idx]);
    if pre > 1 || indent > 12 || t.is_empty() || any_pfx(t, "//|/*|*|#") {
        return false;
    }
    let Some((head, _)) = t.split_once('(') else {
        return false;
    };
    let head = head.trim();
    if head.is_empty() || head.bytes().any(|b| b"=;.,!?+-/|\"'`{}".contains(&b)) {
        return false;
    }
    let first = head.split_whitespace().next().unwrap_or("");
    let last = head
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches(['*', '&', '~'])
        .split('<')
        .next()
        .unwrap_or("");
    if is_non_func_kw(first)
        || last.is_empty()
        || is_non_func_kw(last)
        || !last
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_$:#".contains(&b))
    {
        return false;
    }
    let (mut pd, mut saw) = (0isize, false);
    for &line in &lines[idx..(idx + 10).min(lines.len())] {
        let b = &line.as_bytes()[..line.len().min(512)];
        for (i, &c) in b.iter().enumerate() {
            if c == b'/' && b.get(i + 1) == Some(&b'/') {
                break;
            }
            match c {
                b'(' => {
                    pd += 1;
                    saw = true;
                }
                b')' => {
                    pd -= 1;
                    if pd < 0 {
                        return false;
                    }
                }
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
        let (k, t) = (cur - 1, trim_scan(lines[cur - 1]));
        if t.is_empty() {
            break;
        }
        if indents[k] == ind && t.starts_with('@') {
            (best, cur) = (Some(k), k);
        } else if indents[k] > ind || t.starts_with([')', ']']) {
            cur = k;
        } else {
            break;
        }
    }
    best
}
pub(crate) fn line_brace_counts(line: &str) -> (usize, usize) {
    let b = &line.as_bytes()[..line.len().min(512)];
    let hash = b.iter().find(|&&c| !c.is_ascii_whitespace()) == Some(&b'#');
    let (mut i, mut open, mut close, mut after_lt) = (0, 0usize, 0usize, false);
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => break,
            b'#' if hash => break,
            b'\''
                if (after_lt || (i > 0 && matches!(b[i - 1], b'&' | b'<')))
                    && b.get(i + 1)
                        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') =>
            {
                let mut j = i + 2;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let closed = b.get(j) == Some(&b'\'');
                (i, after_lt) = (j + usize::from(closed), !closed);
            }
            b'"' | b'\'' | b'`' => {
                let (q, mut j, mut closed) = (b[i], i + 1, false);
                while j < b.len() {
                    if b[j] == b'\\' {
                        j += 2;
                    } else if b[j] == q {
                        j += 1;
                        closed = true;
                        break;
                    } else {
                        j += 1;
                    }
                }
                (i, after_lt) = (if q == b'\'' && !closed { i + 1 } else { j }, false);
            }
            b'{' => {
                open += 1;
                i += 1;
                after_lt = false;
            }
            b'}' => {
                close += 1;
                i += 1;
                after_lt = false;
            }
            c => {
                if !matches!(c, b' ' | b'\t' | b',' | b':' | b'+') {
                    after_lt = false;
                }
                i += 1;
            }
        }
    }
    (open, close)
}
fn py_sig_end(lines: &[&str], idx: usize) -> Option<usize> {
    if !any_pfx(trim_scan(lines[idx]), "def |async def |class ") {
        return None;
    }
    let mut depth = 0isize;
    for (off, &raw) in lines[idx..(idx + 12).min(lines.len())].iter().enumerate() {
        let line = scan_slice(raw);
        let (b, mut i, mut q, mut end) = (line.as_bytes(), 0, 0u8, line.len());
        while i < b.len() {
            match b[i] {
                b'\\' if q != 0 => i += 1,
                c if q != 0 => {
                    if c == q {
                        q = 0;
                    }
                }
                b'#' => {
                    end = i;
                    break;
                }
                b'"' | b'\'' => q = b[i],
                b'{' if depth == 0 => return None,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth < 0 {
            return None;
        }
        if depth == 0 {
            let code = line[..end].trim_end();
            if code.ends_with(':') {
                return Some(idx + off);
            }
            if !code.ends_with('\\') {
                return None;
            }
        }
    }
    None
}
pub(crate) fn scan_structural_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let n = lines.len();
    if n == 0 {
        return Vec::new();
    }
    let indents: Vec<usize> = lines
        .iter()
        .map(|l| {
            l.bytes()
                .take(512)
                .take_while(|&b| matches!(b, b' ' | b'\t'))
                .map(|b| if b == b'\t' { 4 } else { 1 })
                .sum()
        })
        .collect();
    let braces: Vec<Span> = lines.iter().map(|l| line_brace_counts(l)).collect();
    let (mut bend, mut stk, mut pref) = (vec![n; n], Vec::<(usize, isize)>::new(), 0isize);
    for (j, &(bo, bc)) in braces.iter().enumerate() {
        stk.push((j, pref));
        pref += bo as isize - bc as isize;
        while stk.last().is_some_and(|&(_, base)| pref <= base) {
            bend[stk.pop().unwrap().0] = j + 1;
        }
    }
    let (mut out, mut depth) = (Vec::new(), 0usize);
    for idx in 0..n {
        let (trimmed, (op, cl), pre) = (trim_scan(lines[idx]), braces[idx], depth);
        if (is_symbol_decl(trimmed, indents[idx]) && pre <= 2)
            || is_brace_func_decl(lines, idx, pre, indents[idx])
        {
            let py_end = py_sig_end(lines, idx);
            let dec = py_end.and_then(|_| py_decorator_start(lines, &indents, idx));
            let start = dec.unwrap_or(idx) + 1;
            let end = if let Some(sig) = py_end {
                let mut last = sig + 1;
                for j in (sig + 1)..n {
                    let tj = trim_scan(lines[j]);
                    if tj.is_empty() || (indents[j] <= indents[idx] && tj.starts_with('#')) {
                        continue;
                    }
                    if indents[j] <= indents[idx] {
                        break;
                    }
                    last = j + 1;
                }
                last
            } else if let Some(oj) = (idx..(idx + 10).min(n))
                .take_while(|&j| j == idx || !trim_scan(lines[j - 1]).ends_with(';'))
                .find(|&j| braces[j].0 > 0)
            {
                bend[oj]
            } else {
                start
            };
            let header = match dec {
                Some(d) => truncate(
                    &format!(
                        "{} {trimmed}",
                        trim_scan(lines[d]).split('(').next().unwrap_or("")
                    ),
                    140,
                ),
                None => truncate(trimmed, 140),
            };
            out.push(SymbolSpan {
                start,
                end,
                depth: py_end.map_or(pre, |_| indents[idx] / 4).min(2),
                header,
            });
        }
        depth = depth.saturating_add(op).saturating_sub(cl);
    }
    out
}
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$')
}
fn take_ident(s: &str) -> &str {
    let s = s.trim_start();
    &s[..s.bytes().take_while(|&b| is_ident_byte(b)).count()]
}
fn skip_balanced_angles(mut s: &str) -> &str {
    s = s.trim_start();
    if !s.starts_with('<') {
        return s;
    }
    let mut depth = 0usize;
    for (i, b) in s.bytes().enumerate() {
        if b == b'<' {
            depth += 1;
        } else if b == b'>' {
            depth -= 1;
            if depth == 0 {
                return &s[i + 1..];
            }
        }
    }
    s
}
fn extract_symbol_name(header: &str) -> (Option<String>, String, &'static str) {
    let split_scoped = |tok: &str, kind: &'static str| {
        let (p, r) = tok
            .rsplit_once("::")
            .map_or((None, tok), |(p, n)| ((!p.is_empty()).then(|| p.into()), n));
        let n = take_ident(r);
        (!n.is_empty()).then(|| (p, n.into(), kind))
    };
    let mut s = header.trim();
    while s.starts_with('@') {
        s = s
            .split_once(char::is_whitespace)
            .map_or("", |(_, r)| r.trim_start());
    }
    if let Some(rest) = s.strip_prefix("func ").map(str::trim_start) {
        let (rt, tail) = rest
            .strip_prefix('(')
            .and_then(|r| r.split_once(')'))
            .map_or((None, rest), |(rcv, t)| {
                let w = rcv
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_start_matches('*')
                    .split('[')
                    .next()
                    .unwrap_or("");
                ((!w.is_empty()).then(|| w.into()), t)
            });
        let name = take_ident(tail);
        if !name.is_empty() {
            return (rt, name.into(), "func");
        }
    }
    if any_pfx(s, "impl |impl<") {
        let rest = skip_balanced_angles(s.strip_prefix("impl").unwrap().trim_start());
        let tgt = rest
            .split_once(" for ")
            .map_or(rest, |(_, r)| r)
            .trim_start();
        let tn = tgt
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | ':'))
            .next()
            .unwrap_or("");
        let short = tn.rsplit("::").next().unwrap_or(tn);
        if !short.is_empty() {
            return (None, short.into(), "impl");
        }
    }
    loop {
        let prev = s;
        if let Some(r) = s
            .strip_prefix("pub(")
            .and_then(|r| r.split_once(')'))
            .map(|(_, r)| r.trim_start())
        {
            s = r;
            continue;
        }
        if let Some(r) = s.strip_prefix("extern ").map(str::trim_start) {
            s = r
                .strip_prefix('"')
                .and_then(|x| x.split_once('"'))
                .map_or(r, |(_, x)| x.trim_start());
            continue;
        }
        for kw in "export |default |declare |pub |public |private |protected |abstract |final |override |virtual |inline |unsafe |async |const |static ".split('|') {
            if let Some(r) = s.strip_prefix(kw) {
                if (kw == "const " && !r.trim_start().starts_with("fn ")) || (kw == "static " && !r.trim_start().starts_with("fn ") && !r.contains('(')) { break; }
                s = r.trim_start();
                break;
            }
        }
        if s == prev {
            break;
        }
    }
    if let Some(r) = s.strip_prefix("macro_rules!") {
        if let Some(h) = split_scoped(r.trim_start(), "macro") {
            return h;
        }
    }
    for kind in "fn|def|function|class|struct|enum|trait|interface|type|mod|namespace|const|static|let|var|get|set".split('|') {
        if let Some(r) = s.strip_prefix(kind).and_then(|r| r.strip_prefix(' ')) {
            let tok = r.trim_start().split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '$' | ':')).next().unwrap_or("");
            if let Some(h) = split_scoped(tok, kind) { return h; }
        }
    }
    if let Some((head, _)) = s.split_once('(') {
        let last = head
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_start_matches(['*', '&', '~'])
            .split('<')
            .next()
            .unwrap_or("");
        if let Some(h) = split_scoped(last, "fn") {
            return h;
        }
    }
    (None, String::new(), "")
}
fn doc_comment_start(lines: &[&str], sym_start_1: usize, floor_1: usize) -> usize {
    let limit = sym_start_1.saturating_sub(15).max(floor_1.max(1));
    let (mut cur, mut in_blk) = (sym_start_1, false);
    while cur > limit {
        let t = lines[cur - 2].trim();
        if t.is_empty() {
            break;
        }
        if in_blk {
            (cur, in_blk) = (cur - 1, !t.starts_with("/*"));
        } else if t.ends_with("*/") && !t.starts_with("/*") {
            (cur, in_blk) = (cur - 1, true);
        } else if any_pfx(t, "//|/*|#|@") {
            cur -= 1;
        } else {
            break;
        }
    }
    cur
}
enum SymbolResolve {
    Unique(Spans),
    Ambiguous(Vec<(String, usize, usize)>),
    NotFound(Vec<(String, usize, usize)>),
}
fn suffix_on_boundary(hay: &str, needle: &str, under: bool) -> bool {
    hay.strip_suffix(needle).is_some_and(|p| {
        p.is_empty() || p.ends_with("::") || p.ends_with('.') || (under && p.ends_with('_'))
    })
}
fn resolve_symbol_in_lines(lines: &[&str], syms: &[SymbolSpan], query: &str) -> SymbolResolve {
    let q = query.trim().trim_end_matches("()");
    if q.is_empty() || syms.is_empty() {
        return SymbolResolve::NotFound(Vec::new());
    }
    let raw: Vec<_> = syms.iter().map(|s| extract_symbol_name(&s.header)).collect();
    let enc: Vec<_> = syms
        .iter()
        .enumerate()
        .map(|(i, s)| {
            syms.iter()
                .enumerate()
                .filter(|&(p, ps)| p != i && ps.start < s.start && s.end <= ps.end && !raw[p].1.is_empty())
                .min_by_key(|&(_, ps)| ps.end - ps.start)
                .map(|(p, _)| p)
        })
        .collect();
    let parent_of = |i: usize| raw[i].0.as_deref().or_else(|| enc[i].map(|p| raw[p].1.as_str()));
    let fmt_item = |i: usize| {
        let lbl = match (parent_of(i), raw[i].2) {
            (Some(p), _) => format!("{p}.{}", raw[i].1),
            (None, k) if !k.is_empty() => format!("{k} {}", raw[i].1),
            _ => raw[i].1.clone(),
        };
        (lbl, syms[i].start, syms[i].end)
    };
    let (qp, qn) = match q.rfind("::").map(|i| (i, 2)).into_iter().chain(q.rfind('.').map(|i| (i, 1))).max_by_key(|&(i, _)| i) {
        Some((i, w)) if i > 0 => (Some(&q[..i]), &q[i + w..]),
        _ => (None, q),
    };
    let find_hits = |fuzzy: bool| -> Vec<usize> {
        let p_tail = qp.map(|p| p.rsplit("::").next().unwrap_or(p).rsplit('.').next().unwrap_or(p));
        let p_norm = qp.filter(|_| fuzzy).map(|p| p.replace("::", "."));
        (0..syms.len())
            .filter(|&i| {
                let (name, par) = (raw[i].1.as_str(), parent_of(i));
                match (qp, fuzzy) {
                    (Some(p), false) => name == qn && par.is_some_and(|mp| mp == p || Some(mp) == p_tail),
                    (None, false) => name == qn,
                    (Some(p), true) => name == qn && par.is_some_and(|mp| {
                        suffix_on_boundary(mp, p, false)
                            || suffix_on_boundary(&mp.replace("::", "."), p_norm.as_deref().unwrap(), false)
                    }),
                    (None, true) => !name.is_empty() && suffix_on_boundary(name, qn, true),
                }
            })
            .collect()
    };
    let mut hits = find_hits(false);
    if hits.is_empty() && qn.len() >= 2 {
        hits = find_hits(true);
    }
    match hits.as_slice() {
        [] => SymbolResolve::NotFound((0..syms.len()).filter(|&i| !raw[i].1.is_empty()).take(12).map(fmt_item).collect()),
        &[i] => {
            let pl = enc[i].map(|p| syms[p].start);
            let start = doc_comment_start(lines, syms[i].start, pl.map_or(1, |l| l + 1));
            let mut ranges: Spans = pl.filter(|&l| l < start).map(|l| (l, l)).into_iter().collect();
            ranges.push((start, syms[i].end.min(lines.len()).max(start)));
            SymbolResolve::Unique(ranges)
        }
        many => SymbolResolve::Ambiguous(many.iter().take(12).map(|&i| fmt_item(i)).collect()),
    }
}
fn build_outline_section(
    symbols: &[SymbolSpan],
    head_lines: usize,
    total: usize,
    budget: usize,
) -> Option<String> {
    let tail: Vec<_> = symbols.iter().filter(|s| s.start > head_lines).collect();
    if tail.is_empty() {
        return None;
    }
    let header = format!("--- outline (lines {}-{total}) ---\n", head_lines + 1);
    let footer = format!("[lines {}..{total} outlined; pass ranges:[[s,e]] or offset/limit for bodies]\n", head_lines + 1);
    let last_line = tail.last().map_or(total, |s| s.end.max(s.start));
    let reserve = format!("(+{} more symbols through line {last_line})\n", tail.len()).len();
    let cap = OUTLINE_MAX_BYTES.min(budget.saturating_sub(header.len() + footer.len())).saturating_sub(reserve);
    let (mut entries, mut shown) = (String::new(), 0usize);
    for sym in tail.iter().take(80) {
        let end = if sym.end > sym.start { format!("-{}", sym.end) } else { String::new() };
        let ent = format!("{}[L{}{end}] {}\n", "  ".repeat(sym.depth), sym.start, sym.header);
        if entries.len() + ent.len() > cap {
            break;
        }
        entries.push_str(&ent);
        shown += 1;
    }
    if entries.is_empty() {
        return None;
    }
    if shown < tail.len() {
        let _ = writeln!(entries, "(+{} more symbols through line {last_line})", tail.len() - shown);
    }
    Some(format!("{header}{entries}{footer}"))
}
fn emit_ranges_with<E>(
    rr: &[Span],
    mb: usize,
    ml: usize,
    line_cap: usize,
    hdr: bool,
    nl_hdr: bool,
    mut on_span: impl FnMut(Span, &mut dyn FnMut(usize, &str, usize, usize) -> bool) -> Result<bool, E>,
) -> Result<(String, Spans, Option<usize>), E> {
    let (mut out, mut buf, mut spans) = (String::new(), String::new(), Vec::new());
    let (mut emitted, mut cut_at) = (0usize, None);
    for &sp in rr {
        if cut_at.is_some() {
            break;
        }
        let (mut s, mut e) = (0usize, 0usize);
        let more = on_span(sp, &mut |ln, line, len, pad| {
            if emitted >= ml {
                cut_at = Some(ln);
                return false;
            }
            let prev = buf.len();
            push_numbered_line(&mut buf, ln, " ", line, len, line_cap);
            if out.len() + pad + buf.len() > mb {
                buf.truncate(prev);
                cut_at = Some(ln);
                return false;
            }
            if s == 0 {
                s = ln;
            }
            e = ln;
            emitted += 1;
            true
        })?;
        if s > 0 {
            if hdr {
                let _ = writeln!(
                    out,
                    "{}--- lines {s}-{e} ---",
                    if nl_hdr { "\n" } else { "" }
                );
            }
            out.push_str(&buf);
            spans.push((s, e));
            buf.clear();
        }
        if !more && cut_at.is_none() {
            break;
        }
    }
    Ok((out, spans, cut_at))
}
struct StreamedRanges {
    total: usize,
    output: String,
    cut_at: Option<usize>,
    shown_spans: Spans,
}
fn stream_ranges(
    file: fs::File,
    rr: &[Span],
    (mb, ml, hdr): (usize, usize, bool),
    c: &CancelToken,
) -> io::Result<StreamedRanges> {
    let mut merged = Vec::new();
    for &(s, e) in rr {
        merge_interval(&mut merged, s.max(1), e.max(1));
    }
    let mut reader = io::BufReader::with_capacity(64 * 1024, Cancellable { file, cancel: c });
    let (mut kept, mut n, mut eof) = (Vec::new(), 0usize, false);
    let (output, shown_spans, cut_at) =
        emit_ranges_with(&merged, mb, ml, MAX_LINE_CHARS, hdr, false, |(rs, re), push| {
            n += skip_newlines(&mut reader, rs.saturating_sub(n + 1))?;
            let mut first = true;
            while n < re {
                let Some(len) = next_line(&mut reader, &mut kept, MAX_LINE_CHARS)? else {
                    eof = true;
                    break;
                };
                n += 1;
                let line = match std::str::from_utf8(&kept) {
                    Ok(l) => l,
                    Err(er) if er.error_len().is_none() && len > kept.len() => {
                        std::str::from_utf8(&kept[..er.valid_up_to()]).unwrap_or_default()
                    }
                    Err(er) => return Err(io::Error::new(io::ErrorKind::InvalidData, er)),
                };
                let pad = usize::from(hdr && first) * 24;
                first = false;
                if !push(n, line, len, pad) {
                    return Ok(false);
                }
            }
            Ok(!eof)
        })?;
    if !eof {
        n += skip_newlines(&mut reader, usize::MAX)?;
    }
    Ok(StreamedRanges {
        total: n,
        output,
        cut_at,
        shown_spans,
    })
}
fn eof_clamp_tail_start(total: usize, tail_lines: usize) -> usize {
    total.saturating_sub(tail_lines).saturating_add(1).max(1)
}
fn eof_clamp_header(requested: usize, total: usize, shown: Option<Span>) -> String {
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
fn emit_in_memory_ranges(
    ls: &CachedLines,
    si: &[Span],
    mb: usize,
    ml: usize,
    hdr: bool,
) -> (String, Spans, Option<usize>) {
    let lc = if ls.0.as_ref().is_some_and(|x| x.0.len() <= mb.min(16_384)) {
        SMALL_FILE_LINE_CHARS
    } else {
        MAX_LINE_CHARS
    };
    emit_ranges_with::<std::convert::Infallible>(si, mb, ml, lc, hdr, false, |(s, e), push| {
        let pad = if hdr {
            format!("--- lines {s}-{e} ---\n").len()
        } else {
            0
        };
        for ln in s..=e {
            let raw = ls.get(ln - 1);
            if !push(ln, raw, raw.len(), pad) {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .unwrap()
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
        Self {
            remaining_slots: MAX_IMAGES,
            remaining_bytes: IMAGE_BUDGET,
            max_dim: MAX_IMAGE_DIM,
            max_area: MAX_IMAGE_AREA,
        }
    }
}
fn levenshtein_bounded(a: &str, b: &str) -> usize {
    fn cut(s: &str) -> &str {
        s.char_indices().nth(64).map_or(s, |(i, _)| &s[..i])
    }
    edit_distance(cut(a), cut(b))
}
fn closest_siblings<'a>(missing: &str, entries: &'a [String]) -> Vec<&'a str> {
    let target = missing.to_ascii_lowercase();
    let t_stem = target.rsplit_once('.').map_or(target.as_str(), |(s, _)| s);
    let mut scored = Vec::new();
    for entry in entries {
        let cand = entry.trim_end_matches('/').to_ascii_lowercase();
        let c_stem = cand.rsplit_once('.').map_or(cand.as_str(), |(s, _)| s);
        let pfx = target
            .bytes()
            .zip(cand.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let contains = t_stem.len() >= 3 && (c_stem.contains(t_stem) || t_stem.contains(c_stem));
        let lev_full = levenshtein_bounded(&target, &cand);
        let lev_stem = levenshtein_bounded(t_stem, c_stem);
        let max_full = (target.len().max(cand.len()) / 3).max(2);
        let max_stem = if t_stem.len() <= 2 {
            1
        } else {
            (t_stem.len().max(c_stem.len()) / 2).max(1)
        };
        let good_pfx = pfx >= 3 && pfx * 2 >= t_stem.len().min(c_stem.len()).max(1);
        if contains || good_pfx || (lev_full <= max_full && lev_stem <= max_stem) {
            scored.push((
                Reverse(contains),
                lev_stem,
                lev_full,
                Reverse(pfx),
                entry.as_str(),
            ));
        }
    }
    scored.sort_unstable();
    scored.into_iter().take(3).map(|x| x.4).collect()
}
fn enoent_sibling_hint(root: &Path, path: &Path) -> String {
    let root_canon = canon_or(root);
    let temps = scoped_temp_roots();
    let dir = std::iter::once(&root_canon)
        .chain(temps.iter())
        .find(|r| path.starts_with(r))
        .and_then(|b| {
            std::iter::successors(path.parent(), |p| p.parent())
                .take_while(|p| p.starts_with(b))
                .find(|p| p.is_dir())
        });
    let Some(dir) = dir else { return String::new() };
    let Ok((entries, trunc)) = sorted_dir_entries(dir, Some(512)) else {
        return String::new();
    };
    if entries.is_empty() {
        return String::new();
    }
    let dym = if path.parent() == Some(dir) {
        path.file_name()
            .and_then(OsStr::to_str)
            .map(|missing| closest_siblings(missing, &entries))
            .filter(|s| !s.is_empty())
            .map(|s| format!("\ndid you mean: {}?", s.join(", ")))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let label = (dir == root_canon)
        .then(|| "./".into())
        .or_else(|| {
            dir.strip_prefix(&root_canon)
                .ok()
                .map(|r| format!("{}/", r.display()))
        })
        .unwrap_or_else(|| format!("{}/", dir.display().to_string().trim_end_matches('/')));
    let more = if entries.len() > 20 || trunc {
        format!(
            ", … (+{}{} more)",
            entries.len().saturating_sub(20),
            if trunc { "+" } else { "" }
        )
    } else {
        Default::default()
    };
    format!(
        "{dym}\nNearby entries in {label}: {}{more}",
        entries[..entries.len().min(20)].join(", ")
    )
}
#[cfg(test)]
pub(crate) fn read_file_for_test(
    root: &Path,
    args: &Value,
    caps: OutputCaps,
    cancel: &CancelToken,
) -> ToolOutcome {
    read_file(root, args, caps, cancel)
}
fn read_file(root: &Path, args: &Value, caps: OutputCaps, cancel: &CancelToken) -> ToolOutcome {
    let entries = match parse_read_file_entries(args) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(e),
    };
    if entries.len() == 1 {
        return read_single_file(
            root,
            &entries[0],
            (caps, caps.read_bytes()),
            ReadImageLimits::single(),
            cancel,
        )
        .unwrap_or_else(ToolOutcome::err);
    }
    read_file_batch(root, &entries, None, caps, cancel)
}
fn render_batch_entries(
    entries: &[Value],
    pre_stubs: Option<&[Option<String>]>,
    caps: OutputCaps,
    img_dims: (u32, u64),
    cancel: &CancelToken,
    mut render_one: impl FnMut(usize, &Value, usize, usize, ReadImageLimits) -> Option<ToolOutcome>,
) -> Option<ToolOutcome> {
    let (batch_cap, single) = (caps.batch_read_bytes(), caps.read_bytes());
    let mut rem = (0..entries.len())
        .filter(|&i| pre_stubs.and_then(|s| s.get(i)?.as_deref()).is_none())
        .count();
    let mut stub_res: usize = pre_stubs.map_or(0, |s| s.iter().flatten().map(|x| x.len() + 24).sum());
    let per_cap = if rem == 1 { single } else { single.min(48 * 1024) };
    let (mut out, mut any_ok, mut images) = (String::new(), false, Vec::new());
    let (mut img_b, mut snaps) = (0u64, Vec::with_capacity(entries.len()));
    for (idx, entry) in entries.iter().enumerate() {
        if cancel.is_cancelled() {
            return None;
        }
        let rel = file_path_arg(entry).unwrap_or("?");
        let sep = ["\n", ""][usize::from(out.is_empty())];
        let hdr = format!("=== {rel} ===\n");
        if let Some(stub) = pre_stubs.and_then(|s| s.get(idx)?.as_deref()) {
            stub_res = stub_res.saturating_sub(stub.len() + 24);
            let _ = writeln!(out, "{sep}{hdr}{stub}");
            any_ok = true;
            continue;
        }
        let avail = batch_cap.saturating_sub(out.len() + sep.len() + stub_res);
        if avail <= hdr.len() + 32 {
            let skip: Vec<_> = entries[idx..].iter().map(|e| file_path_arg(e).unwrap_or("?")).collect();
            let _ = writeln!(out, "{sep}… batch output limit ({batch_cap} bytes) reached; {} remaining file(s) not read: {}", skip.len(), skip.join(", "));
            break;
        }
        let max_e = avail - hdr.len();
        let sh = (avail / rem.max(1)).saturating_sub(hdr.len()).clamp(128.min(max_e), max_e).min(per_cap);
        rem = rem.saturating_sub(1);
        let lim = ReadImageLimits {
            remaining_slots: MAX_IMAGES - images.len(),
            remaining_bytes: IMAGE_BUDGET - img_b,
            max_dim: img_dims.0,
            max_area: img_dims.1,
        };
        let sub = render_one(idx, entry, max_e, sh, lim)?;
        let _ = write!(out, "{sep}{hdr}");
        if !sub.ok {
            let _ = writeln!(out, "[error: {}]", sub.output);
            continue;
        }
        any_ok = true;
        let s0 = out.len();
        out.push_str(&sub.output);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let s1 = out.len();
        snaps.extend(sub.read_snapshots.into_iter().map(|mut s| {
            s.batch_span = Some((s0, s1));
            s
        }));
        for img in sub.images {
            let raw = base64_decoded_len(&img.data) as u64;
            if images.len() < MAX_IMAGES && img_b + raw <= IMAGE_BUDGET {
                img_b += raw;
                images.push(img);
            }
        }
    }
    Some(ToolOutcome { ok: any_ok, output: out, images, read_snapshots: snaps, ..Default::default() })
}
fn read_file_batch(
    root: &Path,
    entries: &[Value],
    pre_stubs: Option<&[Option<String>]>,
    caps: OutputCaps,
    cancel: &CancelToken,
) -> ToolOutcome {
    let n_img = if caps.images {
        entries.iter().filter(|e| {
            file_path_arg(e)
                .and_then(|r| resolve_read_path(root, r).ok())
                .and_then(|p| open_regular(&p).ok())
                .is_some_and(|(mut f, _)| {
                    let mut h = [0u8; 12];
                    f.read_exact(&mut h).is_ok() && image_mime(&h).is_some()
                })
        }).count()
    } else {
        0
    };
    let img_dims = [(MAX_IMAGE_DIM, MAX_IMAGE_AREA), (768, 442_368)][usize::from(n_img >= 4)];
    render_batch_entries(entries, pre_stubs, caps, img_dims, cancel, |_, entry, _, sh, lim| {
        Some(read_single_file(root, entry, (caps, sh), lim, cancel).unwrap_or_else(ToolOutcome::err))
    })
    .unwrap_or_else(|| ToolOutcome::err("tool cancelled by user"))
}
fn read_bytes_bounded(file: &mut fs::File, len_hint: u64, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(len_hint.min(limit) as usize + 1);
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(buf)
}
fn render_image_read_outcome(
    rel: &str,
    mime: &str,
    file_len: u64,
    bytes: Vec<u8>,
    img_lim: ReadImageLimits,
) -> Result<ToolOutcome, String> {
    let blim = || {
        ToolOutcome::ok(format!(
            "{rel}: {mime}, {file_len} bytes [not shown: batch image limit]"
        ))
    };
    if img_lim.remaining_slots == 0 {
        return Ok(blim());
    }
    let mut orig = None;
    match prepare_single_image_bytes(
        rel,
        bytes,
        &mut orig,
        (img_lim.remaining_bytes, img_lim.max_dim, img_lim.max_area),
    ) {
        Ok(i) => {
            let from = orig.map_or_else(String::new, |(w, h)| {
                let severe = i.width.min(i.height) < 64
                    || u64::from(w) > u64::from(i.width) * 4
                    || u64::from(h) > u64::from(i.height) * 4;
                let hint = if severe {
                    "; severe downscale; tile as a 2D grid or crop for legibility"
                } else {
                    ""
                };
                format!(" (resized from {w}x{h}{hint})")
            });
            let out = format!(
                "{rel}: {}, {}x{}{from}, {} bytes, shown to you as an image",
                i.mime,
                i.width,
                i.height,
                base64_decoded_len(&i.data)
            );
            Ok(ToolOutcome {
                ok: true,
                output: out,
                images: vec![i],
                ..Default::default()
            })
        }
        Err(raw) => {
            if img_lim.remaining_bytes < IMAGE_BUDGET && raw.contains("over the 5 MiB of images") {
                return Ok(blim());
            }
            if let Some(why) = raw
                .rsplit_once("not shown: ")
                .and_then(|(_, r)| r.strip_suffix(']'))
                .filter(|r| r.starts_with("corrupt or truncated "))
            {
                return Ok(ToolOutcome::ok(format!(
                    "{rel}: {mime}, {file_len} bytes ({why}; not attached as image)"
                )));
            }
            Err(raw)
        }
    }
}
const LOCKFILE_PREVIEW_LINES: usize = 120;
fn is_lock_or_minified(path: &Path) -> bool {
    path.file_name().and_then(OsStr::to_str).is_some_and(|n| {
        has_tok("package-lock.json|Cargo.lock|pnpm-lock.yaml|yarn.lock", n)
            || any_sfx(n, ".min.js|.bundle.js")
    })
}
fn parse_read_window(args: &Value, caps: OutputCaps) -> (usize, usize, usize, bool, Option<usize>) {
    let (offset, limit) = (arg_u64(args, "offset"), arg_pos(args, "limit"));
    let last_lines = arg_pos(args, "last_lines").map(|l| l.min(MAX_READ_LINES as u64) as usize);
    let off = last_lines.map_or(offset.unwrap_or(1).max(1) as usize, |_| usize::MAX);
    let lim = last_lines.unwrap_or_else(|| read_line_limit(args, caps.default_read_lines()));
    let tail = last_lines.unwrap_or_else(|| limit.map_or(EOF_CLAMP_TAIL_LINES, |_| lim));
    (
        off,
        lim,
        tail,
        offset.is_some() || limit.is_some() || last_lines.is_some(),
        last_lines,
    )
}
fn finish_read_output(
    hdr: bool,
    (off, lim): Span,
    mut out: String,
    cut: Option<usize>,
    (rel, tot): (&str, usize),
) -> Out {
    if hdr {
        push_output_limit_trailer(&mut out, cut, tot);
        return Out::ok(out);
    }
    if off > tot && tot > 0 {
        return Out::err(format!(
            "offset {off} is past the end of {rel} ({tot} lines); retry with a smaller offset"
        ));
    }
    let end = (off - 1).saturating_add(lim);
    if cut.is_some() {
        push_output_limit_trailer(&mut out, cut, tot);
    } else if tot > end {
        let _ = writeln!(
            out,
            "… {} more lines (file has {tot} lines; continue with offset={})",
            tot - end,
            end + 1
        );
    } else if off > 1 && tot > 0 {
        let _ = writeln!(out, "… end of file (showing lines {off}..{tot} of {tot})");
    }
    Out::ok(if out.is_empty() {
        "(empty file)".into()
    } else {
        out
    })
}
fn render_in_memory_read(
    (path, rel, text, st): (PathBuf, &str, String, [u8; 32]),
    args: &Value,
    ranges: Option<&[Span]>,
    (caps, max_b): (OutputCaps, usize),
) -> Out {
    let (fb, has_nul) = (text.len(), memchr(0, text.as_bytes()).is_some());
    let (ls, tot) = CachedLines::from_owned(text, false);
    if tot == 0 {
        let snap = if ranges.is_some() {
            ReadSnapshot::ranged((path, st), Default::default(), Vec::new(), (0, fb, false))
        } else {
            let (off, lim, _, asked, _) = parse_read_window(args, caps);
            ReadSnapshot {
                path,
                stamp: st,
                file_bytes: fb,
                reached_eof: true,
                is_explicit_window: asked,
                req_window: Some((off, lim)),
                ..Default::default()
            }
        };
        return Out {
            ok: true,
            output: "(empty file)".into(),
            read_snapshots: vec![snap],
            ..Default::default()
        };
    }
    let full_b = max_b >= caps.read_bytes();
    let (mut o, mut sp, eof_r, rem_s, mut snap) = if let Some(rr) = ranges {
        let mut mg = normalize_read_ranges(rr, tot);
        let eof = mg.is_empty().then(|| {
            mg.push((eof_clamp_tail_start(tot, EOF_CLAMP_TAIL_LINES), tot));
            rr.iter().map(|&(s, _)| s).min().unwrap_or(1)
        });
        let (out, sp, cut) = emit_in_memory_ranges(&ls, &mg, max_b, MAX_READ_LINES, true);
        let sn = ReadSnapshot::ranged(
            (path, st),
            ls.clone().into_cached(),
            sp.clone(),
            (tot, fb, cut.is_some()),
        );
        (
            finish_read_output(true, (0, 0), out, cut, (rel, tot)),
            sp,
            eof,
            cut.is_some().then_some((mg, MAX_READ_LINES, true)),
            sn,
        )
    } else {
        let (mut off, mut lim, tl, asked, ll) = parse_read_window(args, caps);
        let bare_lock = !asked && is_lock_or_minified(&path);
        if bare_lock {
            lim = lim.min(LOCKFILE_PREVIEW_LINES);
        }
        let eof = if let Some(n) = ll {
            (off, lim) = (eof_clamp_tail_start(tot, n), n);
            None
        } else {
            (off > tot).then(|| {
                let q = off;
                (off, lim) = (eof_clamp_tail_start(tot, tl), tl);
                q
            })
        };
        let (ol, ob) = caps.outline_limits(max_b);
        let head_lines = caps.outline_head_lines();
        let syms = if !asked && !bare_lock && tot > ol && fb > ob {
            scan_structural_symbols(&ls.str_refs())
        } else {
            Vec::new()
        };
        let use_ol = syms.iter().any(|s| s.start > head_lines);
        let (hc, el) = if use_ol {
            (
                max_b.saturating_sub(OUTLINE_MAX_BYTES.min(max_b / 3)),
                head_lines,
            )
        } else {
            (max_b, lim)
        };
        let mut eb = (off - 1).saturating_add(el).min(tot);
        let (mut out, mut sp, mut cut) = emit_in_memory_ranges(&ls, &[(off, eb)], hc, el, false);
        let otail = (use_ol && sp.last().is_some_and(|&(_, e)| e >= off))
            .then(|| {
                build_outline_section(
                    &syms,
                    sp.last().unwrap().1,
                    tot,
                    max_b.saturating_sub(out.len()),
                )
            })
            .flatten();
        let outlined = otail.is_some();
        if use_ol && !outlined {
            eb = (off - 1).saturating_add(lim).min(tot);
            (out, sp, cut) = emit_in_memory_ranges(&ls, &[(off, eb)], max_b, lim, false);
        }
        let cap = !outlined && cut.is_some();
        let lcap = asked
            && !outlined
            && !cap
            && tot > eb
            && arg_pos(args, "limit").is_none_or(|l| l as usize > MAX_READ_LINES);
        let sn = ReadSnapshot {
            path,
            stamp: st,
            lines: ls.clone().into_cached(),
            shown_spans: sp.clone(),
            total_lines: tot,
            file_bytes: fb,
            reached_eof: !cap && !outlined && tot <= eb,
            byte_capped: cap && full_b,
            outlined_unranged: outlined,
            outlined_full: outlined && full_b,
            is_explicit_window: asked,
            req_window: (!outlined).then_some((off, lim)),
            ..Default::default()
        };
        let o = match otail {
            Some(t) => {
                out.push_str(&t);
                Out::ok(out)
            }
            None => finish_read_output(false, (off, lim), out, cut, (rel, tot)),
        };
        (
            o,
            sp,
            eof,
            (asked && (cap || lcap)).then(|| (vec![(off, eb)], lim, false)),
            sn,
        )
    };
    if o.ok {
        let after = sp.last().map_or(0, |&(_, e)| e);
        if let Some((rsp, rlim, hdr)) = rem_s.filter(|_| after < tot && max_b >= 128) {
            let (rcap, syms) = (
                1_536.min(max_b / 2),
                scan_structural_symbols(&ls.str_refs()),
            );
            let er = eof_r.map_or(0, |r| eof_clamp_header(r, tot, Some((tot, tot))).len());
            if let Some(sec) = build_outline_section(&syms, after, tot, rcap) {
                if o.output.len() + sec.len() + er <= max_b {
                    o.output.push_str(&sec);
                } else {
                    let (mut o2, sp2, c2) = emit_in_memory_ranges(
                        &ls,
                        &rsp,
                        max_b.saturating_sub(rcap + er + 96),
                        rlim,
                        hdr,
                    );
                    push_output_limit_trailer(&mut o2, c2, tot);
                    if let Some(s2) = sp2.last().filter(|&&(_, a)| a < tot).and_then(|&(_, a)| {
                        build_outline_section(
                            &syms,
                            a,
                            tot,
                            max_b.saturating_sub(o2.len() + er).min(rcap),
                        )
                    }) {
                        o2.push_str(&s2);
                        (o.output, sp) = (o2, sp2);
                        snap.shown_spans = sp.clone();
                        snap.reached_eof = false;
                        snap.byte_capped = c2.is_some() && (hdr || full_b);
                    }
                }
            }
        }
        if let Some(r) = eof_r {
            o.output = format!(
                "{}{}",
                eof_clamp_header(r, tot, sp.first().copied()),
                o.output
            );
        }
        if !has_nul {
            o.read_snapshots.push(snap);
        }
    }
    o
}
fn image_disabled_err(rel: &str, mime: &str, bytes: &[u8]) -> String {
    let dims = image_size(bytes).map_or_else(String::new, |(w, h)| format!(", {w}x{h}"));
    format!(
        "{rel} is an image ({mime}{dims}); image viewing is disabled for this model — inspect pixels programmatically"
    )
}
fn read_single_file(
    root: &Path,
    args: &Value,
    (caps, max_b): (OutputCaps, usize),
    il: ReadImageLimits,
    cancel: &CancelToken,
) -> Res<Out> {
    let rel = file_path_arg(args).ok_or("missing required argument: path")?;
    let (symbol, ranges, path) = (
        str_nonempty(&args["symbol"]),
        parse_read_ranges(args)?,
        resolve_read_path(root, rel)?,
    );
    let rerr = |e: io::Error| {
        if e.kind() == io::ErrorKind::InvalidData {
            format!("{rel} is not a UTF-8 text file")
        } else {
            format!("cannot read {rel}: {e}")
        }
    };
    let (mut file, meta) = open_regular(&path).map_err(|e| match e {
        NotRegular::Directory => format!("{rel} is a directory; use list_dir to see its entries"),
        NotRegular::Io(e) if e.kind() == io::ErrorKind::NotFound => format!(
            "{}{}",
            NotRegular::Io(e).message(rel),
            enoent_sibling_hint(root, &path)
        ),
        other => other.message(rel),
    })?;
    let (st0, raw0) = (stat_stamp(&meta), raw_fd_stamp(&meta));
    if meta.len() <= MAX_FILE_BYTES {
        let raw = read_bytes_bounded(&mut file, meta.len(), MAX_FILE_BYTES).map_err(rerr)?;
        if let Some(mime) =
            image_mime(&raw).filter(|_| raw.len() >= 12 || std::str::from_utf8(&raw).is_err())
        {
            return if caps.images {
                render_image_read_outcome(rel, mime, raw.len() as u64, raw, il)
            } else {
                Err(image_disabled_err(rel, mime, &raw))
            };
        }
        if raw.len() as u64 <= MAX_FILE_BYTES {
            let text = String::from_utf8(raw)
                .map_err(|e| rerr(io::Error::new(io::ErrorKind::InvalidData, e)))?;
            let (stamp, post) = (sha256_bytes(text.as_bytes()), file.metadata().ok());
            let fd_st = raw0.filter(|b| post.as_ref().and_then(raw_fd_stamp) == Some(*b));
            cache_stat(
                &path,
                st0.filter(|b| post.as_ref().and_then(stat_stamp) == Some(*b)),
                stamp,
            );
            let sym_ranges = if let Some(q) = symbol.filter(|_| ranges.is_none()) {
                let ls: Vec<&str> = text.lines().collect();
                let syms = scan_structural_symbols(&ls);
                let fmt_list = |xs: &[(String, usize, usize)]| {
                    xs.iter()
                        .map(|(l, s, e)| format!("{l} L{s}-{e}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                match resolve_symbol_in_lines(&ls, &syms, q) {
                    SymbolResolve::Unique(sr) => Some(sr),
                    SymbolResolve::Ambiguous(xs) => {
                        return Ok(Out::ok(format!(
                            "ambiguous symbol {q:?} in {rel} ({} matches): {}",
                            xs.len(),
                            fmt_list(&xs)
                        )))
                    }
                    SymbolResolve::NotFound(av) => {
                        let hint = if av.is_empty() {
                            String::new()
                        } else {
                            format!("; available: {}", fmt_list(&av))
                        };
                        return Err(format!("symbol {q:?} not found in {rel}{hint}"));
                    }
                }
            } else {
                ranges
            };
            let mut out = render_in_memory_read(
                (path, rel, text, stamp),
                args,
                sym_ranges.as_deref(),
                (caps, max_b),
            );
            for s in &mut out.read_snapshots {
                s.fd_stamp = fd_st;
            }
            return Ok(out);
        }
        io::Seek::seek(&mut file, io::SeekFrom::Start(0)).map_err(rerr)?;
    } else {
        let mut head = [0u8; 12];
        if file.read_exact(&mut head).is_ok()
            && io::Seek::seek(&mut file, io::SeekFrom::Start(0)).is_ok()
        {
            if let Some(mime) = image_mime(&head) {
                if !caps.images {
                    let hdr = read_bytes_bounded(&mut file, meta.len(), 64 * 1024).unwrap_or_default();
                    return Err(image_disabled_err(rel, mime, &hdr));
                }
                if meta.len() > MAX_IMAGE_FILE_BYTES {
                    return Err(img_omitted(rel, meta.len(), IMG_TOO_BIG));
                }
                return render_image_read_outcome(
                    rel,
                    mime,
                    meta.len(),
                    read_bytes_bounded(&mut file, meta.len(), MAX_IMAGE_FILE_BYTES)
                        .map_err(rerr)?,
                    il,
                );
            }
        }
    }
    if symbol.is_some() && ranges.is_none() {
        return Err(format!(
            "symbol lookup requires a file <= {} MB; use offset/limit or grep",
            MAX_FILE_BYTES as f64 / 1e6
        ));
    }
    let serr = |e: io::Error| {
        if cancel.is_cancelled() {
            "tool cancelled by user".into()
        } else {
            rerr(e)
        }
    };
    let (hdr, rrs, mut elim, tl, ll, mut eoff) = if let Some(rr) = ranges {
        (true, rr, MAX_READ_LINES, EOF_CLAMP_TAIL_LINES, None, 0)
    } else {
        let (off, lim, tl, asked, ll) = parse_read_window(args, caps);
        if asked {
            (
                false,
                vec![(off, off.saturating_add(lim) - 1)],
                lim,
                tl,
                ll,
                off,
            )
        } else if is_lock_or_minified(&path) {
            (
                false,
                vec![(1, LOCKFILE_PREVIEW_LINES)],
                LOCKFILE_PREVIEW_LINES,
                tl,
                None,
                1,
            )
        } else {
            return Err(format!(
                "file too large ({} bytes); read a range of lines with offset and limit",
                meta.len()
            ));
        }
    };
    let mut sr = stream_ranges(file, &rrs, (max_b, elim, hdr), cancel).map_err(serr)?;
    let mut clamped = None;
    if sr.total > 0 && sr.shown_spans.is_empty() && sr.cut_at.is_none() {
        let (req, start) = (
            rrs.iter().map(|&(s, _)| s).min().unwrap_or(1),
            eof_clamp_tail_start(sr.total, tl),
        );
        if let Ok((f2, _)) = open_regular(&path) {
            sr = stream_ranges(f2, &[(start, sr.total)], (max_b, tl, hdr), cancel).map_err(serr)?;
            (eoff, elim) = (start, tl);
            if ll.is_none() && sr.total > 0 && start <= sr.total {
                clamped = Some(req);
            }
        } else if hdr {
            return Err(format!("range start {req} is past the end of {rel} ({} lines); retry with smaller line numbers", sr.total));
        }
    }
    if sr.total == 0 {
        return Ok(Out::ok("(empty file)".into()));
    }
    let mut o = finish_read_output(hdr, (eoff, elim), sr.output, sr.cut_at, (rel, sr.total));
    if let Some(r) = clamped.filter(|_| o.ok) {
        o.output = format!(
            "{}{}",
            eof_clamp_header(r, sr.total, sr.shown_spans.first().copied()),
            o.output
        );
    }
    Ok(o)
}
pub(crate) enum NotRegular {
    Directory,
    Special(&'static str),
    Io(io::Error),
}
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
    if let Some(bad) = fs::symlink_metadata(path).ok().as_ref().and_then(not_regular) {
        return Err(bad);
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.kind() != io::ErrorKind::NotFound {
            if let Some(bad) = fs::symlink_metadata(path).ok().as_ref().and_then(not_regular) {
                return bad;
            }
        }
        NotRegular::Io(e)
    })?;
    let meta = file.metadata().map_err(NotRegular::Io)?;
    not_regular(&meta).map_or(Ok((file, meta)), Err)
}
pub(crate) fn open_regular_following_links(
    path: &Path,
) -> Result<(fs::File, fs::Metadata), NotRegular> {
    match open_regular(path) {
        Err(NotRegular::Special("symlink")) => {
            let canon = fs::canonicalize(path).map_err(NotRegular::Io)?;
            open_regular(&canon)
        }
        other => other,
    }
}
fn not_regular(meta: &fs::Metadata) -> Option<NotRegular> {
    let k = meta.file_type();
    if k.is_file() {
        return None;
    }
    if k.is_dir() {
        return Some(NotRegular::Directory);
    }
    #[cfg(unix)]
    let name = {
        use std::os::unix::fs::FileTypeExt;
        match () {
            _ if k.is_symlink() => "symlink",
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
    let mut raw =
        Vec::with_capacity(usize::try_from(len_hint).unwrap_or(0).min(16 * 1024 * 1024) + 1);
    file.read_to_end(&mut raw)?;
    String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
fn write_regular(
    path: &Path,
    rel: &str,
    bytes: &[u8],
    create_mode: u32,
    preserve_hardlinks: bool,
) -> Result<(), String> {
    let unchanged = |e: io::Error| format!("cannot write {rel}: {e}; {rel} is unchanged");
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOFOLLOW);
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return crate::sessions::replace_atomic_opts(path, bytes, create_mode, false, |_| {
                Ok(())
            })
            .map_err(|e| format!("cannot write {rel}: {e}; {rel} was not created"));
        }
        Err(e) => {
            return Err(fs::symlink_metadata(path)
                .ok()
                .as_ref()
                .and_then(not_regular)
                .map_or_else(|| unchanged(e), |k| k.message(rel)))
        }
    };
    let meta = file.metadata().map_err(unchanged)?;
    if let Some(k) = not_regular(&meta) {
        return Err(k.message(rel));
    }
    #[cfg(unix)]
    let other_links = std::os::unix::fs::MetadataExt::nlink(&meta) > 1;
    #[cfg(not(unix))]
    let other_links = false;
    if !(other_links && preserve_hardlinks) {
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
            Err(e) if other_links => return Err(unchanged(e)),
            Err(_) if !ready => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
                ) => {}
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
    let (tfd, p) = (target.as_raw_fd(), ACCESS.as_ptr());
    let acl = usize::try_from(unsafe { libc::fgetxattr(tfd, p, std::ptr::null_mut(), 0) })
        .map_err(|_| io::Error::last_os_error())
        .and_then(|sz| {
            let mut v = vec![0u8; sz];
            let rd =
                usize::try_from(unsafe { libc::fgetxattr(tfd, p, v.as_mut_ptr().cast(), v.len()) })
                    .map_err(|_| io::Error::last_os_error())?;
            v.truncate(rd);
            Ok(v)
        });
    match acl {
        Ok(acl)
            if unsafe {
                libc::fsetxattr(tmp.as_raw_fd(), p, acl.as_ptr().cast(), acl.len(), 0)
            } == -1 =>
        {
            Err(io::Error::last_os_error())
        }
        Ok(_) => Ok(()),
        Err(e) if none(&e) => {
            if unsafe { libc::fremovexattr(tmp.as_raw_fd(), p) } == -1 {
                let err = io::Error::last_os_error();
                if !none(&err) {
                    return Err(err);
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}
#[cfg(target_vendor = "apple")]
fn take_acl(tmp: &fs::File, target: &fs::File) -> io::Result<()> {
    if has_acl(target)? || has_acl(tmp)? {
        return Err(io::Error::other("an access control list cannot be copied"));
    }
    Ok(())
}
#[cfg(target_vendor = "apple")]
fn has_acl(file: &fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut w = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_EXTENDED_SECURITY,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = [0u8; 256];
    if unsafe {
        libc::fgetattrlist(
            file.as_raw_fd(),
            (&raw mut w).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            0,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    let word = |at: usize| Some(u32::from_ne_bytes(reply.get(at..at + 4)?.try_into().ok()?));
    let count = word(4)
        .and_then(|o| usize::try_from(o as i32).ok())
        .and_then(|o| word(4 + o + 36));
    match (word(8), count) {
        (Some(0), _) | (Some(_), Some(0 | u32::MAX)) => Ok(false),
        (Some(_), Some(_)) => Ok(true),
        _ => Err(io::Error::other("an access control list that does not fit")),
    }
}
#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn take_acl(_: &fs::File, _: &fs::File) -> io::Result<()> {
    Ok(())
}
#[cfg(all(test, unix))]
thread_local! { static CREATED_MODE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) }; }
fn write_in_place(
    p: &Path,
    mut file: fs::File,
    m: &fs::Metadata,
    rel: &str,
    bytes: &[u8],
) -> Res<()> {
    use io::{Seek, Write};
    const MAX_IN_PLACE_BACKUP: u64 = 16 * 1024 * 1024;
    let old = (m.len() <= MAX_IN_PLACE_BACKUP)
        .then(|| open_regular(p).ok())
        .flatten()
        .filter(|(_, s)| same_file(s, m) && s.len() <= MAX_IN_PLACE_BACKUP)
        .and_then(|(r, s)| {
            let mut buf = Vec::with_capacity(s.len() as usize);
            r.take(MAX_IN_PLACE_BACKUP + 1)
                .read_to_end(&mut buf)
                .ok()
                .filter(|&n| n as u64 <= MAX_IN_PLACE_BACKUP)
                .map(|_| buf)
        });
    let Some(old) = old else {
        return Err(format!("cannot write {rel} in place: its contents could not be read to put back if the write failed; {rel} is unchanged"));
    };
    let overwrite = |f: &mut fs::File, bs: &[u8]| {
        #[expect(
            clippy::disallowed_methods,
            reason = "a failed write in place puts back the bytes read above"
        )]
        f.set_len(0)?;
        f.rewind()?;
        f.write_all(bs)?;
        crate::sessions::sync(f, Path::new(rel))
    };
    let Err(e) = overwrite(&mut file, bytes) else {
        return Ok(());
    };
    Err(match overwrite(&mut file, &old) {
        Ok(()) => format!("cannot write {rel}: {e}; its old contents were written back"),
        Err(again) => format!("cannot write {rel}: {e}, and writing its old contents back failed too ({again}), so it may be partly written"),
    })
}
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}
fn skip_newlines(reader: &mut impl io::BufRead, limit: usize) -> io::Result<usize> {
    let (mut n, mut partial) = (0usize, false);
    while n < limit {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(n + usize::from(partial));
        }
        let used = if limit - n > chunk.len() {
            n += count_nl(chunk);
            partial = *chunk.last().unwrap() != b'\n';
            chunk.len()
        } else {
            let stop = memchr_iter(b'\n', chunk)
                .find(|_| {
                    n += 1;
                    n >= limit
                })
                .map(|p| p + 1);
            partial = stop.is_none() && *chunk.last().unwrap() != b'\n';
            stop.unwrap_or(chunk.len())
        };
        reader.consume(used);
    }
    Ok(n)
}
struct Cancellable<'a> {
    file: fs::File,
    cancel: &'a CancelToken,
}
impl io::Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("tool cancelled by user"));
        }
        self.file.read(buf)
    }
}
fn next_line(
    reader: &mut impl io::BufRead,
    kept: &mut Vec<u8>,
    keep: usize,
) -> io::Result<Option<usize>> {
    kept.clear();
    let (mut len, mut last) = (0, None);
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((len > 0).then_some(len));
        }
        let nl = memchr(b'\n', chunk);
        let body = &chunk[..nl.unwrap_or(chunk.len())];
        kept.extend_from_slice(&body[..body.len().min(keep.saturating_sub(kept.len()))]);
        len += body.len();
        last = body.last().copied().or(last);
        let used = nl.map_or(chunk.len(), |i| i + 1);
        reader.consume(used);
        if nl.is_some() {
            if last == Some(b'\r') {
                len -= 1;
                kept.truncate(len);
            }
            return Ok(Some(len));
        }
    }
}
fn push_numbered_line(out: &mut String, n: usize, sep: &str, line: &str, len: usize, cap: usize) {
    if len > cap {
        let end = floor_char_boundary(line, cap);
        let _ = writeln!(
            out,
            "{n}{sep}{}… [line clipped; {} more bytes]",
            &line[..end],
            len - end
        );
    } else {
        let _ = writeln!(out, "{n}{sep}{line}");
    }
}
pub(crate) const DIFF_BUDGET: Duration = Duration::from_millis(200);
fn compact_diag(text: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(max_lines)
        .map(|l| truncate(l, 160))
        .collect();
    (!lines.is_empty()).then(|| truncate(&lines.join(" | "), 300))
}
static DELIM_LUT: [u8; 256] = {
    let (mut t, mut k) = ([0u8; 256], 0);
    while k < 9 {
        t[b"\n\"'()[]{}"[k] as usize] |= 1;
        k += 1;
    }
    k = 0;
    while k < 5 {
        t[b" \t\r\x0b\x0c"[k] as usize] |= 64;
        t[b"/#rR`"[k] as usize] |= 2 << k;
        k += 1;
    }
    t
};
fn check_delimiter_balance(ext: &str, s: &str) -> Option<String> {
    let (py, rs, go) = (ext == "py", ext == "rs", ext == "go");
    let (js, jsx, cpp) = (
        has_tok("js|mjs|ts|tsx|jsx", ext),
        matches!(ext, "tsx" | "jsx"),
        has_tok("c|h|cpp|cc", ext),
    );
    let mask = 1
        | [2, 4][usize::from(py)]
        | (u8::from(rs) << 3)
        | (u8::from(cpp) << 4)
        | (u8::from(go || js) << 5);
    let (b, mut i, mut ln, mut prev, mut stk) =
        (s.as_bytes(), 0, 1usize, b'\n', Vec::<(u8, usize)>::new());
    let close_of = |o: u8| o + 1 + u8::from(o != b'(');
    let skip = |i: &mut usize, ln: &mut usize, end: &[u8], esc: bool| {
        while let Some(off) = if esc {
            memchr2(end[0], b'\\', &b[*i..])
        } else {
            memchr(end[0], &b[*i..])
        } {
            *ln += count_nl(&b[*i..*i + off]);
            *i += off;
            if b[*i..].starts_with(end) && !(esc && b[*i] == b'\\') {
                *i += end.len();
                return;
            }
            let step = 1 + usize::from(esc && b[*i] == b'\\' && *i + 1 < b.len());
            *ln += usize::from(b[*i + step - 1] == b'\n');
            *i += step;
        }
        *ln += count_nl(&b[*i..]);
        *i = b.len();
    };
    while i < b.len() {
        while i < b.len() && (DELIM_LUT[b[i] as usize] & mask) == 0 {
            if js && (DELIM_LUT[b[i] as usize] & 64) == 0 {
                prev = b[i];
            }
            i += 1;
        }
        let Some(&c) = b.get(i) else { break };
        let r = &b[i..];
        match c {
            b'\n' => (ln, prev, i) = (ln + 1, c, i + 1),
            b'(' | b'[' | b'{' => {
                if !jsx || c == b'{' {
                    stk.push((c, ln));
                }
                (prev, i) = (c, i + 1);
            }
            b')' | b']' | b'}' => {
                if !jsx || c == b'}' {
                    match stk.pop() {
                        Some((o, _)) if close_of(o) == c => {}
                        Some((o, ol)) => return Some(format!("unmatched '{}' at line {ln} (expected '{}' for '{}' opened at line {ol})", c as char, close_of(o) as char, o as char)),
                        None => return Some(format!("unexpected '{}' at line {ln}", c as char)),
                    }
                }
                (prev, i) = (c, i + 1);
            }
            b'#' | b'/' if (c == b'#' && py) || (c == b'/' && !py && r.starts_with(b"//")) => {
                i += memchr(b'\n', r).unwrap_or(r.len())
            }
            b'/' if !py && r.starts_with(b"/*") => {
                let mut d = 1usize;
                i += 2;
                while i < b.len() && d > 0 {
                    if rs && b[i..].starts_with(b"/*") {
                        (d, i) = (d + 1, i + 2);
                    } else if b[i..].starts_with(b"*/") {
                        (d, i) = (d - 1, i + 2);
                    } else {
                        (ln, i) = (ln + usize::from(b[i] == b'\n'), i + 1);
                    }
                }
            }
            b'/' if js && b"=([,:;!&|?{}\n".contains(&prev) => {
                let (mut j, mut cls) = (i + 1, false);
                while j < b.len() && b[j] != b'\n' {
                    if b[j] == b'\\' {
                        j += 2;
                    } else if b[j] == b'/' && !cls {
                        (i, prev) = (j + 1, b'/');
                        break;
                    } else {
                        if matches!(b[j], b'[' | b']') {
                            cls = b[j] == b'[';
                        }
                        j += 1;
                    }
                }
                if i <= j {
                    (prev, i) = (c, i + 1);
                }
            }
            b'r' if rs
                && matches!(r.get(1), Some(b'"' | b'#'))
                && (i == 0
                    || !b[i - 1].is_ascii_alphanumeric()
                    || matches!(b[i - 1], b'b' | b'c')) =>
            {
                let h = r[1..].iter().take_while(|&&x| x == b'#').count();
                if r.get(1 + h) == Some(&b'"') {
                    let mut end = vec![b'#'; h + 1];
                    end[0] = b'"';
                    (i, prev) = (i + 2 + h, b'"');
                    skip(&mut i, &mut ln, &end, false);
                } else {
                    i += 1;
                }
            }
            b'R' if cpp && r.starts_with(b"R\"") => {
                let d = r[2..].iter().take(17).take_while(|&&x| x != b'(' && x != b'\n').count();
                if d <= 16 && r.get(2 + d) == Some(&b'(') {
                    (i, prev) = (i + 3 + d, b'"');
                    skip(&mut i, &mut ln, &[b")", &r[2..2 + d], b"\""].concat(), false);
                } else {
                    (prev, i) = (c, i + 1);
                }
            }
            b'`' if go || js => {
                let mut tb = 0usize;
                (i, prev) = (i + 1, b'`');
                while i < b.len() {
                    if js && b[i] == b'\\' && i + 1 < b.len() {
                        (ln, i) = (ln + usize::from(b[i + 1] == b'\n'), i + 2);
                    } else if js && b[i..].starts_with(b"${") {
                        (tb, i) = (tb + 1, i + 2);
                    } else if js && tb > 0 && matches!(b[i], b'{' | b'}') {
                        (tb, i) = (if b[i] == b'{' { tb + 1 } else { tb - 1 }, i + 1);
                    } else if tb == 0 && b[i] == b'`' {
                        i += 1;
                        break;
                    } else {
                        (ln, i) = (ln + usize::from(b[i] == b'\n'), i + 1);
                    }
                }
            }
            b'"' | b'\'' if py && r.starts_with(&[c, c, c]) => {
                (i, prev) = (i + 3, c);
                skip(&mut i, &mut ln, &[c, c, c], true);
            }
            b'\'' if rs => {
                let mut j = i + 1;
                if b.get(j) == Some(&b'\\') {
                    j += 2;
                    while j < b.len() && !matches!(b[j], b'\'' | b'\n') && j - i <= 12 {
                        j += 1;
                    }
                } else if j < b.len() && b[j] != b'\n' {
                    j += s[j..].chars().next().map_or(1, char::len_utf8);
                }
                if b.get(j) == Some(&b'\'') {
                    (prev, i) = (b'\'', j + 1);
                } else {
                    i += 1;
                }
            }
            b'\''
                if cpp
                    && i > 0
                    && b[i - 1].is_ascii_hexdigit()
                    && r.get(1).is_some_and(u8::is_ascii_hexdigit) =>
            {
                i += 1
            }
            b'"' | b'\'' => {
                (i, prev) = (i + 1, c);
                while i < b.len() {
                    let Some(off) = memchr3(c, b'\\', b'\n', &b[i..]) else {
                        i = b.len();
                        break;
                    };
                    i += off;
                    if b[i] == b'\\' {
                        i += 2;
                    } else {
                        i += usize::from(b[i] == c);
                        break;
                    }
                }
            }
            _ => {
                if !c.is_ascii_whitespace() {
                    prev = c;
                }
                i += 1;
            }
        }
    }
    stk.last()
        .map(|&(o, ol)| format!("unclosed '{}' opened at line {ol}", o as char))
}
fn run_tier1_syntax_check_opts(
    program: &Path,
    args: &[&OsStr],
    max_lines: usize,
    timeout_ms: u64,
) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stderr = child.stderr.take()?;
    #[cfg(unix)]
    let fd = {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stderr);
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        fd
    };
    let (dl, max_buf, mut buf, mut tmp) = (
        Instant::now() + Duration::from_millis(timeout_ms),
        (max_lines * 512).max(4096),
        Vec::new(),
        [0u8; 1024],
    );
    let mut drain = |b: &mut Vec<u8>| {
        while b.len() < max_buf {
            match stderr.read(&mut tmp) {
                Ok(n) if n > 0 => b.extend_from_slice(&tmp[..n]),
                _ => break,
            }
        }
    };
    let status = loop {
        drain(&mut buf);
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                };
                #[cfg(unix)]
                {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(
                            &raw mut pfd,
                            1,
                            (rem.as_millis().min(20) as libc::c_int).max(1),
                        );
                    }
                }
                #[cfg(not(unix))]
                std::thread::sleep(rem.min(Duration::from_millis(5)));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    drain(&mut buf);
    (!status.success())
        .then(|| compact_diag(&String::from_utf8_lossy(&buf), max_lines))
        .flatten()
}
fn tier1_bin(i: usize, name: &str) -> Option<&'static PathBuf> {
    static BINS: [OnceLock<Option<PathBuf>>; 4] = [const { OnceLock::new() }; 4];
    BINS[i]
        .get_or_init(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|d| d.is_absolute())
                .map(|d| d.join(name))
                .find(|p| p.is_file())
        })
        .as_ref()
}
fn warm_syntax_check(kind: WorkerKind, path: &Path) -> Option<Option<String>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let in_blk = IN_BLOCKING_TOOL.with(std::cell::Cell::get);
    if !in_blk && handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return None;
    }
    let has_bin = match kind {
        WorkerKind::Python => tier1_bin(0, "python3"),
        WorkerKind::Node => tier1_bin(2, "node"),
        _ => None,
    }
    .is_some();
    if !has_bin {
        return Some(None);
    }
    let run = || handle.block_on(crate::worker::syntax_check(kind, path, ""));
    match if in_blk {
        run()
    } else {
        tokio::task::block_in_place(run)
    } {
        Ok(()) => Some(None),
        Err(e) if any_pfx(&e, "failed to start worker |timed out after |worker ") => None,
        Err(e) => {
            let mut s = e.trim();
            if let Some(i) = s.find("in <module> ") {
                s = s[i + 12..].trim();
            }
            if let Some(i) = [" at new Script", " at Object.", " at node:"]
                .iter()
                .find_map(|p| s.find(p))
            {
                if !s[..i].trim().is_empty() {
                    s = s[..i].trim();
                }
            }
            Some(compact_diag(s, 3))
        }
    }
}
fn batch_py_tier1_checks(items: &[&Path]) -> HashMap<PathBuf, String> {
    let (mut diags, mut warm_ok) = (HashMap::new(), !items.is_empty());
    for &p in items {
        match warm_syntax_check(WorkerKind::Python, p) {
            Some(Some(d)) => {
                diags.insert(p.to_path_buf(), d);
            }
            Some(None) => {}
            None => {
                warm_ok = false;
                break;
            }
        }
    }
    if warm_ok {
        return diags;
    }
    diags.clear();
    let Some(py) = tier1_bin(0, "python3") else {
        return diags;
    };
    let script = OsStr::new("import sys\nrc=0\nfor p in sys.argv[1:]:\n try:\n  compile(open(p,'rb').read(), p, 'exec')\n except Exception as e:\n  sys.stderr.write(f'{p}\\t{type(e).__name__}: {e}\\n')\n  rc=1\nsys.exit(rc)\n");
    let mut args = vec![OsStr::new("-S"), OsStr::new("-c"), script];
    args.extend(items.iter().map(|p| p.as_os_str()));
    let ms = (400 + items.len() as u64 * 150).min(2000);
    if let Some(err) = run_tier1_syntax_check_opts(py, &args, items.len().max(3), ms) {
        for part in err.split(" | ") {
            if let Some((p, msg)) = part.split_once('\t') {
                diags.entry(PathBuf::from(p)).or_insert_with(|| msg.into());
            }
        }
        if diags.is_empty() {
            if let Some(&first) = items.first() {
                diags.insert(first.to_path_buf(), err);
            }
        }
    }
    diags
}
fn post_edit_diagnostic(path: &Path, content: &str, skip_tier1: bool) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "json" => {
            return serde_json::from_str::<serde::de::IgnoredAny>(content)
                .err()
                .and_then(|e| compact_diag(&format!("json: {e}"), 2))
        }
        "toml" => {
            return toml::from_str::<toml::Value>(content)
                .err()
                .and_then(|e| compact_diag(&format!("toml: {e}"), 3))
        }
        e if has_tok("rs|go|py|js|mjs|ts|tsx|jsx|c|h|cpp|cc|java", e) => {
            if let Some(err) = check_delimiter_balance(e, content) {
                return Some(err);
            }
        }
        _ => {}
    }
    if skip_tier1 {
        return None;
    }
    let (p, os) = (path.as_os_str(), OsStr::new);
    fn run(bin: &Path, a: &[&OsStr]) -> Option<String> {
        run_tier1_syntax_check_opts(bin, a, 3, 400)
    }
    match ext.as_str() {
        "py" => warm_syntax_check(WorkerKind::Python, path).unwrap_or_else(|| {
            run(
                tier1_bin(0, "python3")?,
                &[
                    os("-S"),
                    os("-c"),
                    os("import sys; compile(open(sys.argv[1],'rb').read(), sys.argv[1], 'exec')"),
                    p,
                ],
            )
        }),
        "go" => run(tier1_bin(1, "gofmt")?, &[os("-e"), p]),
        "js" | "mjs" => warm_syntax_check(WorkerKind::Node, path)
            .unwrap_or_else(|| run(tier1_bin(2, "node")?, &[os("--check"), p])),
        "bash" => run(tier1_bin(3, "bash")?, &[os("-n"), p]),
        "sh" => {
            let first = content.lines().next().unwrap_or("");
            let bin = if first.starts_with("#!") && first.contains("bash") {
                tier1_bin(3, "bash")?.as_path()
            } else {
                Path::new("/bin/sh")
            };
            run(bin, &[os("-n"), p])
        }
        _ => None,
    }
}
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n && a[i..i + 8] == b[i..i + 8] {
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}
fn common_suffix_len(a: &[u8], b: &[u8]) -> usize {
    let (la, lb) = (a.len(), b.len());
    let n = la.min(lb);
    let mut i = 0;
    while i + 8 <= n && a[la - i - 8..la - i] == b[lb - i - 8..lb - i] {
        i += 8;
    }
    while i < n && a[la - i - 1] == b[lb - i - 1] {
        i += 1;
    }
    i
}
fn changed_file(verb: &str, root: &Path, p: &Path, old: &str, new: &str, t1: bool) -> ToolOutcome {
    let (rel, dl, ob, nb) = (
        rel_display(root, p),
        Instant::now() + DIFF_BUDGET,
        old.as_bytes(),
        new.as_bytes(),
    );
    let pfx = common_prefix_len(ob, nb);
    let (old_mid, new_mid, skip) = if pfx == ob.len() && pfx == nb.len() {
        ("", "", 0)
    } else {
        let prev_nl = |n: usize| memrchr(b'\n', &ob[..n]).map_or(0, |i| i + 1);
        let mut s = prev_nl(pfx);
        for _ in 0..3 {
            s = prev_nl(s.saturating_sub(1));
        }
        let (or, nr) = (&ob[s..], &nb[s..]);
        let sfx = common_suffix_len(or, nr);
        let tail = or.len() - sfx;
        let keep = memchr_iter(b'\n', &or[tail..])
            .nth(3)
            .map_or(sfx, |i| i + 1);
        (
            &old[s..(s + tail + keep).min(old.len())],
            &new[s..(s + nr.len() - sfx + keep).min(new.len())],
            count_nl(&ob[..s]),
        )
    };
    let td = TextDiff::configure()
        .deadline(dl)
        .diff_lines(old_mid, new_mid);
    let gave_up = Instant::now() > dl;
    let (mut added, mut removed) = (0, 0);
    for op in td.ops().iter().filter(|o| o.tag() != DiffTag::Equal) {
        removed += op.old_range().len();
        added += op.new_range().len();
    }
    let anchor = if verb == "edited" && !gave_up {
        edit_anchor(&td, skip)
    } else {
        String::new()
    };
    let diff = if gave_up {
        format!("--- a/{rel}\n+++ b/{rel}\n(diff not shown: the change was too large to compare in time, so +{added} −{removed} may overcount)\n")
    } else {
        let raw = td
            .unified_diff()
            .context_radius(3)
            .header(&format!("a/{rel}"), &format!("b/{rel}"))
            .to_string();
        if skip > 0 && !raw.is_empty() {
            let shift = |t: &str| {
                let (a, b) = t[1..].split_once(',').unwrap_or((&t[1..], ""));
                let n = a.parse::<usize>().map_or(0, |n| n + skip);
                if b.is_empty() {
                    format!("{}{n}", &t[..1])
                } else {
                    format!("{}{n},{b}", &t[..1])
                }
            };
            let mut out = String::with_capacity(raw.len() + 32);
            for l in raw.split_inclusive('\n') {
                let mut it = l
                    .strip_prefix("@@ ")
                    .into_iter()
                    .flat_map(str::split_whitespace);
                if let (Some(a), Some(b), Some("@@")) = (it.next(), it.next(), it.next()) {
                    let _ = writeln!(out, "@@ {} {} @@", shift(a), shift(b));
                } else {
                    out.push_str(l);
                }
            }
            out
        } else {
            raw
        }
    };
    let mut summary = format!("{verb} {rel} (+{added} −{removed}){anchor}");
    if gave_up {
        summary.push_str(" · counts are an upper bound");
    }
    if verb != "deleted" {
        if let Some(diag) = post_edit_diagnostic(p, new, !t1) {
            let _ = write!(summary, "\n[diag: {diag}]");
        }
    }
    ToolOutcome {
        ok: true,
        output: summary,
        diff: Some(DiffInfo {
            path: rel,
            diff: truncate(&diff, 40_000),
            added,
            removed,
        }),
        ..Default::default()
    }
}
fn edit_anchor(diff: &TextDiff<'_, '_, '_, str>, line_offset: usize) -> String {
    let (mut ranges, mut ws, new) = (Vec::<(usize, usize)>::new(), false, diff.new_slices());
    let max = new.len().max(1);
    for op in diff.ops().iter().filter(|o| o.tag() != DiffTag::Equal) {
        let nr = op.new_range();
        let (s, e) = (
            nr.start.min(max - 1) + 1 + line_offset,
            nr.end.max(nr.start + 1).min(max) + line_offset,
        );
        if let Some(last) = ranges.last_mut().filter(|(_, pe)| s <= *pe + 1) {
            last.1 = last.1.max(e);
        } else {
            ranges.push((s, e));
        }
        ws |= new[nr]
            .iter()
            .any(|l| l.trim_end_matches(['\r', '\n']).ends_with([' ', '\t']));
    }
    if ranges.is_empty() {
        return String::new();
    }
    let mut out = String::from(" ");
    for (i, &(s, e)) in ranges.iter().take(3).enumerate() {
        let _ = write!(out, "{}L{s}", if i > 0 { ", " } else { "" });
        if e > s {
            let _ = write!(out, "-{e}");
        }
    }
    if ranges.len() > 3 {
        out.push_str(", ...");
    }
    if ws {
        out.push_str(", trailing ws");
    }
    out
}
pub(crate) fn create_mode_for(root: &Path, path: &Path, skip: bool) -> u32 {
    if skip {
        return 0o666;
    }
    let rel = rel_display(&canon_or(root), path);
    let rel = rel.strip_prefix("./").unwrap_or(&rel);
    if any_pfx(rel, ".openmax/tools/|.openmax/hooks/") && !ext_is_any(path, "toml|json|md|yaml|yml")
    {
        0o777
    } else {
        0o666
    }
}
#[cfg(test)]
pub(crate) fn write_file(root: &Path, args: &Value) -> ToolOutcome {
    write_file_with_policy(root, args, false)
}
fn write_file_with_policy(root: &Path, args: &Value, allow_outside_root: bool) -> ToolOutcome {
    let inner = || -> Result<ToolOutcome, String> {
        let rel = file_path_arg(args).ok_or("missing required argument: path")?;
        let content = args["content"]
            .as_str()
            .ok_or("missing required argument: content")?;
        let (scope, path) = resolve_scoped_path(root, rel, (true, allow_outside_root, false))?;
        let (existed, old) = match open_regular(&path) {
            Ok((mut f, m)) => (true, read_all_sized(&mut f, m.len()).unwrap_or_default()),
            Err(NotRegular::Io(e)) if e.kind() == io::ErrorKind::NotFound => (false, String::new()),
            Err(e) => return Err(e.message(rel)),
        };
        if let Some(p) = path.parent() {
            if !existed {
                fs::create_dir_all(p).map_err(|e| format!("cannot create directories: {e}"))?;
            }
            if !allow_outside_root
                && !p
                    .canonicalize()
                    .map_err(|e| format!("cannot resolve path: {e}"))?
                    .starts_with(&scope)
            {
                return Err(format!("path escapes the project root: {rel}"));
            }
        }
        write_regular(
            &path,
            rel,
            content.as_bytes(),
            create_mode_for(root, &path, existed),
            allow_outside_root,
        )?;
        let mut outcome = changed_file(
            "wrote",
            root,
            &path,
            &old,
            content,
            verify_command(args).is_none(),
        );
        outcome.read_snapshots.extend(make_mutation_snapshot(
            path,
            content.to_string(),
            true,
            None,
        ));
        Ok(outcome)
    };
    inner().unwrap_or_else(ToolOutcome::err)
}
fn hint_text(line: &str) -> &str {
    truncate_bytes(line.trim(), MAX_LINE_CHARS)
}
fn build_bp_mask(s: &[u8]) -> [u128; 128] {
    let mut p = [0u128; 128];
    for (i, &c) in s.iter().enumerate() {
        p[(c & 127) as usize] |= 1u128 << i;
    }
    p
}
fn bp_lcs_128(pm: &[u128; 128], hay: &[u8], lo: usize, hi: usize) -> usize {
    let mask = (!0u128).checked_shl(lo as u32).unwrap_or(0)
        & (!0u128).checked_shr((128 - hi) as u32).unwrap_or(0);
    let mut s = mask;
    for &c in hay {
        let u = s & pm[(c & 127) as usize];
        s = s.wrapping_add(u) | (s ^ u);
    }
    (hi - lo) - (s & mask).count_ones() as usize
}
fn line_similarity_opt(a: &str, b: &str, ascii: bool, min_s: f64, pm: Option<&[u128; 128]>) -> f64 {
    if a == b {
        return 1.0;
    }
    let total = char_len_fast(a) + char_len_fast(b);
    if total == 0 {
        return 0.0;
    }
    let mut pfx = common_prefix_len(a.as_bytes(), b.as_bytes());
    if !ascii {
        pfx = floor_char_boundary(a, pfx).min(floor_char_boundary(b, pfx));
    }
    let (ar, br) = (&a[pfx..], &b[pfx..]);
    let sfx = common_suffix_len(ar.as_bytes(), br.as_bytes());
    let (ae, be) = if ascii {
        (ar.len() - sfx, br.len() - sfx)
    } else {
        (
            ceil_char_boundary(ar, ar.len() - sfx),
            ceil_char_boundary(br, br.len() - sfx),
        )
    };
    let (am, bm) = (&ar[..ae], &br[..be]);
    let outer = char_len_fast(&a[..pfx]) + char_len_fast(&ar[ae..]);
    if (2 * (outer + char_len_fast(am).min(char_len_fast(bm)))) as f64 <= min_s * total as f64 {
        return 0.0;
    }
    let mid = if am.is_empty() || bm.is_empty() {
        0
    } else if let Some(pm) = pm {
        bp_lcs_128(pm, am.as_bytes(), pfx, pfx + be)
    } else if ascii && am.len().min(bm.len()) <= 128 {
        let (s, l) = if am.len() <= bm.len() {
            (am.as_bytes(), bm.as_bytes())
        } else {
            (bm.as_bytes(), am.as_bytes())
        };
        bp_lcs_128(&build_bp_mask(s), l, 0, s.len())
    } else {
        TextDiff::from_chars(am, bm)
            .iter_all_changes()
            .filter(|c| c.tag() == ChangeTag::Equal)
            .map(|c| char_len_fast(c.value()))
            .sum()
    };
    2.0 * (outer + mid) as f64 / total as f64
}
#[cfg(test)]
fn line_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (hint_text(a), hint_text(b));
    line_similarity_opt(a, b, a.is_ascii() && b.is_ascii(), 0.0, None)
}
fn byte_counts(text: &str) -> [u16; 256] {
    let mut c = [0u16; 256];
    for b in text.bytes() {
        c[usize::from(b)] = c[usize::from(b)].saturating_add(1);
    }
    c
}
fn char_len_fast(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}
#[cfg(test)]
fn similarity_ceiling(text: &str, key: &str, key_bytes: &[u16; 256]) -> f64 {
    let (mut left, mut shared) = (*key_bytes, 0usize);
    for b in text.bytes().map(usize::from) {
        if left[b] > 0 {
            left[b] -= 1;
            shared += 1;
        }
    }
    let total = char_len_fast(text) + char_len_fast(key);
    if total == 0 {
        1.0
    } else {
        2.0 * shared as f64 / total as f64
    }
}
fn scan_closest_line(
    content: &str,
    needle: &str,
    dl: Instant,
    cancel: &CancelToken,
) -> (usize, f64, Option<usize>) {
    let key = hint_text(needle);
    let (kb, cb, ascii) = (
        key.as_bytes(),
        content.as_bytes(),
        content.is_ascii() && key.is_ascii(),
    );
    let fast = ascii && kb.len() <= 128;
    let pm = if fast {
        build_bp_mask(kb)
    } else {
        [0u128; 128]
    };
    let (kc, kbs) = if fast {
        (kb.len(), [0u16; 256])
    } else {
        (char_len_fast(key), byte_counts(key))
    };
    let (mut bi, mut bs, mut cut, mut off, mut i) = (0usize, 0.0f64, None, 0usize, 0usize);
    while let Some((end, next, _)) = next_line_bounds(cb, off) {
        if i > 0 && (cancel.is_cancelled() || ((i == 1 || i & 63 == 0) && Instant::now() > dl)) {
            cut = Some(i);
            break;
        }
        let ht = hint_text(&content[off..end]);
        let hc = char_len_fast(ht);
        let tot = hc + kc;
        let mut pass = tot == 0 || (2 * hc.min(kc)) as f64 > bs * tot as f64;
        if pass && tot > 0 && !fast {
            let (mut left, mut sh) = (kbs, 0usize);
            for &b in ht.as_bytes() {
                if left[b as usize] > 0 {
                    left[b as usize] -= 1;
                    sh += 1;
                }
            }
            pass = 2.0 * sh as f64 > bs * tot as f64;
        }
        if pass {
            let sc = line_similarity_opt(ht, key, ascii, bs, fast.then_some(&pm));
            if sc > bs {
                bs = sc;
                bi = i;
            }
        }
        off = next;
        i += 1;
    }
    (bi, bs, cut)
}
pub(crate) const EDIT_MISS_MAX_BYTES: usize = 2_800;
const EDIT_MISS_CTX: usize = 6;
fn show_ws(s: &str) -> String {
    let lead = leading_indent(s);
    let rest = &s[lead.len()..];
    let core = rest.trim_end_matches([' ', '\t', '\r']);
    let mark = |w: &str| {
        let e = floor_char_boundary(w, 32);
        let mut m = w[..e]
            .replace('\t', "→")
            .replace(' ', "·")
            .replace('\r', "↵");
        if e < w.len() {
            m.push('…');
        }
        m
    };
    format!(
        "{}{}{}",
        mark(lead),
        truncate(core, 80),
        mark(&rest[core.len()..])
    )
}
fn ws_mismatch_note(a: &str, e: &str) -> String {
    if a == e || a.trim() != e.trim() {
        return String::new();
    }
    let (al, el) = (leading_indent(a), leading_indent(e));
    let kind = if al == el {
        "Trailing whitespace differs."
    } else if (al.contains('\t') && el.contains(' ')) || (el.contains('\t') && al.contains(' ')) {
        "Leading indentation differs (tabs vs spaces)."
    } else {
        "Leading indentation differs."
    };
    format!(
        " {kind} [ws expected: \"{}\" vs actual: \"{}\"]",
        show_ws(e),
        show_ws(a)
    )
}
pub(crate) fn format_miss_block(
    actual: &[&str],
    s: usize,
    old_l: usize,
    focus: usize,
    cap: usize,
) -> (String, Spans) {
    if actual.is_empty() {
        return (String::new(), Vec::new());
    }
    let end = (s + old_l + EDIT_MISS_CTX).min(actual.len());
    let mut best = (String::new(), Vec::new());
    for from in [
        s.saturating_sub(EDIT_MISS_CTX),
        focus.saturating_sub(EDIT_MISS_CTX),
        focus.min(actual.len() - 1),
    ] {
        let (mut blk, mut spans, mut hi, mut ecap) = (String::new(), Vec::new(), 0usize, cap);
        for (idx, &raw) in actual.iter().enumerate().take(end.max(from + 1)).skip(from) {
            let (prev, text) = (blk.len(), strip_line_ending(raw));
            let lim = if text.len() > 450 {
                ecap = ecap.min(1_490);
                450
            } else {
                MAX_LINE_CHARS
            };
            push_numbered_line(&mut blk, idx + 1, " ", text, text.len(), lim);
            if !raw.ends_with('\n') && idx + 1 == actual.len() {
                blk.push_str("[no newline at end of file]\n");
            }
            if hi > 0 && blk.len() > ecap {
                blk.truncate(prev);
                break;
            }
            if text.len() <= lim {
                merge_interval(&mut spans, idx + 1, idx + 1);
            }
            hi = idx + 1;
        }
        if hi > focus {
            return (blk, spans);
        }
        if best.0.is_empty() && hi > from {
            best = (blk, spans);
        }
    }
    best
}
pub(crate) fn closest_line_hint_until(
    content: &str,
    old: &str,
    dl: Instant,
    cancel: &CancelToken,
) -> (String, Spans) {
    let needle = old.lines().next().unwrap_or(old);
    let (mut bi, bs, cut) = scan_closest_line(content, needle, dl, cancel);
    if cut.is_none()
        && (hint_text(needle).len() < 8 || bs < 0.55)
        && !cancel.is_cancelled()
        && Instant::now() <= dl
    {
        if let Some((off, line)) = old
            .lines()
            .enumerate()
            .skip(1)
            .filter(|(_, l)| hint_text(l).len() >= 8)
            .max_by_key(|(_, l)| hint_text(l).len())
        {
            let (ai, asc, acut) = scan_closest_line(content, line, dl, cancel);
            if acut.is_none() && asc > bs && asc >= 0.55 {
                bi = ai.saturating_sub(off);
            }
        }
    }
    let actual: Vec<&str> = content.split_inclusive('\n').collect();
    let ws = actual.get(bi).map_or_else(String::new, |&l| {
        ws_mismatch_note(strip_line_ending(l), strip_line_ending(needle))
    });
    let scope = cut.map_or_else(String::new, |n| format!(" in lines 1-{n}"));
    let tail = "Read the file around that line if needed and retry with the exact text.";
    let hdr = format!(
        "old_string not found. Closest match{scope} is at line {}:{ws}\n",
        bi + 1
    );
    let (blk, spans) = format_miss_block(
        &actual,
        bi,
        old.lines().count().max(1),
        bi,
        EDIT_MISS_MAX_BYTES
            .saturating_sub(hdr.len() + tail.len())
            .max(256),
    );
    (format!("{hdr}{blk}{tail}"), spans)
}
fn split_line_ending(s: &str) -> (&str, &str) {
    s.strip_suffix("\r\n")
        .map(|b| (b, "\r\n"))
        .or_else(|| s.strip_suffix('\n').map(|b| (b, "\n")))
        .unwrap_or((s, ""))
}
fn strip_line_ending(s: &str) -> &str {
    split_line_ending(s).0
}
pub(crate) fn anchored_hint(
    content: &str,
    old: &str,
    until: Instant,
    cancel: &CancelToken,
) -> Option<(String, Spans)> {
    const UNSEEN: usize = usize::MAX;
    const DUP: usize = usize::MAX - 1;
    let exp: Vec<&str> = old.split_inclusive('\n').collect();
    if exp.len() < 2 || cancel.is_cancelled() || Instant::now() >= until {
        return None;
    }
    let stop = |i: usize| i & 1023 == 0 && (cancel.is_cancelled() || Instant::now() >= until);
    let act: Vec<&str> = content.split_inclusive('\n').collect();
    let f = exp[0];
    let f_amb = !f.trim().is_empty()
        && act
            .iter()
            .enumerate()
            .any(|(i, &l)| !stop(i) && l.ends_with(f) && l.trim() != f.trim());
    let mut cands: Vec<_> = exp
        .iter()
        .copied()
        .enumerate()
        .filter(|&(ei, e)| !e.trim().is_empty() && !(ei == 0 && f_amb))
        .collect();
    cands.sort_by_key(|&(ei, e)| (usize::from(ei != 0), Reverse(e.trim().len()), ei));
    let (mut exact, mut trimd) = (
        HashMap::with_capacity(cands.len()),
        HashMap::with_capacity(cands.len()),
    );
    for (i, &(_, e)) in cands.iter().enumerate() {
        if stop(i) {
            return None;
        }
        exact.insert(strip_line_ending(e), UNSEEN);
        trimd.insert(e.trim(), UNSEEN);
    }
    if exact.is_empty() {
        return None;
    }
    for (fi, &line) in act.iter().enumerate() {
        if stop(fi) {
            return None;
        }
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        for (m, k) in [(&mut exact, strip_line_ending(line)), (&mut trimd, t)] {
            if let Some(s) = m.get_mut(k) {
                *s = if *s == UNSEEN { fi } else { DUP };
            }
        }
    }
    let start = [
        (&exact, strip_line_ending as fn(&str) -> &str),
        (&trimd, str::trim),
    ]
    .into_iter()
    .find_map(|(m, k)| {
        cands
            .iter()
            .find_map(|&(ei, e)| m.get(k(e)).copied().filter(|&v| v < DUP)?.checked_sub(ei))
    })?;
    for (k, &e) in exp.iter().enumerate() {
        if stop(k) {
            return None;
        }
        let ln = start + k;
        let Some(&line) = act.get(ln) else {
            return Some((format!("old_string not found. The file ends at line {ln} before the requested block ends."), Vec::new()));
        };
        if if k + 1 == exp.len() && !e.ends_with('\n') {
            line.starts_with(e)
        } else {
            line == e
        } {
            continue;
        }
        let ws = ws_mismatch_note(strip_line_ending(line), strip_line_ending(e));
        let hdr = format!(
            "old_string not found. First difference at line {}.{ws} Current text:\n",
            ln + 1
        );
        let (blk, spans) = format_miss_block(
            &act,
            start,
            exp.len(),
            ln,
            EDIT_MISS_MAX_BYTES.saturating_sub(hdr.len()).max(256),
        );
        return Some((format!("{hdr}{blk}"), spans));
    }
    None
}
fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}
type NormLine<'a> = (&'a str, usize, usize, usize, bool);
fn normalized_lines(text: &str) -> Vec<NormLine<'_>> {
    let (b, mut lines, mut off) = (text.as_bytes(), Vec::new(), 0);
    while let Some((re, next, nl)) = next_line_bounds(b, off) {
        lines.push((
            text[off..re].trim_end_matches([' ', '\t']),
            off,
            re,
            next,
            nl,
        ));
        off = next;
    }
    lines
}
fn for_each_anchor_window<'a>(
    hay: &'a str,
    want: &[NormLine<'_>],
    win: &mut Vec<NormLine<'a>>,
    mut f: impl FnMut(&[NormLine<'a>]),
) {
    let m = want.len();
    let Some((anchor_k, anchor_t)) = want
        .iter()
        .enumerate()
        .filter_map(|(k, l)| {
            let t = l.0.trim_start_matches([' ', '\t']);
            (!t.is_empty()).then_some((k, t))
        })
        .max_by_key(|&(_, t)| t.len())
    else {
        return;
    };
    let (hb, last_nl) = (hay.as_bytes(), want[m - 1].4);
    let is_ws = |s: &[u8]| s.iter().all(|&b| b == b' ' || b == b'\t');
    'outer: for pos in memmem::find_iter(hb, anchor_t.as_bytes()) {
        let ls = memrchr(b'\n', &hb[..pos]).map_or(0, |i| i + 1);
        if !is_ws(&hb[ls..pos]) {
            continue;
        }
        let after = pos + anchor_t.len();
        let re = memchr(b'\n', &hb[after..]).map_or(hb.len(), |i| {
            let n = after + i;
            n - usize::from(n > ls && hb[n - 1] == b'\r')
        });
        if after > re || !is_ws(&hb[after..re]) {
            continue;
        }
        let mut off = ls;
        for _ in 0..anchor_k {
            if off == 0 {
                continue 'outer;
            }
            off = memrchr(b'\n', &hb[..off - 1]).map_or(0, |i| i + 1);
        }
        win.clear();
        for _ in 0..m {
            let Some((e, next, nl)) = next_line_bounds(hb, off) else {
                continue 'outer;
            };
            win.push((hay[off..e].trim_end_matches([' ', '\t']), off, e, next, nl));
            off = next;
        }
        if !last_nl || win[m - 1].4 {
            f(win);
        }
    }
}
fn leading_indent(line: &str) -> &str {
    &line[..line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count()]
}
fn common_indent<'a>(lines: impl Iterator<Item = &'a str>) -> &'a str {
    let mut common: Option<&'a str> = None;
    for l in lines.filter(|l| !l.trim().is_empty()) {
        let lead = leading_indent(l);
        common = Some(common.map_or(lead, |c| {
            &c[..c
                .bytes()
                .zip(lead.bytes())
                .take_while(|(a, b)| a == b)
                .count()]
        }));
    }
    common.unwrap_or("")
}
fn exact_indent_levels<'a>(
    lines: impl Iterator<Item = &'a str>,
    base: &str,
) -> Option<(String, Vec<Option<usize>>)> {
    let indents: Vec<Option<&str>> = lines
        .map(|l| (!l.trim().is_empty()).then(|| leading_indent(l.strip_prefix(base).unwrap_or(l))))
        .collect();
    let (mut has_tab, mut has_sp, mut ulen) = (false, false, 0usize);
    for ind in indents.iter().flatten().filter(|s| !s.is_empty()) {
        let (t, sp) = (ind.contains('\t'), ind.contains(' '));
        if t && sp {
            return None;
        }
        if t {
            has_tab = true;
        } else {
            has_sp = true;
            let mut b = ind.len();
            while b != 0 {
                (ulen, b) = (b, ulen % b);
            }
        }
    }
    if has_tab && has_sp {
        return None;
    }
    let unit = if has_tab || (ulen == 0 && base.contains('\t')) {
        "\t".into()
    } else if ulen > 0 {
        if !(2..=8).contains(&ulen) {
            return None;
        }
        " ".repeat(ulen)
    } else {
        "    ".into()
    };
    let levels = indents
        .into_iter()
        .map(|o| o.map(|s| s.len() / unit.len()))
        .collect();
    Some((unit, levels))
}
pub(crate) enum LenientHit<'a> {
    None,
    Norm(usize, usize),
    Indent {
        start: usize,
        end: usize,
        hay_base: &'a str,
        want_base: String,
        units: Option<(String, String)>,
    },
    Ambiguous(Vec<usize>),
}
pub(crate) fn find_lenient_anchored<'a>(
    hay: &'a str,
    needle: &str,
    hint_line: Option<usize>,
) -> LenientHit<'a> {
    if needle.trim().is_empty() {
        return LenientHit::None;
    }
    let want = normalized_lines(needle);
    let m = want.len();
    if m == 0 {
        return LenientHit::None;
    }
    let want_base = common_indent(want.iter().map(|l| l.0));
    let strip = |s: &'a str, base: &str| {
        if s.is_empty() {
            ""
        } else {
            s.strip_prefix(base).unwrap_or(s)
        }
    };
    let rel_want: Vec<&str> = want
        .iter()
        .map(|l| {
            if l.0.is_empty() {
                ""
            } else {
                l.0.strip_prefix(want_base).unwrap_or(l.0)
            }
        })
        .collect();
    let stripped_want: Vec<&str> = want
        .iter()
        .map(|l| l.0.trim_start_matches([' ', '\t']))
        .collect();
    let allow_nested = want.iter().filter(|l| !l.0.trim().is_empty()).count() >= 2
        || stripped_want.iter().map(|s| s.len()).sum::<usize>() >= 16;
    let nested_spec = allow_nested
        .then(|| exact_indent_levels(want.iter().map(|l| l.0), want_base))
        .flatten();
    let (mut norm_cnt, mut norm_span, mut diff) = (0usize, (0, 0), false);
    let (mut matches, mut strip_matches, mut win) = (Vec::new(), Vec::new(), Vec::with_capacity(m));
    for_each_anchor_window(hay, &want, &mut win, |w| {
        let end = if want[m - 1].4 {
            w[m - 1].3
        } else {
            w[m - 1].2
        };
        let exact_norm = (0..m).all(|k| w[k].0 == want[k].0 && (!want[k].4 || w[k].4));
        if exact_norm {
            norm_cnt += 1;
            norm_span = (w[0].1, end);
        }
        let hay_base = common_indent(w.iter().map(|l| l.0));
        if (0..m).all(|k| strip(w[k].0, hay_base) == rel_want[k]) {
            diff |= hay_base != want_base;
            matches.push((w[0].1, end, hay_base, None));
        }
        if let Some((wu, wl)) = &nested_spec {
            if !exact_norm
                && (0..m).all(|k| {
                    w[k].0.trim_start_matches([' ', '\t']) == stripped_want[k]
                        && (!want[k].4 || w[k].4)
                })
            {
                if let Some((hu, hl)) = exact_indent_levels(w.iter().map(|l| l.0), hay_base) {
                    if &hu != wu && &hl == wl {
                        strip_matches.push((w[0].1, end, hay_base, Some(hu)));
                    }
                }
            }
        }
    });
    if norm_cnt == 1 {
        return LenientHit::Norm(norm_span.0, norm_span.1);
    }
    let line_of = |off: usize| 1 + count_nl(&hay.as_bytes()[..off]);
    let mut cands = if diff && !matches.is_empty() {
        matches
    } else if nested_spec.is_some() && !strip_matches.is_empty() {
        strip_matches
    } else {
        return LenientHit::None;
    };
    if cands.len() > 1 {
        if let Some(hl) = hint_line {
            let near: Vec<_> = cands
                .iter()
                .filter(|(s, ..)| line_of(*s).abs_diff(hl) <= 15)
                .cloned()
                .collect();
            if near.len() == 1 {
                cands = near;
            }
        }
    }
    if cands.len() == 1 {
        let (start, end, hay_base, hu) = cands.pop().unwrap();
        let units = hu.zip(nested_spec.map(|(wu, _)| wu)).map(|(h, w)| (w, h));
        LenientHit::Indent {
            start,
            end,
            hay_base,
            want_base: want_base.into(),
            units,
        }
    } else {
        LenientHit::Ambiguous(cands.into_iter().map(|(s, ..)| line_of(s)).collect())
    }
}
fn reindent_replacement(
    new_s: &str,
    want_base: &str,
    hay_base: &str,
    units: Option<&(String, String)>,
) -> String {
    if new_s.is_empty() || (want_base == hay_base && units.is_none_or(|(w, h)| w == h)) {
        return new_s.into();
    }
    let all_want = new_s
        .split_inclusive('\n')
        .filter(|c| !strip_line_ending(c).trim().is_empty())
        .all(|c| strip_line_ending(c).starts_with(want_base));
    let sb = if all_want {
        want_base
    } else {
        common_indent(new_s.split_inclusive('\n').map(strip_line_ending))
    };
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
    if !has_sub(s, "\\n|\\t|\\r|\\\"") {
        return None;
    }
    let (mut out, mut chars, mut changed) = (String::with_capacity(s.len()), s.chars(), false);
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(e @ ('n' | 't' | 'r' | '"' | '\'' | '\\')) => {
                    out.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        _ => e,
                    });
                    changed = true;
                }
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    changed.then_some(out)
}
fn trim_boundary_blank_lines(old_str: &str, new_str: &str) -> Option<(String, String)> {
    fn strip_lead(s: &str) -> Option<&str> {
        s.strip_prefix("\r\n")
            .or_else(|| s.strip_prefix('\n'))
            .or_else(|| {
                let nl = s.find('\n')?;
                s[..nl].trim().is_empty().then_some(&s[nl + 1..])
            })
    }
    fn strip_trail(s: &str) -> Option<&str> {
        let w = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n'))?;
        let (l, r) = w
            .rsplit_once('\n')
            .map_or(("", w), |(l, r)| (&w[..l.len() + 1], r));
        r.trim().is_empty().then_some(l)
    }
    let (mut o, mut n, mut changed) = (old_str, new_str, false);
    while let Some(no) = strip_lead(o) {
        o = no;
        if let Some(nn) = strip_lead(n) {
            n = nn;
        }
        changed = true;
    }
    while let Some(no) = strip_trail(o) {
        if no.trim().is_empty() {
            break;
        }
        o = no;
        if let Some(nn) = strip_trail(n) {
            n = nn;
        }
        changed = true;
    }
    if changed && !n.is_empty() && !n.ends_with('\n') {
        o = strip_line_ending(o);
    }
    (changed && !o.trim().is_empty()).then(|| (o.into(), n.into()))
}
#[derive(Clone)]
struct EditOp {
    old_string: String,
    new_string: String,
    replace_all: bool,
    line: Option<usize>,
}
fn replacements(args: &Value) -> Result<Vec<EditOp>, String> {
    let missing = "missing required arguments: old_string and new_string";
    let edits = if args["edits"].is_null() {
        Vec::new()
    } else {
        parse_json_array(&args["edits"])
            .ok_or("edits must be a list of {old_string, new_string, replace_all}")?
    };
    fn field<'a>(v: &'a Value, a: &str, b: &str) -> Option<&'a Value> {
        v.get(a)
            .filter(|x| !x.is_null())
            .or_else(|| v.get(b).filter(|x| !x.is_null()))
    }
    let parse = |v: &Value| -> Result<Option<EditOp>, String> {
        let (ov, nv) = (field(v, "old_string", "old"), field(v, "new_string", "new"));
        if ov.is_none() && nv.is_none() {
            return Ok(None);
        }
        let (old_string, new_string) = (
            ov.and_then(Value::as_str).ok_or(missing)?.into(),
            nv.and_then(Value::as_str).ok_or(missing)?.into(),
        );
        Ok(Some(EditOp {
            old_string,
            new_string,
            replace_all: arg_bool(v, "replace_all"),
            line: arg_pos(v, "line").map(|l| l as usize),
        }))
    };
    let mut list = Vec::new();
    match parse(args)? {
        Some(op) if !edits.is_empty() && op.old_string.is_empty() && op.new_string.is_empty() => {}
        Some(op) => list.push(op),
        None if edits.is_empty() => return Err(missing.into()),
        None => {}
    }
    for (i, item) in edits.iter().enumerate() {
        list.push(
            parse(item)
                .ok()
                .flatten()
                .ok_or_else(|| format!("edits[{i}] needs old_string and new_string"))?,
        );
    }
    Ok(list)
}
#[derive(Default)]
enum PreparedKind {
    #[default]
    Edit,
    Write,
    Delete,
}
#[derive(Default)]
struct PreparedEdit {
    path: PathBuf,
    rel: String,
    file_id: Option<(u64, u64)>,
    old_perms: Option<fs::Permissions>,
    new_perms: Option<fs::Permissions>,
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
fn numbered_context_blocks(content: &str, match_lines: &[usize]) -> (String, Spans) {
    let all: Vec<&str> = content.lines().collect();
    if all.is_empty() || match_lines.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut spans = Vec::new();
    for &ln in match_lines.iter().take(5) {
        merge_interval(
            &mut spans,
            ln.saturating_sub(EDIT_MISS_CTX).max(1),
            (ln + EDIT_MISS_CTX).min(all.len()),
        );
    }
    let (out, shown, _) = emit_ranges_with::<std::convert::Infallible>(
        &spans,
        EDIT_MISS_MAX_BYTES,
        usize::MAX,
        MAX_LINE_CHARS,
        true,
        true,
        |(s, e), push| {
            let pad = format!("\n--- lines {s}-{e} ---\n").len();
            for ln in s..=e {
                if !push(ln, all[ln - 1], all[ln - 1].len(), pad) {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )
    .unwrap();
    (out, shown)
}
fn should_unescape_new(ns: &str) -> bool {
    if ns.contains('\n') {
        return false;
    }
    let (b, mut i, mut q, mut has_q, mut o_nl, mut o_esc) =
        (ns.as_bytes(), 0, 0u8, false, false, false);
    while i < b.len() {
        match b[i] {
            b'\\' if i + 1 < b.len() => {
                let n = b[i + 1];
                if q == 0 && matches!(n, b'n' | b'r') {
                    o_nl = true;
                    o_esc = true;
                } else if q == 0 && matches!(n, b't' | b'"' | b'\'') {
                    o_esc = true;
                } else if q != 0 && matches!(n, b'n' | b'r') {
                    return false;
                }
                i += 2;
            }
            c @ (b'"' | b'\'' | b'`') => {
                has_q = true;
                q = if q == 0 {
                    c
                } else if q == c {
                    0
                } else {
                    q
                };
                i += 1;
            }
            _ => i += 1,
        }
    }
    o_nl || (o_esc && !has_q)
}
fn count_line_endings(b: &[u8]) -> (usize, usize) {
    if memchr(b'\r', b).is_none() {
        return (0, count_nl(b));
    }
    let (mut crlf, mut lf) = (0usize, 0usize);
    for i in memchr_iter(b'\n', b) {
        lf += 1;
        crlf += usize::from(i > 0 && b[i - 1] == b'\r');
    }
    (crlf, lf)
}
fn find_exact_spans(hay: &str, needle: &str) -> (Option<usize>, usize) {
    let mut it = memmem::find_iter(hay.as_bytes(), needle.as_bytes());
    let first = it.next();
    (first, usize::from(first.is_some()) + it.count())
}
fn match_pos_lines(hay: &str, needle: &str, max: usize) -> Vec<(usize, usize)> {
    let (mut at, mut ln, mut out) = (0usize, 1usize, Vec::new());
    for pos in memmem::find_iter(hay.as_bytes(), needle.as_bytes()).take(max) {
        ln += count_nl(&hay.as_bytes()[at..pos]);
        at = pos;
        out.push((pos, ln));
    }
    out
}
fn resolve_edit_match(
    hay: &str,
    op: &mut EditOp,
    (crlf, lf): Span,
    lbl: &str,
    ms: Option<&mut Spans>,
) -> Res<Option<(Option<Span>, bool)>> {
    let ambig =
        |cnt: usize, ls: &[usize], extra: &str, advise: &str, ms: Option<&mut Spans>| -> String {
            let Some(ms) = ms else {
                return String::new();
            };
            let (ctx, csp) = numbered_context_blocks(hay, ls);
            merge_intervals(ms, &csp);
            let nums: Vec<_> = ls.iter().take(8).map(usize::to_string).collect();
            let more = if ls.len() > 8 { ", ..." } else { "" };
            format!(
                "{lbl}old_string matches {cnt} times{extra} (at lines {}{more}); {advise}{ctx}",
                nums.join(", ")
            )
        };
    let (os, ns, all, hl) = (
        &mut op.old_string,
        &mut op.new_string,
        op.replace_all,
        op.line,
    );
    let mixed = crlf > 0 && crlf < lf && os.contains('\n');
    let (first, mut cnt) = find_exact_spans(hay, os);
    let mut span = (cnt == 1 && !all).then(|| (first.unwrap(), first.unwrap() + os.len()));
    let mut norm = false;
    if cnt == 0 {
        if let Some((so, fl, dl)) = strip_line_number_prefixes(os, None) {
            let (sf, sc) = find_exact_spans(hay, &so);
            if sc == 1 || (all && sc > 0) {
                let sn = strip_line_number_prefixes(ns, Some((fl, dl)))
                    .map_or_else(|| ns.clone(), |(s, ..)| s);
                if so != sn {
                    (*os, *ns, cnt) = (so, sn, sc);
                    span = (cnt == 1 && !all).then(|| (sf.unwrap(), sf.unwrap() + os.len()));
                }
            }
        }
    }
    if cnt == 0 && !all {
        let norm_u = |s: &str| match find_lenient_anchored(hay, s, None) {
            LenientHit::Norm(a, b) => Some((a, b)),
            _ => None,
        };
        let trimmed = |o: &str, n: &str| {
            let (to, tn) = trim_boundary_blank_lines(o, n)?;
            let (s, e) = norm_u(&to)?;
            Some((s, e, Cow::Owned(tn)))
        };
        let found: Option<(usize, usize, Cow<'_, str>)> = match find_lenient_anchored(hay, os, hl) {
            LenientHit::Norm(s, e) => Some((s, e, Cow::Borrowed(ns.as_str()))),
            LenientHit::Indent {
                start,
                end,
                hay_base,
                want_base,
                units,
            } => Some((
                start,
                end,
                Cow::Owned(reindent_replacement(
                    ns,
                    &want_base,
                    hay_base,
                    units.as_ref(),
                )),
            )),
            LenientHit::Ambiguous(ls) if !mixed => {
                return Err(ambig(
                    ls.len(),
                    &ls,
                    " after indentation normalization",
                    "provide a longer unique string with exact indentation",
                    ms,
                ));
            }
            _ => unescape_common(os)
                .and_then(|uo| {
                    let un = should_unescape_new(ns)
                        .then(|| unescape_common(ns))
                        .flatten()
                        .unwrap_or_else(|| ns.clone());
                    let mut it = hay.match_indices(&uo);
                    let ex = match (it.next(), it.next()) {
                        (Some((a, _)), None) => Some((a, a + uo.len())),
                        _ => None,
                    };
                    ex.or_else(|| norm_u(&uo))
                        .map(|(s, e)| (s, e, Cow::Owned(un.clone())))
                        .or_else(|| trimmed(&uo, &un))
                })
                .or_else(|| trimmed(os, ns)),
        };
        if let Some((s, e, r)) = found {
            let rep = if crlf > 0 && crlf * 2 > lf {
                to_crlf(&r)
            } else if crlf == 0 && lf > 0 && r.contains("\r\n") {
                r.replace("\r\n", "\n")
            } else {
                r.into_owned()
            };
            if rep != hay[s..e] {
                *ns = rep;
                span = Some((s, e));
                norm = true;
                cnt = 1;
            }
        }
    }
    if cnt > 1 && !all {
        if let Some(hl) = hl {
            let near: Vec<_> = match_pos_lines(hay, os, usize::MAX)
                .into_iter()
                .filter(|&(_, ln)| ln.abs_diff(hl) <= 15)
                .collect();
            if near.len() == 1 {
                span = Some((near[0].0, near[0].0 + os.len()));
                cnt = 1;
            }
        }
        if cnt > 1 {
            let nums: Vec<_> = match_pos_lines(hay, os, 9)
                .into_iter()
                .map(|(_, ln)| ln)
                .collect();
            return Err(ambig(
                cnt,
                &nums,
                "",
                "provide a longer unique string or set replace_all to true",
                ms,
            ));
        }
    }
    Ok((cnt > 0).then_some((span, norm)))
}
fn prepare_single_edit(
    r: &Path,
    a: &Value,
    (out, c): (bool, &CancelToken),
    prior: Option<&mut PreparedEdit>,
    ms: &mut Vec<ReadSnapshot>,
) -> Res<Option<PreparedEdit>> {
    let rel = file_path_arg(a).ok_or("missing required argument: path")?;
    let w_cnt = match a.get("content").filter(|v| !v.is_null()) {
        None => None,
        Some(cv) => {
            let s = cv.as_str().ok_or("content must be a string")?;
            if "old_string|old|new_string|new|edits"
                .split('|')
                .any(|k| a.get(k).is_some_and(|v| !v.is_null()))
            {
                return Err(
                    "cannot combine content with edits or old_string for the same file".into(),
                );
            }
            Some(s)
        }
    };
    let mut fresh = if prior.is_none() {
        let path = resolve_write_path(r, rel, false, out)?;
        let mut pe = PreparedEdit {
            path: path.clone(),
            rel: rel.into(),
            ..Default::default()
        };
        match open_regular(&path) {
            Ok((mut file, meta)) => {
                (pe.file_id, pe.existed, pe.old_perms) =
                    (meta_file_id(&meta), true, Some(meta.permissions()));
                if w_cnt.is_some() {
                    let mut raw = Vec::new();
                    file.read_to_end(&mut raw)
                        .map_err(|e| NotRegular::Io(e).message(rel))?;
                    (pe.old, pe.old_bytes) = (String::from_utf8_lossy(&raw).into_owned(), Some(raw));
                } else {
                    pe.old = read_all_sized(&mut file, meta.len())
                        .map_err(|e| NotRegular::Io(e).message(rel))?;
                    pe.old_stamp = stat_cached(&path, &meta);
                }
            }
            Err(NotRegular::Io(e)) if w_cnt.is_some() && e.kind() == io::ErrorKind::NotFound => {}
            Err(NotRegular::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                if let Ok(mut ops) = replacements(a) {
                    if ops.len() == 1 && ops[0].old_string.is_empty() {
                        pe.new = ops.pop().unwrap().new_string;
                        pe.kind = PreparedKind::Write;
                        pe.total = 1;
                        return Ok(Some(pe));
                    }
                }
                return Err(NotRegular::Io(e).message(rel));
            }
            Err(other) => return Err(other.message(rel)),
        }
        Some(pe)
    } else {
        None
    };
    if let Some(content) = w_cnt {
        let t = prior.unwrap_or_else(|| fresh.as_mut().unwrap());
        t.new = content.into();
        t.kind = PreparedKind::Write;
        t.normalized_any = false;
        t.total = 1;
        t.noops.clear();
        return Ok(fresh);
    }
    let (rel_s, old): (&str, &str) = match (&prior, &fresh) {
        (Some(p), _) => (&p.rel, &p.new),
        (_, Some(b)) => (&b.rel, &b.old),
        _ => unreachable!(),
    };
    let mut list = replacements(a)?;
    let (total, mut noops) = (list.len(), Vec::new());
    let lbl = |i: usize| {
        if total > 1 {
            format!("edit {} of {total}: ", i + 1)
        } else {
            String::new()
        }
    };
    for (i, op) in list.iter().enumerate() {
        if op.old_string.is_empty() {
            return Err(format!("{}old_string is empty; give the exact text to replace, or use write_file to create or replace a whole file", lbl(i)));
        }
        if op.old_string == op.new_string {
            noops.push(i + 1);
        }
    }
    if noops.len() == total {
        return Err(format!(
            "{}old_string and new_string are identical",
            if total == 1 { "" } else { "in every edit, " }
        ));
    }
    let (crlf, lf) = count_line_endings(old.as_bytes());
    if crlf > 0 && crlf == lf {
        for op in &mut list {
            op.old_string = to_crlf(&op.old_string);
            op.new_string = to_crlf(&op.new_string);
        }
    }
    let orig_list = (total > 1).then(|| list.clone());
    let (mut spans, mut msp, mut errs) =
        (Vec::<(usize, usize, usize)>::new(), Vec::new(), Vec::new());
    let (mut norm_any, mut nf, mut ambig) = (false, false, false);
    for (i, op) in list.iter_mut().enumerate() {
        if noops.contains(&(i + 1)) {
            continue;
        }
        if op.old_string == op.new_string {
            return Err(format!("{}old_string and new_string differ only in line endings; {rel_s} uses CRLF throughout and edit_file keeps it, so use write_file to change line endings", lbl(i)));
        }
        let m_arg = (errs.len() < 4).then_some(&mut msp);
        match resolve_edit_match(old, op, (crlf, lf), &lbl(i), m_arg) {
            Err(e) => {
                ambig = true;
                if errs.len() < 4 {
                    errs.push(e);
                }
            }
            Ok(Some((mspan, norm))) => {
                norm_any |= norm;
                if let Some((s, e)) = mspan {
                    spans.push((s, e, i));
                } else {
                    let lim = if op.replace_all { usize::MAX } else { 1 };
                    spans.extend(
                        memmem::find_iter(old.as_bytes(), op.old_string.as_bytes())
                            .take(lim)
                            .map(|at| (at, at + op.old_string.len(), i)),
                    );
                }
            }
            Ok(None) => {
                nf = true;
                if errs.len() >= 4 {
                    continue;
                }
                let mixed = crlf > 0 && crlf < lf && op.old_string.contains('\n');
                let dl = Instant::now() + DIFF_BUDGET;
                let ah = (!mixed)
                    .then(|| anchored_hint(old, &op.old_string, dl, c))
                    .flatten();
                if c.is_cancelled() {
                    return Err("tool cancelled by user".into());
                }
                let (mut hint, sl) =
                    ah.unwrap_or_else(|| closest_line_hint_until(old, &op.old_string, dl, c));
                if c.is_cancelled() {
                    return Err("tool cancelled by user".into());
                }
                merge_intervals(&mut msp, &sl);
                if mixed {
                    let _ = write!(hint, " Note: {rel_s} mixes CRLF and LF line endings, which read_file does not show, so a multi-line old_string must match each line ending exactly; edit one line at a time or rewrite the file with write_file.");
                }
                if total > 1 {
                    hint.push_str(" Each edit matches the file as it was before this call; nothing was written.");
                }
                errs.push(format!("{}{hint}", lbl(i)));
            }
        }
    }
    let new = if !errs.is_empty() {
        let mut seq = None;
        if nf && !ambig && !spans.is_empty() {
            if let Some(origs) = &orig_list {
                let (mut cur, mut norm, mut ok) = (old.to_string(), false, true);
                for (i, orig) in origs.iter().enumerate() {
                    if noops.contains(&(i + 1)) {
                        continue;
                    }
                    let mut op = orig.clone();
                    let Ok(Some((sp, n))) = resolve_edit_match(
                        &cur,
                        &mut op,
                        count_line_endings(cur.as_bytes()),
                        &lbl(i),
                        None,
                    ) else {
                        ok = false;
                        break;
                    };
                    norm |= n;
                    if let Some((s, e)) = sp {
                        cur.replace_range(s..e, &op.new_string);
                    } else {
                        cur = cur.replace(&op.old_string, &op.new_string);
                    }
                }
                if ok {
                    seq = Some((cur, norm));
                }
            }
        }
        if let Some((sn, sm)) = seq {
            norm_any = sm;
            sn
        } else {
            if let Some(p) = fresh
                .filter(|b| !msp.is_empty() && ms.len() < 4 && b.old.len() as u64 <= MAX_FILE_BYTES)
            {
                let (fb, stamp) = (
                    p.old.len(),
                    p.old_stamp
                        .unwrap_or_else(|| sha256_bytes(p.old.as_bytes())),
                );
                let (lines, n_lines) = CachedLines::from_owned(p.old, true);
                ms.push(ReadSnapshot::ranged(
                    (p.path, stamp),
                    lines,
                    msp,
                    (n_lines, fb, false),
                ));
            }
            return Err(errs.join("\n---\n"));
        }
    } else {
        spans.sort_unstable();
        if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
            let (x, y) = (w[0].2.min(w[1].2) + 1, w[0].2.max(w[1].2) + 1);
            let what = if x == y {
                format!("matches of edit {x}")
            } else {
                format!("edits {x} and {y}")
            };
            return Err(format!(
                "{what} overlap in {rel_s}; merge them into one edit. Nothing was written."
            ));
        }
        let (mut new, mut at) = (String::with_capacity(old.len()), 0);
        for (s, e, i) in spans {
            new.push_str(&old[at..s]);
            new.push_str(&list[i].new_string);
            at = e;
        }
        new.push_str(&old[at..]);
        new
    };
    let t = prior.unwrap_or_else(|| fresh.as_mut().unwrap());
    t.new = new;
    t.normalized_any |= norm_any;
    t.noops.extend(noops.into_iter().map(|n| n + t.total));
    t.total += total;
    Ok(fresh)
}
fn format_prepared_edit(
    root: &Path,
    edit: &PreparedEdit,
    skip_t1: bool,
    extra: Option<&str>,
) -> Out {
    let mut o = changed_file(
        match edit.kind {
            PreparedKind::Edit => "edited",
            PreparedKind::Write => "wrote",
            PreparedKind::Delete => "deleted",
        },
        root,
        &edit.path,
        &edit.old,
        &edit.new,
        !skip_t1 && !matches!(edit.kind, PreparedKind::Delete),
    );
    if let Some(d) = extra.filter(|_| !o.output.contains("\n[diag:")) {
        let _ = write!(o.output, "\n[diag: {d}]");
    }
    if edit.normalized_any {
        let nl = o.output.find('\n').unwrap_or(o.output.len());
        let pos = o.output[..nl]
            .find(" · counts are an upper bound")
            .unwrap_or(nl);
        o.output
            .insert_str(pos, " (matched after normalizing whitespace/CRLF)");
    }
    if !edit.noops.is_empty() {
        let ns: Vec<_> = edit.noops.iter().map(usize::to_string).collect();
        let _ = write!(o.output, "\n{} {} of {} changed nothing (old_string and new_string are identical); the others were applied", plural(ns.len(), "edit", "edits"), ns.join(", "), edit.total);
    }
    o
}
fn commit_prepared_edits(
    root: &Path,
    prep: Vec<PreparedEdit>,
    out: bool,
    skip: bool,
) -> Res<Out> {
    let (rc_opt, temps) = (root.canonicalize().ok(), scoped_temp_roots());
    let mut cdirs = Vec::with_capacity(prep.len());
    for (written, edit) in prep.iter().enumerate() {
        let write_one = || -> Res<Vec<PathBuf>> {
            let mut dirs = Vec::new();
            if let Some(ar) = temps.iter().find(|d| {
                edit.path.starts_with(d)
                    && rc_opt
                        .as_deref()
                        .is_none_or(|rc| !edit.path.starts_with(rc))
            }) {
                ensure_safe_scratch_root(ar)?;
            }
            if matches!(edit.kind, PreparedKind::Delete) {
                if !fs::symlink_metadata(&edit.path).is_ok_and(|m| m.file_type().is_file()) {
                    return Err(format!("cannot delete {}: not a regular file", edit.rel));
                }
                fs::remove_file(&edit.path)
                    .map_err(|e| format!("cannot delete {}: {e}", edit.rel))?;
                return Ok(dirs);
            }
            let is_w = matches!(edit.kind, PreparedKind::Write);
            let rm_dirs = |ds: &[PathBuf]| ds.iter().for_each(|d| { let _ = fs::remove_dir(d); });
            if is_w {
                if let Some(par) = edit.path.parent().filter(|p| !p.exists()) {
                    dirs = std::iter::successors(Some(par), |p| p.parent().filter(|q| q != p))
                        .take_while(|p| !p.exists())
                        .map(Path::to_path_buf)
                        .collect();
                    fs::create_dir_all(par)
                        .map_err(|e| format!("cannot create directories: {e}"))?;
                    if !out {
                        let pc = par
                            .canonicalize()
                            .map_err(|e| format!("cannot resolve path: {e}"))?;
                        let rc = rc_opt.as_deref().ok_or("cannot resolve project root")?;
                        if !pc.starts_with(rc) && !temps.iter().any(|d| pc.starts_with(d)) {
                            rm_dirs(&dirs);
                            return Err(format!("path escapes the project root: {}", edit.path.display()));
                        }
                    }
                }
            }
            #[cfg(unix)]
            let mode = edit
                .new_perms
                .as_ref()
                .filter(|_| !edit.existed)
                .map_or_else(
                    || create_mode_for(root, &edit.path, edit.existed || !is_w),
                    |pm| std::os::unix::fs::PermissionsExt::mode(pm) & 0o777,
                );
            #[cfg(not(unix))]
            let mode = create_mode_for(root, &edit.path, edit.existed || !is_w);
            if let Err(e) = write_regular(&edit.path, &edit.rel, edit.new.as_bytes(), mode, out) {
                rm_dirs(&dirs);
                return Err(e);
            }
            if let Some(pm) = &edit.new_perms {
                if let Err(e) = fs::set_permissions(&edit.path, pm.clone()) {
                    if edit.existed {
                        let bytes = edit.old_bytes.as_deref().unwrap_or(edit.old.as_bytes());
                        let _ = write_regular(&edit.path, &edit.rel, bytes, 0o666, out);
                        if let Some(opm) = &edit.old_perms {
                            let _ = fs::set_permissions(&edit.path, opm.clone());
                        }
                    } else {
                        let _ = fs::remove_file(&edit.path);
                    }
                    rm_dirs(&dirs);
                    return Err(format!("cannot preserve permissions on {}: {e}", edit.rel));
                }
            }
            Ok(dirs)
        };
        match write_one() {
            Ok(dirs) => cdirs.push(dirs),
            Err(e) if written == 0 => return Err(e),
            Err(e) => return Err(rollback_prepared_edits(&prep[..written], &cdirs, e, out)),
        }
    }
    let nf = prep.len();
    let py: Vec<&Path> = if !skip && nf > 1 {
        prep.iter()
            .filter(|e| {
                !matches!(e.kind, PreparedKind::Delete)
                    && ext_is_any(&e.path, "py")
                    && check_delimiter_balance("py", &e.new).is_none()
            })
            .map(|e| e.path.as_path())
            .collect()
    } else {
        Vec::new()
    };
    let b_py = py.len() >= 2;
    let py_d = if b_py {
        batch_py_tier1_checks(&py)
    } else {
        HashMap::new()
    };
    let (mut lines, mut snaps, mut dbuf, mut add, mut rem) = (
        Vec::with_capacity(nf),
        Vec::with_capacity(nf),
        String::new(),
        0,
        0,
    );
    for edit in prep {
        let mut s = format_prepared_edit(
            root,
            &edit,
            skip || (b_py && ext_is_any(&edit.path, "py")),
            py_d.get(&edit.path).map(String::as_str),
        );
        let snap = match edit.kind {
            PreparedKind::Delete => None,
            PreparedKind::Write => make_mutation_snapshot(edit.path, edit.new, true, None),
            PreparedKind::Edit if edit.new.len() as u64 <= MAX_FILE_BYTES => {
                let prev = edit.old_stamp.unwrap_or_else(|| {
                    sha256_bytes(edit.old_bytes.as_deref().unwrap_or(edit.old.as_bytes()))
                });
                make_mutation_snapshot(edit.path, edit.new, false, Some(prev))
            }
            PreparedKind::Edit => None,
        };
        if nf == 1 {
            s.read_snapshots.extend(snap);
            return Ok(s);
        }
        lines.push(s.output);
        snaps.extend(snap);
        if let Some(d) = s.diff {
            add += d.added;
            rem += d.removed;
            if dbuf.len() < 40_000 {
                if !dbuf.is_empty() && !dbuf.ends_with('\n') {
                    dbuf.push('\n');
                }
                dbuf.push_str(&d.diff);
            }
        }
    }
    Ok(Out {
        ok: true,
        output: lines.join("\n"),
        diff: Some(DiffInfo {
            path: format!("{nf} files"),
            diff: truncate(&dbuf, 40_000),
            added: add,
            removed: rem,
        }),
        read_snapshots: snaps,
        ..Default::default()
    })
}
#[derive(Default)]
struct PatchHunk {
    anchor: Option<String>,
    line: Option<usize>,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    eof: bool,
    no_nl_old: bool,
    no_nl_new: bool,
}
enum PatchOp {
    Add { path: String, content: String },
    Delete { path: String, hunks: Vec<PatchHunk> },
    Update { path: String, move_to: Option<String>, hunks: Vec<PatchHunk> },
}
fn parse_unified_hunk_hdr(line: &str) -> Option<(usize, usize, usize, usize, Option<String>)> {
    let (ranges, tail) = line.strip_prefix("@@ ")?.split_once(" @@")?;
    let mut it = ranges.split_whitespace();
    let pair = |tok: &str, pfx: char| -> Option<(usize, usize)> {
        let s = tok.strip_prefix(pfx)?;
        s.split_once(',')
            .map_or_else(|| Some((s.parse().ok()?, 1)), |(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
    };
    let ((os, oc), (ns, nc)) = (pair(it.next()?, '-')?, pair(it.next()?, '+')?);
    let anc = tail.trim();
    Some((os, oc, ns, nc, (!anc.is_empty()).then(|| anc.to_string())))
}
fn is_codex_dir(l: &str) -> bool {
    ["*** Add File:", "*** Delete File:", "*** Update File:", "*** End Patch"]
        .iter()
        .any(|p| l.starts_with(p))
}
fn is_diff_meta(l: &str) -> bool {
    "diff --git |index |old mode |new mode |new file mode |deleted file mode |similarity index |dissimilarity index |rename from |rename to "
        .split('|')
        .any(|p| l.starts_with(p))
}
fn parse_hunk_body(
    lines: &[&str],
    i: &mut usize,
    path: &str,
    codex: bool,
    (mut orem, mut nrem): (usize, usize),
    mut h: PatchHunk,
) -> Res<PatchHunk> {
    let mut last = ' ';
    while *i < lines.len() {
        let l = lines[*i];
        if codex {
            if is_codex_dir(l) || l.starts_with("@@") { break; }
            if l.trim() == "*** End of File" { h.eof = true; *i += 1; break; }
        } else {
            if l.starts_with("diff --git ") || parse_unified_hunk_hdr(l).is_some() { break; }
            if l.starts_with("--- ")
                && lines.get(*i + 1).is_some_and(|n| n.starts_with("+++ "))
                && ((orem == 0 && nrem == 0)
                    || lines.get(*i + 2).is_none_or(|n| {
                        parse_unified_hunk_hdr(n).is_some() || n.starts_with("diff --git ")
                    }))
            {
                break;
            }
        }
        if l.trim() == "\\ No newline at end of file" {
            h.no_nl_old |= last != '+';
            h.no_nl_new |= last != '-';
        } else if let Some(s) = l.strip_prefix(' ') {
            h.old_lines.push(s.into());
            h.new_lines.push(s.into());
            (orem, nrem, last) = (orem.saturating_sub(1), nrem.saturating_sub(1), ' ');
        } else if let Some(s) = l.strip_prefix('-') {
            h.old_lines.push(s.into());
            (orem, last) = (orem.saturating_sub(1), '-');
        } else if let Some(s) = l.strip_prefix('+') {
            h.new_lines.push(s.into());
            (nrem, last) = (nrem.saturating_sub(1), '+');
        } else if l.is_empty() {
            let more = (!codex && orem > 0 && nrem > 0)
                || lines[*i + 1..].iter().find(|x| !x.is_empty()).is_some_and(|n| {
                    n.starts_with([' ', '-', '+'])
                        && !(codex && is_codex_dir(n))
                        && !(!codex && (is_diff_meta(n) || n.starts_with("--- ") || parse_unified_hunk_hdr(n).is_some()))
                });
            if !more { break; }
            h.old_lines.push(String::new());
            h.new_lines.push(String::new());
            (orem, nrem, last) = (orem.saturating_sub(1), nrem.saturating_sub(1), ' ');
        } else if !codex && orem == 0 && nrem == 0 && is_diff_meta(l) {
            break;
        } else {
            return Err(format!("invalid hunk line in patch for {path}: {l:?}"));
        }
        *i += 1;
    }
    Ok(h)
}
fn parse_patch(raw: &str, default_path: Option<&str>) -> Res<Vec<PatchOp>> {
    let mut lines: Vec<&str> = raw.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if raw.ends_with('\n') { lines.pop(); }
    if lines.iter().all(|l| l.trim().is_empty()) { return Err("patch is empty".into()); }
    if lines.iter().any(|l| l.starts_with("*** Begin Patch") || is_codex_dir(l)) {
        parse_codex_patch(&lines)
    } else {
        parse_unified_patch(&lines, default_path)
    }
}
fn join_added_lines<S: AsRef<str>>(lines: &[S], no_nl: bool) -> String {
    let mut s = lines.iter().map(AsRef::as_ref).collect::<Vec<_>>().join("\n");
    if !lines.is_empty() && !no_nl {
        s.push('\n');
    }
    s
}
fn parse_codex_patch(lines: &[&str]) -> Res<Vec<PatchOp>> {
    fn req_p<'a>(raw: &'a str, hdr: &str) -> Res<&'a str> {
        let p = raw.trim();
        (!p.is_empty()).then_some(p).ok_or_else(|| format!("empty path in '{hdr}'"))
    }
    let (mut i, mut ops) = (0usize, Vec::new());
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if lines.get(i).is_some_and(|l| l.trim() == "*** Begin Patch") {
        i += 1;
    }
    while i < lines.len() {
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        if i >= lines.len() || lines[i].trim() == "*** End Patch" {
            break;
        }
        if let Some(p) = lines[i].strip_prefix("*** Add File:") {
            let path = req_p(p, "*** Add File:")?;
            i += 1;
            let (mut body, mut no_nl) = (Vec::new(), false);
            while i < lines.len() && !is_codex_dir(lines[i]) {
                let l = lines[i];
                if let Some(s) = l.strip_prefix('+') {
                    body.push(s);
                } else if l.trim() == "\\ No newline at end of file" {
                    no_nl = true;
                } else if !(l.is_empty() && lines.get(i + 1).is_none_or(|n| is_codex_dir(n))) {
                    return Err(format!("invalid line in '*** Add File: {path}': expected '+' prefix"));
                }
                i += 1;
            }
            ops.push(PatchOp::Add { path: path.into(), content: join_added_lines(&body, no_nl) });
        } else if let Some(p) = lines[i].strip_prefix("*** Delete File:") {
            ops.push(PatchOp::Delete { path: req_p(p, "*** Delete File:")?.into(), hunks: Vec::new() });
            i += 1;
        } else if let Some(p) = lines[i].strip_prefix("*** Update File:") {
            let path = req_p(p, "*** Update File:")?;
            i += 1;
            let move_to = match lines.get(i).and_then(|l| l.strip_prefix("*** Move to:")) {
                Some(m) => {
                    let dst = m.trim();
                    if dst.is_empty() {
                        return Err(format!("empty path in '*** Move to:' for {path}"));
                    }
                    i += 1;
                    Some(dst.to_string())
                }
                None => None,
            };
            let mut hunks = Vec::new();
            while i < lines.len() && !is_codex_dir(lines[i]) {
                while i < lines.len() && lines[i].is_empty() {
                    i += 1;
                }
                if i >= lines.len() || is_codex_dir(lines[i]) {
                    break;
                }
                let (line, anchor) = if let Some(u) = parse_unified_hunk_hdr(lines[i]) {
                    i += 1;
                    (Some(u.0), u.4)
                } else if let Some(r) = lines[i].strip_prefix("@@") {
                    i += 1;
                    let a = r.trim();
                    (None, (!a.is_empty()).then(|| a.to_string()))
                } else if lines[i].starts_with([' ', '-', '+']) {
                    (None, None)
                } else {
                    return Err(format!("unexpected line in patch for {path}: {:?}", lines[i]));
                };
                let h = parse_hunk_body(lines, &mut i, path, true, (0, 0), PatchHunk { anchor, line, ..Default::default() })?;
                if !h.old_lines.is_empty() || !h.new_lines.is_empty() {
                    hunks.push(h);
                }
            }
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!("patch for {path} has no hunks"));
            }
            ops.push(PatchOp::Update { path: path.into(), move_to, hunks });
        } else {
            return Err(format!("unexpected patch directive: {:?}", lines[i]));
        }
    }
    if ops.is_empty() { Err("patch contains no file operations".into()) } else { Ok(ops) }
}
fn parse_unified_patch(lines: &[&str], default_path: Option<&str>) -> Res<Vec<PatchOp>> {
    fn trim_p(s: &str) -> &str {
        let p = s.split('\t').next().unwrap_or(s).trim();
        p.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(p)
    }
    let read_hunks = |i: &mut usize, path: &str| -> Res<Vec<PatchHunk>> {
        let mut hunks = Vec::new();
        while *i < lines.len() {
            while *i < lines.len() && lines[*i].is_empty() {
                *i += 1;
            }
            let Some((os, oc, _, nc, anchor)) = lines.get(*i).and_then(|l| parse_unified_hunk_hdr(l)) else {
                break;
            };
            *i += 1;
            let h = parse_hunk_body(lines, i, path, false, (oc, nc), PatchHunk { anchor, line: Some(os), ..Default::default() })?;
            if !h.old_lines.is_empty() || !h.new_lines.is_empty() {
                hunks.push(h);
            }
        }
        Ok(hunks)
    };
    let (mut i, mut ops) = (0usize, Vec::new());
    let flush_ren = |ops: &mut Vec<PatchOp>, rf: &mut Option<String>, rt: &mut Option<String>| {
        if let (Some(path), Some(dst)) = (rf.take(), rt.take()) {
            ops.push(PatchOp::Update { path, move_to: Some(dst), hunks: Vec::new() });
        }
    };
    while i < lines.len() {
        let (mut rfrom, mut rto) = (None, None);
        while i < lines.len() {
            let l = lines[i];
            if l.trim().is_empty() {
                i += 1;
            } else if l.starts_with("diff --git ") {
                flush_ren(&mut ops, &mut rfrom, &mut rto);
                i += 1;
            } else if let Some(f) = l.strip_prefix("rename from ") {
                (rfrom, i) = (Some(f.trim().into()), i + 1);
            } else if let Some(t) = l.strip_prefix("rename to ") {
                (rto, i) = (Some(t.trim().into()), i + 1);
            } else if is_diff_meta(l) {
                i += 1;
            } else {
                break;
            }
        }
        if i >= lines.len() {
            flush_ren(&mut ops, &mut rfrom, &mut rto);
            break;
        }
        if let (Some(oh), Some(nh)) = (lines[i].strip_prefix("--- "), lines.get(i + 1).and_then(|l| l.strip_prefix("+++ "))) {
            i += 2;
            let (oraw, nraw) = (trim_p(oh), trim_p(nh));
            let (onull, nnull) = (oraw == "/dev/null", nraw == "/dev/null");
            let strip_ab = (!onull && oraw.starts_with("a/") && (nnull || nraw.starts_with("b/")))
                || (onull && nraw.starts_with("b/"));
            let clean = |p: &str, pfx: &str| {
                let p = if strip_ab { p.strip_prefix(pfx).unwrap_or(p) } else { p };
                p.strip_prefix("./").unwrap_or(p).to_string()
            };
            let (op, np) = ((!onull).then(|| clean(oraw, "a/")), (!nnull).then(|| clean(nraw, "b/")));
            let hunks = read_hunks(&mut i, np.as_deref().or(op.as_deref()).unwrap_or("?"))?;
            match (op, np) {
                (None, None) => return Err("invalid unified diff: both paths are /dev/null".into()),
                (None, Some(dst)) => {
                    let (mut all, mut no_nl) = (Vec::new(), false);
                    for h in hunks {
                        (no_nl, ()) = (h.no_nl_new, all.extend(h.new_lines));
                    }
                    ops.push(PatchOp::Add { path: dst, content: join_added_lines(&all, no_nl) });
                }
                (Some(src), None) => ops.push(PatchOp::Delete { path: src, hunks }),
                (Some(src), Some(dst)) => {
                    let move_to = (src != dst).then_some(dst);
                    if hunks.is_empty() && move_to.is_none() {
                        return Err(format!("patch for {src} has no hunks"));
                    }
                    ops.push(PatchOp::Update { path: src, move_to, hunks });
                }
            }
        } else if parse_unified_hunk_hdr(lines[i]).is_some() {
            let p = default_path.ok_or("unified diff hunks require '---'/'+++' file headers or a top-level path")?;
            ops.push(PatchOp::Update { path: p.into(), move_to: None, hunks: read_hunks(&mut i, p)? });
        } else {
            return Err("invalid patch: expected '*** Begin Patch'/'*** Update File:' or unified diff '---'/'+++' headers".into());
        }
    }
    if ops.is_empty() { Err("patch contains no file operations".into()) } else { Ok(ops) }
}
fn meta_file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; Some((meta.dev(), meta.ino())) }
    #[cfg(not(unix))]
    { let _ = meta; None }
}
fn is_line_aligned(hay: &str, s: usize, e: usize) -> bool {
    let b = hay.as_bytes();
    (s == 0 || b[s - 1] == b'\n')
        && (e == b.len() || b[e] == b'\n' || (b[e] == b'\r' && b.get(e + 1) == Some(&b'\n')))
}
fn find_anchor_line(hay: &str, anchor: &str) -> Option<(usize, usize)> {
    let want = anchor.trim();
    if want.is_empty() { return None; }
    let scan = |exact: bool| -> Option<(usize, usize)> {
        let (mut hit, mut off) = (None, 0usize);
        for (idx, chunk) in hay.split_inclusive('\n').enumerate() {
            let line = chunk.trim_end_matches(['\r', '\n']);
            if if exact { line.trim() == want } else { line.contains(want) } {
                if hit.is_some() { return None; }
                hit = Some((idx + 1, off + chunk.len()));
            }
            off += chunk.len();
        }
        hit
    };
    scan(true).or_else(|| scan(false))
}
fn is_leaf_symlink(root: &Path, rel: &str) -> bool {
    let t = rel.trim();
    let raw = if Path::new(t).is_absolute() { PathBuf::from(t) } else { root.join(t) };
    fs::symlink_metadata(&raw).is_ok_and(|m| m.file_type().is_symlink())
}
fn match_hunk_span(
    cur: &str,
    (old_str, new_str): (&str, &str),
    (hint, anchor, eof): (Option<usize>, Option<&str>, bool),
    crlf_info: Span,
    lbl: &str,
    (msp, cancel): (&mut Spans, &CancelToken),
) -> Res<(usize, usize, String, bool)> {
    let aligned: Vec<(usize, usize)> = match_pos_lines(cur, old_str, usize::MAX)
        .into_iter()
        .filter(|&(p, _)| is_line_aligned(cur, p, p + old_str.len()))
        .collect();
    let exact = if aligned.len() == 1 { Some(aligned[0].0) } else if aligned.len() > 1 {
        eof.then(|| aligned.last().copied().filter(|&(p, _)| matches!(&cur[p + old_str.len()..], "" | "\n" | "\r\n")).map(|(p, _)| p))
            .flatten()
            .or_else(|| anchor.and_then(|a| find_anchor_line(cur, a)).and_then(|(_, ao)| aligned.iter().find(|&&(p, _)| p >= ao).map(|&(p, _)| p)))
            .or_else(|| hint.and_then(|hl| {
                let near: Vec<_> = aligned.iter().filter(|&&(_, ln)| ln.abs_diff(hl) <= 15).collect();
                (near.len() == 1).then(|| near[0].0)
            }))
    } else { None };
    if let Some(p) = exact { return Ok((p, p + old_str.len(), new_str.into(), false)); }
    let mut op = EditOp { old_string: old_str.into(), new_string: new_str.into(), replace_all: false, line: hint };
    if let Some((mspan, norm)) = resolve_edit_match(cur, &mut op, crlf_info, lbl, Some(msp))? {
        let span = mspan.or_else(|| memmem::find(cur.as_bytes(), op.old_string.as_bytes()).map(|p| (p, p + op.old_string.len())));
        if let Some((s, e)) = span.filter(|&(s, e)| is_line_aligned(cur, s, e)) {
            return Ok((s, e, op.new_string, norm));
        }
    }
    let dl = Instant::now() + DIFF_BUDGET;
    let ah = anchored_hint(cur, old_str, dl, cancel);
    if cancel.is_cancelled() { return Err("tool cancelled by user".into()); }
    let (hint_s, sl) = ah.unwrap_or_else(|| closest_line_hint_until(cur, old_str, dl, cancel));
    if cancel.is_cancelled() { return Err("tool cancelled by user".into()); }
    merge_intervals(msp, &sl);
    Err(format!("{lbl}{hint_s} Nothing was written."))
}
fn apply_patch_hunks(rel: &str, old: &str, hunks: &[PatchHunk], cancel: &CancelToken, msp: &mut Spans) -> Res<(String, bool)> {
    let (mut cur, mut norm_any, mut delta) = (old.to_string(), false, 0isize);
    for (hi, h) in hunks.iter().enumerate() {
        if cancel.is_cancelled() { return Err("tool cancelled by user".into()); }
        let lbl = if hunks.len() > 1 { format!("hunk {} of {} in {rel}: ", hi + 1, hunks.len()) } else { format!("{rel}: ") };
        let (crlf, lf) = count_line_endings(cur.as_bytes());
        let eol = if crlf > 0 && crlf == lf { "\r\n" } else { "\n" };
        if h.old_lines.is_empty() {
            if h.new_lines.is_empty() { continue; }
            let ins = h.new_lines.join(eol);
            let ins_at = |cur: &mut String, off: usize, nl_eof: bool| {
                if off == cur.len() && !cur.ends_with('\n') {
                    if !cur.is_empty() { cur.push_str(eol); }
                    cur.push_str(&ins);
                    if nl_eof { cur.push_str(eol); }
                } else { cur.insert_str(off, &format!("{ins}{eol}")); }
            };
            if cur.is_empty() { ins_at(&mut cur, 0, !h.no_nl_new); }
            else if let Some(ln) = h.line {
                let adj = if ln == 0 { 0 } else { (ln as isize + delta).max(0) as usize };
                let off: usize = cur.split_inclusive('\n').take(adj).map(str::len).sum();
                ins_at(&mut cur, off, !h.no_nl_new);
            } else if let Some((_, ao)) = h.anchor.as_deref().and_then(|a| find_anchor_line(&cur, a)) {
                ins_at(&mut cur, ao, false);
            } else { return Err(format!("{lbl}hunk has no context or removed lines. Nothing was written.")); }
            delta += h.new_lines.len() as isize;
            continue;
        }
        if h.old_lines == h.new_lines && h.no_nl_old == h.no_nl_new { continue; }
        let hint = h.line.filter(|&l| l > 0).map(|l| (l as isize + delta).max(1) as usize)
            .or_else(|| h.eof.then(|| count_nl(cur.as_bytes()).max(1)))
            .or_else(|| h.anchor.as_deref().and_then(|a| find_anchor_line(&cur, a).map(|(ln, _)| ln + 1)));
        let (old_j, new_j) = (h.old_lines.join(eol), h.new_lines.join(eol));
        let (s, mut e, mut rep, norm) = match_hunk_span(
            &cur, (&old_j, &new_j), (hint, h.anchor.as_deref(), h.eof), (crlf, lf), &lbl, (msp, cancel),
        )?;
        if h.new_lines.is_empty() {
            rep.clear();
            if !h.no_nl_old && cur[e..].starts_with(eol) { e += eol.len(); }
        } else if h.no_nl_old && !h.no_nl_new && e == cur.len() {
            rep.push_str(eol);
        } else if !h.no_nl_old && h.no_nl_new && cur[e..].starts_with(eol) && e + eol.len() == cur.len() {
            e += eol.len();
        }
        cur.replace_range(s..e, &rep);
        norm_any |= norm;
        delta += h.new_lines.len() as isize - h.old_lines.len() as isize;
    }
    Ok((cur, norm_any))
}
fn prepare_patch_edits(
    root: &Path,
    patch: &str,
    default_path: Option<&str>,
    (out, cancel): (bool, &CancelToken),
    msnaps: &mut Vec<ReadSnapshot>,
) -> Res<Vec<PreparedEdit>> {
    let ops = parse_patch(patch, default_path)?;
    type PState = (Vec<PreparedEdit>, HashMap<PathBuf, usize>, HashMap<(u64, u64), String>);
    let mut st: PState = (Vec::new(), HashMap::new(), HashMap::new());
    let dup = |r: &str| format!("duplicate target in patch: {r}. Nothing was written.");
    let push_pe = |st: &mut PState, pe: PreparedEdit| -> Res<()> {
        if let Some(prev) = pe.file_id.and_then(|id| st.2.insert(id, pe.rel.clone())) {
            return Err(format!("duplicate target in patch: {prev} and {} refer to the same file. Nothing was written.", pe.rel));
        }
        st.1.insert(pe.path.clone(), st.0.len());
        st.0.push(pe);
        Ok(())
    };
    let read_raw = |p: &Path, r: &str| -> Res<(fs::Metadata, Vec<u8>)> {
        let (mut f, m) = open_regular(p).map_err(|e| e.message(r))?;
        let mut raw = Vec::new();
        f.read_to_end(&mut raw).map_err(|e| NotRegular::Io(e).message(r))?;
        Ok((m, raw))
    };
    let read_for_write = |path: &Path, rel: &str, new: String| -> Res<PreparedEdit> {
        let mut pe = PreparedEdit { path: path.to_path_buf(), rel: rel.into(), kind: PreparedKind::Write, new, total: 1, ..Default::default() };
        match open_regular(path) {
            Ok((mut f, m)) => {
                let mut raw = Vec::new();
                f.read_to_end(&mut raw).map_err(|e| NotRegular::Io(e).message(rel))?;
                (pe.file_id, pe.existed, pe.old_perms) = (meta_file_id(&m), true, Some(m.permissions()));
                (pe.old, pe.old_bytes) = (String::from_utf8_lossy(&raw).into_owned(), Some(raw));
            }
            Err(NotRegular::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            Err(other) => return Err(other.message(rel)),
        }
        Ok(pe)
    };
    let mk_del = |path, rel, fid, perms, old, raw, stamp| PreparedEdit {
        path, rel, file_id: fid, old_perms: perms, kind: PreparedKind::Delete,
        existed: true, old, old_bytes: Some(raw), old_stamp: stamp, total: 1, ..Default::default()
    };
    for op in ops {
        if cancel.is_cancelled() {
            return Err("tool cancelled by user".into());
        }
        match op {
            PatchOp::Add { path: rel, content } => {
                let path = resolve_write_path(root, &rel, false, out)?;
                if st.1.contains_key(&path) {
                    return Err(dup(&rel));
                }
                push_pe(&mut st, read_for_write(&path, &rel, content)?)?;
            }
            PatchOp::Delete { path: rel, hunks } => {
                let path = resolve_write_path(root, &rel, false, out)?;
                if is_leaf_symlink(root, &rel) {
                    return Err(format!("cannot delete symlink: {rel}. Nothing was written."));
                }
                if st.1.contains_key(&path) {
                    return Err(dup(&rel));
                }
                let (meta, raw) = read_raw(&path, &rel)?;
                let old = String::from_utf8_lossy(&raw).into_owned();
                if !hunks.is_empty() {
                    let text = std::str::from_utf8(&raw)
                        .map_err(|_| format!("cannot verify text delete patch on binary file {rel}. Nothing was written."))?;
                    if !apply_patch_hunks(&rel, text, &hunks, cancel, &mut Vec::new())?.0.is_empty() {
                        return Err(format!("stale delete patch for {rel}: current file differs from removed hunks. Nothing was written."));
                    }
                }
                push_pe(&mut st, mk_del(path, rel, meta_file_id(&meta), Some(meta.permissions()), old, raw, None))?;
            }
            PatchOp::Update { path: rel, move_to, hunks } => {
                let src_path = resolve_write_path(root, &rel, false, out)?;
                let dst_opt = move_to
                    .as_deref()
                    .map(|dr| resolve_write_path(root, dr, false, out).map(|dp| (dp != src_path).then_some((dr, dp))))
                    .transpose()?
                    .flatten();
                if dst_opt.is_some() && is_leaf_symlink(root, &rel) {
                    return Err(format!("cannot move symlink: {rel}. Nothing was written."));
                }
                if let Some(&idx) = st.1.get(&src_path) {
                    if matches!(st.0[idx].kind, PreparedKind::Delete) || dst_opt.is_some() {
                        return Err(dup(&rel));
                    }
                    let (new, norm) = apply_patch_hunks(&rel, &st.0[idx].new, &hunks, cancel, &mut Vec::new())?;
                    (st.0[idx].new, st.0[idx].normalized_any, st.0[idx].total) =
                        (new, st.0[idx].normalized_any | norm, st.0[idx].total + hunks.len());
                    continue;
                }
                let (mut file, meta) = open_regular(&src_path).map_err(|e| e.message(&rel))?;
                let old = read_all_sized(&mut file, meta.len()).map_err(|e| NotRegular::Io(e).message(&rel))?;
                let (old_stamp, mut msp) = (stat_cached(&src_path, &meta), Vec::new());
                let (new, norm) = match apply_patch_hunks(&rel, &old, &hunks, cancel, &mut msp) {
                    Ok(v) => v,
                    Err(e) => {
                        if !msp.is_empty() && msnaps.len() < 4 && old.len() as u64 <= MAX_FILE_BYTES {
                            let (fb, stamp) = (old.len(), old_stamp.unwrap_or_else(|| sha256_bytes(old.as_bytes())));
                            let (lines, n_lines) = CachedLines::from_owned(old, true);
                            msnaps.push(ReadSnapshot::ranged((src_path, stamp), lines, msp, (n_lines, fb, false)));
                        }
                        return Err(e);
                    }
                };
                if dst_opt.is_none() && new == old {
                    return Err(format!("patch for {rel} made no changes. Nothing was written."));
                }
                let (fid, perms) = (meta_file_id(&meta), Some(meta.permissions()));
                if let Some((dst_rel, dst_path)) = dst_opt {
                    if st.1.contains_key(&dst_path) {
                        return Err(dup(dst_rel));
                    }
                    let mut dst_pe = read_for_write(&dst_path, dst_rel, new)?;
                    (dst_pe.normalized_any, dst_pe.total, dst_pe.new_perms) = (norm, hunks.len().max(1), perms.clone());
                    push_pe(&mut st, dst_pe)?;
                    let ob = old.as_bytes().to_vec();
                    push_pe(&mut st, mk_del(src_path, rel, fid, perms, old, ob, old_stamp))?;
                } else {
                    push_pe(&mut st, PreparedEdit {
                        path: src_path, rel, file_id: fid, old_perms: perms, kind: PreparedKind::Edit,
                        existed: true, old, old_stamp, new, normalized_any: norm, total: hunks.len(), ..Default::default()
                    })?;
                }
            }
        }
    }
    Ok(st.0)
}
#[cfg(test)]
pub(crate) fn edit_file(root: &Path, args: &Value, cancel: &CancelToken) -> Out {
    edit_file_with_policy(root, args, false, cancel)
}
fn edit_file_with_policy(
    root: &Path,
    args: &Value,
    out: bool,
    cancel: &CancelToken,
) -> Out {
    let (skip, mut msnaps) = (verify_command(args).is_some(), Vec::new());
    let res = (|| -> Res<Out> {
        if let Some(pv) = args.get("patch").filter(|v| !v.is_null()) {
            let patch = pv.as_str().ok_or("patch must be a string")?;
            if "old_string|old|new_string|new|edits|files|content"
                .split('|')
                .any(|k| args.get(k).is_some_and(|v| !v.is_null()))
            {
                return Err(
                    "cannot combine patch with old_string/new_string, edits, files, or content"
                        .into(),
                );
            }
            let prep =
                prepare_patch_edits(root, patch, file_path_arg(args), (out, cancel), &mut msnaps)?;
            return commit_prepared_edits(root, prep, out, skip);
        }
        let entries = parse_edit_file_entries(args)?;
        let multi = entries.len() > 1;
        let (mut prep, mut spaths, mut sids, mut failed, mut errs) = (
            Vec::<PreparedEdit>::new(),
            HashMap::new(),
            HashMap::new(),
            HashSet::new(),
            Vec::new(),
        );
        for (idx, entry) in entries.iter().enumerate() {
            let res_p = multi
                .then(|| {
                    file_path_arg(entry).and_then(|r| resolve_write_path(root, r, false, out).ok())
                })
                .flatten();
            if res_p.as_ref().is_some_and(|p| failed.contains(p)) {
                continue;
            }
            let prior = res_p
                .as_ref()
                .and_then(|p| spaths.get(p).copied())
                .map(|i| &mut prep[i]);
            match prepare_single_edit(root, entry, (out, cancel), prior, &mut msnaps) {
                Ok(Some(edit)) => {
                    if let Some(prev) = edit
                        .file_id
                        .and_then(|id| sids.insert(id, edit.rel.clone()))
                    {
                        return Err(format!("duplicate target in files: {prev} and {} refer to the same file; combine edits for the same file into one entry. Nothing was written.", edit.rel));
                    }
                    spaths.insert(edit.path.clone(), prep.len());
                    prep.push(edit);
                }
                Ok(None) => {}
                Err(e) => {
                    if !multi || cancel.is_cancelled() {
                        return Err(e);
                    }
                    if let Some(p) = res_p {
                        failed.insert(p);
                    }
                    if errs.len() < 4 {
                        errs.push((idx, file_path_arg(entry).unwrap_or("?"), e));
                    }
                }
            }
        }
        if !errs.is_empty() {
            let ls: Vec<_> = errs
                .into_iter()
                .map(|(i, r, e)| {
                    let s = if e.to_ascii_lowercase().contains("nothing was written") {
                        ""
                    } else {
                        " Nothing was written."
                    };
                    format!("files[{i}] ({r}): {e}{s}")
                })
                .collect();
            return Err(ls.join("\n---\n"));
        }
        commit_prepared_edits(root, prep, out, skip)
    })();
    res.unwrap_or_else(|e| Out {
        ok: false,
        output: e,
        read_snapshots: msnaps,
        ..Default::default()
    })
}
fn rollback_prepared_edits(
    written: &[PreparedEdit],
    created_dirs: &[Vec<PathBuf>],
    err: String,
    preserve_hardlinks: bool,
) -> String {
    let mut failed = Vec::new();
    for (p, dirs) in written.iter().zip(created_dirs).rev() {
        let ok = if p.existed {
            if let Some(m) = fs::symlink_metadata(&p.path)
                .ok()
                .filter(|m| m.file_type().is_file())
            {
                #[cfg(unix)]
                let perms = std::os::unix::fs::PermissionsExt::from_mode(
                    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) | 0o200,
                );
                #[cfg(not(unix))]
                let perms = {
                    let mut pm = m.permissions();
                    pm.set_readonly(false);
                    pm
                };
                let _ = fs::set_permissions(&p.path, perms);
            }
            let bytes = p.old_bytes.as_deref().unwrap_or(p.old.as_bytes());
            write_regular(&p.path, &p.rel, bytes, 0o666, preserve_hardlinks).is_ok()
                && p.old_perms
                    .as_ref()
                    .is_none_or(|pm| fs::set_permissions(&p.path, pm.clone()).is_ok())
        } else {
            fs::remove_file(&p.path).is_ok()
        };
        for d in dirs {
            let _ = fs::remove_dir(d);
        }
        if !ok {
            failed.push(p.rel.as_str());
        }
    }
    if failed.is_empty() {
        format!("{err}. Earlier files in this batch were restored.")
    } else {
        format!("{err}; rollback failed for: {}", failed.join(", "))
    }
}
fn strip_line_number_prefixes(
    text: &str,
    expected: Option<(usize, &str)>,
) -> Option<(String, usize, &'static str)> {
    const DELIMS: [&str; 6] = [": ", "| ", " ", "\t", ":", "|"];
    let (mut out, mut first_num, mut prev_num, mut delim) = (
        String::with_capacity(text.len()),
        None,
        None::<usize>,
        None::<&'static str>,
    );
    for chunk in text.split_inclusive('\n') {
        let (line, end) = split_line_ending(chunk);
        if line.is_empty() {
            out.push_str(end);
            continue;
        }
        let t = line.trim_start_matches(' ');
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=6).contains(&digits) {
            return None;
        }
        let (num, rest) = (t[..digits].parse::<usize>().ok()?, &t[digits..]);
        let (d, body) = match (delim, expected) {
            (Some(d), _) => (d, rest.strip_prefix(d)?),
            (None, Some((_, w))) => {
                let &d = DELIMS.iter().find(|&&c| c == w)?;
                (d, rest.strip_prefix(d)?)
            }
            (None, None) => DELIMS
                .iter()
                .find_map(|&d| rest.strip_prefix(d).map(|b| (d, b)))?,
        };
        if expected.is_some_and(|(wf, _)| first_num.is_none() && num != wf)
            || prev_num.is_some_and(|p| num != p.saturating_add(1))
        {
            return None;
        }
        first_num.get_or_insert(num);
        prev_num = Some(num);
        delim = Some(d);
        out.push_str(body);
        out.push_str(end);
    }
    let (first, d) = (first_num?, delim?);
    (expected.is_some() || !out.is_empty()).then_some((out, first, d))
}
struct WalkEntry<'a> {
    #[cfg(unix)]
    dir: &'a Path,
    #[cfg(unix)]
    dfd: libc::c_int,
    #[cfg(unix)]
    nb: &'a [u8],
    #[cfg(unix)]
    c_ptr: *const libc::c_char,
    #[cfg(unix)]
    is_lnk: bool,
    #[cfg(not(unix))]
    path: &'a Path,
    #[cfg(not(unix))]
    entry: &'a ignore::DirEntry,
}
impl WalkEntry<'_> {
    fn matches(
        &self,
        ext: Option<&[u8]>,
        fm: Option<&globset::GlobMatcher>,
        base: &Path,
        name_too: bool,
    ) -> bool {
        #[cfg(unix)]
        {
            if let Some(e) = ext {
                return matches_ext_bytes(self.nb, e);
            }
            let Some(m) = fm else { return true };
            let name = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(self.nb);
            let rel = self.dir.strip_prefix(base).unwrap_or(self.dir).join(name);
            (name_too && m.is_match(Path::new(name))) || m.is_match(rel)
        }
        #[cfg(not(unix))]
        {
            let name = self.path.file_name();
            if let Some(e) = ext {
                return name
                    .and_then(OsStr::to_str)
                    .is_some_and(|n| matches_ext_bytes(n.as_bytes(), e));
            }
            let Some(m) = fm else { return true };
            let rel = self.path.strip_prefix(base).unwrap_or(self.path);
            (name_too && name.is_some_and(|n| m.is_match(Path::new(n)))) || m.is_match(rel)
        }
    }
    fn full(&self) -> PathBuf {
        #[cfg(unix)]
        {
            self.dir
                .join(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(self.nb))
        }
        #[cfg(not(unix))]
        {
            self.path.to_path_buf()
        }
    }
    fn check_scope(&self, sc: &Path) -> Option<Option<PathBuf>> {
        #[cfg(unix)]
        {
            if !self.is_lnk {
                return Some(None);
            }
            let f = self.full();
            f.canonicalize()
                .is_ok_and(|p| p.starts_with(sc))
                .then_some(Some(f))
        }
        #[cfg(not(unix))]
        {
            let _ = sc;
            Some(None)
        }
    }
    fn mtime(&self) -> (i64, i64) {
        #[cfg(unix)]
        {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            if unsafe { libc::fstatat(self.dfd, self.c_ptr, st.as_mut_ptr(), 0) } != 0 {
                return (0, 0);
            }
            let s = unsafe { st.assume_init() };
            #[allow(clippy::unnecessary_cast)]
            (s.st_mtime as i64, s.st_mtime_nsec as i64)
        }
        #[cfg(not(unix))]
        self.entry
            .metadata()
            .ok()
            .and_then(|m| {
                m.modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
            })
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64))
    }
    fn read_bounded<'b>(&self, buf: &'b mut Vec<u8>) -> Result<&'b [u8], usize> {
        #[cfg(unix)]
        let mut file = {
            let flags = libc::O_RDONLY
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC
                | if self.is_lnk { 0 } else { libc::O_NOFOLLOW };
            let fd = unsafe { libc::openat(self.dfd, self.c_ptr, flags) };
            if fd < 0 {
                return Err(4);
            }
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
                unsafe { libc::close(fd) };
                return Err(4);
            }
            let st = unsafe { st.assume_init() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                unsafe { libc::close(fd) };
                return Err(4);
            }
            if st.st_size > MAX_FILE_BYTES as _ {
                unsafe { libc::close(fd) };
                return Err(2);
            }
            unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) }
        };
        #[cfg(not(unix))]
        let mut file = fs::File::open(self.path).map_err(|_| 4usize)?;
        buf.clear();
        file.by_ref()
            .take(65_536)
            .read_to_end(buf)
            .map_err(|_| 4usize)?;
        if buf.len() >= 65_536 {
            if file.metadata().map_err(|_| 4usize)?.len() > MAX_FILE_BYTES {
                return Err(2);
            }
            file.take(MAX_FILE_BYTES - 65_536 + 1)
                .read_to_end(buf)
                .map_err(|_| 4usize)?;
            if buf.len() as u64 > MAX_FILE_BYTES {
                return Err(2);
            }
        }
        Ok(buf.as_slice())
    }
}
#[cfg(not(unix))]
mod unix_walk {
    use super::*;
    pub(super) fn run<
        S: Default + 'static,
        F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static,
        FL: Fn(S) + Send + Sync + 'static,
    >(
        sc: &Path,
        walk_root: &Path,
        _: &Path,
        on_file: F,
        flush: FL,
    ) {
        let canon = canon_or(walk_root);
        let in_repo = canon
            .ancestors()
            .any(|d| d.join(".git").exists() || d.join(".jj").exists());
        let mut w = ignore::WalkBuilder::new(walk_root);
        w.hidden(false)
            .require_git(false)
            .parents(in_repo)
            .git_ignore(true)
            .git_exclude(in_repo)
            .git_global(in_repo)
            .filter_entry(|e| e.file_name() != OsStr::new(".git"))
            .max_depth(Some(24));
        w.threads(walk_threads()).build_parallel().run(|| {
            let mut buf = Vec::new();
            Box::new(move |entry| {
                if let Ok(e) = entry {
                    let is_f = e.file_type().map_or_else(
                        || e.path().is_file(),
                        |t| t.is_file() || (t.is_symlink() && e.path().is_file()),
                    );
                    if is_f
                        && (!e.path_is_symlink()
                            || e.path().canonicalize().is_ok_and(|p| p.starts_with(sc)))
                    {
                        let mut st = S::default();
                        on_file(
                            &mut st,
                            WalkEntry {
                                path: e.path(),
                                entry: &e,
                            },
                            &mut buf,
                        );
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
    G.get_or_init(|| {
        let (g, _) = Gitignore::global();
        (!g.is_empty()).then_some(g)
    })
    .as_ref()
}
#[cfg(unix)]
struct FdGuard(libc::c_int);
#[cfg(unix)]
impl Drop for FdGuard {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}
#[cfg(all(unix, not(target_os = "linux")))]
struct DirGuard(*mut libc::DIR);
#[cfg(all(unix, not(target_os = "linux")))]
impl Drop for DirGuard {
    fn drop(&mut self) {
        unsafe {
            libc::closedir(self.0);
        }
    }
}
#[cfg(unix)]
fn visit_dir_with_fd<T>(
    dir: &Path,
    nofollow: bool,
    st: &mut T,
    mut cb: impl FnMut(&mut T, libc::c_int, &[u8], *const libc::c_char, u8) -> bool,
    on_done: impl FnOnce(&mut T, libc::c_int),
) -> Option<()> {
    let cpath = std::ffi::CString::new(<OsStr as std::os::unix::ffi::OsStrExt>::as_bytes(
        dir.as_os_str(),
    ))
    .ok()?;
    let open_flags = libc::O_RDONLY
        | libc::O_DIRECTORY
        | libc::O_CLOEXEC
        | if nofollow { libc::O_NOFOLLOW } else { 0 };
    #[cfg(target_os = "linux")]
    let (dfd, _g) = {
        let fd = unsafe { libc::open(cpath.as_ptr(), open_flags) };
        if fd < 0 {
            return None;
        }
        let g = FdGuard(fd);
        #[repr(align(8))]
        struct Buf([u8; 8192]);
        let mut buf = Buf([0u8; 8192]);
        'rd: loop {
            let n =
                unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.0.as_mut_ptr(), buf.0.len()) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let (n, mut off) = (n as usize, 0usize);
            while off + 19 < n {
                let rlen = u16::from_ne_bytes([buf.0[off + 16], buf.0[off + 17]]) as usize;
                if rlen < 20 || off + rlen > n {
                    break;
                }
                let Some(nul) = memchr(0, &buf.0[off + 19..off + rlen]) else {
                    break;
                };
                let nb = &buf.0[off + 19..off + 19 + nul];
                if !cb(
                    st,
                    fd,
                    nb,
                    nb.as_ptr().cast::<libc::c_char>(),
                    buf.0[off + 18],
                ) {
                    break 'rd;
                }
                off += rlen;
            }
        }
        (fd, g)
    };
    #[cfg(not(target_os = "linux"))]
    let (dfd, _g) = {
        let fd = unsafe { libc::open(cpath.as_ptr(), open_flags) };
        if fd < 0 {
            return None;
        }
        let d = unsafe { libc::fdopendir(fd) };
        if d.is_null() {
            unsafe { libc::close(fd) };
            return None;
        }
        let (g, dfd) = (DirGuard(d), unsafe { libc::dirfd(d) });
        loop {
            let ent = unsafe { libc::readdir(d) };
            if ent.is_null() {
                break;
            }
            let np = unsafe { (*ent).d_name.as_ptr() };
            if !cb(
                st,
                dfd,
                unsafe { std::ffi::CStr::from_ptr(np) }.to_bytes(),
                np,
                unsafe { (*ent).d_type },
            ) {
                break;
            }
        }
        (dfd, g)
    };
    on_done(st, dfd);
    Some(())
}
#[cfg(unix)]
pub(crate) fn visit_dir_raw(
    dir: &Path,
    mut cb: impl FnMut(libc::c_int, &[u8], *const libc::c_char, u8) -> bool,
) -> Option<()> {
    visit_dir_with_fd(
        dir,
        true,
        &mut (),
        |(), d, nb, np, dt| cb(d, nb, np, dt),
        |(), _| {},
    )
}
pub(crate) fn par_pool_run(n: usize, work: Arc<dyn Fn() + Send + Sync>) {
    #[cfg(unix)]
    unix_walk::par_run(n, work);
    #[cfg(not(unix))]
    {
        let _ = n;
        work();
    }
}
#[cfg(unix)]
mod unix_walk {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{
        atomic::Ordering::{AcqRel, Acquire},
        Condvar,
    };

    type Task = Arc<dyn Fn() + Send + Sync>;
    struct Pool {
        q: Mutex<Vec<Task>>,
        cv: Condvar,
        threads: AtomicUsize,
    }
    fn pool() -> &'static Arc<Pool> {
        static POOL: OnceLock<Arc<Pool>> = OnceLock::new();
        POOL.get_or_init(|| {
            let p = Arc::new(Pool {
                q: Mutex::new(Vec::with_capacity(32)),
                cv: Condvar::new(),
                threads: AtomicUsize::new(0),
            });
            let n = (0..walk_threads())
                .filter(|_| {
                    let wp = p.clone();
                    std::thread::Builder::new()
                        .name("omx-walk".into())
                        .spawn(move || loop {
                            let task = {
                                let mut q = lock(&wp.q);
                                while q.is_empty() {
                                    q = wp.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                                }
                                q.pop().unwrap()
                            };
                            let _ =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task()));
                        })
                        .is_ok()
                })
                .count();
            p.threads.store(n, Relaxed);
            p
        })
    }
    impl Pool {
        fn submit(&self, n: usize, mut mk: impl FnMut() -> Task) {
            {
                let mut q = lock(&self.q);
                for _ in 0..n {
                    q.push(mk());
                }
            }
            if n == 1 {
                self.cv.notify_one();
            } else {
                self.cv.notify_all();
            }
        }
    }
    struct Barrier {
        pending: AtomicUsize,
        done: Mutex<bool>,
        cv: Condvar,
    }
    impl Barrier {
        fn new(n: usize) -> Self {
            Self {
                pending: AtomicUsize::new(n),
                done: Mutex::new(false),
                cv: Condvar::new(),
            }
        }
        fn dec(&self) {
            if self.pending.fetch_sub(1, AcqRel) == 1 {
                *lock(&self.done) = true;
                self.cv.notify_all();
            }
        }
        fn wait(&self) {
            if self.pending.load(Acquire) == 0 {
                return;
            }
            let mut d = lock(&self.done);
            while !*d {
                d = self.cv.wait(d).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
    struct DecGuard<'a>(&'a Barrier);
    impl Drop for DecGuard<'_> {
        fn drop(&mut self) {
            self.0.dec();
        }
    }
    struct WorkerGuard<'a>(&'a AtomicUsize);
    impl Drop for WorkerGuard<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, AcqRel);
        }
    }
    pub(super) fn par_run(n: usize, work: Task) {
        let p = pool();
        let spawn = n.saturating_sub(1).min(p.threads.load(Relaxed));
        if spawn == 0 {
            work();
            return;
        }
        let bar = Arc::new(Barrier::new(spawn));
        p.submit(spawn, || {
            let (w, b) = (work.clone(), bar.clone());
            Arc::new(move || {
                let _g = DecGuard(&b);
                w();
            })
        });
        work();
        bar.wait();
    }
    struct Scratch {
        names: Vec<u8>,
        ents: Vec<(u32, u32, u8)>,
        buf: Vec<u8>,
    }
    thread_local! {
        static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch { names: Vec::with_capacity(4096), ents: Vec::with_capacity(128), buf: Vec::new() });
    }
    type IgLevel = (Option<Arc<Gitignore>>, Option<Arc<Gitignore>>);
    fn load_ig_pair(base: &Path, gi: bool, ig: bool) -> Option<IgLevel> {
        let load = |on: bool, n: &str| {
            let p = on.then(|| base.join(n)).filter(|p| p.is_file())?;
            let (r, _) = Gitignore::new(&p);
            (!r.is_empty()).then(|| Arc::new(r))
        };
        match (load(gi, ".gitignore"), load(ig, ".ignore")) {
            (None, None) => None,
            pair => Some(pair),
        }
    }
    struct IgCfg {
        repo_root: Option<PathBuf>,
        exclude: Option<Arc<Gitignore>>,
        global: Option<&'static Gitignore>,
        remap: Option<PathPair>,
    }
    impl IgCfg {
        fn build(scope_canon: &Path, walk_root: &Path, canon: &Path) -> (Self, Vec<IgLevel>) {
            let repo_root = canon
                .ancestors()
                .find(|d| d.join(".git").exists() || d.join(".jj").exists())
                .map(Path::to_path_buf);
            let exclude = repo_root.as_deref().and_then(|rr| {
                let dg = rr.join(".git");
                let cd = if dg.is_dir() {
                    dg
                } else {
                    crate::notes::resolve_git_dirs(rr).map_or(dg, |(_, _, c)| c)
                };
                let ex = cd.join("info/exclude");
                if !ex.is_file() {
                    return None;
                }
                let mut gb = ignore::gitignore::GitignoreBuilder::new(rr);
                let _ = gb.add(&ex);
                gb.build().ok().filter(|g| !g.is_empty()).map(Arc::new)
            });
            let mut levels = Vec::new();
            let top = repo_root.as_deref().unwrap_or(scope_canon);
            if let Ok(rel) = canon.strip_prefix(top) {
                let mut cur = top.to_path_buf();
                for c in rel.components() {
                    levels.extend(load_ig_pair(&cur, true, true));
                    cur.push(c);
                }
            }
            let global = repo_root.as_ref().and_then(|_| global_gitignore());
            let remap =
                (walk_root != canon).then(|| (walk_root.to_path_buf(), canon.to_path_buf()));
            (
                Self {
                    repo_root,
                    exclude,
                    global,
                    remap,
                },
                levels,
            )
        }
        fn map_path<'a>(&self, raw: &'a Path) -> Cow<'a, Path> {
            self.remap
                .as_ref()
                .and_then(|(f, t)| raw.strip_prefix(f).ok().map(|r| Cow::Owned(t.join(r))))
                .unwrap_or(Cow::Borrowed(raw))
        }
        fn dropped(&self, levels: &[IgLevel], raw_path: &Path, is_dir: bool) -> bool {
            let path = self.map_path(raw_path);
            let hit = |r: &Gitignore, p: &Path| {
                let m = r.matched(p, is_dir);
                (!m.is_none()).then(|| m.is_ignore())
            };
            for (gi, ig) in levels.iter().rev() {
                for r in [ig, gi].into_iter().flatten() {
                    if let Some(v) = hit(r, &path) {
                        return v;
                    }
                }
            }
            if let Some(v) = self.exclude.as_deref().and_then(|r| hit(r, &path)) {
                return v;
            }
            self.global
                .zip(self.repo_root.as_deref())
                .and_then(|(g, rr)| hit(g, path.strip_prefix(rr).unwrap_or(&path)))
                .unwrap_or(false)
        }
    }
    struct DirWork {
        dir: PathBuf,
        depth: usize,
        levels: Arc<[IgLevel]>,
    }
    struct Job<S, F, FL> {
        cfg: IgCfg,
        work: Mutex<Vec<DirWork>>,
        bar: Barrier,
        workers: AtomicUsize,
        on_file: F,
        flush: FL,
        _m: std::marker::PhantomData<fn() -> S>,
    }
    pub(super) fn run<
        S: Default + 'static,
        F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static,
        FL: Fn(S) + Send + Sync + 'static,
    >(
        sc: &Path,
        walk_root: &Path,
        canon: &Path,
        on_file: F,
        flush: FL,
    ) {
        let Ok(meta) = fs::metadata(walk_root) else {
            return;
        };
        if meta.is_file() {
            if let Ok(cp) = CString::new(walk_root.as_os_str().as_bytes()) {
                let mut st = S::default();
                let nb = walk_root.file_name().map_or(&b""[..], OsStr::as_bytes);
                let we = WalkEntry {
                    dir: walk_root.parent().unwrap_or(Path::new("")),
                    dfd: libc::AT_FDCWD,
                    nb,
                    c_ptr: cp.as_ptr(),
                    is_lnk: false,
                };
                SCRATCH.with(|sc| on_file(&mut st, we, &mut sc.borrow_mut().buf));
                flush(st);
            }
            return;
        }
        if !meta.is_dir() {
            return;
        }
        let (cfg, init) = IgCfg::build(sc, walk_root, canon);
        let first = DirWork {
            dir: walk_root.to_path_buf(),
            depth: 0,
            levels: init.into(),
        };
        let job = Arc::new(Job {
            cfg,
            work: Mutex::new(vec![first]),
            bar: Barrier::new(1),
            workers: AtomicUsize::new(0),
            on_file,
            flush,
            _m: std::marker::PhantomData,
        });
        job.drain();
        job.bar.wait();
    }
    fn classify(dfd: libc::c_int, c_ptr: *const libc::c_char, dt: u8) -> Option<(bool, bool)> {
        match dt {
            libc::DT_REG => Some((false, false)),
            libc::DT_DIR => Some((true, false)),
            libc::DT_LNK => {
                (stat_ft(dfd, c_ptr, 0) == Some(libc::S_IFREG)).then_some((false, true))
            }
            libc::DT_UNKNOWN => match stat_ft(dfd, c_ptr, libc::AT_SYMLINK_NOFOLLOW)? {
                libc::S_IFREG => Some((false, false)),
                libc::S_IFDIR => Some((true, false)),
                libc::S_IFLNK => classify(dfd, c_ptr, libc::DT_LNK),
                _ => None,
            },
            _ => None,
        }
    }
    impl<
            S: Default + 'static,
            F: Fn(&mut S, WalkEntry<'_>, &mut Vec<u8>) + Send + Sync + 'static,
            FL: Fn(S) + Send + Sync + 'static,
        > Job<S, F, FL>
    {
        fn wake_pool(self: &Arc<Self>, rem: usize) {
            let target = rem.min(pool().threads.load(Relaxed));
            if target == 0 {
                return;
            }
            let wake = loop {
                let cur = self.workers.load(Acquire);
                if cur >= target {
                    return;
                }
                if self
                    .workers
                    .compare_exchange_weak(cur, target, AcqRel, Acquire)
                    .is_ok()
                {
                    break target - cur;
                }
            };
            pool().submit(wake, || {
                let j2 = self.clone();
                Arc::new(move || {
                    let _wg = WorkerGuard(&j2.workers);
                    j2.drain();
                })
            });
        }
        fn process_dir(&self, item: DirWork, local: &mut S, pushed: &mut Vec<DirWork>) {
            SCRATCH.with(|sc| {
                let Scratch { names, ents, buf } = &mut *sc.borrow_mut();
                names.clear();
                ents.clear();
                let mut st = (names, ents, false, false);
                let _ = visit_dir_with_fd(
                    &item.dir,
                    item.depth > 0,
                    &mut st,
                    |(names, ents, gi, ig), _, nb, _, dt| {
                        if nb != b"." && nb != b".." && nb != b".git" {
                            if nb == b".gitignore" {
                                *gi = true;
                            } else if nb == b".ignore" {
                                *ig = true;
                            }
                            let off = names.len() as u32;
                            names.extend_from_slice(nb);
                            names.push(0);
                            ents.push((off, nb.len() as u32, dt));
                        }
                        true
                    },
                    |(names, ents, gi, ig), dfd| {
                        let extra = (*gi || *ig)
                            .then(|| load_ig_pair(&self.cfg.map_path(&item.dir), *gi, *ig))
                            .flatten();
                        let levels: Arc<[IgLevel]> = match extra {
                            Some(ex) => item
                                .levels
                                .iter()
                                .cloned()
                                .chain([ex])
                                .collect::<Vec<_>>()
                                .into(),
                            None => item.levels,
                        };
                        let has_rules = !levels.is_empty()
                            || self.cfg.exclude.is_some()
                            || self.cfg.global.is_some();
                        let mut sp = if has_rules {
                            item.dir.clone()
                        } else {
                            PathBuf::new()
                        };
                        for &(off, len, dt) in ents.iter() {
                            let nb = &names[off as usize..(off + len) as usize];
                            let c_ptr =
                                unsafe { names.as_ptr().add(off as usize).cast::<libc::c_char>() };
                            let Some((is_dir, is_lnk)) = classify(dfd, c_ptr, dt) else {
                                continue;
                            };
                            if has_rules {
                                sp.push(OsStr::from_bytes(nb));
                                let drop_it = self.cfg.dropped(&levels, &sp, is_dir);
                                sp.pop();
                                if drop_it {
                                    continue;
                                }
                            }
                            if is_dir && item.depth + 1 < 24 {
                                let dir = item.dir.join(OsStr::from_bytes(nb));
                                pushed.push(DirWork {
                                    dir,
                                    depth: item.depth + 1,
                                    levels: Arc::clone(&levels),
                                });
                            } else if !is_dir {
                                (self.on_file)(
                                    local,
                                    WalkEntry {
                                        dir: &item.dir,
                                        dfd,
                                        nb,
                                        c_ptr,
                                        is_lnk,
                                    },
                                    buf,
                                );
                            }
                        }
                    },
                );
            });
        }
        fn drain(self: &Arc<Self>) {
            let mut local = S::default();
            let mut cur = lock(&self.work).pop();
            while let Some(mut item) = cur {
                let _guard = DecGuard(&self.bar);
                loop {
                    let mut pushed = Vec::new();
                    self.process_dir(item, &mut local, &mut pushed);
                    let next = pushed.pop();
                    if !pushed.is_empty() {
                        let rem = {
                            let mut w = lock(&self.work);
                            self.bar.pending.fetch_add(pushed.len(), Relaxed);
                            w.extend(pushed);
                            w.len()
                        };
                        self.wake_pool(rem);
                    }
                    let Some(n) = next else { break };
                    item = n;
                }
                cur = lock(&self.work).pop();
                if cur.is_none() {
                    (self.flush)(std::mem::take(&mut local));
                }
            }
        }
    }
}
pub(crate) fn glob_walk_root(root: &Path, pattern: &str) -> PathBuf {
    let lit = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    let Some(i) = pattern[..lit].rfind('/') else {
        return root.to_path_buf();
    };
    let p = Path::new(&pattern[..i]);
    if !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_))) {
        root.join(p)
    } else {
        root.to_path_buf()
    }
}
fn touches_git(rel: &Path) -> bool {
    rel.components()
        .any(|c| c.as_os_str() == OsStr::new(".git"))
}
pub(crate) fn normalize_pattern(mut p: &str) -> &str {
    loop {
        let t = p.trim_start_matches('/').trim_start_matches("./");
        if t == p {
            return t;
        }
        p = t;
    }
}
fn walk_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(6)
}
fn search_roots(root: &Path, sub: Option<&str>) -> Res<(PathBuf, PathBuf, PathBuf)> {
    let rc = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve project root: {e}"))?;
    let (sc, base) = match sub {
        Some(s) => resolve_scoped_path_with_canon((root, &rc), s, (false, false, true))?,
        None => (rc.clone(), rc.clone()),
    };
    if base.strip_prefix(&sc).is_ok_and(touches_git) {
        return Err(".git is excluded from search".into());
    }
    Ok((rc, sc, base))
}
fn matches_ext_bytes(name: &[u8], ext: &[u8]) -> bool {
    name.len() > ext.len()
        && name[name.len() - ext.len() - 1] == b'.'
        && &name[name.len() - ext.len()..] == ext
}
fn compile_glob<'a>(
    raw: &'a str,
    no_slash: bool,
    empty_err: &str,
) -> Res<(globset::GlobMatcher, Option<&'a str>)> {
    let g = normalize_pattern(raw);
    if g.is_empty() {
        return Err(empty_err.into());
    }
    let ext = (!no_slash || !g.contains('/'))
        .then(|| g.strip_prefix("**/").unwrap_or(g).strip_prefix("*."))
        .flatten()
        .filter(|e| !e.is_empty() && !e.contains(['*', '?', '[', ']', '{', '}', '/', '\\', '.']));
    Ok((
        globset::Glob::new(g)
            .map_err(|e| format!("invalid glob: {e}"))?
            .compile_matcher(),
        ext,
    ))
}
pub(crate) fn glob_tool(root: &Path, args: &Value) -> Out {
    glob_inner(root, args).unwrap_or_else(Out::err)
}
fn glob_inner(root: &Path, args: &Value) -> Res<Out> {
    let pat = args["pattern"]
        .as_str()
        .ok_or("missing required argument: pattern")?;
    let (matcher, fast_ext) = compile_glob(
        pat,
        false,
        "empty glob pattern; give a pattern like \"**/*.rs\"",
    )?;
    let pattern = normalize_pattern(pat);
    let sub = str_nonempty(&args["path"]).filter(|&s| s != ".");
    let (rc, sc, base) = search_roots(root, sub)?;
    if let Some(p) = sub.filter(|_| !base.is_dir()) {
        return Err(format!("not a directory: {p}"));
    }
    let wroot = glob_walk_root(&base, pattern);
    let wcanon = if wroot != base {
        let c = wroot.canonicalize().ok();
        if c.as_ref().is_some_and(|c| !c.starts_with(&sc)) {
            return Err(format!("path escapes the project root: {pattern}"));
        }
        if wroot.strip_prefix(&base).map_or(true, touches_git)
            || c.as_deref()
                .and_then(|c| c.strip_prefix(&sc).ok())
                .is_some_and(touches_git)
        {
            return Err(".git is excluded from search".into());
        }
        c.unwrap_or_else(|| wroot.clone())
    } else {
        wroot.clone()
    };
    let merged = Arc::new(Mutex::new(Vec::new()));
    let (m_flush, has_sub) = (merged.clone(), sub.is_some());
    let ext_b = fast_ext.map(|s| s.as_bytes().to_vec());
    let (bc, rcc, scc) = (base.clone(), rc.clone(), sc.clone());
    unix_walk::run::<Vec<((i64, i64), String)>, _, _>(
        &sc,
        &wroot,
        &wcanon,
        move |local, ent, _| {
            if !ent.matches(ext_b.as_deref(), Some(&matcher), &bc, false) {
                return;
            }
            let Some(full_opt) = ent.check_scope(&scc) else {
                return;
            };
            let full = full_opt.unwrap_or_else(|| ent.full());
            let shown = if has_sub {
                rel_display(&rcc, &full)
            } else {
                rel_display(&bc, &full)
            };
            local.push((ent.mtime(), shown));
        },
        move |mut local| {
            if !local.is_empty() {
                lock(&m_flush).append(&mut local);
            }
        },
    );
    let mut hits = std::mem::take(&mut *lock(&merged));
    if hits.len() > MAX_RESULTS {
        hits.select_nth_unstable_by_key(MAX_RESULTS, |h| Reverse(h.0));
    }
    let total = hits.len();
    let keep = total.min(MAX_RESULTS);
    hits[..keep].sort_by_key(|h| Reverse(h.0));
    if total == 0 {
        return Ok(Out::ok("no files matched".into()));
    }
    let mut out = hits
        .into_iter()
        .take(MAX_RESULTS)
        .map(|(_, p)| p)
        .collect::<Vec<_>>()
        .join("\n");
    if total > MAX_RESULTS {
        let _ = write!(out, "\n… {} more matches not shown", total - MAX_RESULTS);
    }
    Ok(Out::ok(out))
}
const MAX_GREP_LINE_CHARS: usize = 450;
struct GrepHit {
    before: Vec<(usize, String)>,
    line: String,
    after: Vec<(usize, String)>,
}
fn clip_match_line(line: &str, m_start: usize, m_end: usize, max_bytes: usize) -> String {
    let lead = line.len() - line.trim_start().len();
    let t = line.trim();
    if t.len() <= max_bytes {
        return t.into();
    }
    let (ms, me) = (
        m_start.saturating_sub(lead).min(t.len()),
        m_end.saturating_sub(lead).min(t.len()),
    );
    if me <= max_bytes {
        return format!("{}…", &t[..floor_char_boundary(t, max_bytes)]);
    }
    let raw = if me - ms >= max_bytes {
        ms.saturating_sub(32)
    } else {
        ((ms + me) / 2).saturating_sub(max_bytes / 2)
    };
    let lo = ceil_char_boundary(t, raw.min(t.len().saturating_sub(max_bytes)));
    let hi = floor_char_boundary(t, (lo + max_bytes).min(t.len())).max(lo);
    format!(
        "{}{}{}",
        if lo > 0 { "…" } else { "" },
        &t[lo..hi],
        if hi < t.len() { "…" } else { "" }
    )
}
type GrepByFile = BTreeMap<String, (PathBuf, usize, Vec<(usize, GrepHit)>, Option<String>)>;
fn enclosing_symbol(syms: &[SymbolSpan], ln: usize) -> Option<&SymbolSpan> {
    syms.iter()
        .filter(|s| s.start <= ln && ln <= s.end)
        .min_by_key(|s| s.end - s.start)
}
fn cached_or_read_text<'a>(path: &Path, cached: &'a Option<String>) -> Option<Cow<'a, str>> {
    match cached.as_deref() {
        Some(t) => memchr(0, t.as_bytes())
            .is_none()
            .then_some(Cow::Borrowed(t)),
        None => read_small_utf8_text(path).map(|(t, _)| Cow::Owned(t)),
    }
}
fn render_sparse_block_grep(
    root: &Path,
    map: &GrepByFile,
    (bctx, actx): Span,
) -> Option<(String, Vec<ReadSnapshot>)> {
    let (mut out, mut snaps) = (String::new(), Vec::with_capacity(map.len()));
    for (rel, (path, _, file_hits, cached_text)) in map {
        let text = cached_or_read_text(path, cached_text)?;
        let all: Vec<&str> = text.lines().collect();
        let total = all.len();
        if total == 0 {
            continue;
        }
        let syms = scan_structural_symbols(&all);
        let mmap: HashMap<usize, &str> = file_hits
            .iter()
            .map(|(ln, h)| (*ln, h.line.as_str()))
            .collect();
        let mut spans = Vec::new();
        for &(ln, _) in file_hits {
            let (lo, hi) = (ln.saturating_sub(bctx).max(1), (ln + actx).min(total));
            let (mut s, mut e) = match enclosing_symbol(&syms, ln) {
                Some(sym) if sym.end - sym.start < GREP_BLOCK_MAX_LINES => (sym.start, sym.end),
                Some(sym) => {
                    let s = if ln - sym.start < GREP_BLOCK_MAX_LINES {
                        sym.start
                    } else {
                        ln.saturating_sub(GREP_BLOCK_MAX_LINES / 2).max(sym.start)
                    };
                    (s, (s + GREP_BLOCK_MAX_LINES - 1).min(sym.end))
                }
                None => (lo, hi),
            };
            if bctx > 0 || actx > 0 {
                (s, e) = (s.min(lo), e.max(hi));
                if e - s + 1 > GREP_BLOCK_MAX_LINES {
                    s = ln.saturating_sub(GREP_BLOCK_MAX_LINES / 2).max(1);
                    e = (s + GREP_BLOCK_MAX_LINES - 1).min(total);
                }
            }
            merge_interval(&mut spans, s, e);
        }
        let (mut fbuf, mut shown_sp) = (format!("{rel}:\n"), Vec::new());
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if idx > 0 {
                fbuf.push_str("--\n");
            }
            let mut clipped = false;
            for ln in s..=e {
                let raw = all[ln - 1];
                clipped |= raw.len() > MAX_GREP_LINE_CHARS;
                match mmap.get(&ln) {
                    Some(c) if raw.len() > MAX_GREP_LINE_CHARS => {
                        let _ = writeln!(fbuf, "{ln}: {c}");
                    }
                    Some(_) => {
                        push_numbered_line(&mut fbuf, ln, ": ", raw, raw.len(), MAX_GREP_LINE_CHARS)
                    }
                    None => {
                        push_numbered_line(&mut fbuf, ln, "- ", raw, raw.len(), MAX_GREP_LINE_CHARS)
                    }
                }
                if out.len() + fbuf.len() > MAX_GREP_BYTES {
                    return None;
                }
            }
            if !clipped {
                shown_sp.push((s, e));
            }
        }
        out.push_str(&fbuf);
        if shown_sp.is_empty() {
            continue;
        }
        let stamp = sha256_bytes(text.as_bytes());
        let bytes = all.iter().map(|l| l.len() + 1).sum();
        drop((mmap, all));
        let cached = if text.len() <= MAX_READ_CACHE_TEXT_BYTES {
            CachedLines::from_owned(text.into_owned(), true).0
        } else {
            CachedLines::default()
        };
        let cp = path.canonicalize().unwrap_or_else(|_| root.join(rel));
        snaps.push(ReadSnapshot::ranged(
            (cp, stamp),
            cached,
            shown_sp,
            (total, bytes, false),
        ));
    }
    Some((out, snaps))
}
fn insert_top_n<V>(map: &mut BTreeMap<String, V>, cap: usize, key: String, val: V) {
    if map.len() < cap {
        map.insert(key, val);
    } else if map.last_key_value().is_some_and(|(last, _)| &key < last) {
        map.pop_last();
        map.insert(key, val);
    }
}
fn grep_overflow_rollup(
    summary: &BTreeMap<String, usize>,
    shown: &HashSet<&str>,
    total_files: usize,
    cap: usize,
) -> String {
    let unshown_n = total_files.saturating_sub(shown.len());
    let mut unshown: Vec<_> = summary
        .iter()
        .filter(|(r, _)| !shown.contains(r.as_str()))
        .map(|(r, &n)| (r.as_str(), n))
        .collect();
    if unshown_n == 0 || unshown.is_empty() || cap < 96 {
        return String::new();
    }
    unshown.sort_by_key(|&(r, n)| (Reverse(n), r));
    let mut out = String::new();
    let (unit, rows): (&str, Vec<String>) = if unshown_n <= 30 {
        let _ = writeln!(
            out,
            "--- {unshown_n} more matching {} ---",
            plural(unshown_n, "file", "files")
        );
        (
            "files",
            unshown
                .iter()
                .map(|(r, n)| format!("{r} ({n})\n"))
                .collect(),
        )
    } else {
        let mut groups = BTreeMap::<String, Span>::new();
        for &(rel, n) in &unshown {
            let d = rel.rsplit_once('/').map_or(".", |(d, _)| d);
            let k = format!(
                "{}/",
                d.match_indices('/').nth(1).map_or(d, |(i, _)| &d[..i])
            );
            let e = groups.entry(k).or_default();
            (e.0, e.1) = (e.0 + 1, e.1 + n);
        }
        let mut dirs: Vec<_> = groups.into_iter().collect();
        dirs.sort_by(|a, b| (b.1 .1, b.1 .0, &a.0).cmp(&(a.1 .1, a.1 .0, &b.0)));
        let idx = if total_files > 500 {
            format!(" (first {} indexed)", unshown.len())
        } else {
            String::new()
        };
        let _ = writeln!(out, "--- {unshown_n} more matching files{idx} by dir ---");
        (
            "dirs",
            dirs.into_iter()
                .map(|(d, (f, h))| {
                    format!(
                        "{d} ({f} {}, {h} {})\n",
                        plural(f, "file", "files"),
                        plural(h, "hit", "hits")
                    )
                })
                .collect(),
        )
    };
    let mut n = 0;
    for row in &rows {
        if out.len() + row.len() + 24 > cap {
            break;
        }
        out.push_str(row);
        n += 1;
    }
    if n < rows.len() {
        let _ = writeln!(out, "(+{} more {unit})", rows.len() - n);
    } else if unshown_n > 30 && out.len() + 48 < cap {
        let mut top = String::from("top files: ");
        for (i, &(r, c)) in unshown.iter().take(10).enumerate() {
            let item = format!("{}{r} ({c})", if i == 0 { "" } else { ", " });
            if out.len() + top.len() + item.len() + 1 > cap {
                break;
            }
            top.push_str(&item);
        }
        if top.len() > 11 {
            let _ = writeln!(out, "{top}");
        }
    }
    out
}
enum GrepMatcher {
    Lit(Box<memmem::Finder<'static>>, usize),
    Re(regex::bytes::Regex, Option<regex::bytes::Regex>, bool),
}
impl GrepMatcher {
    fn find_fast(&self, b: &[u8], min: usize) -> Option<Option<Span>> {
        match self {
            Self::Lit(f, nl) => Some(f.find(b.get(min..)?).map(|r| (min + r, min + r + *nl))),
            Self::Re(re, fast, fs) => fast
                .as_ref()
                .or(fs.then_some(re))
                .map(|r| r.find_at(b, min).map(|m| (m.start(), m.end()))),
        }
    }
}
struct GrepCtx {
    matcher: GrepMatcher,
    fm: Option<globset::GlobMatcher>,
    ext: Option<Vec<u8>>,
    bctx: usize,
    actx: usize,
    files_only: bool,
    counts: [AtomicUsize; 5],
    seen: Option<Mutex<HashSet<PathBuf>>>,
    ks: Mutex<(GrepByFile, BTreeMap<String, usize>)>,
}
fn collect_grep_hits(
    text: &str,
    m: &GrepMatcher,
    first_hit: Option<Span>,
    (bctx, actx, fo): (usize, usize, bool),
) -> (usize, Vec<(usize, GrepHit)>) {
    let b = text.as_bytes();
    if b.is_empty() {
        return (0, Vec::new());
    }
    let (mut res, mut all) = ((0usize, Vec::new()), None::<Vec<&str>>);
    let mut push =
        |res: &mut (usize, Vec<(usize, GrepHit)>), ln: usize, line: &str, ms: usize, me: usize| {
            res.0 += 1;
            if fo || res.1.len() >= MAX_GREP_RESULTS {
                return;
            }
            let (before, after) = if bctx > 0 || actx > 0 {
                let ls = all.get_or_insert_with(|| text.lines().collect());
                let grab = |r: std::ops::Range<usize>| {
                    r.map(|k| (k + 1, truncate(ls[k].trim(), MAX_GREP_LINE_CHARS)))
                        .collect()
                };
                (
                    grab((ln - 1).saturating_sub(bctx)..ln - 1),
                    grab(ln..(ln + actx).min(ls.len())),
                )
            } else {
                (Vec::new(), Vec::new())
            };
            res.1.push((
                ln,
                GrepHit {
                    before,
                    line: clip_match_line(line, ms, me, MAX_GREP_LINE_CHARS),
                    after,
                },
            ));
        };
    if first_hit.is_some() {
        let (mut prev, mut ln, mut min) = (0, 1, 0);
        let (mut pend, mut ok) = (first_hit, true);
        while min <= b.len() {
            let Some((ms, me)) = pend.take().or_else(|| m.find_fast(b, min).flatten()) else {
                break;
            };
            if matches!(m, GrepMatcher::Re(..)) && memchr(b'\n', &b[ms..me]).is_some() {
                ok = false;
                break;
            }
            if ms == b.len() && b.ends_with(b"\n") {
                break;
            }
            let ls = memrchr(b'\n', &b[..ms]).map_or(0, |p| p + 1);
            (ln, prev) = (ln + count_nl(&b[prev..ls]), ls);
            let re = memchr(b'\n', &b[ms..]).map_or(b.len(), |p| ms + p);
            let le = re - usize::from(re < b.len() && re > ls && b[re - 1] == b'\r');
            if me > le {
                ok = false;
                break;
            }
            min = re + 1;
            push(&mut res, ln, &text[ls..le], ms - ls, me - ls);
        }
        if ok {
            return res;
        }
        res = (0, Vec::new());
    }
    if let GrepMatcher::Re(re, ..) = m {
        for (i, line) in text.lines().enumerate() {
            if let Some(h) = re.find(line.as_bytes()) {
                push(&mut res, i + 1, line, h.start(), h.end());
            }
        }
    }
    res
}
impl GrepCtx {
    fn push_kept(
        kept: &mut GrepByFile,
        (rel, p): (String, PathBuf),
        ff: usize,
        mut fh: Vec<(usize, GrepHit)>,
        txt: Option<String>,
    ) {
        if !kept.is_empty() {
            if kept.len() == 1 {
                if let Some((_, _, ex, _)) = kept.values_mut().next() {
                    ex.truncate(MAX_GREP_PER_FILE);
                }
            }
            fh.truncate(MAX_GREP_PER_FILE);
        }
        insert_top_n(
            kept,
            MAX_GREP_RESULTS,
            rel,
            (
                p,
                ff,
                fh,
                (kept.len() < GREP_SPARSE_MAX_FILES)
                    .then_some(txt)
                    .flatten(),
            ),
        );
    }
    fn merge(&self, (local_kept, local_sum): (GrepByFile, BTreeMap<String, usize>)) {
        if local_kept.is_empty() && local_sum.is_empty() {
            return;
        }
        let (kept, summary) = &mut *lock(&self.ks);
        for (rel, ff) in local_sum {
            insert_top_n(summary, 500, rel, ff);
        }
        for (rel, (p, ff, fh, txt)) in local_kept {
            Self::push_kept(kept, (rel, p), ff, fh, txt);
        }
    }
    fn scan(
        &self,
        data: &[u8],
        path_fn: impl FnOnce() -> PathBuf,
        rc: &Path,
        (kept, summary): (&mut GrepByFile, &mut BTreeMap<String, usize>),
    ) {
        let first_hit = match self.matcher.find_fast(data, 0) {
            Some(None) => return,
            Some(h) => h,
            None => None,
        };
        if memchr(0, &data[..data.len().min(8_192)]).is_some() {
            self.counts[3].fetch_add(1, Relaxed);
            return;
        }
        let Ok(text) = std::str::from_utf8(data) else {
            self.counts[3].fetch_add(1, Relaxed);
            return;
        };
        let (ff, fh) = collect_grep_hits(
            text,
            &self.matcher,
            first_hit,
            (self.bctx, self.actx, self.files_only),
        );
        if ff == 0 {
            return;
        }
        let path = path_fn();
        let rel = rel_display(rc, &path);
        self.counts[0].fetch_add(ff, Relaxed);
        self.counts[1].fetch_add(1, Relaxed);
        insert_top_n(summary, 500, rel.clone(), ff);
        if !self.files_only {
            let txt = (kept.len() < GREP_SPARSE_MAX_FILES && ff <= GREP_SPARSE_MAX_HITS)
                .then(|| text.to_string());
            Self::push_kept(kept, (rel, path), ff, fh, txt);
        }
    }
}
fn render_dense_grep(
    map: &GrepByFile,
    summary: &BTreeMap<String, usize>,
    (found, files, bctx, actx): (usize, usize, usize, usize),
) -> String {
    let wide = found > MAX_GREP_RESULTS && files > 20;
    let (eb, ea) = if wide {
        (0, 0)
    } else if found > 15 {
        (bctx.min(1), actx.min(1))
    } else {
        (bctx, actx)
    };
    let (multi, mut out) = (files >= 2, String::new());
    let (mut shown_m, mut trunc, mut shown_f) = (0usize, false, HashSet::<&str>::new());
    'render: for (fidx, (rel, (path, ff, fh, cached))) in map.iter().enumerate() {
        if shown_m >= MAX_GREP_RESULTS || (wide && shown_f.len() >= 25) {
            break;
        }
        let rem = MAX_GREP_RESULTS - shown_m;
        let fcap = if wide {
            2.min(rem)
        } else if multi {
            MAX_GREP_PER_FILE.min(rem)
        } else {
            rem
        };
        let budget =
            MAX_GREP_BYTES - usize::from(files > fidx + 1) * (MAX_GREP_BYTES / 6).min(1_200);
        let syms = cached_or_read_text(path, cached)
            .map(|t| scan_structural_symbols(&t.lines().collect::<Vec<_>>()))
            .unwrap_or_default();
        let mut lines = BTreeMap::<usize, (bool, &str)>::new();
        for (ln, hit) in &fh[..fh.len().min(fcap)] {
            for &(n, ref t) in &hit.before[hit.before.len().saturating_sub(eb)..] {
                lines.entry(n).or_insert((false, t));
            }
            for &(n, ref t) in hit.after.iter().take(ea) {
                lines.entry(n).or_insert((false, t));
            }
            lines.insert(*ln, (true, &hit.line));
        }
        let (mut hdr, mut fshown) = (false, 0usize);
        let (mut prev_ln, mut cur_sym) = (None::<usize>, None::<Span>);
        for (ln, (is_m, txt)) in lines {
            let prev = out.len();
            if !hdr {
                let _ = writeln!(out, "{rel}:");
            }
            let sym = enclosing_symbol(&syms, ln);
            if let Some(s) = sym.filter(|s| cur_sym != Some((s.start, s.end))) {
                let _ = writeln!(
                    out,
                    "[in {} (L{}-L{})]",
                    truncate(&s.header, 80),
                    s.start,
                    s.end
                );
            } else if (eb > 0 || ea > 0) && prev_ln.is_some_and(|p| ln > p + 1) {
                out.push_str("--\n");
            }
            let _ = writeln!(out, "{ln}{} {txt}", if is_m { ':' } else { '-' });
            if shown_m > 0 && out.len() > budget {
                out.truncate(prev);
                trunc = true;
                break 'render;
            }
            (hdr, prev_ln, cur_sym) = (true, Some(ln), sym.map(|s| (s.start, s.end)));
            if is_m {
                (shown_m, fshown) = (shown_m + 1, fshown + 1);
                shown_f.insert(rel.as_str());
            }
        }
        if multi && *ff > fshown {
            let prev = out.len();
            let _ = writeln!(out, "[+{} more in {rel}]", *ff - fshown);
            if shown_m > 0 && out.len() > budget {
                out.truncate(prev);
                trunc = true;
                break 'render;
            }
        }
    }
    if trunc || found > MAX_GREP_RESULTS {
        let rcap = MAX_GREP_BYTES.saturating_sub(out.len()).min(1_500);
        out.push_str(&grep_overflow_rollup(summary, &shown_f, files, rcap));
        let (lead, tail) = if trunc {
            (
                "output limit reached after",
                "; narrow it with path, glob, or a more specific pattern",
            )
        } else {
            (
                "the first",
                ", by path; narrow it with path, glob or a more specific pattern",
            )
        };
        let _ = writeln!(
            out,
            "… {lead} {shown_m} of {found} matches in {files} {}{tail}",
            plural(files, "file", "files")
        );
    }
    out
}
pub(crate) fn grep_tool(root: &Path, args: &Value) -> Out {
    (|| -> Res<Out> {
        let pattern = args["pattern"].as_str().ok_or("missing required argument: pattern")?;
        let (ic, fixed, files_only) = (arg_bool(args, "ignore_case"), arg_bool(args, "fixed"), arg_bool(args, "files_only"));
        let use_lit = !ic && !pattern.is_empty() && pattern.len() <= 16_384 && !pattern.contains(['\n', '\r'])
            && (fixed || !pattern.bytes().any(|b| b"\\^$.|?*+()[]{}".contains(&b)));
        let matcher = if use_lit {
            GrepMatcher::Lit(Box::new(memmem::Finder::new(pattern.as_bytes()).into_owned()), pattern.len())
        } else {
            let src: Cow<'_, str> = if fixed { Cow::Owned(regex::escape(pattern)) } else { Cow::Borrowed(pattern) };
            let mk = |ml: bool| regex::bytes::RegexBuilder::new(&src).case_insensitive(ic).multi_line(ml).crlf(ml).size_limit(1 << 20).build();
            let re = mk(false).map_err(|e| format!("invalid regex: {e}"))?;
            let simple = fixed || !has_sub(pattern, "\\A|\\z|(?");
            let anchors = !fixed && pattern.contains(['^', '$']);
            GrepMatcher::Re(re, (simple && anchors).then(|| mk(true).ok()).flatten(), simple && !anchors)
        };
        let paths: Vec<&str> = match &args["path"] {
            Value::Array(arr) if !arr.is_empty() => arr.iter().filter_map(str_nonempty).collect(),
            v => vec![str_nonempty(v).unwrap_or(".")],
        };
        if paths.is_empty() { return Err("empty path list".into()); }
        let roots: Vec<_> = paths.iter().map(|&pa| search_roots(root, Some(pa))).collect::<Result<_, _>>()?;
        let (fm, fast_ext) = match args["glob"].as_str() {
            Some(g) => { let (m, e) = compile_glob(g, true, "empty glob filter; give a pattern like \"*.rs\"")?; (Some(m), e) }
            None => (None, None),
        };
        let context = arg_u64(args, "context").unwrap_or(0).min(5) as usize;
        let bctx = arg_u64(args, "before_context").map_or(context, |n| n.min(5) as usize);
        let actx = arg_u64(args, "after_context").map_or(context, |n| n.min(5) as usize);
        let ctx = Arc::new(GrepCtx {
            matcher, fm, ext: fast_ext.map(|s| s.as_bytes().to_vec()), bctx, actx, files_only,
            counts: Default::default(), seen: (roots.len() > 1).then(|| Mutex::new(HashSet::new())),
            ks: Mutex::new((GrepByFile::new(), BTreeMap::new())),
        });
        for (rc, sc, sroot) in &roots {
            let (rc_c, sc_c, c1, c2) = (rc.clone(), sc.clone(), ctx.clone(), ctx.clone());
            unix_walk::run::<(GrepByFile, BTreeMap<String, usize>), _, _>(
                sc, sroot, sroot,
                move |(kept, sum), ent, buf| {
                    if !ent.matches(c1.ext.as_deref(), c1.fm.as_ref(), &sc_c, true) { return; }
                    let Some(mut fopt) = ent.check_scope(&sc_c) else { return };
                    if let Some(sf) = &c1.seen { if !lock(sf).insert(fopt.get_or_insert_with(|| ent.full()).clone()) { return; } }
                    match ent.read_bounded(buf) {
                        Ok(data) => c1.scan(data, || fopt.take().unwrap_or_else(|| ent.full()), &rc_c, (kept, sum)),
                        Err(ci) => { c1.counts[ci].fetch_add(1, Relaxed); }
                    }
                },
                move |local| c2.merge(local),
            );
        }
        let [found, files, too_large, not_text, unreadable] = std::array::from_fn(|i| ctx.counts[i].load(Relaxed));
        let skipped = skipped_note(too_large, not_text, unreadable);
        let (file_hits_map, summary) = std::mem::take(&mut *lock(&ctx.ks));
        let (mut out, snaps) = if files == 0 {
            ("no matches".into(), Vec::new())
        } else if files_only {
            let (mut o, mut shown) = (String::new(), 0usize);
            for (rel, n) in &summary {
                let line = format!("{rel} ({n})\n");
                if shown > 0 && o.len() + line.len() > MAX_GREP_BYTES { break; }
                o.push_str(&line); shown += 1;
            }
            if files > shown { let _ = writeln!(o, "… {shown} of {files} matching files shown ({found} total matches); narrow with path or glob"); }
            (o, Vec::new())
        } else if let Some(sp) = (found <= GREP_SPARSE_MAX_HITS && files <= GREP_SPARSE_MAX_FILES).then(|| render_sparse_block_grep(root, &file_hits_map, (bctx, actx))).flatten() {
            sp
        } else {
            (render_dense_grep(&file_hits_map, &summary, (found, files, bctx, actx)), Vec::new())
        };
        if let Some(n) = skipped { if files == 0 { let _ = write!(out, "\n{n}"); } else { let _ = writeln!(out, "{n}"); } }
        Ok(Out { ok: true, output: out, read_snapshots: snaps, ..Default::default() })
    })().unwrap_or_else(Out::err)
}
fn skipped_note(too_large: usize, not_text: usize, unreadable: usize) -> Option<String> {
    let mb = format!("over {} MB", MAX_FILE_BYTES as f64 / 1e6);
    let r: Vec<_> = [
        (too_large, mb.as_str()),
        (not_text, "not UTF-8 text"),
        (unreadable, "unreadable"),
    ]
    .into_iter()
    .filter(|&(n, _)| n > 0)
    .map(|(n, lbl)| format!("{n} {} {lbl}", plural(n, "file", "files")))
    .collect();
    (!r.is_empty()).then(|| format!("… not searched: {}", r.join(", ")))
}
fn kept_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        text
    } else {
        from_a_line_start(&text[ceil_char_boundary(text, text.len() - max_bytes)..])
    }
}
fn kept_head(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        text
    } else {
        to_a_line_end(&text[..floor_char_boundary(text, max_bytes)])
    }
}
fn from_a_line_start(text: &str) -> &str {
    match text.find('\n') {
        Some(nl) if nl < 200 => &text[nl + 1..],
        _ => text,
    }
}
fn to_a_line_end(text: &str) -> &str {
    match text.rfind('\n') {
        Some(nl) if text.len() - nl <= 200 => &text[..nl + 1],
        _ => text,
    }
}
fn omission_marker(omitted: u64) -> String {
    format!("[… {omitted} bytes omitted …]\n")
}
fn kept_stream(stream: &execution::CapturedStream, text: &str, share: usize) -> (String, bool) {
    let whole = !stream_was_truncated(stream);
    if whole && text.len() <= share {
        return (text.into(), false);
    }
    let hcap = stream.head.len().min(share / HEAD_SHARE_DIVISOR);
    if hcap == 0 {
        return (format!("…{}", kept_tail(text, share)), false);
    }
    let rendered = whole.then(|| stream.rendered_bytes());
    let (hb, tb) = rendered
        .as_deref()
        .map_or((&stream.head[..], &stream.tail[..]), |r| (r, r));
    let hraw = String::from_utf8_lossy(hb);
    let (hs, hm) = clean_runs(if whole { &hraw } else { to_a_line_end(&hraw) }, true, true);
    let (traw, tclean);
    let (ts, tm, tdrop) = if whole {
        (&*hs, &hm[..], 0)
    } else {
        traw = String::from_utf8_lossy(tb);
        let tt = from_a_line_start(&traw);
        tclean = clean_runs(tt, true, true);
        (&*tclean.0, &tclean.1[..], traw.len() - tt.len())
    };
    let head = kept_head(&hs, hcap);
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let tcap =
        share.saturating_sub(head.len() + sep.len() + omission_marker(stream.total_bytes).len());
    let tail = kept_tail(ts, tcap);
    let kept = printed_len(hb, map_clean_to_raw(&hm, head.len())) + tb.len()
        - printed_len(tb, tdrop + map_clean_to_raw(tm, ts.len() - tail.len()));
    let mark = omission_marker(stream.total_bytes.saturating_sub(kept as u64));
    (format!("{head}{sep}{mark}{tail}"), true)
}
fn printed_len(printed: &[u8], shown: usize) -> usize {
    let (mut pl, mut sl) = (0, 0);
    for c in printed.utf8_chunks() {
        let v = c.valid().len();
        if sl + v >= shown {
            return pl + (shown - sl);
        }
        pl += v + c.invalid().len();
        sl += v + usize::from(!c.invalid().is_empty()) * 3;
    }
    pl
}
pub(crate) use crate::util::strip_ansi;
fn map_clean_to_raw(spans: &[[usize; 4]], off: usize) -> usize {
    if spans.is_empty() || off == 0 {
        return off;
    }
    let Some(&[c0, c1, r0, r1]) = spans.get(spans.partition_point(|s| s[1] < off)) else {
        return spans.last().map_or(off, |s| s[3]);
    };
    match (off <= c0, off >= c1) {
        (true, _) => r0,
        (_, true) => r1,
        _ => r0 + ((off - c0) as u64 * (r1 - r0) as u64 / (c1 - c0) as u64) as usize,
    }
}
pub(crate) fn collapse_cr_line(line: &str) -> Cow<'_, str> {
    let (body, eol) = split_line_ending(line);
    if !body.contains('\r') {
        return Cow::Borrowed(line);
    }
    let (mut out, mut cur) = (String::new(), "");
    for seg in body.split('\r') {
        if cur.len() > 8 * 1024 {
            let _ = write!(out, "{cur}\r");
            cur = seg;
        } else if !seg.is_empty() {
            cur = seg;
        }
    }
    Cow::Owned(format!("{out}{cur}{eol}"))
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
fn trim_line(line: &str) -> &str {
    strip_line_ending(line).trim_end_matches('\r').trim()
}
fn is_error_line(t: &str) -> bool {
    static KEEP: OnceLock<regex::Regex> = OnceLock::new();
    KEEP.get_or_init(|| regex::Regex::new("FAIL|ERROR|Error|error[:\\[]|warning|WARNING|Traceback|Exception|panic|assert|fatal:").unwrap()).is_match(t)
}
fn is_important_line(t: &str) -> bool {
    is_error_line(t) || t.contains("diff")
}
fn is_passing_or_progress_line(line: &str) -> bool {
    let t = trim_line(line);
    if t.is_empty() || is_important_line(t) {
        return false;
    }
    let dots = t.bytes().take_while(|b| matches!(b, b'.' | b's' | b'x')).count();
    let dot_ok = dots >= 15 && {
        let r = t[dots..].trim();
        r.is_empty()
            || r.strip_prefix('[')
                .and_then(|s| s.strip_suffix("%]"))
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit() || b == b' '))
    };
    let dl = t.strip_prefix("Downloading ").is_some_and(|r| {
        let w = r.split_whitespace().next().unwrap_or("");
        any_pfx(r, "http://|https://")
            || any_sfx(w, ".whl|.tar.gz|.tgz|.zip|.tar.bz2|.tar.xz")
            || (r.contains(" (") && any_sfx(r, " B)| kB)| MB)| GB)"))
    });
    let cached = t.strip_prefix("Using cached ").is_some_and(|r| {
        r.split_whitespace().next().is_some_and(|w| w.contains(['.', '-', '/']))
    });
    dot_ok
        || dl
        || cached
        || any_pfx(t, "✔ |✓ |PASS |--- PASS:|Requirement already satisfied:")
        || (any_pfx(t, "Unpacking |Setting up ") && t.contains(" (") && t.contains(')'))
        || (t.starts_with("test ") && t.ends_with(" ... ok"))
        || (t.contains("::") && (t.starts_with("PASSED ") || t.ends_with(" PASSED") || t.contains(" PASSED ")))
}
fn flush_lines(
    out: &mut String,
    sp: &mut Vec<[usize; 4]>,
    s: &str,
    mut off: usize,
    prev: &[[usize; 4]],
    map: bool,
    f: impl Fn(&str) -> Cow<'_, str>,
) {
    for l in s.split_inclusive('\n') {
        let c0 = out.len();
        out.push_str(&f(l));
        if map {
            sp.push([
                c0,
                out.len(),
                map_clean_to_raw(prev, off),
                map_clean_to_raw(prev, off + l.len()),
            ]);
        }
        off += l.len();
    }
}
fn clean_runs(raw: &str, strip: bool, map: bool) -> (Cow<'_, str>, Vec<[usize; 4]>) {
    fn key(s: &str) -> &str {
        strip_line_ending(s).trim_end_matches('\r')
    }
    let bare_cr = raw.as_bytes().windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n') || raw.ends_with('\r');
    let (ansi, cr) = (strip && raw.contains('\x1b'), strip && bare_cr);
    let (mut out, mut sp, mut copied, mut pos) = (String::new(), Vec::new(), 0usize, 0usize);
    let (mut first, mut run_r0, mut clen, mut n, mut nl) = (Cow::Borrowed(""), 0usize, 0usize, 0usize, false);
    let flush1 = |out: &mut String, sp: &mut Vec<[usize; 4]>, a: usize, b: usize| {
        if a >= b {
            return;
        }
        if !map && !cr {
            out.push_str(&if ansi { strip_ansi(&raw[a..b]) } else { Cow::Borrowed(&raw[a..b]) });
        } else {
            flush_lines(out, sp, &raw[a..b], a, &[], map, |r| clean_line_piece(r, ansi, cr));
        }
    };
    for item in raw.split_inclusive('\n').map(Some).chain([None]) {
        let c = item.map(|r| clean_line_piece(r, ansi, cr));
        if let Some(s) = c.as_deref().filter(|s| n > 0 && key(s) == key(&first)) {
            (clen, n) = (clen + s.len(), n + 1);
        } else {
            if n >= 4 && 23 + (n - 1).ilog10() as usize + usize::from(nl) < clen - first.len() {
                flush1(&mut out, &mut sp, copied, run_r0);
                let c0 = out.len();
                let _ = write!(out, "{first}[repeated {} more times]{}", n - 1, ["", "\n"][usize::from(nl)]);
                if map {
                    sp.push([c0, out.len(), run_r0, pos]);
                }
                copied = pos;
            }
            if let Some(x) = c {
                (clen, first, run_r0, n) = (x.len(), x, pos, 1);
            }
        }
        if let Some(r) = item {
            (nl, pos) = (r.ends_with('\n'), pos + r.len());
        }
    }
    let (mid, prev) = if copied == 0 && !(ansi || cr) {
        (Cow::Borrowed(raw), sp)
    } else {
        flush1(&mut out, &mut sp, copied, raw.len());
        (Cow::Owned(out), sp)
    };
    let s = &*mid;
    let (mut out2, mut sp2, mut c2, mut p2, mut rn, mut fe, mut ls) = (String::new(), Vec::new(), 0usize, 0usize, 0usize, 0usize, 0usize);
    let flush2 = |o: &mut String, sp: &mut Vec<[usize; 4]>, a: usize, b: usize| {
        if a < b {
            if !map {
                o.push_str(&s[a..b]);
            } else {
                flush_lines(o, sp, &s[a..b], a, &prev, true, |l| Cow::Borrowed(l));
            }
        }
    };
    for item in s.split_inclusive('\n').map(Some).chain([None]) {
        if let Some(l) = item.filter(|l| is_passing_or_progress_line(l)) {
            if rn == 0 {
                fe = p2 + l.len();
            }
            (ls, rn, p2) = (p2, rn + 1, p2 + l.len());
            continue;
        }
        if rn >= 5 {
            let m = format!("[... {} passing/progress lines collapsed ...]\n", rn - 2);
            if m.len() < ls - fe {
                flush2(&mut out2, &mut sp2, c2, fe);
                let c0 = out2.len();
                out2.push_str(&m);
                if map {
                    sp2.push([
                        c0,
                        out2.len(),
                        map_clean_to_raw(&prev, fe),
                        map_clean_to_raw(&prev, ls),
                    ]);
                }
                c2 = ls;
            }
        }
        rn = 0;
        if let Some(l) = item {
            p2 += l.len();
        }
    }
    if c2 == 0 {
        return (mid, prev);
    }
    flush2(&mut out2, &mut sp2, c2, s.len());
    (Cow::Owned(out2), sp2)
}
#[cfg(test)]
pub(crate) fn collapse_repeated_lines(text: &str) -> Cow<'_, str> {
    clean_runs(text, false, false).0
}
fn clean_output(text: &str) -> Cow<'_, str> {
    clean_runs(text, true, false).0
}
fn captured_text(s: &execution::CapturedStream) -> String {
    clean_output(&String::from_utf8_lossy(&s.rendered_bytes())).into_owned()
}
fn stream_was_truncated(s: &execution::CapturedStream) -> bool {
    s.total_bytes > s.head.len().saturating_add(s.tail.len()) as u64
}
const FAILURE_HIGHLIGHTS_HEADER: &str = "[failure highlights]\n";
fn is_failure_highlight_line(trimmed: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    !trimmed.is_empty() && RE.get_or_init(|| {
        regex::Regex::new("(?i-u)failed|error[:\\[]|--- fail:|assertionerror|traceback|exception:|panic|fatal:|^fail\\b|^error\\b").unwrap()
    }).is_match(trimmed)
}
fn select_failure_highlights(
    log_text: &str,
    final_preview: &str,
    unshrunk: &str,
    max_bytes: usize,
) -> Option<String> {
    if max_bytes <= FAILURE_HIGHLIGHTS_HEADER.len() {
        return None;
    }
    let existing: HashSet<&str> = final_preview
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let (mut seen, mut out) = (HashSet::new(), String::from(FAILURE_HIGHLIGHTS_HEADER));
    let (mut count, mut blocks, mut diff_bytes) = (0usize, 0usize, 0usize);
    for src in [unshrunk, log_text] {
        let lines: Vec<&str> = src.lines().collect();
        let scan_pair = |i: usize, ends: &str| -> Option<Span> {
            let lim = (i + 6).min(lines.len());
            let hit = (i + 1..lim).find(|&k| any_pfx(lines[k].trim(), ends))?;
            let e = (hit + 1..lim).find(|&k| lines[k].trim().is_empty()).unwrap_or(lim);
            Some((i, e))
        };
        let mut i = 0;
        while i < lines.len() && blocks < 3 && diff_bytes < 1_228 {
            let (raw, t) = (lines[i], lines[i].trim());
            let (tl, lim) = (t.to_ascii_lowercase(), (i + 6).min(lines.len()));
            let next_t = lines.get(i + 1).map_or("", |n| n.trim());
            let span = if any_pfx(t, "Expected:|Expected |- Expected") {
                scan_pair(i, "Received:|Received |+ Received|Actual:")
            } else if t.starts_with("left:") || (tl.starts_with("assertion") && next_t.starts_with("left:")) {
                scan_pair(i, "right:")
            } else if raw.starts_with("E   ") {
                let e = (i + 1..lim).find(|&k| !lines[k].starts_with("E   ")).unwrap_or(lim);
                (e - i >= 2 || t.contains("assert")).then_some((i, e))
            } else if tl.starts_with("--- expected") && next_t.to_ascii_lowercase().starts_with("+++ actual") {
                Some((i, (i + 2..lim).find(|&k| lines[k].trim().is_empty()).unwrap_or(lim)))
            } else {
                None
            };
            let Some((s, e)) = span else {
                i += 1;
                continue;
            };
            i = e;
            let disp: Vec<String> = lines[s..e]
                .iter()
                .map(|l| truncate(l.trim(), 240))
                .filter(|l| !l.is_empty())
                .collect();
            if disp.is_empty()
                || disp
                    .iter()
                    .all(|l| existing.contains(l.as_str()) || seen.contains(l))
            {
                continue;
            }
            let blk = format!("{}\n", disp.join("\n"));
            if diff_bytes + blk.len() > 1_228 || out.len() + blk.len() > max_bytes {
                break;
            }
            out.push_str(&blk);
            diff_bytes += blk.len();
            blocks += 1;
            count += disp.len();
            seen.extend(disp);
        }
    }
    for t in unshrunk.lines().chain(log_text.lines()).map(str::trim) {
        if !is_failure_highlight_line(t) || existing.contains(t) {
            continue;
        }
        let disp = truncate(t, 240);
        if existing.contains(disp.as_str()) || !seen.insert(disp.clone()) {
            continue;
        }
        if out.len() + disp.len() + 1 > max_bytes {
            if count == 0 {
                let cut = floor_char_boundary(&disp, max_bytes.saturating_sub(out.len() + 1));
                if cut > 0 {
                    out.push_str(&disp[..cut]);
                    out.push('\n');
                    count += 1;
                }
            }
            break;
        }
        out.push_str(&disp);
        out.push('\n');
        count += 1;
    }
    (count > 0).then_some(out)
}
fn is_distill_boilerplate_line(lines: &[&str], idx: usize) -> Option<usize> {
    let (line, t) = (lines[idx], trim_line(lines[idx]));
    if t.is_empty() {
        return None;
    }
    if let Some(n) = t
        .strip_prefix("[... ")
        .and_then(|s| s.strip_suffix(" passing/progress lines collapsed ...]"))
        .and_then(|s| s.parse().ok())
    {
        return Some(n);
    }
    if is_important_line(t) {
        return None;
    }
    if let Some(name) = t
        .strip_prefix("=== RUN")
        .map(str::trim_start)
        .filter(|s| !s.is_empty())
    {
        let pass = lines.get(idx + 1).and_then(|n| {
            trim_line(n)
                .strip_prefix("--- PASS:")?
                .split_whitespace()
                .next()
        });
        return (pass == Some(name)).then_some(1);
    }
    if is_passing_or_progress_line(line)
        || any_pfx(t, "ok  \t|collecting ... |npm http fetch |npm info ")
    {
        return Some(1);
    }
    if let Some((v, rest)) = line.starts_with(' ').then(|| t.split_once(' ')).flatten() {
        let r = rest.trim_start();
        let mut ws = r.split_whitespace();
        let (w0, w1) = (ws.next().unwrap_or(""), ws.next().unwrap_or(""));
        let ver = w1.starts_with('v') && w1.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
        let num = !w0.is_empty() && w0.bytes().all(|b| b.is_ascii_digit());
        let ok = match v {
            "Compiling" | "Checking" | "Fresh" => ver,
            "Downloading" => ver || r == "crates ...",
            "Downloaded" => ver || (num && w1.starts_with("crate")),
            "Locking" => num && w1.starts_with("package"),
            "Updating" => ver || has_sub(r, " index| repository| registry"),
            "Building" => ver || r.starts_with('['),
            "Fetching" => ver || r.starts_with("crates"),
            "Finished" => r.contains("target(s) in "),
            _ => false,
        };
        if ok {
            return Some(1);
        }
    }
    if let Some(r) = ["Get:", "Hit:", "Ign:"].iter().find_map(|p| t.strip_prefix(p)) {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        if n > 0 && r.as_bytes().get(n) == Some(&b' ') { return Some(1); }
    }
    t.strip_prefix("Collecting ")
        .filter(|r| {
            r.contains(" (from ")
                || any_pfx(r, "http://|https://")
                || r.split_whitespace().next().is_some_and(|w| w.contains(['=', '<', '>', '~', '[']))
        })
        .map(|_| 1)
}
fn collapse_long_num_line(line: &str) -> Option<String> {
    let t = trim_line(line);
    let b = t.as_bytes();
    if b.len() < 6_144 || b"+-@".contains(&b[0]) || is_error_line(t) { return None; }
    let (mut nw, mut np, mut dg) = (0usize, 0usize, 0usize);
    for &c in line.as_bytes().iter().filter(|c| !c.is_ascii_whitespace()) {
        let d = usize::from(c.is_ascii_digit());
        (nw, dg, np) = (nw + 1, dg + d, np + d + usize::from(b",.;:+-[]()".contains(&c)));
    }
    if nw == 0 || dg * 10 < nw * 4 || np * 4 < nw * 3 { return None; }
    let head = crate::util::truncate_bytes(line, 1_024);
    let t = (line.len().saturating_sub(512)..=line.len()).find(|&k| line.is_char_boundary(k))?;
    let om = t.saturating_sub(head.len());
    (om >= 2_048).then(|| format!("{head} [... {om} bytes of numeric array collapsed ...] {}", &line[t..]))
}
fn num_line_skel(line: &str) -> Option<String> {
    let t = trim_line(line);
    let b = t.as_bytes();
    if b.is_empty() || b.len() >= 6_144 || b"+-@".contains(&b[0]) || is_important_line(t) { return None; }
    let (mut sk, mut nums, mut i) = (String::with_capacity(t.len().min(96)), 0usize, 0);
    while i < b.len() {
        if b[i].is_ascii_digit() {
            if i == 0 || (!b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b'_') {
                nums += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() { i += 1; }
            if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() { i += 1; }
            }
            sk.push('#');
        } else if b[i].is_ascii_whitespace() {
            while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            sk.push(' ');
        } else {
            let ch = t[i..].chars().next()?;
            sk.push(ch);
            i += ch.len_utf8();
        }
    }
    (nums >= 2).then_some(sk)
}
fn collapse_numeric_telemetry(lines: &[&str], orig_len: usize) -> Option<String> {
    let (mut out, mut any, mut i) = (String::with_capacity(orig_len / 2), false, 0);
    while i < lines.len() {
        let Some(sk) = num_line_skel(lines[i]) else {
            match collapse_long_num_line(lines[i]) {
                Some(c) => (out.push_str(&c), any = true),
                None => (out.push_str(lines[i]), ()),
            };
            i += 1;
            continue;
        };
        let mut j = i + 1;
        while j < lines.len() && num_line_skel(lines[j]).as_deref() == Some(sk.as_str()) {
            j += 1;
        }
        if j - i >= 150 {
            out.extend(lines[i..i + 24].iter().copied());
            let _ = writeln!(out, "[... {} similar numeric lines collapsed]", j - i - 36);
            out.extend(lines[j - 12..j].iter().copied());
            any = true;
        } else {
            out.extend(lines[i..j].iter().copied());
        }
        i = j;
    }
    (any && out.len() < orig_len).then_some(out)
}
pub(crate) fn distill_process_text(text: &str, exit_ok: bool) -> Cow<'_, str> {
    if exit_ok && text.len() <= 2_048 {
        return Cow::Borrowed(text);
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut wts = vec![0usize; lines.len()];
    let (mut non_empty, mut boiler, mut cur, mut max_run) = (0usize, 0usize, 0usize, 0usize);
    for (i, &line) in lines.iter().enumerate() {
        if trim_line(line).is_empty() {
            cur = 0;
            continue;
        }
        if let Some(w) = is_distill_boilerplate_line(&lines, i) {
            (wts[i], boiler, non_empty, cur) = (w, boiler + w, non_empty + w, cur + w);
            max_run = max_run.max(cur);
        } else {
            (non_empty, cur) = (non_empty + 1, 0);
        }
    }
    let ok = if exit_ok {
        boiler >= 10 && boiler * 2 >= non_empty
    } else {
        boiler >= 6 && boiler < non_empty && (max_run >= 6 || (max_run >= 4 && boiler * 3 >= non_empty))
    };
    if !ok {
        let try_num = exit_ok && text.len() >= 12_288 && (lines.len() >= 180 || lines.iter().any(|l| l.len() >= 6_144));
        return try_num.then(|| collapse_numeric_telemetry(&lines, text.len())).flatten().map_or(Cow::Borrowed(text), Cow::Owned);
    }
    let mark = ["omitted", "collapsed"][usize::from(exit_ok)];
    let (mut out, mut rc, mut raw) = (String::with_capacity(text.len() / 2), 0usize, None::<&str>);
    for (&line, &w) in lines.iter().zip(&wts).chain([(&"", &0)]) {
        if w > 0 {
            raw = raw.or(Some(line));
            rc += w;
        } else {
            if rc >= 2 { let _ = writeln!(out, "[... {rc} passing/build lines {mark}]"); }
            else if let Some(s) = raw { out.push_str(s); }
            (rc, raw) = (0, None);
            out.push_str(line);
        }
    }
    if out.len() < text.len() && !out.trim().is_empty() { Cow::Owned(out) } else { Cow::Borrowed(text) }
}
pub(crate) fn slice_head_tail(text: &str, share: usize, failure_anchor: bool) -> (String, bool) {
    if text.len() <= share { return (text.into(), false); }
    let tail_only = kept_tail(text, share);
    if share < 256 { return (tail_only.into(), false); }
    let tstart = text.len().saturating_sub(tail_only.len());
    let anchor = failure_anchor.then(|| {
        let mut off = 0;
        text.split_inclusive('\n').find_map(|l| {
            let at = off;
            off += l.len();
            (at < tstart && is_failure_highlight_line(l.trim())).then_some(at)
        })
    }).flatten();
    let (hs, hb) = anchor.map_or((text, share / HEAD_SHARE_DIVISOR), |p| (&text[p..], share / 3));
    let head = kept_head(hs, hb);
    let sep = ["\n", ""][usize::from(head.ends_with('\n'))];
    let tb = share.saturating_sub(head.len() + sep.len() + omission_marker(text.len() as u64).len());
    if head.is_empty() || tb < 64 { return (tail_only.into(), false); }
    let rem = &text[anchor.unwrap_or(0) + head.len()..];
    let tail = kept_tail(rem, tb);
    let omitted = rem.len().saturating_sub(tail.len()) as u64;
    let mid = if omitted > 0 { omission_marker(omitted) } else { String::new() };
    (format!("{head}{sep}{mid}{tail}"), anchor.is_none())
}
pub(crate) fn render_process_output(output: &ProcessOutput, max_bytes: usize) -> (String, bool) {
    render_process_output_for(output, max_bytes, false, None)
}
fn write_ok_spill_log(data_dir: &Path, output: &ProcessOutput) -> Option<PathBuf> {
    let dir = data_dir.join("cmd-logs");
    crate::sessions::create_dir_private(&dir).ok()?;
    crate::execution::prune_spill_dir_sync(&dir);
    let path = dir.join(format!("cmd-ok-{}.log", uuid::Uuid::new_v4()));
    let (mut buf, err) = (output.stdout.rendered_bytes(), output.stderr.rendered_bytes());
    if !err.is_empty() {
        buf.extend_from_slice(if !buf.is_empty() && !buf.ends_with(b"\n") { b"\n[stderr]\n" } else { b"[stderr]\n" });
        buf.extend_from_slice(&err);
    }
    crate::sessions::replace_atomic_opts(&path, &buf, 0o600, false, |_| Ok(()))
        .ok()
        .map(|()| path)
}
fn render_process_output_for(
    o: &ProcessOutput,
    max_bytes: usize,
    full: bool,
    ok_cap: Option<(usize, &Path)>,
) -> (String, bool) {
    let exit_ok = matches!(&o.termination, Termination::Exited(s) if s.success());
    let (rs, re) = (captured_text(&o.stdout), captured_text(&o.stderr));
    let (ds, de) = (distill_process_text(&rs, exit_ok), distill_process_text(&re, exit_ok));
    let (sd, ed) = (matches!(ds, Cow::Owned(_)), matches!(de, Cow::Owned(_)));
    let (stdout, de) = (ds.into_owned(), de.into_owned());
    let (label, stderr) = match (de.trim().is_empty(), stdout.is_empty()) {
        (true, _) => ("", String::new()),
        (false, true) => ("[stderr]\n", de),
        (false, false) => ("\n[stderr]\n", de),
    };
    let eff_max = ok_cap.filter(|_| exit_ok && !full).map_or(max_bytes, |(c, _)| max_bytes.min(c));
    let (st_tr, er_tr) = (stream_was_truncated(&o.stdout), stream_was_truncated(&o.stderr));
    let has_num = |s: &str| s.contains("similar numeric lines collapsed") || s.contains("bytes of numeric array collapsed");
    let num_cut = (sd && has_num(&stdout)) || (ed && has_num(&stderr));
    let notice = o.log_truncated || st_tr || er_tr || stdout.len() + label.len() + stderr.len() > eff_max;
    let extra = ((notice || num_cut) && exit_ok && !full && o.log_path.is_none())
        .then(|| ok_cap.and_then(|(_, d)| write_ok_spill_log(d, o)))
        .flatten();
    let log_path = o.log_path.as_ref().or(extra.as_ref());
    let spill = notice && !o.log_truncated && log_path.is_some();
    let sc = [max_bytes, 10 * 1024][usize::from(max_bytes <= LARGE_WINDOW_BASH_OUTPUT_BYTES)];
    let shown = if spill && exit_ok && !full && eff_max < 16 * 1024 { sc.min(max_bytes.saturating_mul(2) / 3).min(eff_max).max(1) } else { eff_max };
    let budget = shown.saturating_sub(label.len());
    let render1 = |s: &execution::CapturedStream, t: &str, d: bool, tr: bool, sh: usize| match (d, tr || t.len() > sh) {
        (false, _) => kept_stream(s, t, sh),
        (true, true) => slice_head_tail(t, sh, !exit_ok),
        (true, false) => (t.into(), false),
    };
    let render_both = |b: usize| {
        let (sn, en) = (if st_tr && !sd { b } else { stdout.len() }, if er_tr && !ed { b } else { stderr.len() });
        let er = if !label.is_empty() && sn > 0 && en > 0 && sn.saturating_add(en) > b { ([budget, b][usize::from(exit_ok)] / 4).min(en).min(b) } else { 0 };
        let sh = sn.min((b / 2).max(b.saturating_sub(en)).min(b.saturating_sub(er)));
        let (mut txt, mut hk) = render1(&o.stdout, &stdout, sd, st_tr, sh);
        if !label.is_empty() {
            let (kept, ehk) = render1(&o.stderr, &stderr, ed, er_tr, b.saturating_sub(sh).max(er));
            txt.push_str(label);
            txt.push_str(&kept);
            hk |= ehk;
        }
        (txt, hk)
    };
    let (mut text, mut hk) = render_both(budget);
    let hl_budget = [(shown / 2).min(3 * 1024), (shown / 3).min(1_200)][usize::from(exit_ok)];
    let (lines, fails) = text.lines().map(str::trim).filter(|l| !l.is_empty()).fold((0, 0), |(ls, fs), l| {
        (ls + 1, fs + usize::from(is_failure_highlight_line(l)))
    });
    let want_hl = (spill || (!exit_ok && notice && log_path.is_some()))
        && hl_budget > FAILURE_HIGHLIGHTS_HEADER.len()
        && !(fails >= 4 && fails * 2 >= lines);
    if let Some(raw) = want_hl.then(|| log_path.and_then(|p| read_spill_capped(open_regular(p).ok()?.0))).flatten() {
        let log_text = clean_output(&String::from_utf8_lossy(&raw)).into_owned();
        if let Some(probe) = select_failure_highlights(&log_text, &text, "", hl_budget) {
            for (res, cap_rem) in [(probe.len(), false), (hl_budget, true)] {
                let (mut shrunk, shk) = render_both(budget.saturating_sub(res));
                let lim = [hl_budget, shown.saturating_sub(shrunk.len()).min(hl_budget)][usize::from(cap_rem)];
                let Some(hl) = select_failure_highlights(&log_text, &shrunk, &text, lim) else { break };
                if !cap_rem && shrunk.len() + hl.len() > shown { continue; }
                const END: &str = " bytes omitted …]\n";
                shrunk.insert_str(shrunk.find(END).map_or(0, |p| p + END.len()), &hl);
                (text, hk) = (shrunk, shk);
                break;
            }
        }
    }
    if notice {
        let cut = ["start", "middle"][usize::from(hk)];
        let hdr = log_path.map_or_else(
            || format!("[{cut} of output truncated]"),
            |p| format!("[{cut} of output truncated; bounded output log saved to {}; tail or grep it with bash]", p.display()),
        );
        text = format!("{hdr}\n{text}");
    } else if let Some(p) = num_cut.then_some(log_path).flatten() {
        text = format!("[numeric output collapsed; full output saved to {}; tail or grep it with bash]\n{text}", p.display());
    }
    let tr = notice || sd || ed;
    (if text.trim().is_empty() { "(no output)".into() } else { text }, tr)
}
pub(crate) fn bash_shell() -> &'static str {
    static SHELL: OnceLock<&'static str> = OnceLock::new();
    SHELL.get_or_init(|| {
        const SH: &str =
            "/bin/bash|/usr/bin/bash|/usr/local/bin/bash|/run/current-system/sw/bin/bash";
        SH.split('|')
            .find(|p| Path::new(p).exists())
            .unwrap_or("/bin/sh")
    })
}
pub(crate) const BASH_DEFAULT_TIMEOUT_SECS: u64 = 180;
pub(crate) const BASH_MAX_TIMEOUT_SECS: u64 = 600;
const SILENT_STALL_THRESHOLD: Duration = Duration::from_secs(30);
const DETACHED_EXITED_EARLY_NOTE: &str =
    "[openmax: detached process exited before this command returned]";
const STOPPED_DEAD_SLEEP_NOTE: &str =
    "[openmax: stopped sleep early — no detached background process is running]";
#[derive(Clone, Copy)]
struct BashDeadline {
    secs: u64,
    requested: Option<u64>,
    explicit: bool,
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
    let mut tokens = Vec::new();
    for (seg, op) in split_shell_segments(command) {
        let (b, mut i) = (seg.as_bytes(), 0);
        while i < b.len() {
            match b[i] {
                c if c.is_ascii_whitespace() => i += 1,
                b'(' | b')' => {
                    tokens.push(&seg[i..i + 1]);
                    i += 1;
                }
                b'<' if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') => {
                    i += 2 + usize::from(b.get(i + 2) == Some(&b'-'));
                    while i < b.len() && matches!(b[i], b' ' | b'\t') {
                        i += 1;
                    }
                    while i < b.len() && !b[i].is_ascii_whitespace() && !b"()<>".contains(&b[i]) {
                        i += 1;
                    }
                }
                _ => {
                    let (start, mut q) = (i, 0u8);
                    while i < b.len() {
                        match (q, b[i]) {
                            (0 | b'"', b'\\') => i += 2,
                            (x, c) if x != 0 => {
                                if c == x {
                                    q = 0;
                                }
                                i += 1;
                            }
                            (0, b'\'' | b'"') => {
                                q = b[i];
                                i += 1;
                            }
                            (0, b'<' | b'>') if b.get(i + 1) == Some(&b'&') => i += 2,
                            (0, b'<')
                                if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') =>
                            {
                                break
                            }
                            (0, c) if c.is_ascii_whitespace() || matches!(c, b'(' | b')') => break,
                            _ => i += 1,
                        }
                    }
                    if i > start {
                        tokens.push(&seg[start..i.min(b.len())]);
                    }
                }
            }
        }
        let op_s = match op {
            ShellOp::Pipe => "|",
            ShellOp::Or => "||",
            ShellOp::And => "&&",
            ShellOp::Semi => ";",
            ShellOp::Newline => "\n",
            ShellOp::CaseSemi => ";;",
            ShellOp::Bg => "&",
            ShellOp::End => "",
        };
        if !op_s.is_empty() {
            tokens.push(op_s);
        }
    }
    tokens
}
fn is_shell_sep(t: &str) -> bool {
    matches!(
        t,
        "\n" | ";"
            | ";;"
            | "&&"
            | "||"
            | "|"
            | "&"
            | "("
            | ")"
            | "{"
            | "}"
            | "then"
            | "do"
            | "else"
    )
}
fn is_shell_cond(t: &str) -> bool {
    matches!(t, "if" | "elif" | "while" | "until" | "!")
}
fn is_cmd_sep(t: &str) -> bool {
    is_shell_sep(t) || is_shell_cond(t)
}
fn for_each_shell_cmd(command: &str, mut f: impl FnMut(&str, &[&str], bool)) {
    const WRAPS: &[(&str, &str)] = &[
        ("env", "-u|--unset|-C|--chdir|-S|--split-string|-P|-a"),
        ("nice", "-n|--adjustment"),
        ("stdbuf", "-i|--input|-o|--output|-e|--error"),
        ("sudo", "-u|-g|-C|-D|-p|-r|-t|-T|-h|-U"),
        ("exec", "-a"),
        ("time", "-f|-o"),
        ("command", ""),
        ("nohup", ""),
    ];
    let toks = shell_tokens(command);
    let (mut at_cmd, mut cond, mut depth, mut k) = (true, false, 0usize, 0usize);
    while k < toks.len() {
        let tok = toks[k];
        if is_cmd_sep(tok) {
            match tok {
                "(" | "{" => depth += 1,
                ")" | "}" => depth = depth.saturating_sub(1),
                "&&" | "||" | "if" | "elif" | "while" | "until" => cond = true,
                ";" | "\n" if depth == 0 => cond = false,
                _ => {}
            }
            at_cmd = true;
            k += 1;
            continue;
        }
        if at_cmd {
            if tok.contains('=') && !tok.starts_with(['-', '\'', '"']) {
                k += 1;
                continue;
            }
            let base = tok.rsplit('/').next().unwrap_or(tok);
            if let Some(&(_, flags)) = WRAPS.iter().find(|&&(w, _)| w == base) {
                k += 1;
                while k < toks.len() && toks[k].starts_with('-') && toks[k] != "--" {
                    let take = !flags.is_empty() && has_tok(flags, toks[k]);
                    k += 1;
                    if take && k < toks.len() && !is_cmd_sep(toks[k]) {
                        k += 1;
                    }
                }
                if toks.get(k) == Some(&"--") {
                    k += 1;
                }
                continue;
            }
            let end = toks[k + 1..]
                .iter()
                .position(|&t| is_cmd_sep(t))
                .map_or(toks.len(), |p| k + 1 + p);
            f(base, &toks[k + 1..end], cond);
            at_cmd = false;
        }
        k += 1;
    }
}
#[cfg(test)]
fn bash_deadline(args: &Value) -> BashDeadline {
    bash_deadline_for(args, args["command"].as_str())
}
fn bash_deadline_for(args: &Value, command: Option<&str>) -> BashDeadline {
    match arg_u64(args, "timeout_secs").max(arg_u64(args, "timeout")) {
        None => {
            let mut best = None::<u64>;
            if let Some(cmd) = command {
                for_each_shell_cmd(cmd, |base, a, _| {
                    if !matches!(base, "timeout" | "gtimeout") {
                        return;
                    }
                    let mut j = 0;
                    while let Some(&x) = a.get(j) {
                        if x == "--" {
                            j += 1;
                            break;
                        }
                        j += if matches!(x, "-k" | "--kill-after" | "-s" | "--signal") {
                            2
                        } else if x.starts_with('-') {
                            1
                        } else {
                            break;
                        };
                    }
                    if let Some(s) = a.get(j).copied().and_then(parse_coreutils_duration) {
                        best = Some(best.map_or(s, |c| c.max(s)));
                    }
                });
            }
            let secs = best.map_or(BASH_DEFAULT_TIMEOUT_SECS, |n| {
                BASH_DEFAULT_TIMEOUT_SECS.max(n.saturating_add(10).min(BASH_MAX_TIMEOUT_SECS))
            });
            BashDeadline {
                secs,
                requested: None,
                explicit: false,
            }
        }
        Some(a) if a > BASH_MAX_TIMEOUT_SECS => BashDeadline {
            secs: BASH_MAX_TIMEOUT_SECS,
            requested: Some(a),
            explicit: true,
        },
        Some(a) => BashDeadline {
            secs: a.max(1),
            requested: None,
            explicit: true,
        },
    }
}
fn stall_note(silent_for: Option<Duration>, had_output: bool, secs: u64, long: bool) -> String {
    if let Some(s) = silent_for.filter(|&d| d > SILENT_STALL_THRESHOLD) {
        let p = if long {
            "silent stall: no output for"
        } else {
            "silent stall:"
        };
        format!(" ({p} {}s)", s.as_secs())
    } else if had_output && secs > SILENT_STALL_THRESHOLD.as_secs() {
        if long {
            " (active output until timeout)"
        } else {
            " (active output)"
        }
        .into()
    } else {
        String::new()
    }
}
impl BashDeadline {
    #[cfg(test)]
    fn timed_out_heading(&self) -> String {
        self.timed_out_heading_for(None, false)
    }
    fn timed_out_heading_for(&self, silent_for: Option<Duration>, had_output: bool) -> String {
        let cap = self.requested.map_or_else(String::new, |a| {
            format!(", the most one call may run (requested {a}s)")
        });
        let stall = stall_note(silent_for, had_output, self.secs, true);
        format!(
            "command timed out after {}s{cap}{stall}; output until the kill:",
            self.secs
        )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepWake {
    Off,
    KeepExit,
    TrailingSleep,
}
fn sleep_wake_policy(command: &str) -> SleepWake {
    let toks = shell_tokens(command);
    let sf = |a: &str, ch: char| a.starts_with('-') && !a.starts_with("--") && a.contains(ch);
    let (mut blks, mut depth, mut neg_d) = (Vec::<(bool, bool)>::new(), 0usize, None::<usize>);
    let (mut trailing, mut other) = (false, false);
    for (k, &tok) in toks.iter().enumerate() {
        let prev = k.checked_sub(1).map(|p| toks[p]);
        let cpos = prev.is_none_or(is_cmd_sep);
        match tok {
            "(" => depth += 1,
            "{" if cpos => depth += 1,
            ")" | "}" => {
                depth = depth.saturating_sub(1);
                neg_d = neg_d.filter(|&d| depth >= d);
            }
            ";" | "\n" | "&&" | "||" | "&" | "then" | "do" | "else" | "elif" | "fi" | "done"
                if neg_d == Some(depth) =>
            {
                neg_d = None
            }
            _ => {}
        }
        if cpos {
            match tok {
                "if" | "elif" => blks.push((true, true)),
                "while" | "until" => blks.push((false, true)),
                "for" | "select" => blks.push((false, false)),
                "!" if neg_d.is_none() => neg_d = Some(depth),
                _ => {}
            }
        }
        if prev.is_none_or(is_shell_sep)
            && blks.last().is_some_and(|&(t, _)| (t && tok == "then") || (!t && tok == "do"))
        {
            blks.pop();
        }
        let end = toks[k + 1..].iter().position(|&a| is_shell_sep(a)).map_or(toks.len(), |p| k + 1 + p);
        let args = &toks[k + 1..end];
        let is_ee = |o: usize, a: &str| (a == "-o" && args.get(o + 1) == Some(&"errexit")) || sf(a, 'e');
        if tok == "set"
            && prev.is_none_or(is_shell_sep)
            && args.iter().take_while(|&&a| a != "--").enumerate().any(|(o, &a)| is_ee(o, a))
        {
            return SleepWake::Off;
        }
        let mut is_slp = (tok == "sleep" || tok.ends_with("/sleep"))
            && prev.is_none_or(|p| is_cmd_sep(p) || p.contains('=') || matches!(p, "command" | "env" | "exec" | "time"));
        if matches!(tok.rsplit('/').next().unwrap_or(tok), "bash" | "sh" | "dash" | "zsh") {
            for (o, &a) in args.iter().take_while(|&&a| a != "--").enumerate() {
                if is_ee(o, a) || (sf(a, 'c') && a != "-c") {
                    return SleepWake::Off;
                }
                if a != "-c" {
                    continue;
                }
                let inner = args.get(o + 1).copied().and_then(|s| {
                    s.strip_prefix('\'')
                        .and_then(|r| r.strip_suffix('\''))
                        .filter(|i| !i.contains('\''))
                        .or_else(|| s.strip_prefix('"').and_then(|r| r.strip_suffix('"')).filter(|i| !i.contains(['"', '$', '`', '\\'])))
                });
                match inner.map(|i| (i, sleep_wake_policy(i))) {
                    Some((_, SleepWake::TrailingSleep)) => is_slp = true,
                    Some((i, SleepWake::KeepExit)) => other |= i.contains("sleep"),
                    _ => return SleepWake::Off,
                }
            }
        }
        if is_slp {
            let mut nj = end;
            while matches!(toks.get(nj).copied(), Some(")" | "}"))
                || toks.get(nj..nj + 2) == Some([";", "}"].as_slice())
            {
                nj += 1;
            }
            if blks.iter().any(|&(_, c)| c)
                || neg_d.is_some()
                || prev.is_some_and(is_shell_cond)
                || matches!(toks.get(nj).copied(), Some("&&" | "||" | "|"))
            {
                return SleepWake::Off;
            }
            let at_end = toks[end..].iter().all(|&t| matches!(t, ";" | "\n" | ")" | "}"));
            (trailing, other) = (trailing | at_end, other | !at_end);
        }
    }
    [SleepWake::KeepExit, SleepWake::TrailingSleep][usize::from(trailing && !other)]
}
#[cfg(test)]
fn can_wake_sleep(command: &str) -> bool {
    sleep_wake_policy(command) != SleepWake::Off
}
fn command_starts_detached_setsid(command: &str) -> (bool, bool) {
    let (mut found, mut uncond) = (false, false);
    for_each_shell_cmd(command, |base, args, cond| {
        if base != "setsid" {
            return;
        }
        let (mut j, mut waits) = (0, false);
        while let Some(&a) = args.get(j) {
            if a == "--" {
                j += 1;
                break;
            }
            if matches!(a, "--wait" | "--help" | "--version")
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(['w', 'h', 'V']))
            {
                waits = true;
            }
            if a.starts_with('-') {
                j += 1;
            } else {
                break;
            }
        }
        if !waits && j < args.len() {
            found = true;
            uncond |= !cond;
        }
    });
    (found, uncond)
}
fn cap_bare_leading_sleep(command: &str) -> Option<String> {
    let b = command.as_bytes();
    let skip = |i: &mut usize| {
        while *i < b.len() && matches!(b[*i], b' ' | b'\t') {
            *i += 1;
        }
    };
    let word = |i: &mut usize| {
        let s = *i;
        while *i < b.len() && !b[*i].is_ascii_whitespace() && !b";|&()<>#".contains(&b[*i]) {
            *i += 1;
        }
        &command[s..*i]
    };
    let mut i = b.iter().take_while(|c| c.is_ascii_whitespace()).count();
    let cmd = word(&mut i);
    if cmd != "sleep" && !cmd.ends_with("/sleep") {
        return None;
    }
    let ws0 = i;
    skip(&mut i);
    if i == ws0 || i >= b.len() {
        return None;
    }
    let (args_start, mut args_end, mut total) = (i, i, 0u64);
    while i < b.len() {
        let s = i;
        let tok = word(&mut i);
        if tok.is_empty()
            || (tok.bytes().all(|c| c.is_ascii_digit()) && matches!(b.get(i), Some(b'<' | b'>')))
        {
            i = s;
            break;
        }
        total = total.saturating_add(parse_coreutils_duration(tok)?);
        args_end = i;
        skip(&mut i);
    }
    if args_end == args_start || total <= 30 {
        return None;
    }
    while i < b.len() {
        skip(&mut i);
        if i >= b.len()
            || matches!(b[i], b';' | b'\n' | b'#')
            || matches!(b.get(i..i + 2), Some(b"&&" | b"||"))
        {
            break;
        }
        let fd = i + b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if !matches!(b.get(fd), Some(b'<' | b'>')) {
            return None;
        }
        i = fd + 1 + usize::from(matches!(b.get(fd + 1), Some(b'<' | b'>' | b'&')));
        skip(&mut i);
        if word(&mut i).is_empty() {
            return None;
        }
    }
    Some(format!(
        "{}2{}",
        &command[..args_start],
        &command[args_end..]
    ))
}
struct BashRunMeta {
    allow_wake_exit: bool,
    oom_delta: Option<u64>,
    stopped_dead_sleep: bool,
    detached_exited_early: bool,
}
type ExtraEnv = Vec<(std::ffi::OsString, std::ffi::OsString)>;
type BashOpts = (u64, usize, IdleWatch, bool, bool);
const SHELL_BUILTINS: &str = ".|:|[|alias|bg|bind|break|builtin|caller|case|cd|command|compgen|complete|compopt|continue|coproc|declare|dirs|disown|do|done|echo|elif|else|enable|esac|eval|exec|exit|export|false|fc|fg|fi|for|function|getopts|hash|help|history|if|in|jobs|kill|let|local|logout|mapfile|openmax|popd|printf|pushd|pwd|read|readarray|readonly|return|select|set|shift|shopt|source|suspend|test|then|time|times|trap|true|type|typeset|ulimit|umask|unalias|unset|until|wait|while";
fn is_direct_exec_magic(path: &Path) -> bool {
    let mut head = [0u8; 4];
    let Ok(n) = fs::File::open(path).and_then(|mut f| f.read(&mut head)) else {
        return false;
    };
    (n >= 2 && &head[..2] == b"#!")
        || (n == 4
            && matches!(
                &head,
                b"\x7fELF"
                    | b"\xfe\xed\xfa\xce"
                    | b"\xfe\xed\xfa\xcf"
                    | b"\xce\xfa\xed\xfe"
                    | b"\xcf\xfa\xed\xfe"
                    | b"\xca\xfe\xba\xbe"
            ))
}
fn resolve_exe_in_path(prog: &str, path_env: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_env)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(prog))
        .find(|p| is_exec_file(p))
        .filter(|p| is_direct_exec_magic(p))
}
fn resolve_cached_path_exe(prog: &str) -> Option<PathBuf> {
    type PathExeCache = (Option<std::ffi::OsString>, HashMap<String, PathBuf>);
    static CACHE: OnceLock<Mutex<PathExeCache>> = OnceLock::new();
    let path_env = std::env::var_os("PATH")?;
    let mut g = lock(CACHE.get_or_init(|| Mutex::new((None, HashMap::new()))));
    if g.0.as_ref() != Some(&path_env) {
        (g.0, _) = (Some(path_env.clone()), g.1.clear());
    }
    if let Some(hit) = g.1.get(prog) {
        if is_exec_file(hit) {
            return Some(hit.clone());
        }
        g.1.remove(prog);
    }
    let found = resolve_exe_in_path(prog, &path_env)?;
    if g.1.len() < 256 {
        g.1.insert(prog.to_string(), found.clone());
    }
    Some(found)
}
fn try_direct_execve(cmd: &str, root: &Path) -> Option<(PathBuf, Vec<String>)> {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b"|&;<>$`(){}[]*?~#\n\r\0\x0c!\\".contains(&b))
    {
        return None;
    }
    let mut argv = Vec::new();
    for w in shell_words(trimmed) {
        let (mut tok, mut q) = (String::with_capacity(w.len()), '\0');
        for ch in w.chars() {
            if q == '\0' && matches!(ch, '\'' | '"') {
                q = ch;
            } else if q != '\0' && ch == q {
                q = '\0';
            } else {
                tok.push(ch);
            }
        }
        if q != '\0' {
            return None;
        }
        argv.push(tok);
    }
    let prog = argv.first()?.as_str();
    if prog.is_empty() || prog.contains('=') || has_tok(SHELL_BUILTINS, prog) {
        return None;
    }
    let resolved = if prog.contains('/') {
        let p = if Path::new(prog).is_absolute() { PathBuf::from(prog) } else { root.join(prog) };
        (is_exec_file(&p) && is_direct_exec_magic(&p)).then_some(p)?
    } else {
        resolve_cached_path_exe(prog)?
    };
    Some((resolved, argv.split_off(1)))
}
async fn run_bash_process(
    (data, root): (&Path, &Path),
    cmd: &str,
    (secs, cap, iw, cap_slp, allow_grace): BashOpts,
    mut env: ExtraEnv,
    (cancel, bg): (Tok, Bg<'_>),
) -> (Result<ProcessOutput, ProcessError>, BashRunMeta) {
    static SCRATCH_READY: OnceLock<()> = OnceLock::new();
    SCRATCH_READY.get_or_init(|| {
        let _ = ensure_safe_scratch_root(&std::env::temp_dir().join("openmax-scratch"));
        #[cfg(unix)]
        let _ = ensure_safe_scratch_root(Path::new("/tmp/openmax-scratch"));
    });
    let had = !lock(&bg.detached).is_empty();
    let watched = execution::track_detached(&bg.detached, &[]);
    if watched.is_empty() && had {
        bg.detached_exited.store(true, Relaxed);
    } else if !watched.is_empty() {
        bg.detached_exited.store(false, Relaxed);
    }
    let cs = (cap_slp && watched.is_empty() && bg.detached_exited.load(Relaxed))
        .then(|| cap_bare_leading_sleep(cmd))
        .flatten();
    if cap_slp && watched.is_empty() {
        bg.detached_exited.store(false, Relaxed);
    }
    let eff = cs.as_deref().unwrap_or(cmd);
    env.push(("OPENMAX_COMMAND".into(), eff.into()));
    let (program, args) = match try_direct_execve(eff, root) {
        Some((p, a)) => (p.into_os_string(), a.into_iter().map(Into::into).collect()),
        None => (
            bash_shell().into(),
            vec![
                "-c".into(),
                "eval \"unset OPENMAX_COMMAND; $OPENMAX_COMMAND\"".into(),
            ],
        ),
    };
    let hs = cap / HEAD_SHARE_DIVISOR;
    let capture = CaptureSpec {
        head_bytes: hs,
        tail_bytes: cap - hs,
        spill_dir: Some(data.join("cmd-logs")),
        spill_bytes_per_stream: 16 * 1024 * 1024,
        redraws: true,
    };
    let req = ProcessRequest {
        program,
        args,
        cwd: root.to_path_buf(),
        stdin: StdinMode::Null,
        timeout: execution::timeout_secs(secs),
        idle_watch: iw,
        capture,
        env_allowlist: None,
        self_link: true,
        env,
    };
    let pol = if watched.is_empty() {
        SleepWake::Off
    } else {
        sleep_wake_policy(cmd)
    };
    let wake = if pol != SleepWake::Off {
        watched
    } else {
        Vec::new()
    };
    if OOM_KILLS.load(Relaxed) == 0 {
        if let Some((_, n)) = execution::memory_kill_counter() {
            let _ = OOM_KILLS.compare_exchange(0, n + 1, Relaxed, Relaxed);
        }
    }
    let prog = cancel.take_progress();
    let grace = (allow_grace && (BASH_DEFAULT_TIMEOUT_SECS..BASH_MAX_TIMEOUT_SECS).contains(&secs))
        .then(|| execution::timeout_secs(BASH_MAX_TIMEOUT_SECS));
    let res = execution::run_process_watching(req, cancel, wake, prog, grace).await;
    let mstop = res.as_ref().is_ok_and(|p| {
        matches!(
            p.termination,
            Termination::Stuck {
                after_memory_kill: true,
                ..
            }
        )
    });
    let (s_st, s_un) = if cfg!(target_os = "linux") {
        command_starts_detached_setsid(cmd)
    } else {
        (false, false)
    };
    let mut early = false;
    if let Ok(o) = &res {
        if !o.detached_pids.is_empty() || o.woke_sleep.is_some() {
            execution::track_detached(&bg.detached, &o.detached_pids);
        }
        if !o.detached_pids.is_empty() {
            bg.detached_exited.store(false, Relaxed);
        } else if o.woke_sleep.is_some() {
            bg.detached_exited.store(true, Relaxed);
        }
        let ok_exit = matches!(&o.termination, Termination::Exited(s) if s.success() || (s_un && s.code() != Some(127)));
        if s_st
            && o.detached_pids.is_empty()
            && o.left_running
                .as_ref()
                .is_none_or(|l| l.detached.is_empty())
            && ok_exit
        {
            early = true;
            bg.detached_exited.store(true, Relaxed);
        }
    }
    let now = res
        .as_ref()
        .ok()
        .and_then(|o| o.oom_kills_after)
        .or_else(|| execution::memory_kill_counter().map(|(_, n)| n));
    let oom_delta = now.and_then(|n| {
        let b = OOM_KILLS.fetch_max(n + 1, Relaxed);
        (!mstop && b != 0 && b < n + 1).then_some(n + 1 - b)
    });
    (
        res,
        BashRunMeta {
            allow_wake_exit: pol == SleepWake::TrailingSleep,
            oom_delta,
            stopped_dead_sleep: cs.is_some(),
            detached_exited_early: early,
        },
    )
}
fn process_error_text(err: ProcessError) -> String {
    match err {
        ProcessError::Spawn(e) => format!("failed to spawn shell: {e}"),
        ProcessError::Wait(e) => format!("command failed: {e}"),
    }
}
use crate::util::parse_cgroup_memory_max_mib;
fn cgroup_memory_max_mib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
        *LIMIT.get_or_init(|| {
            fs::read_to_string("/sys/fs/cgroup/memory.max")
                .ok()
                .as_deref()
                .and_then(parse_cgroup_memory_max_mib)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
fn oom_note_suffix_with_limit(oom_delta: Option<u64>, limit_mib: Option<u64>) -> String {
    oom_delta.filter(|&d| d > 0).map_or_else(String::new, |d| {
        let cap = limit_mib.map_or_else(String::new, |m| format!(" (cgroup memory.max: {m} MiB)"));
        format!("\n[openmax: since the last result, the kernel killed {d} process(es) in this cgroup for running out of memory{cap}.]")
    })
}
fn named_procs(n: &[String]) -> String {
    if n.len() > 8 {
        format!("{} and {} more", n[..8].join(", "), n.len() - 8)
    } else {
        n.join(", ")
    }
}
pub(crate) fn try_promote_pure_read_bash(cmd: &str) -> Option<Value> {
    try_promote_bash_inner(cmd, true).map(|(_, v)| v)
}
pub(crate) fn try_promote_bash_tool(cmd: &str) -> Option<(&'static str, Value)> {
    try_promote_bash_inner(cmd, false)
}
fn unquote_shell_toks(s: &str) -> Option<Vec<&str>> {
    shell_words(s)
        .into_iter()
        .map(|t| {
            let q = t
                .strip_prefix('\'')
                .and_then(|r| r.strip_suffix('\''))
                .or_else(|| t.strip_prefix('"').and_then(|r| r.strip_suffix('"')));
            match q {
                Some(s) if !s.contains(['\'', '"']) => Some(s),
                None if !t.contains(['\'', '"']) => Some(t),
                _ => None,
            }
        })
        .collect()
}
fn has_unsafe_promote_chars(cmd: &str) -> bool {
    let (bs, mut q) = (cmd.as_bytes(), 0u8);
    for (i, &b) in bs.iter().enumerate() {
        if matches!(b, b'\n' | b'\r' | b'\0' | b'\\' | b';' | b'<') {
            return true;
        }
        if q != 0 {
            if b == q {
                q = 0;
            } else if q == b'"' && matches!(b, b'$' | b'`' | b'!') {
                return true;
            }
        } else if matches!(b, b'\'' | b'"') {
            q = b;
        } else if b"*?[]$`~(){}#!".contains(&b)
            || b == b'>'
            || (b == b'&'
                && bs.get(i.wrapping_sub(1)) != Some(&b'&')
                && bs.get(i + 1) != Some(&b'&'))
        {
            return true;
        }
    }
    q != 0
}
fn try_promote_bash_inner<'a>(cmd: &'a str, read_only: bool) -> Option<(&'static str, Value)> {
    const RG_OPTS: &str = "g=glob|C=context|B=before-context|A=after-context|i=ignore-case|F=fixed-strings|l=files-with-matches|n=line-number";
    let trimmed = cmd.trim();
    let trimmed = trimmed
        .strip_suffix("2>/dev/null")
        .filter(|s| s.ends_with([' ', '\t']))
        .map_or(trimmed, str::trim_end);
    if trimmed.is_empty() || has_unsafe_promote_chars(trimmed) {
        return None;
    }
    let all_segs = split_shell_segments(trimmed);
    let (segs, dir) = match all_segs.as_slice() {
        [(head, ShellOp::And), rest @ ..] => {
            let cd = unquote_shell_toks(head)?;
            if cd.len() != 2
                || cd[0] != "cd"
                || cd[1].is_empty()
                || cd[1].starts_with('-')
                || cd[1].contains(['|', '&', '>'])
            {
                return None;
            }
            (rest, Some(cd[1]))
        }
        s => (s, None),
    };
    let join = |p: &str| match dir {
        Some(_) if Path::new(p).is_absolute() || p.contains("..") => None,
        Some(d) => Some(Path::new(d).join(p).to_string_lossy().into_owned()),
        None => Some(p.into()),
    };
    let pos = |n: &str| parse_pos_prefix(n).filter(|(_, r)| r.is_empty()).map(|(v, _)| v);
    let ctx_num = |n: &str| n.parse::<usize>().ok().filter(|&v| v <= 5);
    let ok_p = |p: &str| !p.is_empty() && !p.starts_with('-');
    let lim = |m: &[&str]| {
        match m {
            [] => Some(10),
            ["-n", n] => pos(n),
            [f] => pos(f.strip_prefix("-n").or_else(|| f.strip_prefix('-'))?),
            _ => None,
        }
        .filter(|&n| n <= MAX_READ_LINES)
    };
    let slice = |s: &[&str], p: String| match s {
        ["head", m @ ..] => Some(json!({"path": p, "offset": 1, "limit": lim(m)?})),
        ["tail", m @ ..] => Some(json!({"path": p, "last_lines": lim(m)?})),
        ["sed", "-n", e] => {
            let b = e.strip_suffix('p')?;
            let (l, r) = b.split_once(',').unwrap_or((b, b));
            let (a, z) = (pos(l)?, pos(r)?);
            (z >= a && z - a < MAX_READ_LINES).then(|| json!({"path": p, "offset": a, "limit": z - a + 1}))
        }
        _ => None,
    };
    let rest = match segs {
        [(lhs, ShellOp::Pipe), (rhs, ShellOp::End)] => {
            let (l, r) = (unquote_shell_toks(lhs)?, unquote_shell_toks(rhs)?);
            let ["cat", rp] = l.as_slice() else { return None };
            return ok_p(rp).then(|| slice(&r, join(rp)?).map(|v| ("read_file", v))).flatten();
        }
        [(only, ShellOp::End)] => *only,
        _ => return None,
    };
    let s = unquote_shell_toks(rest)?;
    if s.len() >= 3 && s[0] == "cat" && s.len() <= 17 && s[1..].iter().all(|p| ok_p(p)) {
        let f: Vec<_> = s[1..].iter().map(|p| join(p).map(|p| json!({"path": p}))).collect::<Option<_>>()?;
        return Some(("read_file", json!({"files": f})));
    }
    if !read_only {
        match s.as_slice() {
            ["ls"] => return Some(("list_dir", json!({"path": dir.unwrap_or(".")}))),
            ["ls", p] if ok_p(p) => return Some(("list_dir", json!({"path": join(p)?}))),
            ["pwd"] | ["pwd", "-P"] | ["pwd", "-L"] => return Some(("pwd", json!({"path": dir.unwrap_or(".")}))),
            ["wc", fl @ ("-l" | "-c"), fs @ ..]
                if (1..=16).contains(&fs.len()) && fs.iter().all(|f| ok_p(f)) =>
            {
                let paths: Vec<_> = fs.iter().map(|f| join(f)).collect::<Option<_>>()?;
                return Some(("wc", json!({"mode": &fl[1..], "files": paths, "labels": fs})));
            }
            ["stat", f] if ok_p(f) => return Some(("stat", json!({"path": join(f)?, "label": f}))),
            ["stat", fl @ ("-c" | "-f"), fmt, f] if ok_p(f) => {
                let norm = match (*fl, *fmt) {
                    ("-c", "%s") | ("-f", "%z") => "size",
                    ("-c", "%Y") | ("-f", "%m") => "mtime",
                    ("-c", "%a") | ("-f", "%Lp") => "mode",
                    _ => return None,
                };
                return Some(("stat", json!({"path": join(f)?, "label": f, "fmt": norm})));
            }
            ["rg", tail @ ..] => {
                let (mut i, mut fbits, mut bctx, mut actx, mut glob_v, mut end_opts) =
                    (0, 0u8, None, None, None, false);
                let mut apply = |code: u8, val: Option<&'a str>| -> Option<()> {
                    match code {
                        b'i' | b'F' | b'l' => fbits |= 1 << b"iFl".iter().position(|&x| x == code)?,
                        b'n' => {}
                        b'g' => {
                            let v = val.filter(|v| glob_v.is_none() && !v.is_empty() && !v.starts_with('!'))?;
                            glob_v = Some(v);
                        }
                        b'C' | b'B' | b'A' => {
                            let n = ctx_num(val?)?;
                            if code != b'A' { bctx = Some(n); }
                            if code != b'B' { actx = Some(n); }
                        }
                        _ => return None,
                    }
                    Some(())
                };
                while let Some(&f) = tail.get(i).filter(|t| t.starts_with('-')) {
                    if f == "--" {
                        (i, end_opts) = (i + 1, true);
                        break;
                    }
                    if let Some(long) = f.strip_prefix("--") {
                        let (k, veq) = long.split_once('=').map_or((long, None), |(k, v)| (k, Some(v)));
                        let code = RG_OPTS.split('|').find_map(|p| {
                            p.split_once('=').filter(|&(_, n)| n == k).map(|(c, _)| c.as_bytes()[0])
                        })?;
                        let nv = matches!(code, b'g' | b'C' | b'B' | b'A');
                        if !nv && veq.is_some() {
                            return None;
                        }
                        let v = if nv {
                            Some(veq.or_else(|| { i += 1; tail.get(i).copied() })?)
                        } else {
                            None
                        };
                        apply(code, v)?;
                    } else if f.len() > 1 {
                        for (k, &c) in f.as_bytes().iter().enumerate().skip(1) {
                            let nv = matches!(c, b'g' | b'C' | b'B' | b'A');
                            let v = if nv {
                                Some(if k + 1 < f.len() { &f[k + 1..] } else { i += 1; *tail.get(i)? })
                            } else {
                                None
                            };
                            apply(c, v)?;
                            if nv {
                                break;
                            }
                        }
                    } else {
                        return None;
                    }
                    i += 1;
                }
                let ps = &tail[i..];
                if !(1..=2).contains(&ps.len())
                    || ps.iter().enumerate().any(|(x, p)| p.is_empty() || ((!end_opts || x > 0) && p.starts_with('-')))
                {
                    return None;
                }
                let mut o = json!({"pattern": ps[0]});
                if let Some(p) = ps.get(1) {
                    o["path"] = join(p)?.into();
                } else if let Some(d) = dir {
                    o["path"] = d.into();
                }
                for (b, k) in [(1, "ignore_case"), (2, "fixed"), (4, "files_only")] {
                    if fbits & b != 0 {
                        o[k] = true.into();
                    }
                }
                if let Some(g) = glob_v {
                    o["glob"] = g.into();
                }
                if let Some(b) = bctx.filter(|_| bctx == actx) {
                    o["context"] = b.into();
                } else {
                    for (k, v) in [("before_context", bctx), ("after_context", actx)] {
                        if let Some(v) = v {
                            o[k] = v.into();
                        }
                    }
                }
                return Some(("grep", o));
            }
            _ => {}
        }
    }
    let p = join(s.last().copied().filter(|p| ok_p(p))?)?;
    match s.as_slice() {
        ["cat", _] | ["nl", _] | ["nl", "-ba", _] | ["nl", "-b", "a", _] => Some(("read_file", json!({"path": p}))),
        _ => slice(&s[..s.len() - 1], p).map(|v| ("read_file", v)),
    }
}
fn dir_safe_for_ls_promote(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut count = 0usize;
    for ent in rd {
        let Ok(e) = ent else { return false };
        let name = e.file_name();
        let nb = name.as_encoded_bytes();
        if nb.first() == Some(&b'.') || nb == b"node_modules" || count >= 200 {
            return false;
        }
        count += 1;
    }
    count > 0
}
fn promote_wc_bash(root: &Path, pa: &Value) -> Option<ToolOutcome> {
    let (mode, files, labels) = (
        pa["mode"].as_str()?,
        pa["files"].as_array()?,
        pa["labels"].as_array()?,
    );
    if files.len() != labels.len() || files.is_empty() {
        return None;
    }
    let (mut out, mut total, mut buf) = (String::new(), 0u64, Vec::new());
    for (fv, lv) in files.iter().zip(labels) {
        let (rel, lbl) = (fv.as_str()?, lv.as_str()?);
        let (f, m) = open_regular(&resolve(root, rel).ok()?).ok()?;
        let n = match mode {
            "c" => m.len(),
            "l" if m.len() <= MAX_FILE_BYTES => {
                buf.clear();
                f.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf).ok()?;
                if buf.len() as u64 > MAX_FILE_BYTES {
                    return None;
                }
                count_nl(&buf) as u64
            }
            _ => return None,
        };
        total = total.saturating_add(n);
        let _ = writeln!(out, "{n} {lbl}");
    }
    if files.len() > 1 {
        let _ = writeln!(out, "{total} total");
    }
    Some(ToolOutcome::ok(out))
}
fn promote_stat_bash(root: &Path, pa: &Value) -> Option<ToolOutcome> {
    let rel = pa["path"].as_str()?;
    let lbl = pa["label"].as_str().unwrap_or(rel);
    let m = fs::metadata(resolve(root, rel).ok()?).ok()?;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if let Some(fmt) = pa["fmt"].as_str() {
        let val = match fmt {
            "size" => m.len().to_string(),
            #[cfg(unix)]
            "mtime" => m.mtime().to_string(),
            #[cfg(not(unix))]
            "mtime" => m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs()
                .to_string(),
            #[cfg(unix)]
            "mode" => format!("{:o}", m.permissions().mode() & 0o7777),
            _ => return None,
        };
        return Some(ToolOutcome::ok(format!("{val}\n")));
    }
    let kind = if m.is_dir() {
        "directory"
    } else if m.is_file() {
        "regular file"
    } else {
        "other"
    };
    #[cfg(unix)]
    return Some(ToolOutcome::ok(format!(
        "File: {lbl}\nSize: {}  Type: {kind}  Mode: {:04o}  Inode: {}  Mtime: {}\n",
        m.len(),
        m.mode() & 0o7777,
        m.ino(),
        m.mtime()
    )));
    #[cfg(not(unix))]
    Some(ToolOutcome::ok(format!(
        "File: {lbl}\nSize: {}  Type: {kind}\n",
        m.len()
    )))
}
fn read_validated_promote_entry(
    root: &Path,
    entry: &Value,
) -> Option<(PathBuf, String, String, [u8; 32])> {
    let rel = file_path_arg(entry)?;
    let path = resolve(root, rel).ok()?;
    let (txt, sha) = read_small_utf8_text(&path)?;
    if txt.len() >= 12 && image_mime(&txt.as_bytes()[..12]).is_some() {
        return None;
    }
    if entry["offset"]
        .as_u64()
        .is_some_and(|o| o > 1 && o as usize > txt.lines().count())
        || txt.lines().any(|l| l.len() > MAX_LINE_CHARS)
    {
        return None;
    }
    Some((path, rel.to_string(), txt, sha))
}
#[cfg(test)]
fn promoted_read_args(root: &Path, cmd: &str) -> Option<Value> {
    let args = try_promote_pure_read_bash(cmd)?;
    for entry in single_or_batch_entries(&args)? {
        read_validated_promote_entry(root, &entry)?;
    }
    Some(args)
}
fn promote_and_read_bash(
    root: &Path,
    args: &Value,
    mut caps: OutputCaps,
    cancel: &CancelToken,
) -> Option<ToolOutcome> {
    if cancel.is_cancelled() {
        return None;
    }
    caps.images = false;
    let entries = single_or_batch_entries(args)?;
    let mut loaded = Vec::with_capacity(entries.len());
    for entry in &entries {
        if cancel.is_cancelled() {
            return None;
        }
        loaded.push(Some(read_validated_promote_entry(root, entry)?));
    }
    let render_one =
        |(path, rel, txt, sha): (PathBuf, String, String, [u8; 32]), entry: &Value, cap: usize| {
            let out = render_in_memory_read(
                (path, &rel, txt, sha),
                entry,
                parse_read_ranges(entry).ok().flatten().as_deref(),
                (caps, cap),
            );
            out.ok.then_some(out)
        };
    if entries.len() == 1 {
        return render_one(loaded[0].take().unwrap(), &entries[0], caps.read_bytes());
    }
    render_batch_entries(
        &entries,
        None,
        caps,
        (MAX_IMAGE_DIM, MAX_IMAGE_AREA),
        cancel,
        |i, e, _, sh, _| render_one(loaded[i].take().unwrap(), e, sh),
    )
}
fn extract_missing_cmd_127(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(i) = line
            .find(": command not found")
            .or_else(|| line.find(": not found"))
        else {
            continue;
        };
        let pre = &line[..i];
        let cand = pre
            .rsplit(':')
            .next()
            .unwrap_or(pre)
            .trim()
            .trim_matches(['\'', '"', '`', '\u{2018}', '\u{2019}']);
        if !cand.is_empty()
            && cand.len() <= 128
            && !cand.contains(['/', '\\', ' ', '\t'])
            && !matches!(cand, "." | "..")
            && cand.bytes().all(|b| b >= 0x20 && b != 0x7f)
        {
            return Some(cand.to_string());
        }
    }
    None
}
pub(crate) fn is_exec_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            m.is_file()
        }
    })
}
fn bash_exit_127_hint(root: &Path, output: &ProcessOutput, rendered: &str) -> Option<String> {
    if !matches!(&output.termination, Termination::Exited(s) if s.code() == Some(127)) {
        return None;
    }
    let err = String::from_utf8_lossy(&output.stderr.rendered_bytes()).into_owned();
    let cmd = extract_missing_cmd_127(&err).or_else(|| extract_missing_cmd_127(rendered))?;
    let dirs = [
        Some((root.join(".venv/bin"), ".venv/bin")),
        Some((root.join("venv/bin"), "venv/bin")),
        Some((root.join("node_modules/.bin"), "node_modules/.bin")),
        std::env::var_os("HOME").map(|h| (PathBuf::from(h).join(".cargo/bin"), "~/.cargo/bin")),
        Some((PathBuf::from("/usr/local/bin"), "/usr/local/bin")),
    ];
    dirs.into_iter().flatten().find_map(|(d, lbl)| {
        is_exec_file(&d.join(&cmd)).then(|| format!("[hint: found at {lbl}/{cmd}]"))
    })
}
fn is_bash_file_dump(cmd: &str) -> bool {
    if cmd.contains('>') || cmd.contains("<<") {
        return false;
    }
    let (mut saw, mut ok) = (false, true);
    for_each_shell_cmd(cmd, |head, args, _| {
        if head == "cd" {
            return;
        }
        if !(head == "sed" && args.iter().any(|a| is_inplace_flag(a)))
            && matches!(head, "cat" | "sed" | "head" | "tail" | "nl" | "awk")
        {
            saw = true;
        } else {
            ok = false;
        }
    });
    saw && ok
}
type Bg<'a> = &'a SessionBackground;
fn waterfill_threshold(lens: &[usize], budget: usize) -> usize {
    let mut sorted = lens.to_vec();
    sorted.sort_unstable();
    let mut rem = budget;
    for (i, &len) in sorted.iter().enumerate() {
        let fair = rem / (sorted.len() - i);
        if len <= fair {
            rem -= len;
        } else {
            return fair;
        }
    }
    sorted.last().copied().unwrap_or(0)
}
async fn run_bash(d: &Path, r: &Path, a: &Value, cp: OutputCaps, k: Tok, bg: Bg<'_>) -> Out {
    let cmds = match parse_bash_commands(a) {
        Ok(c) => c,
        Err(e) => return Out::err(e),
    };
    if cmds.len() == 1 {
        return run_bash_single((d, r), &cmds[0], a, cp, (k, bg)).await;
    }
    let total_cap = match cp.explicit_output_bytes {
        Some(b) => b,
        None if cp.large_window => cp.bash_output_bytes(),
        None => cp.bash_output_bytes().max(16 * 1024),
    };
    let all_ro = cmds.iter().all(|c| crate::batch::is_safe_parallel_ro_bash(c));
    let outcomes: Vec<(&str, Out)> = if all_ro {
        let futs: Vec<_> = cmds
            .iter()
            .map(|cmd| {
                let k = k.clone();
                async move {
                    if k.is_cancelled() {
                        (cmd.as_str(), Out::err("tool cancelled by user"))
                    } else {
                        (cmd.as_str(), run_bash_single((d, r), cmd, a, cp, (k, bg)).await)
                    }
                }
            })
            .collect();
        let done = crate::batch::collect_bounded(futs, 8).await;
        if k.is_cancelled() {
            return Out::err("tool cancelled by user");
        }
        done
    } else {
        let mut done = Vec::with_capacity(cmds.len());
        for cmd in &cmds {
            if k.is_cancelled() {
                return Out::err("tool cancelled by user");
            }
            let out = run_bash_single((d, r), cmd, a, cp, (k.clone(), bg)).await;
            let ok = out.ok;
            done.push((cmd.as_str(), out));
            if !ok {
                break;
            }
        }
        done
    };
    let (mut acc, mut bytes, mut parts) =
        (Out::ok(String::new()), 0u64, Vec::with_capacity(outcomes.len()));
    for (cmd, out) in outcomes {
        acc.ok &= out.ok;
        bytes = bytes.saturating_add(out.process_bytes.unwrap_or(0));
        acc.process_truncated |= out.process_truncated;
        if !out.ok && out.spill_log.is_some() {
            acc.spill_log = out.spill_log;
        }
        acc.images.extend(out.images);
        parts.push((format!("=== {cmd} ===\n"), out.output, out.ok, out.read_snapshots));
    }
    let join_parts = |thresh: Option<usize>| {
        let mut s = String::with_capacity(total_cap);
        for (i, (hdr, body, ok, _)) in parts.iter().enumerate() {
            if i > 0 {
                s.push('\n');
            }
            s.push_str(hdr);
            match thresh {
                Some(t) if body.len() > t => s.push_str(&slice_head_tail(body, t, !ok).0),
                _ => s.push_str(body),
            }
        }
        s
    };
    let (mut joined, mut clipped_thresh, mut hard_clipped) = (join_parts(None), None, false);
    if joined.len() > total_cap {
        acc.process_truncated = true;
        let hdr_sum: usize = parts.iter().map(|(h, _, _, _)| h.len()).sum::<usize>() + parts.len().saturating_sub(1);
        let lens: Vec<_> = parts.iter().map(|(_, b, _, _)| b.len()).collect();
        let thresh = waterfill_threshold(&lens, total_cap.saturating_sub(hdr_sum));
        (clipped_thresh, joined) = (Some(thresh), join_parts(Some(thresh)));
        if joined.len() > total_cap {
            hard_clipped = true;
            let note = "\n[… combined commands output truncated]";
            joined.truncate(floor_char_boundary(&joined, total_cap.saturating_sub(note.len())));
            joined.push_str(note);
        }
    }
    if !hard_clipped {
        for (_, body, _, snaps) in parts {
            if clipped_thresh.is_none_or(|t| body.len() <= t) {
                acc.read_snapshots.extend(snaps);
            }
        }
    }
    (acc.output, acc.process_bytes) = (joined, (bytes > 0).then_some(bytes));
    acc
}
async fn run_bash_single(
    (data, root): (&Path, &Path),
    command: &str,
    args: &Value,
    caps: OutputCaps,
    (cancel, bg): (Arc<CancelToken>, &SessionBackground),
) -> ToolOutcome {
    if cancel.is_cancelled() {
        return ToolOutcome::err("tool cancelled by user");
    }
    if let Some((tool, pa)) = try_promote_bash_tool(command) {
        let (ro, tc) = (root.to_path_buf(), cancel.clone());
        let task = tokio::task::spawn_blocking(move || match tool {
            "read_file" => promote_and_read_bash(&ro, &pa, caps, &tc),
            "list_dir" => resolve(&ro, pa["path"].as_str().unwrap_or("."))
                .ok()
                .filter(|p| p.is_dir() && dir_safe_for_ls_promote(p))
                .map(|_| list_dir(&ro, &pa))
                .filter(|o| o.ok),
            "grep" => {
                if pa["path"].as_str().is_some_and(|p| !resolve(&ro, p).is_ok_and(|r| r.exists())) {
                    return None;
                }
                let o = grep_tool(&ro, &pa);
                if !o.ok {
                    return None;
                }
                if o.output == "no matches" || (o.output.starts_with("no matches\n") && !o.output.contains("over ")) {
                    return Some(ToolOutcome::err("exit code 1\n(no output)"));
                }
                (!o.output.starts_with("no matches\n")).then_some(o)
            }
            "pwd" => resolve(&ro, pa["path"].as_str().unwrap_or("."))
                .ok()
                .filter(|p| p.is_dir())
                .map(|p| ToolOutcome::ok(format!("{}\n", p.display()))),
            "wc" => promote_wc_bash(&ro, &pa),
            "stat" => promote_stat_bash(&ro, &pa),
            _ => None,
        });
        if let Some(out) = tokio::select! { _ = cancel.cancelled() => return ToolOutcome::err("tool cancelled by user"), r = task => r.ok().flatten() }
        {
            return out;
        }
    }
    let deadline = bash_deadline_for(args, Some(command));
    let logs_s = data.join("cmd-logs").to_string_lossy().into_owned();
    let spec = caps.explicit_output_bytes.is_some() || command.contains("openmax --spec");
    let full = spec || has_sub(command, ".openmax/cmd-logs|/cmd-logs/") || (!logs_s.is_empty() && command.contains(&logs_s));
    let eff_cmd = caps.bash_output_bytes();
    let (flim, ok_inline) = [
        (8 * 1024, BASH_OK_INLINE_CAP_BYTES),
        (LARGE_WINDOW_BASH_FAIL_BYTES, LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES),
    ][usize::from(caps.large_window)];
    let icap = eff_cmd.min(flim);
    let cap = if spec { eff_cmd } else { icap };
    let ok_cap = (!full && cap >= icap).then_some((eff_cmd.min(ok_inline), data));
    let img_dir = crate::worker::make_image_dir(data, caps.images);
    let extra_env = img_dir
        .path()
        .map(|d| vec![(IMAGE_DIR_ENV.into(), d.to_path_buf().into_os_string())])
        .unwrap_or_default();
    let opts = (deadline.secs, cap, caps.idle_watch, true, !deadline.explicit);
    let (result, meta) = run_bash_process((data, root), command, opts, extra_env, (cancel, bg)).await;
    let output = match result {
        Err(err) => {
            drop(img_dir);
            return ToolOutcome::err(format!("{}{}", process_error_text(err), oom_note_suffix_with_limit(meta.oom_delta, cgroup_memory_max_mib())));
        }
        Ok(o) => o,
    };
    let (lim, exited) = (cgroup_memory_max_mib(), matches!(output.termination, Termination::Exited(_)));
    let pcfg = (Some(&deadline), deadline.secs, cap, meta.allow_wake_exit, full, false);
    let (_, _, mut out) = render_proc_core(&output, pcfg, &bg.noted, ok_cap, (meta.oom_delta, lim));
    img_dir.take_into(&mut out, exited);
    let tip = (out.ok && out.process_truncated && !full && is_bash_file_dump(command))
        .then_some("[tip: use read_file(files=[{path,ranges}]) for cached file reads]");
    let h127 = (!out.ok).then(|| bash_exit_127_hint(root, &output, &out.output)).flatten();
    let ds = (meta.stopped_dead_sleep && exited).then_some(STOPPED_DEAD_SLEEP_NOTE);
    let de = meta.detached_exited_early.then_some(DETACHED_EXITED_EARLY_NOTE);
    let tel = long_bash_telemetry(output.elapsed, output.peak_rss_bytes, lim);
    for s in [tip, h127.as_deref(), ds, de, tel.as_deref()]
        .into_iter()
        .flatten()
    {
        out.output.push('\n');
        out.output.push_str(s);
    }
    out
}
fn long_bash_telemetry(
    elapsed: Duration,
    peak_rss: Option<u64>,
    limit_mib: Option<u64>,
) -> Option<String> {
    let secs = elapsed.as_secs();
    let high_rss = peak_rss
        .zip(limit_mib.filter(|&m| m > 0))
        .is_some_and(|(p, m)| u128::from(p) * 2 >= u128::from(m) * (1024 * 1024));
    if secs < 30 && !high_rss {
        return None;
    }
    let rss = peak_rss
        .filter(|&b| b > 0)
        .map(|b| b as f64 / (1024.0 * 1024.0 * 1024.0));
    let mut out = match (rss, limit_mib.map(|m| m as f64 / 1024.0)) {
        (Some(y), Some(z)) => format!("[bash: {secs}s elapsed, peak RSS {y:.2}/{z:.2} GiB]"),
        (Some(y), None) => format!("[bash: {secs}s elapsed, peak RSS {y:.2} GiB]"),
        (None, _) => format!("[bash: {secs}s elapsed]"),
    };
    if high_rss {
        out.push_str(
            "\n[warn: peak RSS >=50% of container RAM — stream/chunk data to avoid OOM on larger inputs]",
        );
    }
    Some(out)
}
type ProcCfg<'a> = (Option<&'a BashDeadline>, u64, usize, bool, bool, bool);
type OkCap<'a> = Option<(usize, &'a Path)>;
type OomCfg = (Option<u64>, Option<u64>);
fn render_proc_core(
    o: &ProcessOutput,
    (dl, secs, cap, wake, full, ver): ProcCfg<'_>,
    bg: &AtomicBool,
    oc: OkCap<'_>,
    (od, lm): OomCfg,
) -> (String, String, Out) {
    let (mut ok, mut note, mut oom) = (false, None, None);
    let lbl = match &o.termination {
        Termination::Cancelled => {
            let body = "command cancelled by user".to_string();
            let sub = if ver { format!("cancelled\n{body}") } else { body.clone() };
            return ("cancelled".into(), body, Out::from_killed_process(sub, o));
        }
        Termination::Exited(st) => {
            let wk = wake && o.woke_sleep.is_some_and(|s| {
                #[cfg(unix)]
                let sig = std::os::unix::process::ExitStatusExt::signal(st) == Some(s);
                #[cfg(not(unix))]
                let sig = false;
                st.code() == Some(128 + s) || sig
            });
            ok = st.success() || wk;
            oom = (!ok && !st.success() && o.oom_killed).then_some("[env: oom_killed]");
            let bn = o.left_running.as_ref().map(|l| match l.detached.is_empty() {
                false => format!("[openmax: when this command returned, the processes it left in its process group were stopped: {}. Processes they started outside the group are still running: {}.]", named_procs(&l.stopped), named_procs(&l.detached)),
                true if bg.swap(true, Relaxed) => BACKGROUND_TERMINATED_AGAIN.into(),
                true => BACKGROUND_TERMINATED_NOTE.into(),
            });
            note = match (bn, o.woke_sleep.is_some()) {
                (Some(b), true) => Some(format!("{b}\n{WAKE_SLEEP_NOTE}")),
                (None, true) => Some(WAKE_SLEEP_NOTE.into()),
                (b, false) => b,
            };
            if ok {
                "exit 0".into()
            } else if ver {
                st.code().map_or_else(|| describe_exit(st), |c| format!("exit {c}"))
            } else {
                describe_exit(st)
            }
        }
        Termination::TimedOut => {
            let sh = o.elapsed.as_secs().max(secs);
            match dl {
                Some(d) => BashDeadline { secs: sh, ..*d }
                    .timed_out_heading_for(o.silent_before_timeout, o.had_output),
                None => format!("timed out after {sh}s{}", stall_note(o.silent_before_timeout, o.had_output, sh, false)),
            }
        }
        Termination::Stuck { idle, .. } if o.spam_loop.is_some() => {
            let (b, sp) = o.spam_loop.as_ref().unwrap();
            let d = format!(
                "stopped after {}s: repetitive output loop (~{:.1} MiB of repeated \"{sp}\")",
                idle.as_secs(),
                *b as f64 / 1_048_576.0
            );
            if ver { d } else { format!("[openmax: {d}]") }
        }
        Termination::Stuck { idle, running, after_memory_kill: mk } => {
            let s = idle.as_secs();
            if ver {
                let why = if *mk { "following OOM kill".into() } else { format!("({})", named_procs(running)) };
                format!("stopped after {s}s idle {why}")
            } else {
                let r = if *mk {
                    format!("command stopped after {s}s of inactivity following a kernel memory kill in its cgroup. Retry with less parallelism or a smaller workload.")
                } else {
                    format!("command stopped: for {s}s its processes used no CPU and read or wrote nothing, so it looked stuck.")
                };
                format!("{r} Still running then: {}. Output until the stop:", named_procs(running))
            }
        }
    };
    if !ver && !matches!(o.termination, Termination::Exited(_)) && o.oom_killed {
        oom = Some("[env: oom_killed]");
    }
    let res = usize::from(ver) * ("\n[verify ]\n".len() + lbl.len())
        + note.as_ref().map_or(0, |n| n.len() + 1)
        + oom.map_or(0, |t| t.len() + 1);
    let (mut body, tr) = render_process_output_for(
        o,
        cap.saturating_sub(res).max(1),
        full || ver,
        oc.map(|(c, d)| (c.saturating_sub(res).max(1), d)),
    );
    for s in [note.as_deref(), oom].into_iter().flatten() {
        body.push('\n');
        body.push_str(s);
    }
    let mut sub = Out::from_process(
        ok,
        if ok {
            body.clone()
        } else {
            format!("{lbl}\n{body}")
        },
        o,
        tr,
    );
    if oom.is_none() {
        let suf = oom_note_suffix_with_limit(od, lm);
        if !suf.is_empty() {
            body.push_str(&suf);
            sub.output.push_str(&suf);
        }
    }
    (lbl, body, sub)
}
#[cfg(test)]
fn render_bash_result(
    o: &ProcessOutput,
    d: BashDeadline,
    cap: usize,
    bg: &AtomicBool,
    wake: bool,
) -> Out {
    render_proc_core(
        o,
        (Some(&d), d.secs, cap, wake, false, false),
        bg,
        None,
        (None, None),
    )
    .2
}
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_bash_result_with_oom(
    o: &ProcessOutput,
    d: BashDeadline,
    cap: usize,
    bg: &AtomicBool,
    wake: bool,
    full: bool,
    ok_cap: OkCap<'_>,
    oom_delta: Option<u64>,
    limit_mib: Option<u64>,
) -> Out {
    render_proc_core(
        o,
        (Some(&d), d.secs, cap, wake, full, false),
        bg,
        ok_cap,
        (oom_delta, limit_mib),
    )
    .2
}
pub(crate) fn exited_outcome(
    o: &ProcessOutput,
    _s: &std::process::ExitStatus,
    cap: usize,
    bg: &AtomicBool,
    wake: bool,
) -> Out {
    render_proc_core(
        o,
        (None, 0, cap, wake, false, false),
        bg,
        None,
        (None, None),
    )
    .2
}
pub(crate) const WAKE_SLEEP_NOTE: &str =
    "[openmax: sleep ended early because the tracked background process(es) exited.]";
pub(crate) const BACKGROUND_TERMINATED_NOTE: &str = "[openmax: this command left running background processes, and they were terminated when it returned. Every bash or external tool call runs in its own process group and that group is cleaned up on exit, so `&`, `nohup` and `disown` do not survive the call. To keep something running, start it in a named tmux session you can inspect and reattach, or, on Linux only, detach it from the group with `setsid`.]";
#[cfg(target_os = "linux")]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; `setsid` or a named tmux session keeps one running.]";
#[cfg(not(target_os = "linux"))]
pub(crate) const BACKGROUND_TERMINATED_AGAIN: &str = "[openmax: background processes were terminated when this command returned; a named tmux session keeps one running.]";
pub(crate) fn describe_exit(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(status) {
        const SIGS: &str =
            "1:HUP 2:INT 4:ILL 6:ABRT 8:FPE 9:KILL 11:SEGV 13:PIPE 14:ALRM 15:TERM 24:XCPU";
        let name = SIGS
            .split(' ')
            .find_map(|p| {
                p.split_once(':')
                    .filter(|(n, _)| n.parse() == Ok(sig))
                    .map(|(_, s)| format!(" (SIG{s})"))
            })
            .unwrap_or_default();
        return format!("killed by signal {sig}{name}");
    }
    format!("exit code {}", status.code().unwrap_or(-1))
}

#[cfg(test)]
pub(crate) mod tests {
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
        run_bash(
            data_dir,
            root,
            args,
            caps,
            cancel,
            &SessionBackground::default(),
        )
        .await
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
            proc_walked: false,
        }
    }

    fn stream(total_bytes: u64, head: &[u8], tail: &[u8]) -> execution::CapturedStream {
        execution::CapturedStream {
            total_bytes,
            head: head.to_vec(),
            tail: tail.to_vec(),
        }
    }

    fn png(width: u32, height: u32, len: usize) -> Vec<u8> {
        let mut b = [
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..],
            b"IHDR",
            &width.to_be_bytes(),
            &height.to_be_bytes(),
        ]
        .concat();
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
        enc.write_header()
            .unwrap()
            .write_image_data(&img.2)
            .unwrap();
        out
    }

    fn encode_jpeg_rgb(img: &(u32, u32, Vec<u8>), quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality)
            .encode(
                &img.2,
                img.0 as u16,
                img.1 as u16,
                jpeg_encoder::ColorType::Rgb,
            )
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
                let alone = write_regular(&tp, "pipe", b"x", 0o666, false).err();
                let r = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&tp)
                    .unwrap();
                let attached = write_regular(&tp, "pipe", b"x", 0o666, false).err();
                drop(r);
                let _ = dtx.send((alone, attached));
            });
            let (alone, attached) = drx.recv_timeout(Duration::from_secs(5)).unwrap();
            let want = Some("pipe is a named pipe, not a regular file".to_string());
            assert_eq!((alone, attached), (want.clone(), want));
            assert!(std::fs::symlink_metadata(&pipe)
                .unwrap()
                .file_type()
                .is_fifo());

            // write_in_place refuses when path was renamed over.
            let linked = root.join("linked.txt");
            std::fs::write(&linked, "old\n").unwrap();
            std::fs::hard_link(&linked, root.join("alias.txt")).unwrap();
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&linked)
                .unwrap();
            let meta = f.metadata().unwrap();
            std::fs::write(root.join("other.txt"), "other\n").unwrap();
            std::fs::rename(root.join("other.txt"), &linked).unwrap();
            assert!(write_in_place(&linked, f, &meta, "linked.txt", b"new\n").is_err());
            assert_eq!(
                std::fs::read_to_string(root.join("alias.txt")).unwrap(),
                "old\n"
            );
            assert_eq!(std::fs::read_to_string(&linked).unwrap(), "other\n");

            // Temp replacement file is created 0600 before taking target's 0640 mode.
            let sec = root.join("secret.env");
            std::fs::write(&sec, "old\n").unwrap();
            std::fs::set_permissions(&sec, std::fs::Permissions::from_mode(0o640)).unwrap();
            CREATED_MODE.with(|c| c.set(None));
            assert_eq!(
                write_regular(&sec, "secret.env", b"new\n", 0o666, false),
                Ok(())
            );
            let created = CREATED_MODE.with(|c| c.take()).unwrap();
            assert_eq!(created & 0o077, 0);
            assert_eq!(
                std::fs::metadata(&sec).unwrap().permissions().mode() & 0o7777,
                0o640
            );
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

        for p in [
            "notes.txt",
            "cache/planted.txt",
            "relay.txt",
            "src/../notes.txt",
            "notes.txt/",
            "notes.txt/.",
            "trail.txt",
        ] {
            let out = write_file(&root, &json!({"path": p, "content": "x\n"}));
            assert!(
                !out.ok && out.output.contains("path escapes the project root"),
                "{p}: {}",
                out.output
            );
        }
        assert!(!outside.join("planted.txt").exists() && !outside.join("missing").exists());

        assert_eq!(
            grep_tool(&root, &json!({"pattern": "alpha outside"})).output,
            "no matches"
        );
        assert!(!grep_tool(&root, &json!({"pattern": "alpha", "path": "vendor"})).ok);
        assert!(!glob_tool(&root, &json!({"pattern": "**/*.txt"}))
            .output
            .contains("leak.txt"));
        assert!(!glob_tool(&root, &json!({"pattern": "vendor/**"})).ok);
        assert!(!list_dir(&root, &json!({"path": "vendor"})).ok);
        for p in ["docs/leak.txt", "docs/leak.txt/", "docs/leak.txt/."] {
            assert!(!read_file(&root, &json!({"path": p})).ok);
            assert!(
                !edit_file(
                    &root,
                    &json!({"path": p, "old_string": "alpha", "new_string": "b"})
                )
                .ok
            );
        }

        // In-root symlinks keep working.
        std::os::unix::fs::symlink(root.join("src"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink("src/a.rs", root.join("a_link.rs")).unwrap();
        assert!(read_file(&root, &json!({"path": "a_link.rs"}))
            .output
            .contains("alpha_two"));
        assert!(
            write_file(
                &root,
                &json!({"path": "alias/fresh.rs", "content": "fn f() {}\n"})
            )
            .ok
        );
        assert!(root.join("src/fresh.rs").exists());

        // Scoped temp dirs (openmax-check / openmax-scratch) allow read/write/edit & block escapes.
        let tmp_base = temp_project();
        let (check_dir, scratch_dir) = {
            let _um = TEST_UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            struct TmpRestore(Option<std::ffi::OsString>);
            impl Drop for TmpRestore {
                fn drop(&mut self) {
                    match &self.0 {
                        Some(v) => std::env::set_var("TMPDIR", v),
                        None => std::env::remove_var("TMPDIR"),
                    }
                }
            }
            let _restore = TmpRestore(std::env::var_os("TMPDIR"));
            std::env::set_var("TMPDIR", &tmp_base);
            let nonce = uuid::Uuid::new_v4();
            let check_root = tmp_base.join("openmax-check");
            let scratch_root = tmp_base.join("openmax-scratch");
            ensure_safe_scratch_root(&check_root).unwrap();
            ensure_safe_scratch_root(&scratch_root).unwrap();
            let check_dir = check_root.join(format!("t-{nonce}"));
            let scratch_dir = scratch_root.join(format!("t-{nonce}"));
            std::fs::create_dir_all(&check_dir).unwrap();
            std::fs::create_dir_all(&scratch_dir).unwrap();
            let scr_nested = scratch_dir.join("nested/s.py");
            assert!(
                write_file(
                    &root,
                    &json!({"path": scr_nested.to_string_lossy(), "content": "x = 1\n"})
                )
                .ok
            );
            assert!(
                edit_file(
                    &root,
                    &json!({"path": scr_nested.to_string_lossy(), "old_string": "1", "new_string": "2"})
                )
                .ok
            );
            assert_eq!(std::fs::read_to_string(&scr_nested).unwrap(), "x = 2\n");
            let esc_link = check_dir.join("escape.txt");
            std::os::unix::fs::symlink(outside.join("secret.txt"), &esc_link).unwrap();
            assert!(!read_file(&root, &json!({"path": esc_link.to_string_lossy()})).ok);
            assert!(
                !write_file(
                    &root,
                    &json!({"path": esc_link.to_string_lossy(), "content": "x"})
                )
                .ok
            );
            assert!(
                read_file(
                    &root,
                    &json!({"path": outside.join("secret.txt").to_string_lossy()})
                )
                .ok
            );
            assert!(
                !write_file(
                    &root,
                    &json!({"path": outside.join("secret.txt").to_string_lossy(), "content": "x"})
                )
                .ok
            );
            (check_dir, scratch_dir)
        };

        // Ask mode confines write/edit; Auto mode unjails canonical host paths while keeping .. & escaping symlinks blocked.
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, ApprovalMode::Ask).unwrap();
        core.set_project_approval_mode(&root, ApprovalMode::Ask)
            .unwrap();
        let reg = Registry::builtin_only();
        let cache = ReadCache::with_caps(&root, OutputCaps::default());
        let cancel = Arc::new(CancelToken::default());
        let host_w = outside.join("nested/site.conf");
        let host_e = outside.join("svc.conf");
        std::fs::write(&host_e, "port = 80\n").unwrap();
        assert!(
            !cache
                .run(
                    &reg,
                    "write_file",
                    &json!({"path": host_w.to_string_lossy(), "content": "a\n"}),
                    &core,
                    OutputCaps::default(),
                    &cancel
                )
                .await
                .ok
        );
        assert!(!cache.run(&reg, "edit_file", &json!({"path": host_e.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await.ok);

        core.set_project_approval_mode(&root, ApprovalMode::Auto)
            .unwrap();
        assert!(
            cache
                .run(
                    &reg,
                    "write_file",
                    &json!({"path": host_w.to_string_lossy(), "content": "ok\n"}),
                    &core,
                    OutputCaps::default(),
                    &cancel
                )
                .await
                .ok
        );
        assert!(cache.run(&reg, "edit_file", &json!({"path": host_e.to_string_lossy(), "old_string": "80", "new_string": "443"}), &core, OutputCaps::default(), &cancel).await.ok);
        assert_eq!(std::fs::read_to_string(&host_e).unwrap(), "port = 443\n");
        assert!(
            !cache
                .run(
                    &reg,
                    "write_file",
                    &json!({"path": "../escaped.txt", "content": "no"}),
                    &core,
                    OutputCaps::default(),
                    &cancel
                )
                .await
                .ok
        );
        assert!(!cache.run(&reg, "edit_file", &json!({"path": root.join("docs/leak.txt").to_string_lossy(), "old_string": "a", "new_string": "b"}), &core, OutputCaps::default(), &cancel).await.ok);

        // Permissions deny matches both raw and canonical symlink targets.
        let denied = outside.join("denied.conf");
        let alias = outside.join("alias_denied.conf");
        std::fs::write(&denied, "s=1\n").unwrap();
        std::os::unix::fs::symlink(&denied, &alias).unwrap();
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            format!(
                "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = '{}'\n",
                regex::escape(&denied.to_string_lossy())
            ),
        )
        .unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(
            &root,
            &data,
            ApprovalMode::Auto,
        ));
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "write_file",
                &json!({"path": alias.to_string_lossy(), "content": "x"})
            ),
            PermissionDecision::Deny { .. }
        ));

        let _ = std::fs::remove_dir_all(check_dir);
        let _ = std::fs::remove_dir_all(scratch_dir);
        let _ = std::fs::remove_dir_all(tmp_base);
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
                .args([
                    "--exact",
                    "tools::tests::global_git_excludes_apply_only_inside_a_repository",
                ])
                .env(CHILD, "1")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&home);
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        let project = outside_dir();
        std::fs::write(project.join("notes.log"), "alpha\n").unwrap();
        assert_eq!(
            glob_tool(&project, &json!({"pattern": "**/*.log"})).output,
            "notes.log"
        );
        assert_eq!(
            strip_grep_revs(&grep_tool(&project, &json!({"pattern": "alpha"})).output),
            "notes.log:\n1: alpha\n"
        );
        std::fs::create_dir_all(project.join(".git")).unwrap();
        assert_eq!(
            glob_tool(&project, &json!({"pattern": "**/*.log"})).output,
            "no files matched"
        );
        assert_eq!(
            grep_tool(&project, &json!({"pattern": "alpha"})).output,
            "no matches"
        );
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
        assert!(
            g.output.contains(".env")
                && !g.output.contains(".git/")
                && !g.output.contains("drop.ignored"),
            "{}",
            g.output
        );
        let gr = grep_tool(&root, &json!({"pattern": "alpha", "glob": "*.rs"}));
        assert_eq!(
            strip_grep_revs(&gr.output).lines().collect::<Vec<_>>(),
            [
                "src/a.rs:",
                "1: fn alpha() {}",
                "2: fn alpha_two() {}",
                "src/deep/b.rs:",
                "1: fn alpha_three() {}"
            ]
        );
        let fo = grep_tool(&root, &json!({"pattern": "alpha", "files_only": true}));
        assert!(
            fo.ok
                && fo.output.contains("src/a.rs")
                && !fo.output.contains(".git/config")
                && !fo.output.contains("drop.ignored")
        );
        assert_eq!(
            skipped_note(1, 2, 3).as_deref(),
            Some("… not searched: 1 file over 1.5 MB, 2 files not UTF-8 text, 3 files unreadable")
        );
        assert_eq!(skipped_note(0, 0, 0), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_matching_ladder_batch_atomicity_hardlinks_and_diagnostics() {
        let root = temp_project();

        // Empty old_string, ambiguous match, mixed endings, and overlapping batch edits fail cleanly.
        assert!(
            !edit_file(
                &root,
                &json!({"path": "src/a.rs", "old_string": "", "new_string": "x"})
            )
            .ok
        );
        assert!(
            !edit_file(
                &root,
                &json!({"path": "src/a.rs", "old_string": "alpha", "new_string": "beta"})
            )
            .ok
        );
        std::fs::write(
            root.join("src/mix.txt"),
            "one\r\ntwo\nthree\r\none\r\ntwo\n",
        )
        .unwrap();
        let mix_err = edit_file(
            &root,
            &json!({"path": "src/mix.txt", "old_string": "one\ntwo", "new_string": "1\n2"}),
        );
        assert!(!mix_err.ok && mix_err.output.contains("mixes CRLF and LF line endings"));
        assert!(
            !edit_file(
                &root,
                &json!({
                    "path": "src/a.rs",
                    "edits": [
                        {"old_string": "fn alpha() {}", "new_string": "fn one() {}"},
                        {"old_string": "alpha() {}", "new_string": "two() {}"}
                    ]
                })
            )
            .ok
        );

        // Lenient replacer ladder: line-number strip + CRLF preserve, reject internal whitespace, escape-normalized, blank-line trim without mid-identifier match.
        std::fs::write(root.join("src/s2.txt"), "zero\r\nalpha\r\nbeta\r\n").unwrap();
        assert!(edit_file(&root, &json!({"path": "src/s2.txt", "old_string": "2 alpha\n3 beta", "new_string": "ALPHA\nBETA"})).ok);
        assert_eq!(
            std::fs::read_to_string(root.join("src/s2.txt")).unwrap(),
            "zero\r\nALPHA\r\nBETA\r\n"
        );

        std::fs::write(root.join("src/s56.rs"), "fn g() { let s = \"a  b\"; }\n").unwrap();
        assert!(!edit_file(&root, &json!({"path": "src/s56.rs", "old_string": "let s = \"a b\";", "new_string": "let s = \"x\";"})).ok);

        std::fs::write(
            root.join("src/s7.rs"),
            "fn hi() {\n\tlet msg = \"ok\";\n}\n",
        )
        .unwrap();
        assert!(edit_file(&root, &json!({"path": "src/s7.rs", "old_string": "fn hi() {\\n\\tlet msg = \\\"ok\\\";\\n}", "new_string": "fn hi() {\n\tlet msg = \"done\\n\";\n}"})).ok);
        assert_eq!(
            std::fs::read_to_string(root.join("src/s7.rs")).unwrap(),
            "fn hi() {\n\tlet msg = \"done\\n\";\n}\n"
        );

        std::fs::write(root.join("src/s8.rs"), "let foobar = 1;\n").unwrap();
        assert!(
            !edit_file(
                &root,
                &json!({"path": "src/s8.rs", "old_string": "\nfoo\n", "new_string": "baz"})
            )
            .ok
        );

        // similarity_ceiling never undercuts line_similarity.
        let long = format!("let table = [{}];", "7, ".repeat(400));
        for (line, needle) in [
            ("fn alpha() {}", "fn almost() {}"),
            ("", ""),
            ("naïve café", "naive cafe"),
            (long.as_str(), "let table = [7, 7, 8];"),
        ] {
            let key = hint_text(needle);
            assert!(
                similarity_ceiling(hint_text(line), key, &byte_counts(key))
                    >= line_similarity(line, needle)
            );
        }

        // Hard-link duplicate target rejection & batch rollback preserving 0755 mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let la = root.join("src/link_a.txt");
            let lb = root.join("src/link_b.txt");
            std::fs::write(&la, "a = 1\nb = 2\n").unwrap();
            std::fs::hard_link(&la, &lb).unwrap();
            let dup = edit_file(
                &root,
                &json!({"files": [
                    {"path": "src/link_a.txt", "old_string": "a = 1", "new_string": "a = 10"},
                    {"path": "src/link_b.txt", "old_string": "b = 2", "new_string": "b = 20"}
                ]}),
            );
            assert!(
                !dup.ok
                    && dup.output.contains("refer to the same file")
                    && std::fs::read_to_string(&la).unwrap() == "a = 1\nb = 2\n"
            );

            let script = root.join("src/run.sh");
            let created = root.join("src/new_dir/f.txt");
            std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let batch = vec![
                PreparedEdit {
                    path: script.clone(),
                    rel: "src/run.sh".into(),
                    file_id: None,
                    old_perms: Some(std::fs::Permissions::from_mode(0o755)),
                    new_perms: None,
                    kind: PreparedKind::Edit,
                    existed: true,
                    old: "#!/bin/sh\necho old\n".into(),
                    old_bytes: Some(b"#!/bin/sh\necho old\n".to_vec()),
                    old_stamp: None,
                    new: "#!/bin/sh\necho new\n".into(),
                    normalized_any: false,
                    noops: Vec::new(),
                    total: 1,
                },
                PreparedEdit {
                    path: created.clone(),
                    rel: "src/new_dir/f.txt".into(),
                    file_id: None,
                    old_perms: None,
                    new_perms: None,
                    kind: PreparedKind::Write,
                    existed: false,
                    old: String::new(),
                    old_bytes: None,
                    old_stamp: None,
                    new: "fresh\n".into(),
                    normalized_any: false,
                    noops: Vec::new(),
                    total: 1,
                },
                PreparedEdit {
                    path: root.join("src"),
                    rel: "src".into(),
                    file_id: None,
                    old_perms: None,
                    new_perms: None,
                    kind: PreparedKind::Edit,
                    existed: true,
                    old: String::new(),
                    old_bytes: None,
                    old_stamp: None,
                    new: "x".into(),
                    normalized_any: false,
                    noops: Vec::new(),
                    total: 1,
                },
            ];
            assert!(commit_prepared_edits(&root, batch, false, false).is_err());
            assert_eq!(
                std::fs::read_to_string(&script).unwrap(),
                "#!/bin/sh\necho old\n"
            );
            assert_eq!(
                std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
                0o755
            );
            assert!(!created.exists() && !root.join("src/new_dir").exists());
        }

        // Two-tier post-edit diagnostics: zero overhead on clean edits & tools.rs self-check; [diag:] on broken files, no __pycache__.
        let self_src =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools.rs")).unwrap();
        assert_eq!(check_delimiter_balance("rs", &self_src), None);
        assert!(!write_file(
            &root,
            &json!({"path": "src/ok.json", "content": "{\"a\":[1]}\n"})
        )
        .output
        .contains("[diag:"));
        assert!(write_file(
            &root,
            &json!({"path": "src/bad.rs", "content": "fn f() { let x = (1; }\n"})
        )
        .output
        .contains("[diag:"));
        assert!(write_file(
            &root,
            &json!({"path": "src/bad.json", "content": "{\"a\":[1,}\n"})
        )
        .output
        .contains("[diag:"));
        assert!(write_file(
            &root,
            &json!({"path": "src/bad.toml", "content": "[broken\nk = \n"})
        )
        .output
        .contains("[diag:"));
        assert!(write_file(
            &root,
            &json!({"path": "src/bad.py", "content": "def broken(:\n pass\n"})
        )
        .output
        .contains("[diag:"));
        assert!(!root.join("src/__pycache__").exists());
        assert!(write_file(
            &root,
            &json!({"path": "src/bad.sh", "content": "#!/bin/sh\nif true; then\n echo x\n"})
        )
        .output
        .contains("[diag:"));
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
        )
        .unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(
            &root,
            &data,
            crate::config::ApprovalMode::Auto,
        ));
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"path": "src/a.rs", "verify": "rm -rf /"})
            ),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"path": "src/a.rs", "verify": "echo hi"})
            ),
            PermissionDecision::Default
        );
        assert_eq!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"path": "src/a.rs", "verify": "cargo test"})
            ),
            PermissionDecision::Allow
        );
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"files": [{"path": "src/a.rs"}, {"path": "secrets/k"}]})
            ),
            PermissionDecision::Deny { .. }
        ));

        let hook = root.join(".openmax/hooks/block.sh");
        std::fs::write(
            &hook,
            "#!/bin/sh\ngrep -q 'FORBIDDEN' && { echo 'blocked' >&2; exit 2; }\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            root.join(".openmax/hooks/block.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \".openmax/hooks/block.sh\"\n",
        )
        .unwrap();
        let hooks =
            crate::hooks::Hooks::discover_for_mode(&root, &data, crate::config::ApprovalMode::Auto);
        let cancel = Arc::new(CancelToken::default());
        assert!(matches!(
            pre_tool_use_checked(
                &hooks,
                "s1",
                "edit_file",
                &json!({"path": "src/a.rs", "verify": "echo FORBIDDEN"}),
                &root,
                &cancel
            )
            .await,
            crate::hooks::PreToolResult::Block { .. }
        ));
        assert!(matches!(
            pre_tool_use_checked(
                &hooks,
                "s1",
                "bash",
                &json!({"command": "echo fine"}),
                &root,
                &cancel
            )
            .await,
            crate::hooks::PreToolResult::Allow
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    fn configuration_doc() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
        std::fs::read_to_string(path)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn cap_for(max_output_bytes: Option<usize>, window: Option<usize>) -> usize {
        OutputCaps::from_settings(
            &crate::config::Settings {
                max_output_bytes,
                ..Default::default()
            },
            window,
        )
        .command_bytes
    }

    #[test]
    fn the_output_cap_follows_its_setting_down_to_the_documented_floor() {
        let (default, floor) = (cap_for(None, None), cap_for(Some(0), None));
        let documented =
            format!("`max_output_bytes` (default {default} with no known window, floor {floor})");
        assert!(
            configuration_doc().contains(&documented),
            "docs/configuration.md missing: {documented}"
        );
        for window in [None, Some(16_384), Some(1_000_000)] {
            assert_eq!(cap_for(Some(floor + 1), window), floor + 1);
            assert_eq!(cap_for(Some(floor - 1), window), floor);
        }
    }

    #[test]
    fn the_output_cap_follows_the_window_between_its_bounds() {
        let (floor, ceiling) = (cap_for(None, None), cap_for(None, Some(usize::MAX)));
        assert!(floor < ceiling);
        for (window, expected) in [
            (16_384, floor),
            (32_000, 32_000 * 3 / 8),
            (65_536, ceiling),
            (1_000_000, ceiling),
        ] {
            assert_eq!(cap_for(None, Some(window)), expected);
        }
        let documented = format!(
            "three eighths of a byte per token of `context_tokens`, between {floor} and {ceiling}"
        );
        assert!(
            configuration_doc().contains(&documented),
            "docs/configuration.md missing: {documented}"
        );
    }

    #[tokio::test]
    async fn spill_log_keeps_every_byte_and_previews_within_cap() {
        let root = temp_project();
        let data = root.join("data");
        let caps = OutputCaps {
            command_bytes: 4_000,
            images: false,
            idle_watch: IdleWatch::Off,
            ..OutputCaps::default()
        };
        let fits = bash_tool(
            &data,
            &root,
            &json!({"command": "head -c 4000 /dev/zero | tr '\\0' a"}),
            caps,
            Arc::new(CancelToken::default()),
        )
        .await;
        assert_eq!((fits.output.len(), fits.process_truncated), (4_000, false));

        let out = bash_tool(
            &data,
            &root,
            &json!({"command": "seq 1 3000"}),
            caps,
            Arc::new(CancelToken::default()),
        )
        .await;
        let (notice, body) = out.output.split_once('\n').unwrap();
        let log = notice
            .split("bounded output log saved to ")
            .nth(1)
            .and_then(|r| r.split(';').next())
            .unwrap();
        let printed: String = (1..=3000).map(|i| format!("{i}\n")).collect();
        assert_eq!(std::fs::read_to_string(log).unwrap(), printed);
        assert!(
            body.len() <= 4_000 * 2 / 3
                && body.starts_with("1\n2\n")
                && body.ends_with("2999\n3000\n")
        );
        let (head, rest) = body.split_once("[… ").unwrap();
        let (omitted, tail) = rest.split_once(" bytes omitted …]\n").unwrap();
        assert_eq!(
            head.len() + omitted.parse::<usize>().unwrap() + tail.len(),
            printed.len()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_eof_overflow_enoent_siblings_and_images() {
        let root = temp_project();
        std::fs::write(root.join("small.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        let eof = read_file(&root, &json!({"path": "small.txt", "offset": 50}));
        assert!(
            eof.ok
                && eof
                    .output
                    .contains("[EOF clamp: requested line 50 > 3 total lines; showing lines 1-3]")
                && eof.output.contains("1 one\n")
        );
        for off in [json!(u64::MAX), json!(u64::MAX.to_string())] {
            assert!(
                read_file(&root, &json!({"path": "small.txt", "offset": off}))
                    .output
                    .contains("[EOF clamp:")
            );
            assert_eq!(
                read_file(&root, &json!({"path": "empty.txt", "offset": off})).output,
                "(empty file)"
            );
        }

        // ENOENT sibling listing: sorted, capped at 20, never leaks outside root.
        std::fs::create_dir_all(root.join("many")).unwrap();
        for i in 0..25 {
            std::fs::write(root.join(format!("many/f{i:02}.txt")), "").unwrap();
        }
        let many = read_file(&root, &json!({"path": "many/nope.txt"}));
        assert!(
            !many.ok
                && many.output.contains("f19.txt, … (+5 more)")
                && !many.output.contains("f20.txt")
        );
        let ext = outside_dir();
        std::fs::write(ext.join("secret_sib.txt"), "x").unwrap();
        let abs_miss = read_file(
            &root,
            &json!({"path": ext.join("missing.txt").to_string_lossy()}),
        );
        assert!(!abs_miss.ok && !abs_miss.output.contains("secret_sib.txt"));

        // Image header sizing, 5 MiB / 8-image budget, and batch 768px downscale at >= 4 images.
        let gif = [&b"GIF89a"[..], &300u16.to_le_bytes(), &200u16.to_le_bytes()].concat();
        let jpeg = [
            &[
                0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xFF, 0xC0, 0, 17, 8,
            ][..],
            &768u16.to_be_bytes(),
            &1024u16.to_be_bytes(),
        ]
        .concat();
        let webp_x = [
            &b"RIFF\0\0\0\0WEBP"[..],
            b"VP8X",
            &[0; 4],
            &[0, 0, 0, 0, 0x7F, 0x07, 0, 0x37, 0x04, 0],
        ]
        .concat();
        assert_eq!(image_size(&png(640, 480, 0)), Some((640, 480)));
        assert_eq!(image_size(&gif), Some((300, 200)));
        assert_eq!(image_size(&jpeg), Some((1024, 768)));
        assert_eq!(image_size(&webp_x), Some((1920, 1080)));
        assert_eq!(image_size(&png(640, 480, 0)[..20]), None);
        assert_eq!(image_size(b"plain"), None);

        let on = OutputCaps {
            images: true,
            ..OutputCaps::default()
        };
        let small_png = encode_png_rgb(&synthetic_rgb(16, 12));
        let mut ten = Vec::new();
        for i in 1..=10 {
            let name = format!("f{i:02}.png");
            std::fs::write(root.join(&name), &small_png).unwrap();
            ten.push(json!({"path": name}));
        }
        let out10 = super::read_file(&root, &json!({"files": ten}), on, &CancelToken::default());
        assert_eq!(
            (
                out10.ok,
                out10.images.len(),
                out10
                    .output
                    .matches("[not shown: batch image limit]")
                    .count()
            ),
            (true, MAX_IMAGES, 2)
        );

        let big_jpg = encode_jpeg_rgb(&synthetic_rgb(1600, 1200), 80);
        for i in 1..=4 {
            std::fs::write(root.join(format!("b{i}.jpg")), &big_jpg).unwrap();
        }
        let out3 = super::read_file(
            &root,
            &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}]}),
            on,
            &CancelToken::default(),
        );
        assert!(out3
            .images
            .iter()
            .all(|i| (i.width, i.height) == (1024, 768)));
        let out4 = super::read_file(
            &root,
            &json!({"files": [{"path": "b1.jpg"}, {"path": "b2.jpg"}, {"path": "b3.jpg"}, {"path": "b4.jpg"}]}),
            on,
            &CancelToken::default(),
        );
        assert!(out4
            .images
            .iter()
            .all(|i| (i.width, i.height) == (768, 576)));

        let mib = 1024 * 1024;
        let mut big_gif = [&b"GIF89a"[..], &10u16.to_le_bytes(), &10u16.to_le_bytes()].concat();
        big_gif.resize(2 * mib, 7);
        for name in ["big1.gif", "big2.gif", "big3.gif"] {
            std::fs::write(root.join(name), &big_gif).unwrap();
        }
        let out_b = super::read_file(
            &root,
            &json!({"files": [{"path": "big1.gif"}, {"path": "big2.gif"}, {"path": "big3.gif"}]}),
            on,
            &CancelToken::default(),
        );
        assert_eq!(
            (
                out_b.images.len(),
                out_b
                    .output
                    .matches("[not shown: batch image limit]")
                    .count()
            ),
            (2, 1)
        );
        let _ = std::fs::remove_dir_all(ext);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn bash_deadlines_sleep_wake_hygiene_and_stream_rendering() {
        assert_eq!(bash_deadline(&json!({})).secs, BASH_DEFAULT_TIMEOUT_SECS);
        assert_eq!(bash_deadline(&json!({"timeout_secs": 0})).secs, 1);
        let past = bash_deadline(&json!({"timeout_secs": BASH_MAX_TIMEOUT_SECS + 300}));
        assert_eq!(
            (past.secs, past.requested),
            (BASH_MAX_TIMEOUT_SECS, Some(BASH_MAX_TIMEOUT_SECS + 300))
        );
        assert!(past
            .timed_out_heading()
            .contains("the most one call may run"));
        assert!(bash_deadline(&json!({"timeout_secs": 5}))
            .timed_out_heading()
            .contains("after 5s;"));

        let watch = |secs| {
            OutputCaps::from_settings(
                &crate::config::Settings {
                    stuck_command_secs: secs,
                    ..Default::default()
                },
                None,
            )
            .idle_watch
        };
        assert_eq!(
            watch(None),
            IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(DEFAULT_STUCK_IDLE_SECS))
        );
        assert_eq!(watch(Some(0)), IdleWatch::Off);
        assert_eq!(
            watch(Some(5)),
            IdleWatch::AfterIdle(Duration::from_secs(MIN_STUCK_SECS))
        );

        for safe in [
            "sleep 30",
            "sleep 60; tail -5 log",
            "cd /app && sleep 90; tail -5 log",
            "bash -c 'sleep 30; echo ok'",
        ] {
            assert!(can_wake_sleep(safe), "{safe}");
        }
        for bad in [
            "sleep 2 && pytest",
            "sleep 60 || echo fail",
            "set -e; sleep 60; tail log",
            "bash -ec 'sleep 30; echo ok'",
            "sleep 30 | cat",
            "if sleep 60; then echo ok; fi",
        ] {
            assert!(!can_wake_sleep(bad), "{bad}");
        }
        assert_eq!(
            sleep_wake_policy("cd /app && sleep 30"),
            SleepWake::TrailingSleep
        );
        assert_eq!(
            sleep_wake_policy("sleep 30; echo done"),
            SleepWake::KeepExit
        );

        // ANSI strip, repeated-line collapsing, CR progress stripping, UTF-8 cut safety.
        assert_eq!(
            strip_ansi("\x1b[31merr\x1b[0m \x1b]0;t\x07café"),
            "err café"
        );
        assert_eq!(collapse_repeated_lines("x\nx\nx\n"), "x\nx\nx\n");
        assert_eq!(
            collapse_repeated_lines("polling...\n".repeat(4).as_str()),
            "polling...\n[repeated 3 more times]\n"
        );
        assert_eq!(
            clean_output("\x1b[31mwarning line\x1b[0m\n".repeat(4).as_str()),
            "warning line\n[repeated 3 more times]\n"
        );
        assert_eq!((kept_head("ééééé", 5), kept_tail("ééééé", 5)), ("éé", "éé"));

        let raw = "DL 10%\rDL 100%\nwin\r\nwarm 10%\rwarm 99%\r";
        let cr_out = rendered_output(
            stream(raw.len() as u64, b"", raw.as_bytes()),
            stream(0, b"", b""),
            None,
            false,
        );
        assert_eq!(
            render_process_output(&cr_out, 4_000),
            ("DL 100%\nwin\r\nwarm 99%".into(), false)
        );

        let ov = rendered_output(stream(3, b"ab", b"abc"), stream(0, b"", b""), None, false);
        assert_eq!(render_process_output(&ov, 100).0, "abc");
        let both = rendered_output(
            stream(6, b"", b"stdout"),
            stream(6, b"", b"stderr"),
            None,
            false,
        );
        assert_eq!(
            render_process_output(&both, 100).0,
            "stdout\n[stderr]\nstderr"
        );

        #[cfg(target_os = "linux")]
        {
            let root = temp_project();
            let caps = OutputCaps {
                idle_watch: IdleWatch::AfterIdle(Duration::from_millis(600)),
                ..OutputCaps::default()
            };
            let stuck = bash_tool(
                &root.join("data"),
                &root,
                &json!({"command": "echo before; mkfifo never; cat never", "timeout_secs": 60}),
                caps,
                Arc::new(CancelToken::default()),
            )
            .await;
            assert!(
                !stuck.ok
                    && stuck.output.contains("looked stuck")
                    && stuck.output.contains("before"),
                "{}",
                stuck.output
            );
            let slept = bash_tool(
                &root.join("data"),
                &root,
                &json!({"command": "sleep 2; echo slept", "timeout_secs": 60}),
                caps,
                Arc::new(CancelToken::default()),
            )
            .await;
            assert!(slept.ok && slept.output.contains("slept"));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn apex_v8_oom_spam_loop_and_dead_sleep_regressions() {
        assert_eq!(parse_cgroup_memory_max_mib("4294967296\n"), Some(4096));
        assert_eq!(parse_cgroup_memory_max_mib("max\n"), None);
        assert!(oom_note_suffix_with_limit(Some(2), Some(4096))
            .contains("(cgroup memory.max: 4096 MiB)"));

        let exit0 = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .status()
            .unwrap();
        let exit137 = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 137"])
            .status()
            .unwrap();
        let dl = || BashDeadline {
            secs: 60,
            requested: None,
            explicit: false,
        };
        let empty = || stream(0, b"", b"");

        let mut silent_oom = rendered_output(
            stream(10, b"tail line\n", b"tail line\n"),
            empty(),
            None,
            false,
        );
        silent_oom.termination = Termination::Exited(exit0);
        silent_oom.oom_killed = true;
        let out = render_bash_result_with_oom(
            &silent_oom,
            dl(),
            8192,
            &AtomicBool::new(false),
            false,
            false,
            None,
            Some(1),
            Some(4096),
        );
        assert!(
            out.ok
                && !out.output.contains("[env: oom_killed]")
                && out.output.contains("killed 1 process(es)")
                && out.output.contains("4096 MiB")
        );

        let mut loud_oom =
            rendered_output(stream(7, b"Killed\n", b"Killed\n"), empty(), None, false);
        loud_oom.termination = Termination::Exited(exit137);
        loud_oom.oom_killed = true;
        let out2 = render_bash_result_with_oom(
            &loud_oom,
            dl(),
            8192,
            &AtomicBool::new(false),
            false,
            false,
            None,
            Some(1),
            Some(4096),
        );
        assert!(
            !out2.ok
                && out2.output.contains("[env: oom_killed]")
                && !out2.output.contains("since the last result")
        );

        let mut spam = rendered_output(
            stream(20, b"retrying connection\n", b"retrying connection\n"),
            empty(),
            None,
            false,
        );
        spam.termination = Termination::Stuck {
            idle: Duration::from_secs(17),
            running: Vec::new(),
            after_memory_kill: false,
        };
        spam.spam_loop = Some((5 * 1024 * 1024 + 512 * 1024, "retrying connection".into()));
        let rendered = render_bash_result(&spam, dl(), 8192, &AtomicBool::new(false), false);
        assert!(
            !rendered.ok
                && rendered
                    .output
                    .starts_with("[openmax: stopped after 17s: repetitive output loop (~5.5 MiB")
        );

        assert_eq!(
            command_starts_detached_setsid("setsid sh -c 'exit 1' </dev/null >/dev/null 2>&1 &"),
            (true, true)
        );
        assert_eq!(
            command_starts_detached_setsid("setsid --wait true"),
            (false, false)
        );
        assert_eq!(
            cap_bare_leading_sleep("sleep 270; tail -n 3 log").as_deref(),
            Some("sleep 2; tail -n 3 log")
        );
        assert_eq!(cap_bare_leading_sleep("sleep 30"), None);

        #[cfg(target_os = "linux")]
        {
            let root = temp_project();
            let data = root.join("data");
            let bg = SessionBackground::default();
            let cancel = Arc::new(CancelToken::default());
            let fast = execute_in_session(
                "bash",
                &json!({"command": "setsid sh -c 'exit 1' </dev/null >/dev/null 2>&1 & sleep 0.2"}),
                &data,
                &root,
                OutputCaps::default(),
                cancel.clone(),
                &bg,
            )
            .await;
            assert!(
                fast.ok && fast.output.contains(DETACHED_EXITED_EARLY_NOTE),
                "{}",
                fast.output
            );
            let t0 = std::time::Instant::now();
            let dead = execute_in_session(
                "bash",
                &json!({"command": "sleep 60; echo woke_after_cap"}),
                &data,
                &root,
                OutputCaps::default(),
                cancel.clone(),
                &bg,
            )
            .await;
            assert!(
                dead.ok
                    && t0.elapsed() < Duration::from_secs(10)
                    && dead.output.contains("woke_after_cap")
                    && dead.output.contains(STOPPED_DEAD_SLEEP_NOTE)
            );
            let fresh_bg = SessionBackground::default();
            let legit = execute_in_session(
                "bash",
                &json!({"command": "sleep 35", "timeout_secs": 1}),
                &data,
                &root,
                OutputCaps::default(),
                cancel.clone(),
                &fresh_bg,
            )
            .await;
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
        let same_alpha: String = (1..=140).map(|i| format!("alpha_{i:03}_row\n")).collect();
        let same_omega: String = (1..=140).map(|i| format!("omega_{i:03}_row\n")).collect();
        assert_eq!(same_alpha.len(), same_omega.len());
        std::fs::write(&same, &same_alpha).unwrap();
        let orig_mtime = std::fs::metadata(&same).unwrap().modified().unwrap();
        let same_args = json!({"path": "docs/same.txt"});
        let mut cache = ReadCache::new(&root);
        let mut r0 = read_file(&root, &same_args);
        cache.observe("read_file", &same_args, &mut r0, false);
        assert!(cache.lookup("read_file", &same_args).is_some());
        std::fs::write(&same, &same_omega).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&same)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        cache.observe(
            "bash",
            &json!({"command": "printf 'omega\\n' > docs/same.txt"}),
            &mut ToolOutcome::ok(String::new()),
            true,
        );
        assert!(cache.lookup("read_file", &same_args).is_none());

        let racy = root.join("docs/racy.txt");
        let racy_args = json!({"path": "docs/racy.txt"});
        let racy_v = |tag: &str| -> String {
            (1..=140).map(|i| format!("{tag}_{i:03}_row\n")).collect()
        };
        std::fs::write(&racy, racy_v("v1")).unwrap();
        let mut stale = read_file(&root, &racy_args);
        std::fs::write(&racy, racy_v("v2")).unwrap();
        cache.observe("read_file", &racy_args, &mut stale, false);
        assert!(cache.lookup("read_file", &racy_args).is_none());
        let mut fresh = read_file(&root, &racy_args);
        cache.observe("read_file", &racy_args, &mut fresh, false);
        let (canon, stamp, _) = cache.lookup_stamped("read_file", &racy_args).unwrap();
        assert!(file_matches_stamp(&canon, stamp));
        std::fs::write(&racy, racy_v("v3")).unwrap();
        assert!(!file_matches_stamp(&canon, stamp));

        // Reduced-cap batched read never poisons standalone ReadCache.
        let caps = OutputCaps {
            explicit_output_bytes: Some(24_000),
            ..OutputCaps::default()
        };
        let big_body: String = (1..=220)
            .map(|i| format!("plain data row {i:03}: {}\n", "x".repeat(32)))
            .collect();
        std::fs::write(root.join("big.txt"), &big_body).unwrap();
        for i in 1..=5 {
            std::fs::write(root.join(format!("f{i}.txt")), format!("small {i}\n")).unwrap();
        }
        let batch_args = json!({"files": [{"path": "big.txt"}, {"path": "f1.txt"}, {"path": "f2.txt"}, {"path": "f3.txt"}, {"path": "f4.txt"}, {"path": "f5.txt"}]});
        let mut bout = super::read_file(&root, &batch_args, caps, &cancel);
        assert!(bout.ok && bout.output.contains("… output limit reached at line "));
        cache.observe("read_file", &batch_args, &mut bout, false);
        assert!(cache
            .lookup("read_file", &json!({"path": "big.txt"}))
            .is_none());

        // Overlap collapsing, post-edit diff, clear().
        let lines_path = root.join("docs/lines.txt");
        let lines_text: String = (1..=360).map(|i| format!("line {i:03} body\n")).collect();
        std::fs::write(&lines_path, &lines_text).unwrap();
        let mut o1 = read_file(
            &root,
            &json!({"path": "docs/lines.txt", "offset": 1, "limit": 100}),
        );
        cache.observe(
            "read_file",
            &json!({"path": "docs/lines.txt", "offset": 1, "limit": 100}),
            &mut o1,
            false,
        );
        // CE-6c: edit unread line 101 directly adjacent to shown=[1..=100] must NOT mark L101/L102 as shown.
        let mut e1 = edit_file(
            &root,
            &json!({"path": "docs/lines.txt", "old_string": "line 101 body\n", "new_string": "LINE 101A\nLINE 101B\n"}),
        );
        assert!(e1.ok);
        cache.observe(
            "edit_file",
            &json!({"path": "docs/lines.txt"}),
            &mut e1,
            true,
        );
        let lcanon = lines_path.canonicalize().unwrap();
        assert_eq!(cache.entries[&lcanon].shown_line_intervals, vec![(1, 100)]);
        // Part B.5: sliding-window overlap collapses cleanly.
        let mut o2 = read_file(
            &root,
            &json!({"path": "docs/lines.txt", "offset": 101, "limit": 100}),
        );
        cache.observe(
            "read_file",
            &json!({"path": "docs/lines.txt", "offset": 101, "limit": 100}),
            &mut o2,
            false,
        );
        let mut o3 = read_file(
            &root,
            &json!({"path": "docs/lines.txt", "offset": 160, "limit": 201}),
        );
        cache.observe(
            "read_file",
            &json!({"path": "docs/lines.txt", "offset": 160, "limit": 201}),
            &mut o3,
            false,
        );
        assert!(
            o3.output
                .contains("[lines 160-197 unchanged since earlier read]")
                && o3.output.contains("198 ")
        );

        // CE-5: reached_eof from partial tail read never suppresses unranged outline.
        let mut ce5 = String::new();
        for i in 1..=185 {
            ce5.push_str(&format!(
                "// hdr {i:03} padding comment text for outline sizing\n"
            ));
        }
        ce5.push_str("pub fn mid_one() {}\n");
        for i in 187..=520 {
            ce5.push_str(&format!(
                "// body {i:03} padding comment text for outline sizing\n"
            ));
        }
        ce5.push_str("pub fn hidden_mid() {}\n");
        for i in 522..=540 {
            ce5.push_str(&format!(
                "// tail {i:03} padding comment text for outline sizing\n"
            ));
        }
        std::fs::write(root.join("src/ce5.rs"), &ce5).unwrap();
        for a in [
            json!({"path": "src/ce5.rs", "offset": 1, "limit": 180}),
            json!({"path": "src/ce5.rs", "offset": 525, "limit": 50}),
        ] {
            let mut o = read_file(&root, &a);
            cache.observe("read_file", &a, &mut o, false);
        }
        assert!(cache
            .lookup("read_file", &json!({"path": "src/ce5.rs"}))
            .is_none());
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
        let mut eout = execute_in_session(
            "edit_file",
            &eargs,
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(eout.ok && eout.read_snapshots.is_empty());
        cache.observe("edit_file", &eargs, &mut eout, true);
        assert!(cache
            .lookup("read_file", &json!({"path": "src/fmt.txt"}))
            .is_none());

        cache.clear();
        assert!(cache
            .lookup("read_file", &json!({"path": "src/ce5.rs"}))
            .is_none());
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
            fn range(&mut self, hi: usize) -> usize {
                (self.next() as usize) % hi.max(1)
            }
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
                if let Some(d) = self
                    .disk
                    .as_deref()
                    .filter(|_| self.ctx_sha.is_some() && !self.shown.is_empty())
                {
                    self.epoch_bases
                        .push((d.lines().map(str::to_string).collect(), self.shown.clone()));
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
            for i in 1..=185 {
                s.push_str(&format!("// big_{tag} hdr {i:03} padding text for size\n"));
            }
            s.push_str(&format!(
                "pub fn big_mid_{tag}() {{\n    let v = {tag};\n}}\n"
            ));
            for i in 189..=525 {
                s.push_str(&format!("// big_{tag} row {i:03} padding text for size\n"));
            }
            s.push_str(&format!("pub fn big_tail_{tag}() {{}}\n"));
            s
        }
        fn make_mid_rs(tag: usize, count: usize) -> String {
            let mut s = format!("pub fn mid_head_{tag}() {{}}\n");
            for i in 2..=count {
                s.push_str(&format!("let mid_{tag}_line_{i:03} = {i};\n"));
            }
            s
        }
        fn make_small_txt(tag: usize, count: usize) -> String {
            (1..=count)
                .map(|i| format!("small_{tag} item {i:03}\n"))
                .collect()
        }
        fn parse_collapsed_spans(output: &str) -> Vec<(usize, usize)> {
            let mut spans = Vec::new();
            for line in output.lines() {
                if let Some(rest) = line
                    .strip_prefix("[lines ")
                    .and_then(|r| r.strip_suffix(" unchanged since earlier read]"))
                {
                    if let Some((a, b)) = rest.split_once('-') {
                        if let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>()) {
                            spans.push((s, e));
                        }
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
                model.insert(
                    rel,
                    ShadowFile {
                        disk: Some(text),
                        ..Default::default()
                    },
                );
            }

            for step in 0..140 {
                let rel = files[rng.range(files.len())];
                let path = root.join(rel);
                let op = rng.range(100);

                // Ensure deleted files get recreated occasionally so ops stay rich.
                if model[rel].disk.is_none() && op < 45 {
                    seq += 1;
                    let text = if rel == "src/big.rs" {
                        make_big_rs(seq)
                    } else if rel == "src/mid.rs" {
                        make_mid_rs(seq, 140)
                    } else {
                        make_small_txt(seq, 20)
                    };
                    std::fs::write(&path, &text).unwrap();
                    let sf = model.get_mut(rel).unwrap();
                    sf.disk = Some(text);
                    sf.clear_epoch_coverage();
                }

                if op < 30 {
                    // 1. read(offset, limit)
                    let total_hint = model[rel]
                        .disk
                        .as_deref()
                        .map_or(20, |d| d.lines().count().max(1));
                    let offset = 1 + rng.range(total_hint + 15);
                    let limit = [20, 65, 120, 220, 500][rng.range(5)];
                    let args = json!({"path": rel, "offset": offset, "limit": limit});
                    let lookup = cache.lookup("read_file", &args);
                    let sf = model.get_mut(rel).unwrap();
                    if let Some(hit) = lookup {
                        assert!(
                            hit.ok && hit.output.starts_with(UNCHANGED_READ_PREFIX),
                            "seed={seed} step={step}"
                        );
                        let disk = sf
                            .disk
                            .as_deref()
                            .expect("lookup must never hit deleted file");
                        assert_eq!(
                            sf.ctx_sha,
                            Some(sha256_bytes(disk.as_bytes())),
                            "stale lookup hit! seed={seed} step={step} {rel}"
                        );
                        let total = disk.lines().count();
                        if total > 0 && offset <= total {
                            let req_end = offset.saturating_add(limit).saturating_sub(1).min(total);
                            let all_shown = (offset..=req_end).all(|l| sf.shown.contains(&l));
                            let byte_cap_ok = sf
                                .byte_capped_starts
                                .iter()
                                .any(|&(s, e, cap)| s == offset && (limit >= cap || req_end >= e));
                            assert!(all_shown || byte_cap_ok, "lookup hit without full coverage: seed={seed} step={step} {rel} {offset}..={req_end}");
                        } else if total > 0 {
                            assert!(sf.reached_eof, "past-EOF lookup hit without reached_eof: seed={seed} step={step} {rel}");
                        }
                    } else {
                        let mut out = read_file(&root, &args);
                        let raw_snap = out.read_snapshots.first().cloned();
                        cache.observe("read_file", &args, &mut out, false);
                        if out.ok {
                            let disk = sf
                                .disk
                                .as_deref()
                                .expect("read_file succeeded on deleted file");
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
                                for &(s, e) in &snap.shown_spans {
                                    for ln in s..=e {
                                        sf.shown.insert(ln);
                                    }
                                }
                                if snap.reached_eof
                                    || (snap.total_lines > 0
                                        && (1..=snap.total_lines).all(|l| sf.shown.contains(&l))
                                        && !snap.byte_capped)
                                {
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
                        let disk = sf
                            .disk
                            .as_deref()
                            .expect("unranged lookup hit deleted file");
                        assert_eq!(
                            sf.ctx_sha,
                            Some(sha256_bytes(disk.as_bytes())),
                            "stale unranged lookup: seed={seed} step={step} {rel}"
                        );
                        let lines: Vec<&str> = disk.lines().collect();
                        let total = lines.len();
                        let outline_eligible = total
                            > DEFAULT_READ_LINES.min(UNRANGED_OUTLINE_LINES)
                            && disk.len() > MAX_READ_BYTES.min(UNRANGED_OUTLINE_BYTES)
                            && scan_structural_symbols(&lines)
                                .iter()
                                .any(|s| s.start > OUTLINE_HEAD_LINES);
                        if outline_eligible {
                            assert!(
                                sf.outline_shown || (1..=total).all(|l| sf.shown.contains(&l)),
                                "CE-5 VIOLATION: unranged lookup suppressed outline without full coverage! seed={seed} step={step} {rel}"
                            );
                        } else if total > 0 {
                            let need_end = total.min(DEFAULT_READ_LINES);
                            let all_shown = (1..=need_end).all(|l| sf.shown.contains(&l));
                            let byte_cap_ok = sf.byte_capped_starts.iter().any(|&(s, e, cap)| {
                                s == 1 && (DEFAULT_READ_LINES >= cap || need_end >= e)
                            });
                            assert!(all_shown || byte_cap_ok, "unranged lookup hit without 1..={need_end}: seed={seed} step={step} {rel}");
                        }
                    } else {
                        let mut out = read_file(&root, &args);
                        let raw_snap = out.read_snapshots.first().cloned();
                        let raw_outlined = raw_snap.as_ref().is_some_and(|s| s.outlined_unranged);
                        cache.observe("read_file", &args, &mut out, false);
                        if out.ok {
                            let disk = sf
                                .disk
                                .as_deref()
                                .expect("unranged read succeeded on deleted file");
                            let disk_sha = sha256_bytes(disk.as_bytes());
                            let total = disk.lines().count();
                            if raw_outlined
                                && !sf.outline_shown
                                && !(1..=total).all(|l| sf.shown.contains(&l))
                            {
                                assert!(
                                    !out.output.starts_with(UNCHANGED_READ_PREFIX),
                                    "CE-5 VIOLATION in observe: seed={seed} step={step} {rel}"
                                );
                            }
                            if sf.ctx_sha != Some(disk_sha) {
                                sf.archive_base();
                                sf.clear_epoch_coverage();
                                sf.ctx_sha = Some(disk_sha);
                            }
                            if let Some(snap) = raw_snap {
                                for &(s, e) in &snap.shown_spans {
                                    for ln in s..=e {
                                        sf.shown.insert(ln);
                                    }
                                }
                                if snap.outlined_full {
                                    sf.outline_shown = true;
                                }
                                if snap.reached_eof
                                    || (snap.total_lines > 0
                                        && (1..=snap.total_lines).all(|l| sf.shown.contains(&l))
                                        && !snap.byte_capped)
                                {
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
                    let Some(old_disk) = model[rel].disk.clone() else {
                        continue;
                    };
                    let old_lines: Vec<String> = old_disk.lines().map(str::to_string).collect();
                    if old_lines.is_empty() {
                        continue;
                    }
                    seq += 1;
                    // Bias target toward unread boundary adjacent to shown lines to stress CE-6c.
                    let pick_idx = if let Some(&max_s) = model[rel]
                        .shown
                        .iter()
                        .next_back()
                        .filter(|&&m| m < old_lines.len() && rng.range(2) == 0)
                    {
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
                        execute_in_session(
                            "edit_file",
                            &args,
                            &data,
                            &root,
                            OutputCaps::default(),
                            cancel.clone(),
                            &bg,
                        )
                        .await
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
                            let new_lines: Vec<String> =
                                new_disk.lines().map(str::to_string).collect();
                            let old_sha = sha256_bytes(old_disk.as_bytes());
                            let new_sha = sha256_bytes(new_disk.as_bytes());
                            if sf.ctx_sha == Some(old_sha) {
                                sf.archive_base();
                                // Exact ground-truth shifted shown lines: never mark unread adjacent lines as shown!
                                let mut next_shown = BTreeSet::new();
                                let old_refs: Vec<&str> =
                                    old_lines.iter().map(String::as_str).collect();
                                let new_refs: Vec<&str> =
                                    new_lines.iter().map(String::as_str).collect();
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
                                            or.start > 0
                                                && sf.shown.contains(&or.start)
                                                && sf.shown.contains(&(or.start + 1))
                                        } else {
                                            (or.start + 1..=or.end).any(|l| sf.shown.contains(&l))
                                        };
                                        if inside {
                                            for ln in (nr.start + 1)..=nr.end {
                                                next_shown.insert(ln);
                                            }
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
                                sf.reached_eof = sf.reached_eof
                                    && !new_lines.is_empty()
                                    && sf.shown.contains(&new_lines.len());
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
                        args["verify"] =
                            json!(format!("printf '// write_verify_{seq}\\n' >> {rel}"));
                    }
                    let mut out = if verify_mutates {
                        execute_in_session(
                            "write_file",
                            &args,
                            &data,
                            &root,
                            OutputCaps::default(),
                            cancel.clone(),
                            &bg,
                        )
                        .await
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
                    cache.observe(
                        "bash",
                        &json!({"command": format!("true > {rel}")}),
                        &mut bash_ok,
                        true,
                    );
                    let sf = model.get_mut(rel).unwrap();
                    sf.archive_base();
                    sf.disk = Some(new_disk);
                    sf.clear_epoch_coverage();
                } else if op < 95 {
                    // 6. bash_delete
                    if model[rel].disk.is_some() {
                        let _ = std::fs::remove_file(&path);
                        let mut bash_ok = ToolOutcome::ok(String::new());
                        cache.observe(
                            "bash",
                            &json!({"command": format!("rm -f {rel}")}),
                            &mut bash_ok,
                            true,
                        );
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
                    let line = summary.lines().find(|l| {
                        l.starts_with(&prefix)
                            && l[prefix.len()..]
                                .starts_with([' ', '(', ':', '\n'])
                                .then_some(())
                                .is_some()
                            || l == &prefix
                    });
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
        // 1500 * 30 B = 45,000 B (> 36 KiB large-window ok cap); 900 * 30 B = 27,000 B (inline on large-window 36 KiB); 300 * 30 B = 9,000 B (> 8 KiB default).
        let big: String = (1..=1500)
            .map(|i| format!("line_{i:04}_payload_for_testing\n"))
            .collect();
        let med27: String = (1..=900)
            .map(|i| format!("line_{i:04}_payload_for_testing\n"))
            .collect();
        let med: String = (1..=300)
            .map(|i| format!("line_{i:04}_payload_for_testing\n"))
            .collect();
        std::fs::write(root.join("big.txt"), &big).unwrap();
        std::fs::write(root.join("med27.txt"), &med27).unwrap();
        std::fs::write(root.join("med.txt"), &med).unwrap();
        let caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let small_caps = OutputCaps::default();
        let bg = SessionBackground::default();
        // Passing 45 KiB file dump on large_window spills & keeps ~36 KiB inline preview (not crushed to 10 KiB), saves exact log, and appends read_file tip.
        let ok = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && /bin/cat big.txt"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            ok.ok
                && ok.process_truncated
                && ok.output.len() > 30_000
                && ok.output.len() <= LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES + 1_024,
            "got len={}",
            ok.output.len()
        );
        let log_path = ok
            .output
            .split("bounded output log saved to ")
            .nth(1)
            .and_then(|r| r.split(';').next())
            .unwrap();
        assert!(std::fs::read_to_string(log_path).unwrap() == big);
        assert!(ok.output.contains("use read_file(files=[{path,ranges}])"));
        // 27 KiB, 9 KiB and 4 KiB stay inline on large_window (36 KiB exit-0 cap); 9 KiB spills on default window (6 KiB cap).
        let small4: String = (1..=120)
            .map(|i| format!("line_{i:04}_payload_for_testing\n"))
            .collect();
        std::fs::write(root.join("small4.txt"), &small4).unwrap();
        let before_logs = std::fs::read_dir(data.join("cmd-logs")).unwrap().count();
        let sm4_lw = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && /bin/cat small4.txt"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(sm4_lw.ok && !sm4_lw.process_truncated && sm4_lw.output.len() >= 3_600);
        assert_eq!(
            std::fs::read_dir(data.join("cmd-logs")).unwrap().count(),
            before_logs
        );
        let med27_lw = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && /bin/cat med27.txt"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            med27_lw.ok && !med27_lw.process_truncated && med27_lw.output.len() >= 27_000,
            "med27_lw len={} trunc={}",
            med27_lw.output.len(),
            med27_lw.process_truncated
        );
        let med_lw = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && /bin/cat med.txt"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            med_lw.ok && !med_lw.process_truncated && med_lw.output.len() >= 9_000,
            "med_lw len={}",
            med_lw.output.len()
        );
        let med_def = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && /bin/cat med.txt"}),
            small_caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            med_def.ok && med_def.process_truncated && med_def.output.len() < 6_500,
            "med_def len={}",
            med_def.output.len()
        );
        // Failing 9 KiB command on large_window keeps full output untruncated.
        let fail = run_bash(
            &data,
            &root,
            &json!({"command": "cat med.txt; exit 1"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            !fail.ok && !fail.process_truncated && fail.output.len() >= 9_000,
            "fail len={}",
            fail.output.len()
        );
        // is_bash_file_dump rejects writes/in-place edits and accepts prefixed read-only dumps.
        assert!(is_bash_file_dump(
            "cd /app && env LANG=C sed -n '1,200p' a.rs"
        ));
        assert!(!is_bash_file_dump(
            "cat <<'EOF' > run.py\nprint(1)\nEOF\npython3 run.py"
        ));
        assert!(!is_bash_file_dump("sed -i 's/a/b/' a.py && pytest -v"));
        // Non-sleep command clears stale detached_exited so a later sleep is not truncated.
        bg.detached_exited.store(true, Relaxed);
        let _ = run_bash(
            &data,
            &root,
            &json!({"command": "echo move on"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(!bg.detached_exited.load(Relaxed));
        // write_ok_spill_log prunes expired cmd-ok-*.log entries via prune_spill_dir_sync (combined stdout+stderr > 32 KiB cap).
        let expired = data.join("cmd-logs").join("cmd-ok-expired.log");
        std::fs::write(&expired, "old").unwrap();
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&expired)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let _ = run_bash(
            &data,
            &root,
            &json!({"command": "cd . && head -n 750 big.txt && head -n 750 big.txt >&2"}),
            caps,
            Arc::new(CancelToken::default()),
            &bg,
        )
        .await;
        assert!(
            !expired.exists(),
            "expired cmd-ok log must be pruned on write_ok_spill_log"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v10_aci_large_window_edit_shims_limit_zero_and_scratch_search() {
        let root = temp_project();
        // 1. Large-window 1-turn read fidelity (900L/36KiB full in large_window (1500L/48KiB), outline in small; 1620L/60KiB outlines in both with 500L head in large_window).
        let mk_mod = |funcs: usize| {
            (1..=funcs)
                .map(|i| {
                    let body: String = (1..=28)
                        .map(|j| format!("    let value_slot_{j:02} = {i} + {j} + 1000;\n"))
                        .collect();
                    format!("pub fn fn_{i:03}() -> usize {{\n{body}    {i}\n}}\n")
                })
                .collect::<String>()
        };
        let f900 = mk_mod(30); // 900 lines, ~36 KiB, 30 symbols
        let f1620 = mk_mod(54); // 1620 lines, ~60 KiB, 54 symbols
        std::fs::write(root.join("med.rs"), &f900).unwrap();
        std::fs::write(root.join("big.rs"), &f1620).unwrap();
        let small_caps = OutputCaps::default();
        let large_caps =
            OutputCaps::from_settings(&crate::config::Settings::default(), Some(256_000));
        assert!(large_caps.large_window && !small_caps.large_window);
        let cancel = CancelToken::default();
        let r_small = super::read_file(&root, &json!({"path": "med.rs"}), small_caps, &cancel);
        assert!(
            r_small.ok && r_small.output.contains("--- outline (lines 251-"),
            "small should outline at 250L: {}",
            &r_small.output[..200.min(r_small.output.len())]
        );
        let mut lcache = ReadCache::with_caps(&root, large_caps);
        let med_args = json!({"path": "med.rs"});
        let mut r_large = super::read_file(&root, &med_args, large_caps, &cancel);
        assert!(
            r_large.ok
                && !r_large.output.contains("--- outline (lines ")
                && r_large.output.contains("pub fn fn_030()"),
            "large should return 900L/36KiB complete without outline"
        );
        lcache.observe("read_file", &med_args, &mut r_large, false);
        let r_large_dup = lcache.lookup("read_file", &med_args).unwrap();
        assert!(r_large_dup.ok && r_large_dup.output.contains("[unchanged: med.rs"));
        let r_1620 = super::read_file(&root, &json!({"path": "big.rs"}), large_caps, &cancel);
        assert!(
            r_1620.ok
                && r_1620.output.contains("--- outline (lines 501-")
                && r_1620.output.contains("pub fn fn_054()"),
            "large_window outlines 1620L/60KiB with 500L head"
        );
        let r_1620_win = super::read_file(
            &root,
            &json!({"path": "big.rs", "offset": 1, "limit": 1500}),
            large_caps,
            &cancel,
        );
        assert!(
            r_1620_win.ok
                && !r_1620_win.output.contains("--- outline (lines ")
                && r_1620_win.output.contains("pub fn fn_046()"),
            "explicit window returns verbatim lines without auto-outline"
        );

        // 2. Exposed schema parameters & tight schema budget.
        let schemas = tool_schemas();
        let serialized = serde_json::to_string(schemas).unwrap();
        assert!(
            serialized.len() <= 3_600,
            "tool_schemas exceeded 3600B: {}",
            serialized.len()
        );
        let by_name = |n: &str| {
            schemas
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == n)
                .unwrap()["function"]["parameters"]
                .clone()
        };
        assert!(by_name("write_file")["properties"]["verify"].is_object());
        assert!(by_name("write_file")["properties"]["timeout_secs"].is_object());
        assert!(by_name("read_file")["properties"]["last_lines"].is_object());
        assert!(by_name("edit_file")["properties"]["replace_all"].is_object());
        assert!(
            by_name("edit_file")["properties"]["edits"]["items"]["properties"]["replace_all"]
                .is_object()
        );
        assert!(by_name("edit_file")["properties"]["timeout_secs"].is_object());
        assert!(by_name("glob")["properties"]["path"].is_object());
        assert!(by_name("grep")["properties"]["files_only"].is_object());
        assert!(by_name("grep")["properties"]["ignore_case"].is_object());
        assert!(by_name("grep")["properties"]["fixed"].is_object());
        assert!(by_name("edit_file")["properties"]["line"].is_object());
        assert!(by_name("bash")["properties"]["commands"].is_object());
        assert_eq!(by_name("py")["required"], json!(["code"]));

        // 3. All 4 forgiving edit_file.files[] parser shims.
        std::fs::write(root.join("s1.rs"), "alpha beta\n").unwrap();
        // (a) Dummy empty files entry ignored when top-level path + old_string/new_string present.
        let e1 = edit_file(
            &root,
            &json!({"path": "s1.rs", "old_string": "alpha", "new_string": "ALPHA", "files": [{"path": "", "edits": []}]}),
        );
        assert!(
            e1.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "ALPHA beta\n",
            "{}",
            e1.output
        );
        // (b) Empty "content": "" inside files[] ignored when edits/old_string present, while content:"" alone still writes empty & non-empty content+edits errors.
        let e2 = edit_file(
            &root,
            &json!({"files": [{"path": "s1.rs", "content": "", "edits": [{"old_string": "beta", "new_string": "BETA"}]}]}),
        );
        assert!(
            e2.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "ALPHA BETA\n",
            "{}",
            e2.output
        );
        let e2_err = edit_file(
            &root,
            &json!({"files": [{"path": "s1.rs", "content": "x", "edits": [{"old_string": "ALPHA", "new_string": "a"}]}]}),
        );
        assert!(!e2_err.ok && e2_err.output.contains("cannot combine content"));
        std::fs::write(root.join("empty_me.txt"), "nonempty").unwrap();
        let e2_empty = edit_file(
            &root,
            &json!({"files": [{"path": "empty_me.txt", "content": ""}]}),
        );
        assert!(
            e2_empty.ok
                && std::fs::read_to_string(root.join("empty_me.txt"))
                    .unwrap()
                    .is_empty()
        );
        // (c) 1-entry files:[{path}] hoists top-level old_string/new_string.
        let e3 = edit_file(
            &root,
            &json!({"old_string": "ALPHA", "new_string": "GAMMA", "files": [{"path": "s1.rs"}]}),
        );
        assert!(
            e3.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "GAMMA BETA\n",
            "{}",
            e3.output
        );
        // (d) Identical top-level + files[0] deduplicated (applied once, not failing on 2nd apply!).
        let e4 = edit_file(
            &root,
            &json!({"path": "s1.rs", "old_string": "GAMMA", "new_string": "DELTA", "files": [{"path": "s1.rs", "old_string": "GAMMA", "new_string": "DELTA"}]}),
        );
        assert!(
            e4.ok && std::fs::read_to_string(root.join("s1.rs")).unwrap() == "DELTA BETA\n",
            "{}",
            e4.output
        );

        // 4. read_file(limit=0) returns default lines instead of 0 lines (direct & through ReadCache).
        std::fs::write(root.join("ten.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let mut r0c = ReadCache::new(&root);
        let r0_args = json!({"path": "ten.txt", "offset": 1, "limit": 0});
        let mut r0 = super::read_file(&root, &r0_args, small_caps, &cancel);
        assert!(
            r0.ok && r0.output.contains("1 l1") && r0.output.contains("5 l5"),
            "{}",
            r0.output
        );
        r0c.observe("read_file", &r0_args, &mut r0, false);
        let r0_dup = r0c.lookup("read_file", &r0_args).unwrap();
        assert!(
            r0_dup.ok && r0_dup.output.contains("[unchanged: ten.txt"),
            "{}",
            r0_dup.output
        );

        // 5. /tmp/openmax-scratch works in list_dir, glob, grep while /tmp, /etc, and escaping symlinks stay blocked!
        let scratch_base = std::env::temp_dir().join("openmax-scratch");
        let sub = scratch_base.join(format!("v10-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("probe.py"), "MAGIC_SCRATCH_NEEDLE = 42\n").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hosts", sub.join("escape.txt"));
        let l_root = list_dir(&root, &json!({"path": scratch_base.display().to_string()}));
        assert!(
            l_root.ok
                && l_root
                    .output
                    .contains(sub.file_name().unwrap().to_str().unwrap()),
            "{}",
            l_root.output
        );
        let l_sub = list_dir(&root, &json!({"path": sub.display().to_string()}));
        assert!(
            l_sub.ok && l_sub.output.contains("probe.py"),
            "{}",
            l_sub.output
        );
        let g_sub = glob_tool(
            &root,
            &json!({"path": sub.display().to_string(), "pattern": "**/*.py"}),
        );
        assert!(
            g_sub.ok && g_sub.output.contains("probe.py"),
            "{}",
            g_sub.output
        );
        let gr_sub = grep_tool(
            &root,
            &json!({"path": sub.display().to_string(), "pattern": "MAGIC_SCRATCH_NEEDLE"}),
        );
        assert!(
            gr_sub.ok && gr_sub.output.contains("MAGIC_SCRATCH_NEEDLE"),
            "{}",
            gr_sub.output
        );
        // Symlink escaping /tmp/openmax-scratch must NOT be matched by glob/grep.
        let gr_esc = grep_tool(
            &root,
            &json!({"path": sub.display().to_string(), "pattern": "localhost"}),
        );
        assert!(
            gr_esc.ok && !gr_esc.output.contains("escape.txt"),
            "{}",
            gr_esc.output
        );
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
        assert_eq!(
            try_promote_pure_read_bash("cat src/a.rs"),
            Some(json!({"path": "src/a.rs"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("nl src/a.rs"),
            Some(json!({"path": "src/a.rs"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("nl -ba src/a.rs"),
            Some(json!({"path": "src/a.rs"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("nl -b a src/a.rs"),
            Some(json!({"path": "src/a.rs"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("head src/a.rs"),
            Some(json!({"path": "src/a.rs", "offset": 1, "limit": 10}))
        );
        assert_eq!(
            try_promote_pure_read_bash("head -n 25 src/a.rs"),
            Some(json!({"path": "src/a.rs", "offset": 1, "limit": 25}))
        );
        assert_eq!(
            try_promote_pure_read_bash("head -25 src/a.rs"),
            Some(json!({"path": "src/a.rs", "offset": 1, "limit": 25}))
        );
        assert_eq!(
            try_promote_pure_read_bash("tail src/a.rs"),
            Some(json!({"path": "src/a.rs", "last_lines": 10}))
        );
        assert_eq!(
            try_promote_pure_read_bash("tail -n 30 src/a.rs"),
            Some(json!({"path": "src/a.rs", "last_lines": 30}))
        );
        assert_eq!(
            try_promote_pure_read_bash("tail -30 src/a.rs"),
            Some(json!({"path": "src/a.rs", "last_lines": 30}))
        );
        assert_eq!(
            try_promote_pure_read_bash("sed -n '10,40p' src/a.rs"),
            Some(json!({"path": "src/a.rs", "offset": 10, "limit": 31}))
        );
        assert_eq!(
            try_promote_pure_read_bash("sed -n '12p' src/a.rs"),
            Some(json!({"path": "src/a.rs", "offset": 12, "limit": 1}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cat 'dir/my file.txt'"),
            Some(json!({"path": "dir/my file.txt"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cat a b"),
            Some(json!({"files": [{"path": "a"}, {"path": "b"}]}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cd src && cat a.rs deep/b.rs"),
            Some(json!({"files": [{"path": "src/a.rs"}, {"path": "src/deep/b.rs"}]}))
        );
        for bad in [
            "",
            "cat a | grep x",
            "cat a; id",
            "cat a && id",
            "cat a || id",
            "cat a > out",
            "cat < a",
            "cat *.rs",
            "cat a?.rs",
            "cat [a].rs",
            "cat $HOME/a",
            "cat $(id)",
            "cat `id`",
            "cat a\nid",
            "cat -n a b",
            "cat -",
            "head -c 10 a",
            "head -n 0 a",
            "tail -f a",
            "tail -n +5 a",
            "sed -n '1w out' a",
            "sed -n '40,10p' a",
            "sed -i 's/a/b/' a",
            "cat ~/a",
        ] {
            assert_eq!(
                try_promote_pure_read_bash(bad),
                None,
                "must not promote: {bad}"
            );
        }
        // Outside-root, symlink escape, binary NUL, PNG image, dir, missing file must NOT promote.
        std::fs::write(root.join("bin.dat"), b"abc\0def").unwrap();
        std::fs::write(root.join("img.png"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hosts", root.join("esc.txt"));
        for no_p in [
            "cat /etc/hosts",
            "cat ../outside",
            "cat esc.txt",
            "cat bin.dat",
            "cat img.png",
            "cat src",
            "cat missing.txt",
        ] {
            assert_eq!(
                promoted_read_args(&root, no_p),
                None,
                "must not resolve-promote: {no_p}"
            );
        }
        // Out-of-range sed must fall back to shell (empty output), never read_file EOF tail fallback!
        std::fs::write(root.join("short3.txt"), "a\nb\nc\n").unwrap();
        assert!(promoted_read_args(&root, "sed -n '3p' short3.txt").is_some());
        assert_eq!(promoted_read_args(&root, "sed -n '10p' short3.txt"), None);
        let sed_oob = bash_tool(
            &data,
            &root,
            &json!({"command": "sed -n '10p' short3.txt"}),
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        assert!(
            sed_oob.ok && sed_oob.output.trim() == "(no output)",
            "out-of-range sed must stay empty: {}",
            sed_oob.output
        );
        // End-to-end promotion inside run_bash + ReadCache dedup + post-edit diff collapse!
        let big_body: String = (1..=220)
            .map(|i| format!("line_{i:03} = value_{i:03} // padding text for 10kb file\n"))
            .collect();
        assert!(big_body.len() > 10_000);
        std::fs::write(root.join("big.txt"), &big_body).unwrap();
        let mut rcache = ReadCache::new(&root);
        let cat_args = json!({"command": "cat big.txt"});
        let mut out1 = bash_tool(
            &data,
            &root,
            &cat_args,
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        assert!(
            out1.ok
                && !out1.process_truncated
                && out1.output.contains("1 line_001")
                && out1.output.contains("220 line_220"),
            "{}",
            out1.output
        );
        assert_eq!(out1.read_snapshots.len(), 1);
        rcache.observe("bash", &cat_args, &mut out1, true);
        let hit_bash = rcache
            .lookup("bash", &cat_args)
            .expect("promoted bash repeat hits ReadCache");
        assert!(
            hit_bash.ok && hit_bash.output.contains("[unchanged: big.txt"),
            "{}",
            hit_bash.output
        );
        let hit_rf = rcache
            .lookup("read_file", &json!({"path": "big.txt"}))
            .expect("read_file shares ReadCache with promoted bash");
        assert!(
            hit_rf.ok && hit_rf.output.contains("[unchanged: big.txt"),
            "{}",
            hit_rf.output
        );
        // Edit 1 line via edit_file -> post-edit read NEVER stubs (returns verbatim edited content), and subsequent duplicate read hits ReadCache!
        let mut ed = edit_file(
            &root,
            &json!({"path": "big.txt", "old_string": "line_110 = value_110", "new_string": "line_110 = CHANGED_110"}),
        );
        assert!(ed.ok, "{}", ed.output);
        rcache.observe("edit_file", &json!({"path": "big.txt"}), &mut ed, true);
        assert!(
            rcache.lookup("bash", &cat_args).is_none(),
            "post-edit lookup must never stub"
        );
        let mut out2 = bash_tool(
            &data,
            &root,
            &cat_args,
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        rcache.observe("bash", &cat_args, &mut out2, true);
        assert!(
            out2.ok
                && !out2.output.starts_with(UNCHANGED_READ_PREFIX)
                && out2.output.contains("line_110 = CHANGED_110"),
            "{}",
            out2.output
        );
        let hit_after_reread = rcache
            .lookup("bash", &cat_args)
            .expect("second read after post-edit read hits ReadCache");
        assert!(
            hit_after_reread.ok && hit_after_reread.output.contains("[unchanged: big.txt"),
            "{}",
            hit_after_reread.output
        );
        // External 1-line change on disk -> promoted bash re-read collapses unchanged spans!
        let ext_body = big_body.replace("line_110 = value_110", "line_110 = EXTERNAL_110");
        std::fs::write(root.join("big.txt"), &ext_body).unwrap();
        let mut out3 = bash_tool(
            &data,
            &root,
            &cat_args,
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        rcache.observe("bash", &cat_args, &mut out3, true);
        assert!(
            out3.ok && out3.output.contains("EXTERNAL_110") && out3.output.contains("unchanged"),
            "{}",
            out3.output
        );

        // 2. batch::is_safe_parallel_ro_bash: strict allowlist positive + negative cases.
        for ok_cmd in [
            "ls -la",
            "stat src/a.rs",
            "cat src/a.rs",
            "head -n 20 src/a.rs",
            "tail -n 20 src/a.rs",
            "wc -l src/a.rs",
            "pwd",
            "file src/a.rs",
            "which sh",
            "find src -type f",
            "rg alpha src",
            "grep -rn alpha src",
            "git diff HEAD",
            "git log -n 5",
            "git show HEAD",
            "git rev-parse HEAD",
            "git branch --list",
            "git branch --list -a",
            "ls src && wc -l src/a.rs | head -n 5",
        ] {
            assert!(
                crate::batch::is_safe_parallel_ro_bash(ok_cmd),
                "should be parallel-safe RO: {ok_cmd}"
            );
        }
        for unsafe_cmd in [
            "",
            "sed -n 1w out.txt src/a.rs",
            "sed -i s/a/b/ src/a.rs",
            "git -c core.pager=sh log",
            "git diff --ext-diff",
            "git diff --textconv",
            "git diff --output=x",
            "git diff -o x",
            "git branch new_br",
            "git branch -D old_br",
            "find . -exec rm {} +",
            "find . -delete",
            "find . -ok rm {} ;",
            "find . -fprint x",
            "rg --pre sh foo",
            "rg --pre=sh foo",
            "tail -f src/a.rs",
            "tail -F src/a.rs",
            "tail --follow src/a.rs",
            "cat \"$HOME\"",
            "echo hi > out",
            "cat < src/a.rs",
            "ls $(id)",
            "ls `id`",
            "cat <(ls)",
            "ls &",
            "ls || pwd",
            "ls\npwd",
            "cat src/a.rs | tee out",
            "rm src/a.rs",
        ] {
            assert!(
                !crate::batch::is_safe_parallel_ro_bash(unsafe_cmd),
                "must NOT be parallel-safe RO: {unsafe_cmd}"
            );
        }

        // 3. read_file.last_lines (normal, > total, empty, streaming > MAX_FILE_BYTES, ReadCache).
        let hundred: String = (1..=100).map(|i| format!("row_{i:03}\n")).collect();
        std::fs::write(root.join("hundred.txt"), &hundred).unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        let tl = read_file(&root, &json!({"path": "hundred.txt", "last_lines": 10}));
        assert!(
            tl.ok
                && tl.output.contains("91 row_091")
                && tl.output.contains("100 row_100")
                && !tl.output.contains("90 row_090")
                && !tl.output.contains("[EOF clamp:"),
            "{}",
            tl.output
        );
        let tl_all = read_file(&root, &json!({"path": "hundred.txt", "last_lines": 500}));
        assert!(
            tl_all.ok
                && tl_all.output.contains("1 row_001")
                && tl_all.output.contains("100 row_100"),
            "{}",
            tl_all.output
        );
        assert_eq!(
            read_file(&root, &json!({"path": "empty.txt", "last_lines": 10})).output,
            "(empty file)"
        );
        let mut lrc = ReadCache::new(&root);
        let mut half = read_file(
            &root,
            &json!({"path": "hundred.txt", "offset": 1, "limit": 50}),
        );
        lrc.observe(
            "read_file",
            &json!({"path": "hundred.txt", "offset": 1, "limit": 50}),
            &mut half,
            false,
        );
        assert!(
            lrc.lookup(
                "read_file",
                &json!({"path": "hundred.txt", "last_lines": 90})
            )
            .is_none(),
            "unread EOF must not hit cache"
        );
        let mut full = read_file(&root, &json!({"path": "hundred.txt"}));
        lrc.observe(
            "read_file",
            &json!({"path": "hundred.txt"}),
            &mut full,
            false,
        );
        assert!(lrc
            .lookup(
                "read_file",
                &json!({"path": "hundred.txt", "last_lines": 90})
            )
            .is_some());
        assert!(
            lrc.lookup(
                "read_file",
                &json!({"path": "hundred.txt", "last_lines": 80})
            )
            .is_none(),
            "narrow <=80L & <=4KiB last_lines bypasses cache"
        );
        assert!(
            lrc.lookup(
                "read_file",
                &json!({"path": "hundred.txt", "last_lines": 10})
            )
            .is_none(),
            "narrow last_lines bypasses cache"
        );
        let mut big_buf = String::with_capacity(1_600_000);
        for i in 0..16_000 {
            big_buf.push_str(&format!("pad_{i:05}_{}\n", "z".repeat(86)));
        }
        big_buf.push_str("TAIL_ONE\nTAIL_TWO\n");
        std::fs::write(root.join("huge.txt"), &big_buf).unwrap();
        let tl_huge = read_file(&root, &json!({"path": "huge.txt", "last_lines": 2}));
        assert!(
            tl_huge.ok
                && tl_huge.output.contains("TAIL_ONE")
                && tl_huge.output.contains("TAIL_TWO")
                && !tl_huge.output.contains("[EOF clamp:"),
            "{}",
            tl_huge.output
        );

        // 4. grep match-centered 450-char clipping past col 300 (sparse + dense), ignore_case, fixed, glob.path.
        let long_line = format!("{}FAR_NEEDLE_TOKEN{}", "a".repeat(1200), "b".repeat(1200));
        std::fs::write(root.join("src/min1.js"), format!("{long_line}\n")).unwrap();
        let g_sparse = grep_tool(
            &root,
            &json!({"pattern": "FAR_NEEDLE_TOKEN", "path": "src"}),
        );
        assert!(
            g_sparse.ok
                && g_sparse.output.contains("FAR_NEEDLE_TOKEN")
                && g_sparse.output.contains("…"),
            "sparse clip: {}",
            g_sparse.output
        );
        let dense_body: String = (0..8)
            .map(|i| {
                format!(
                    "{}FAR_NEEDLE_TOKEN_{i}{}\n",
                    "c".repeat(1200),
                    "d".repeat(1200)
                )
            })
            .collect();
        std::fs::write(root.join("src/min2.js"), &dense_body).unwrap();
        let g_dense = grep_tool(
            &root,
            &json!({"pattern": "FAR_NEEDLE_TOKEN", "path": "src"}),
        );
        assert!(
            g_dense.ok
                && g_dense.output.contains("FAR_NEEDLE_TOKEN_7")
                && g_dense.output.contains("…"),
            "dense clip: {}",
            g_dense.output
        );
        std::fs::write(
            root.join("src/case.txt"),
            "Hello MixedCase\nfoo(bar)[0]+\nfoobar00\n",
        )
        .unwrap();
        assert_eq!(
            grep_tool(
                &root,
                &json!({"pattern": "mixedcase", "path": "src/case.txt"})
            )
            .output,
            "no matches"
        );
        assert!(grep_tool(
            &root,
            &json!({"pattern": "mixedcase", "path": "src/case.txt", "ignore_case": true})
        )
        .output
        .contains("MixedCase"));
        let g_fix = grep_tool(
            &root,
            &json!({"pattern": "foo(bar)[0]+", "path": "src/case.txt", "fixed": true}),
        );
        assert!(
            g_fix.ok && g_fix.output.contains("foo(bar)[0]+") && !g_fix.output.contains("foobar00"),
            "{}",
            g_fix.output
        );
        let gl = glob_tool(&root, &json!({"pattern": "*.rs", "path": "src/deep"}));
        assert!(
            gl.ok && gl.output.contains("src/deep/b.rs") && !gl.output.contains("src/a.rs"),
            "{}",
            gl.output
        );

        // 5. edit_file: duplicate-path sequential auto-merge (incl. atomic failure), mismatch ±4-line context, skip tier-1 when verify=, write_file.timeout_secs.
        std::fs::write(root.join("dup.rs"), "fn f() { let a = 1; let b = 2; }\n").unwrap();
        let dm = edit_file(
            &root,
            &json!({"files": [
                {"path": "dup.rs", "old_string": "let a = 1;", "new_string": "let a = 10;"},
                {"path": "./dup.rs", "old_string": "let a = 10; let b = 2;", "new_string": "let a = 10; let b = 20;"},
            ]}),
        );
        assert!(
            dm.ok
                && std::fs::read_to_string(root.join("dup.rs")).unwrap()
                    == "fn f() { let a = 10; let b = 20; }\n",
            "{}",
            dm.output
        );
        let dm_fail = edit_file(
            &root,
            &json!({"files": [
                {"path": "dup.rs", "old_string": "let a = 10;", "new_string": "let a = 99;"},
                {"path": "dup.rs", "old_string": "NONEXISTENT", "new_string": "x"},
            ]}),
        );
        assert!(
            !dm_fail.ok
                && std::fs::read_to_string(root.join("dup.rs")).unwrap()
                    == "fn f() { let a = 10; let b = 20; }\n"
        );
        let multi_txt: String = (1..=30)
            .map(|i| {
                if matches!(i, 5 | 15 | 25) {
                    "    DUP_TARGET()\n".into()
                } else {
                    format!("    ctx_line_{i:02}\n")
                }
            })
            .collect();
        std::fs::write(root.join("multi.rs"), &multi_txt).unwrap();
        let mm = edit_file(
            &root,
            &json!({"path": "multi.rs", "old_string": "DUP_TARGET()", "new_string": "X"}),
        );
        assert!(
            !mm.ok
                && mm.output.contains("--- lines 1-30 ---")
                && mm.output.contains("5     DUP_TARGET()")
                && mm.output.contains("15     DUP_TARGET()")
                && mm.output.contains("25     DUP_TARGET()"),
            "{}",
            mm.output
        );
        let nf = edit_file(
            &root,
            &json!({"path": "multi.rs", "old_string": "ctx_line_13_typo", "new_string": "X"}),
        );
        assert!(
            !nf.ok && nf.output.contains("10 ") && nf.output.contains("16 "),
            "{}",
            nf.output
        );
        // Skip tier-1 python compile check when verify= is set (while running it when verify= is absent).
        std::fs::write(root.join("bad.py"), "x = 1\n").unwrap();
        let no_v = edit_file(
            &root,
            &json!({"path": "bad.py", "old_string": "x = 1", "new_string": "def :\n    pass"}),
        );
        assert!(
            no_v.ok && no_v.output.contains("[diag:"),
            "expected tier1 diag without verify: {}",
            no_v.output
        );
        std::fs::write(root.join("bad.py"), "x = 1\n").unwrap();
        let with_v = execute("edit_file", &json!({"path": "bad.py", "old_string": "x = 1", "new_string": "def :\n    pass", "verify": "true"}), &data, &root, OutputCaps::default(), cancel.clone()).await;
        assert!(
            with_v.ok
                && !with_v.output.contains("[diag:")
                && with_v.output.contains("[verify exit 0]"),
            "{}",
            with_v.output
        );
        let wt = execute(
            "write_file",
            &json!({"path": "t.txt", "content": "ok\n", "verify": "sleep 5", "timeout_secs": 1}),
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        assert!(
            wt.ok && wt.output.contains("[verify timed out after 1s"),
            "{}",
            wt.output
        );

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
        assert!(
            br.output.len() > 60_000,
            "96 KiB batch cap must keep ~6x15 KiB files: {}",
            br.output.len()
        );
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

        // 1. ReadCache 2nd-ask anti-boomerang bypass (<=2 rounds) + 4-round staleness decay.
        let body: String = (1..=140).map(|i| format!("row_{i:03} = {i}\n")).collect();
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
        assert!(
            rc.lookup("read_file", &args).is_none(),
            "round 2 immediate re-ask after stub must bypass boomerang"
        );
        let mut r2 = super::read_file(&root, &args, OutputCaps::default(), &cancel);
        rc.observe("read_file", &args, &mut r2, false);
        assert!(r2.output.contains("1 row_001"));
        for _ in 0..4 {
            rc.next_round();
        }
        assert!(
            rc.lookup("read_file", &args).is_none(),
            "4+ rounds later must decay and deliver fresh content"
        );

        // 2. edit_file: line hint disambiguation, multi-hunk error aggregation, sequential dependent edits[], batched .py tier-1.
        let dup_lines: String = (1..=60)
            .map(|i| {
                if matches!(i, 5 | 45) {
                    "    target_call()\n".into()
                } else {
                    format!("    pad_{i:02}()\n")
                }
            })
            .collect();
        std::fs::write(root.join("hint.rs"), &dup_lines).unwrap();
        let h_ok = edit_file(
            &root,
            &json!({"path": "hint.rs", "edits": [{"old_string": "    target_call()", "new_string": "    replaced_call()", "line": 44}]}),
        );
        assert!(h_ok.ok, "{}", h_ok.output);
        let after_hint = std::fs::read_to_string(root.join("hint.rs")).unwrap();
        assert!(
            after_hint.lines().nth(4).unwrap() == "    target_call()"
                && after_hint.lines().nth(44).unwrap() == "    replaced_call()"
        );
        let multi_err = edit_file(
            &root,
            &json!({"path": "hint.rs", "edits": [
                {"old_string": "MISSING_ONE", "new_string": "A"},
                {"old_string": "MISSING_TWO", "new_string": "B"},
            ]}),
        );
        assert!(
            !multi_err.ok
                && multi_err.output.contains("edit 1 of 2")
                && multi_err.output.contains("edit 2 of 2"),
            "{}",
            multi_err.output
        );
        std::fs::write(root.join("seq.rs"), "let a = 1; let b = 2;\n").unwrap();
        let seq_ok = edit_file(
            &root,
            &json!({"path": "seq.rs", "edits": [
                {"old_string": "let a = 1;", "new_string": "let a = 10;"},
                {"old_string": "let a = 10; let b = 2;", "new_string": "let a = 10; let b = 20;"},
            ]}),
        );
        assert!(
            seq_ok.ok
                && std::fs::read_to_string(root.join("seq.rs")).unwrap()
                    == "let a = 10; let b = 20;\n",
            "{}",
            seq_ok.output
        );
        std::fs::write(root.join("p1.py"), "x = 1\n").unwrap();
        std::fs::write(root.join("p2.py"), "y = 2\n").unwrap();
        let batch_py = edit_file(
            &root,
            &json!({"files": [
                {"path": "p1.py", "old_string": "x = 1", "new_string": "x = 2"},
                {"path": "p2.py", "old_string": "y = 2", "new_string": "def :\n    pass"},
            ]}),
        );
        assert!(
            batch_py.ok
                && batch_py.output.contains("[diag:")
                && !batch_py.output.lines().next().unwrap().contains("[diag:"),
            "{}",
            batch_py.output
        );

        // 3. list_dir optional path & depth=2; grep path: string[] & sparse MAX_GREP_LINE_CHARS clip.
        let ld_def = list_dir(&root, &json!({}));
        assert!(
            ld_def.ok && ld_def.output.contains("src/"),
            "{}",
            ld_def.output
        );
        let ld_tree = list_dir(&root, &json!({"path": "src", "depth": 2}));
        assert!(
            ld_tree.ok && ld_tree.output.contains("deep/") && ld_tree.output.contains("  b.rs"),
            "{}",
            ld_tree.output
        );
        std::fs::create_dir_all(root.join("extra")).unwrap();
        std::fs::write(root.join("extra/k.rs"), "MULTI_PATH_SENTINEL = 1\n").unwrap();
        let gp_arr = grep_tool(
            &root,
            &json!({"pattern": "MULTI_PATH_SENTINEL", "path": ["src", "extra"]}),
        );
        assert!(
            gp_arr.ok && gp_arr.output.contains("extra/k.rs"),
            "{}",
            gp_arr.output
        );

        // 4. try_promote_pure_read_bash: cd &&, 2>/dev/null, cat | head/tail/sed.
        assert_eq!(
            try_promote_pure_read_bash("cd src && cat a.rs"),
            Some(json!({"path": "src/a.rs"}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cd src && head -n 20 a.rs 2>/dev/null"),
            Some(json!({"path": "src/a.rs", "offset": 1, "limit": 20}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cat src/a.rs | tail -n 15"),
            Some(json!({"path": "src/a.rs", "last_lines": 15}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cat src/a.rs | sed -n '2,8p'"),
            Some(json!({"path": "src/a.rs", "offset": 2, "limit": 7}))
        );
        assert_eq!(
            try_promote_pure_read_bash("cd .. && cat /etc/passwd"),
            None,
            "cd + absolute path must not bypass cd validation"
        );
        assert_eq!(
            promoted_read_args(&root, "cd .. && cat /etc/passwd"),
            None,
            "resolve jail must still reject escaped cd path"
        );

        // 5. run_bash OPENMAX_IMAGE_DIR attaches generated PNG when caps.images == true.
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";
        let img_caps = OutputCaps {
            images: true,
            ..OutputCaps::default()
        };
        let img_cmd = format!("python3 -c \"import base64,os; open(os.path.join(os.environ['OPENMAX_IMAGE_DIR'],'dot.png'),'wb').write(base64.b64decode('{png_b64}'))\"");
        let img_out = bash_tool(
            &data,
            &root,
            &json!({"command": img_cmd}),
            img_caps,
            cancel.clone(),
        )
        .await;
        assert!(
            img_out.ok && img_out.images.len() == 1 && img_out.images[0].mime == "image/png",
            "bash OPENMAX_IMAGE_DIR failed: {}",
            img_out.output
        );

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
            "edit_file",
            &json!({"path": "w1.py", "old_string": "return 1", "new_string": "return ("}),
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            py_bad.ok && py_bad.output.contains("[diag:"),
            "warm py diag missing: {}",
            py_bad.output
        );
        let py_fix = execute_in_session(
            "edit_file",
            &json!({"path": "w1.py", "old_string": "return (", "new_string": "return 2"}),
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            py_fix.ok && !py_fix.output.contains("[diag:"),
            "fixed py should have no diag: {}",
            py_fix.output
        );
        let py_batch = execute_in_session(
            "edit_file",
            &json!({"files": [
                {"path": "w1.py", "old_string": "return 2", "new_string": "return 3"},
                {"path": "w2.py", "old_string": "x = 1", "new_string": "def broken(:\n    pass"},
            ]}),
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            py_batch.ok
                && py_batch.output.contains("[diag:")
                && !py_batch.output.lines().next().unwrap().contains("[diag:"),
            "{}",
            py_batch.output
        );
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            std::fs::write(root.join("w.mjs"), "export const a = 1;\n").unwrap();
            let js_bad = execute_in_session(
                "edit_file", &json!({"path": "w.mjs", "old_string": "export const a = 1;", "new_string": "export const a = (;" }),
                &data, &root, OutputCaps::default(), cancel.clone(), &bg,
            ).await;
            assert!(
                js_bad.ok && js_bad.output.contains("[diag:"),
                "warm js diag missing: {}",
                js_bad.output
            );
        }

        // 2. Nested tab-vs-spaces & indent-width matching in edit_file + short-string false-match guard.
        let tab_go = "func run() {\n\tif ready {\n\t\tdoWork(1)\n\t\tdoWork(2)\n\t}\n}\n";
        std::fs::write(root.join("main.go"), tab_go).unwrap();
        let tab_ed = edit_file(
            &root,
            &json!({
                "path": "main.go",
                "old_string": "    if ready {\n        doWork(1)\n        doWork(2)\n    }",
                "new_string": "    if ready {\n        doWork(10)\n        if extra {\n            doWork(20)\n        }\n    }",
            }),
        );
        assert!(tab_ed.ok, "tab-vs-spaces edit failed: {}", tab_ed.output);
        assert_eq!(
            std::fs::read_to_string(root.join("main.go")).unwrap(),
            "func run() {\n\tif ready {\n\t\tdoWork(10)\n\t\tif extra {\n\t\t\tdoWork(20)\n\t\t}\n\t}\n}\n"
        );
        let two_sp = "fn f() {\n  if a {\n    step1();\n    step2();\n  }\n}\n";
        std::fs::write(root.join("two.rs"), two_sp).unwrap();
        let two_ed = edit_file(
            &root,
            &json!({
                "path": "two.rs",
                "old_string": "    if a {\n        step1();\n        step2();\n    }",
                "new_string": "    if a {\n        step1();\n        step3();\n    }",
            }),
        );
        assert!(
            two_ed.ok,
            "2-space vs 4-space edit failed: {}",
            two_ed.output
        );
        assert_eq!(
            std::fs::read_to_string(root.join("two.rs")).unwrap(),
            "fn f() {\n  if a {\n    step1();\n    step3();\n  }\n}\n"
        );
        // Short 1-line (< 16 trimmed chars) must NOT match across mismatched tabs/spaces if stripped fallback is gated.
        std::fs::write(root.join("short.go"), "\t\tx := 1\n").unwrap();
        let short_no = edit_file(
            &root,
            &json!({"path": "short.go", "old_string": "    x := 1", "new_string": "    x := 2"}),
        );
        // Note: 1-line `x := 1` matches pass 1 common-base strip (relative indent 0) as intended; test 1-line with interior diff fails.
        assert!(short_no.ok);
        std::fs::write(root.join("short2.go"), "func a() {\n\t\tx()\n}\n").unwrap();
        let short_guard = edit_file(
            &root,
            &json!({"path": "short2.go", "old_string": "  y()", "new_string": "  z()"}),
        );
        assert!(!short_guard.ok);

        // 3. Partial-success commit for disjoint multi-file edit_file(files=[...]) + single-file atomicity.
        std::fs::write(root.join("p_ok1.rs"), "const A: i32 = 1;\n").unwrap();
        std::fs::write(root.join("p_ok2.rs"), "const B: i32 = 2;\n").unwrap();
        std::fs::write(
            root.join("p_bad.rs"),
            "const C: i32 = 3;\nconst D: i32 = 4;\n",
        )
        .unwrap();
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
        assert!(
            !atomic_multi.ok,
            "multi-file batch with error must report ok=false"
        );
        assert!(
            atomic_multi.output.contains("p_bad.rs")
                && atomic_multi.output.contains("Closest match"),
            "{}",
            atomic_multi.output
        );
        assert_eq!(
            std::fs::read_to_string(root.join("p_ok1.rs")).unwrap(),
            "const A: i32 = 1;\n",
            "atomic rollback preserves p_ok1.rs"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("p_ok2.rs")).unwrap(),
            "const B: i32 = 2;\n",
            "atomic rollback preserves p_ok2.rs"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("p_bad.rs")).unwrap(),
            "const C: i32 = 3;\nconst D: i32 = 4;\n"
        );
        assert_eq!(atomic_multi.read_snapshots.len(), 1);
        assert!(
            atomic_multi.read_snapshots[0].is_ranged
                && atomic_multi.read_snapshots[0].path.ends_with("p_bad.rs")
        );
        // H4: mismatched control-flow indentation MUST NOT match silently!
        std::fs::write(root.join("ctrl.py"), "def process(items):\n    for x in items:\n        if x > 0:\n            total += x\n        return total\n").unwrap();
        let bad_indent = edit_file(
            &root,
            &json!({
                "path": "ctrl.py",
                "old_string": "if x > 0:\n    total += x\n    return total",
                "new_string": "if x > 0:\n    total += x * 2\n    return total"
            }),
        );
        assert!(
            !bad_indent.ok,
            "must refuse control-flow-corrupting indent mismatch: {}",
            bad_indent.output
        );
        let _ = rcache;
        // Single-file duplicate-path batch remains strictly atomic!
        std::fs::write(root.join("atomic_one.rs"), "let x = 1;\nlet y = 2;\n").unwrap();
        let atomic_fail = edit_file(
            &root,
            &json!({"files": [
                {"path": "atomic_one.rs", "old_string": "let x = 1;", "new_string": "let x = 9;"},
                {"path": "atomic_one.rs", "old_string": "MISSING", "new_string": "NOPE"},
            ]}),
        );
        assert!(!atomic_fail.ok && !atomic_fail.output.contains("applied"));
        assert_eq!(
            std::fs::read_to_string(root.join("atomic_one.rs")).unwrap(),
            "let x = 1;\nlet y = 2;\n"
        );

        // 4. large_window 40 KiB bash cap, 24 KiB verify cap, and 25% stderr reserve.
        let lw_caps = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let sm_caps = OutputCaps::default();
        assert_eq!(lw_caps.bash_output_bytes(), 40 * 1024);
        assert_eq!(lw_caps.verify_output_bytes(), 24 * 1024);
        assert_eq!(sm_caps.verify_output_bytes(), 8 * 1024);
        let stderr_res = run_bash(
            &data, &root,
            &json!({"command": "python3 -c 'import sys; print(\"S\"*40000); sys.stderr.write(\"Traceback (most recent call last):\\n\" + \"  frame\\n\"*15 + \"ValueError: UNIQUE_STDERR_SENTINEL\\n\"); sys.exit(1)'"}),
            sm_caps, cancel.clone(), &bg,
        ).await;
        assert!(
            !stderr_res.ok && stderr_res.output.contains("UNIQUE_STDERR_SENTINEL"),
            "stderr drowned out: {}",
            stderr_res.output
        );
        std::fs::write(root.join("vtest.txt"), "before\n").unwrap();
        let v_lw = execute_in_session(
            "edit_file", &json!({"path": "vtest.txt", "old_string": "before", "new_string": "after", "verify": "python3 -c 'print(\"V\"*16000)'"}),
            &data, &root, lw_caps, cancel.clone(), &bg,
        ).await;
        assert!(
            v_lw.ok && v_lw.output.len() >= 16_000 && !v_lw.output.contains("bytes omitted"),
            "16KiB verify should stay inline on large_window: len={}",
            v_lw.output.len()
        );
        let v_sm = execute_in_session(
            "edit_file", &json!({"path": "vtest.txt", "old_string": "after", "new_string": "again", "verify": "python3 -c 'print(\"V\"*16000)'"}),
            &data, &root, sm_caps, cancel.clone(), &bg,
        ).await;
        assert!(
            v_sm.ok && v_sm.output.len() < 10_000,
            "16KiB verify should truncate on small window: len={}",
            v_sm.output.len()
        );

        // 5. Multi-file cat a b promotion + ReadCache dedup.
        let f1_body: String = (1..=120)
            .map(|i| format!("f1_line_{i:03}_padding_text_for_cache\n"))
            .collect();
        let f2_body: String = (1..=120)
            .map(|i| format!("f2_line_{i:03}_padding_text_for_cache\n"))
            .collect();
        std::fs::write(root.join("cat_a.rs"), &f1_body).unwrap();
        std::fs::write(root.join("cat_b.rs"), &f2_body).unwrap();
        let mut cat_rc = ReadCache::new(&root);
        let cat2_args = json!({"command": "cat cat_a.rs cat_b.rs"});
        let mut cat2 = run_bash(&data, &root, &cat2_args, sm_caps, cancel.clone(), &bg).await;
        assert!(
            cat2.ok
                && cat2.read_snapshots.len() == 2
                && cat2.output.contains("f1_line_001")
                && cat2.output.contains("f2_line_120"),
            "{}",
            cat2.output
        );
        cat_rc.observe("bash", &cat2_args, &mut cat2, true);
        let cat2_hit = cat_rc
            .lookup("bash", &cat2_args)
            .expect("multi-file promoted cat hits ReadCache");
        assert!(
            cat2_hit.ok
                && cat2_hit.output.contains("[unchanged: cat_a.rs")
                && cat2_hit.output.contains("[unchanged: cat_b.rs"),
            "{}",
            cat2_hit.output
        );

        // 6. read_file ENOENT closest sibling 'did you mean:'.
        std::fs::create_dir_all(root.join("hints")).unwrap();
        for f in ["helper.rs", "helpers.rs", "handler.rs", "unrelated_xyz.rs"] {
            std::fs::write(root.join("hints").join(f), "x\n").unwrap();
        }
        let enoent = read_file(&root, &json!({"path": "hints/hlper.rs"}));
        assert!(
            !enoent.ok
                && enoent.output.contains("did you mean:")
                && enoent.output.contains("helper.rs"),
            "{}",
            enoent.output
        );
        let enoent_far = read_file(&root, &json!({"path": "hints/qqq_zzz_999.py"}));
        assert!(
            !enoent_far.ok && !enoent_far.output.contains("did you mean:"),
            "{}",
            enoent_far.output
        );

        // 7. bash exit 127 hint (.venv/bin & node_modules/.bin).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(root.join(".venv/bin")).unwrap();
            let venv_bin = root.join(".venv/bin/omx_fake_pytool");
            std::fs::write(&venv_bin, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&venv_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let e127_py = run_bash(
                &data,
                &root,
                &json!({"command": "omx_fake_pytool --version"}),
                sm_caps,
                cancel.clone(),
                &bg,
            )
            .await;
            assert!(
                !e127_py.ok
                    && e127_py
                        .output
                        .contains("[hint: found at .venv/bin/omx_fake_pytool]"),
                "{}",
                e127_py.output
            );

            std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
            let nm_bin = root.join("node_modules/.bin/omx_fake_jstool");
            std::fs::write(&nm_bin, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&nm_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let e127_js = run_bash(
                &data,
                &root,
                &json!({"command": "omx_fake_jstool"}),
                sm_caps,
                cancel.clone(),
                &bg,
            )
            .await;
            assert!(
                !e127_js.ok
                    && e127_js
                        .output
                        .contains("[hint: found at node_modules/.bin/omx_fake_jstool]"),
                "{}",
                e127_js.output
            );
        }

        // 8. ReadCache <=80 lines AND <=4096 bytes slice returns lines directly; >4096 B or >80L returns stub.
        let thin_100: String = (1..=100).map(|i| format!("r{i:03}\n")).collect();
        let wide_60: String = (1..=60)
            .map(|i| format!("row_{i:02}_{}\n", "W".repeat(90)))
            .collect(); // ~5940 B
        std::fs::write(root.join("thin100.txt"), &thin_100).unwrap();
        std::fs::write(root.join("wide60.txt"), &wide_60).unwrap();
        let mut nrc = ReadCache::new(&root);
        let mut r_thin = read_file(&root, &json!({"path": "thin100.txt"}));
        nrc.observe(
            "read_file",
            &json!({"path": "thin100.txt"}),
            &mut r_thin,
            false,
        );
        assert!(
            nrc.lookup(
                "read_file",
                &json!({"path": "thin100.txt", "offset": 1, "limit": 80})
            )
            .is_none(),
            "<=80L & <=4KiB slice must return lines directly"
        );
        assert!(
            nrc.lookup(
                "read_file",
                &json!({"path": "thin100.txt", "offset": 1, "limit": 85})
            )
            .is_some(),
            ">80L slice must return [unchanged:] stub"
        );
        let mut r_wide = read_file(&root, &json!({"path": "wide60.txt"}));
        nrc.observe(
            "read_file",
            &json!({"path": "wide60.txt"}),
            &mut r_wide,
            false,
        );
        assert!(
            nrc.lookup(
                "read_file",
                &json!({"path": "wide60.txt", "offset": 1, "limit": 50})
            )
            .is_some(),
            "50L > 4KiB slice must still return [unchanged:] stub"
        );
        assert!(
            nrc.lookup(
                "read_file",
                &json!({"path": "wide60.txt", "offset": 1, "limit": 20})
            )
            .is_none(),
            "20L <= 4KiB slice must return lines directly"
        );

        // 9. SIMD memmem fixed grep (LF + CRLF + context + files_only).
        std::fs::write(root.join("simd_lf.txt"), "alpha\nbeta [fixed]+\ngamma\n").unwrap();
        std::fs::write(
            root.join("simd_crlf.txt"),
            "alpha\r\nbeta [fixed]+\r\ngamma\r\n",
        )
        .unwrap();
        let g_lf = grep_tool(
            &root,
            &json!({"pattern": "[fixed]+", "path": "simd_lf.txt", "fixed": true, "context": 1}),
        );
        assert!(
            g_lf.ok
                && g_lf.output.contains("alpha")
                && g_lf.output.contains("beta [fixed]+")
                && g_lf.output.contains("gamma"),
            "{}",
            g_lf.output
        );
        let g_crlf = grep_tool(
            &root,
            &json!({"pattern": "[fixed]+", "path": "simd_crlf.txt", "fixed": true}),
        );
        assert!(
            g_crlf.ok && g_crlf.output.contains("beta [fixed]+"),
            "{}",
            g_crlf.output
        );
        let g_fo = grep_tool(
            &root,
            &json!({"pattern": "[fixed]+", "path": ".", "fixed": true, "files_only": true}),
        );
        assert!(
            g_fo.ok && g_fo.output.contains("simd_lf.txt") && g_fo.output.contains("simd_crlf.txt"),
            "{}",
            g_fo.output
        );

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
            .map(|i| {
                if i == 25 {
                    "    return 1 / 0  # PY_BOOM_LINE\n".into()
                } else {
                    format!("    x_{i} = {i}\n")
                }
            })
            .collect();
        let py_full = format!("def boom():\n{py_src}boom()\n");
        std::fs::write(root.join("boom.py"), &py_full).unwrap();
        let mut rc = ReadCache::new(&root);
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let reg = crate::registry::Registry::build(&data, &root);

        let py_cmd = json!({"command": "python3 boom.py"});
        let mut py_out = rc.run(&reg, "bash", &py_cmd, &core, caps, &cancel).await;
        assert!(!py_out.ok);
        assert!(
            py_out.output.contains("[error context: boom.py:26]"),
            "missing py error context: {}",
            py_out.output
        );
        assert!(
            py_out
                .output
                .contains("26     return 1 / 0  # PY_BOOM_LINE"),
            "missing numbered boom line: {}",
            py_out.output
        );
        assert!(
            py_out.output.contains("[error context: boom.py:42]"),
            "missing caller frame context: {}",
            py_out.output
        );
        assert_eq!(
            py_out.read_snapshots.len(),
            2,
            "expected 2 ReadSnapshots pushed (innermost + caller)"
        );
        rc.observe("bash", &py_cmd, &mut py_out, true);

        // Repeat failing bash while ReadCache is fresh: must dedup and NOT re-append error context.
        let py_out2 = rc.run(&reg, "bash", &py_cmd, &core, caps, &cancel).await;
        assert!(!py_out2.ok);
        assert!(
            !py_out2.output.contains("[error context:"),
            "fresh ReadCache range must dedup: {}",
            py_out2.output
        );
        assert!(py_out2.read_snapshots.is_empty());

        // Rust/compiler multi-frame (<path>:<line>:<col>), max 2 frames, ignoring URLs, non-existent,
        // outside-root, binary, and oversized files.
        let rs_a: String = (1..=60)
            .map(|i| format!("fn a_{i}() {{ let v = {i}; }}\n"))
            .collect();
        let rs_b: String = (1..=60)
            .map(|i| format!("fn b_{i}() {{ let w = {i}; }}\n"))
            .collect();
        let rs_c: String = (1..=60)
            .map(|i| format!("fn c_{i}() {{ let z = {i}; }}\n"))
            .collect();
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
        rc.append_bash_error_context(&mut fake_fail, &data, false, None, &cancel)
            .await;
        assert!(
            fake_fail
                .output
                .contains("[failure summary: 3 distinct errors across 3 files]"),
            "{}",
            fake_fail.output
        );
        assert!(
            fake_fail.output.contains("[error context: src/foo.rs:42]"),
            "{}",
            fake_fail.output
        );
        assert!(
            fake_fail.output.contains("42 fn a_42()"),
            "{}",
            fake_fail.output
        );
        assert!(
            fake_fail.output.contains("[error context: src/bar.rs:15]"),
            "{}",
            fake_fail.output
        );
        assert!(
            fake_fail.output.contains("15 fn b_15()"),
            "{}",
            fake_fail.output
        );
        assert!(
            fake_fail.output.contains("[error context: src/baz.rs:20]"),
            "{}",
            fake_fail.output
        );
        assert!(
            !fake_fail.output.contains("SECRET_OUTSIDE"),
            "outside-root file leaked: {}",
            fake_fail.output
        );
        assert!(
            !fake_fail.output.contains("bin.dat")
                || !fake_fail.output.contains("[error context: bin.dat"),
            "binary file included"
        );
        assert!(
            !fake_fail.output.contains("[error context: huge.rs"),
            "oversized file included"
        );
        assert_eq!(fake_fail.read_snapshots.len(), 3);

        // Small-window 2.4 KiB context + 1.2 KiB summary cap honored even with wide lines (and failing line itself is still included).
        let wide_src: String = (1..=30)
            .map(|i| format!("let wide_{i:02} = \"{}\";\n", "X".repeat(220)))
            .collect();
        std::fs::write(root.join("wide_err.rs"), &wide_src).unwrap();
        let base_err = "error at wide_err.rs:15:1\nerror at src/baz.rs:20:1\n";
        let mut cap_out = ToolOutcome::err(base_err);
        rc.append_bash_error_context(&mut cap_out, &data, false, None, &cancel)
            .await;
        let appended_len = cap_out.output.len() - base_err.len();
        assert!(
            appended_len > 0
                && appended_len <= BASH_ERR_CTX_MAX_BYTES_SMALL + BASH_ERR_SUMMARY_MAX_BYTES,
            "appended_len={appended_len}"
        );
        assert!(
            cap_out.output.contains("15 let wide_15"),
            "failing line must be shown: {}",
            cap_out.output
        );

        // Exit-0 bash command must NOT append error context.
        let ok_cmd = json!({"command": "echo 'src/baz.rs:20:1'"});
        let ok_out = rc.run(&reg, "bash", &ok_cmd, &core, caps, &cancel).await;
        assert!(
            ok_out.ok && !ok_out.output.contains("[error context:"),
            "{}",
            ok_out.output
        );

        // 2. ReadCache stale-stub & partial-collapse regression (DEV12 video-processing T103->T109->T110).
        let vid_src: String = (1..=320)
            .map(|i| format!("def step_{i:03}(): return {i}  # video pipeline body padding\n"))
            .collect();
        std::fs::write(root.join("video.py"), &vid_src).unwrap();
        let mut vrc = ReadCache::new(&root);
        // T103: read lines 1..=200.
        for _ in 0..103 {
            vrc.next_round();
        }
        let r103_args = json!({"path": "video.py", "offset": 1, "limit": 200});
        let mut r103 = read_file(&root, &r103_args);
        vrc.observe("read_file", &r103_args, &mut r103, false);
        assert!(r103.output.contains("1 def step_001"));
        // T105 (+2 rounds, within 4-round window): ranges spanning already-seen [1, 120] and unseen [201, 260] -> collapses [1, 120].
        for _ in 0..2 {
            vrc.next_round();
        }
        let r109_args = json!({"path": "video.py", "ranges": [[1, 120], [201, 260]]});
        assert!(vrc.lookup("read_file", &r109_args).is_none());
        let mut r109 = read_file(&root, &r109_args);
        vrc.observe("read_file", &r109_args, &mut r109, false);
        assert!(
            r109.output.contains(UNCHANGED_READ_PREFIX) && r109.output.contains("201 def step_201"),
            "T105 should collapse [1,120]: {}",
            r109.output
        );
        // T106 (+1 round): re-requesting [1, 120] (with or without another range) must bypass BOTH full-stub AND partial-collapse!
        vrc.next_round();
        let r110_args = json!({"path": "video.py", "ranges": [[1, 120], [261, 310]]});
        assert!(
            vrc.lookup("read_file", &r110_args).is_none(),
            "T106 must bypass full-stub"
        );
        let mut r110 = read_file(&root, &r110_args);
        vrc.observe("read_file", &r110_args, &mut r110, false);
        assert!(
            !r110.output.contains(UNCHANGED_READ_PREFIX) && !r110.output.contains("unchanged"),
            "T106 must bypass partial-collapse: {}",
            r110.output
        );
        assert!(
            r110.output.contains("1 def step_001")
                && r110.output.contains("120 def step_120")
                && r110.output.contains("310 def step_310")
        );

        // Exact 4-round staleness boundary (3 rounds still stubs; 4 rounds decays & bypasses both stub and post-edit collapse).
        let stale_args = json!({"path": "video.py", "offset": 1, "limit": 120});
        for _ in 0..3 {
            vrc.next_round();
        }
        assert!(
            vrc.lookup("read_file", &stale_args).is_some(),
            "3 rounds must still hit cache"
        );
        vrc.next_round();
        assert!(
            vrc.lookup("read_file", &stale_args).is_none(),
            "4 rounds must decay"
        );
        // Even if edited externally (!same), >=4 rounds stale must NOT partial-collapse!
        std::fs::write(
            root.join("video.py"),
            vid_src.replace("step_050", "step_050_edited"),
        )
        .unwrap();
        let mut r_post = read_file(&root, &stale_args);
        vrc.observe("read_file", &stale_args, &mut r_post, false);
        assert!(
            !r_post.output.contains("unchanged"),
            "stale !same read must bypass partial-collapse: {}",
            r_post.output
        );
        assert!(
            r_post.output.contains("1 def step_001")
                && r_post.output.contains("50 def step_050_edited")
        );

        // 3. HFT cached promoted bash metadata validation (zero disk read on hit, OOB/NUL/long-line/changed fallback).
        let promo_src: String = (1..=120)
            .map(|i| format!("promo_line_{i:03}_padding_body_for_read_cache\n"))
            .collect();
        std::fs::write(root.join("promo.txt"), &promo_src).unwrap();
        let mut prc = ReadCache::new(&root);
        let p_args = json!({"command": "cat promo.txt"});
        let mut p1 = run_bash(&data, &root, &p_args, caps, cancel.clone(), &bg).await;
        assert!(p1.ok && p1.read_snapshots.len() == 1);
        prc.observe("bash", &p_args, &mut p1, true);
        assert!(
            prc.lookup("bash", &p_args).is_some(),
            "cached promoted bash hits ReadCache"
        );
        assert!(
            prc.lookup("bash", &json!({"command": "sed -n '500p' promo.txt"}))
                .is_none(),
            "OOB sed must not promote from cache"
        );
        std::fs::write(root.join("promo.txt"), format!("{promo_src}extra\n")).unwrap();
        assert!(
            prc.lookup("bash", &p_args).is_none(),
            "changed file must miss cache"
        );

        // NUL byte or >MAX_LINE_CHARS file read via read_file must NOT be promoted via cached bash lookup.
        let long_line_txt = format!("{}\n{}", "L".repeat(MAX_LINE_CHARS + 50), "ok\n".repeat(90));
        std::fs::write(root.join("longline.txt"), &long_line_txt).unwrap();
        let mut rl = read_file(&root, &json!({"path": "longline.txt"}));
        prc.observe(
            "read_file",
            &json!({"path": "longline.txt"}),
            &mut rl,
            false,
        );
        assert!(
            prc.lookup("bash", &json!({"command": "cat longline.txt"}))
                .is_none(),
            ">MAX_LINE_CHARS file must not promote from cache"
        );

        // 4. Large-file (>1.5 MB) SIMD stream_window & stream_ranges exactness (including no trailing newline).
        let big_n = 25_000usize;
        let mut big_buf = String::with_capacity(big_n * 70);
        for i in 1..=big_n {
            let nl = if i == big_n { "" } else { "\n" };
            let _ = write!(big_buf, "line_{i:06}_{}{nl}", "z".repeat(55));
        }
        assert!(big_buf.len() as u64 > MAX_FILE_BYTES);
        std::fs::write(root.join("large_stream.txt"), &big_buf).unwrap();
        let sw_mid = read_file(
            &root,
            &json!({"path": "large_stream.txt", "offset": 12_345, "limit": 3}),
        );
        assert!(
            sw_mid.ok
                && sw_mid.output.contains("12345 line_012345_")
                && sw_mid.output.contains("12347 line_012347_")
                && sw_mid.output.contains(&format!("file has {big_n} lines")),
            "{}",
            sw_mid.output
        );
        let sw_tail = read_file(&root, &json!({"path": "large_stream.txt", "last_lines": 2}));
        assert!(
            sw_tail.ok
                && sw_tail.output.contains("24999 line_024999_")
                && sw_tail.output.contains("25000 line_025000_"),
            "{}",
            sw_tail.output
        );
        let sw_ranges = read_file(
            &root,
            &json!({"path": "large_stream.txt", "ranges": [[100, 101], [24_999, 25_000]]}),
        );
        assert!(
            sw_ranges.ok
                && sw_ranges.output.contains("100 line_000100_")
                && sw_ranges.output.contains("25000 line_025000_"),
            "{}",
            sw_ranges.output
        );
        let sw_eof = read_file(
            &root,
            &json!({"path": "large_stream.txt", "ranges": [[30_000, 30_005]]}),
        );
        assert!(
            sw_eof.ok
                && sw_eof.output.contains("[EOF clamp:")
                && sw_eof.output.contains("25000 line_025000_"),
            "{}",
            sw_eof.output
        );

        // 5. bash_shell() cached OnceLock stability.
        let sh1 = bash_shell();
        let sh2 = bash_shell();
        assert_eq!(sh1, sh2);
        assert!(Path::new(sh1).exists());

        // 6. Blind Challenger C1 (permissions deny/ask & skip_err_ctx), H1 (usize::MAX overflow), H2 (stale interval non-resurrection).
        std::fs::write(root.join("secret.py"), "API_SECRET = 'top-secret-12345'\n").unwrap();
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntools = [\"read_file\"]\narg_regex = \"secret[.]py\"\n",
        )
        .unwrap();
        let perms = TurnPermissions::new(crate::permissions::Permissions::discover(&root, &data));
        let leak_cmd = json!({"command": "printf 'secret.py:1:1: err\\n'; exit 1"});
        let denied_out = rc
            .run_checked(
                &reg,
                "bash",
                &leak_cmd,
                &core,
                caps,
                &cancel,
                Some(&perms),
                false,
            )
            .await;
        assert!(
            !denied_out.output.contains("top-secret-12345"),
            "C1: denied file must never leak in bash error context: {}",
            denied_out.output
        );
        let hooked_out = rc
            .run_checked(
                &reg,
                "bash",
                &json!({"command": "printf 'boom.py:26:1: err\\n'; exit 1"}),
                &core,
                caps,
                &cancel,
                None,
                true,
            )
            .await;
        assert!(
            !hooked_out.output.contains("[error context:"),
            "C1: active hooks must skip bash error context"
        );
        let ovf_cmd =
            json!({"command": format!("printf 'boom.py:{}:1: err\\n'; exit 1", usize::MAX)});
        let ovf_out = rc
            .run_checked(&reg, "bash", &ovf_cmd, &core, caps, &cancel, None, false)
            .await;
        assert!(
            !ovf_out.ok && !ovf_out.output.contains("[error context:"),
            "H1: usize::MAX line must not panic or inject"
        );

        let h2_src: String = (1..=200)
            .map(|i| format!("line_{i:03}_padding_body_for_h2_stale_test\n"))
            .collect();
        std::fs::write(root.join("h2.py"), &h2_src).unwrap();
        let mut h2rc = ReadCache::new(&root);
        let mut h2_full = read_file(&root, &json!({"path": "h2.py"}));
        h2rc.observe("read_file", &json!({"path": "h2.py"}), &mut h2_full, false);
        for _ in 0..16 {
            h2rc.next_round();
        }
        let mut h2_part = read_file(&root, &json!({"path": "h2.py", "offset": 1, "limit": 20}));
        h2rc.observe(
            "read_file",
            &json!({"path": "h2.py", "offset": 1, "limit": 20}),
            &mut h2_part,
            false,
        );
        assert!(
            h2rc.lookup(
                "read_file",
                &json!({"path": "h2.py", "offset": 51, "limit": 100})
            )
            .is_none(),
            "H2: stale lines 51-150 must not be resurrected by partial read"
        );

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
        let lw_caps = OutputCaps {
            large_window: true,
            ..Default::default()
        };
        let fmt_syms = |v: &[SymbolSpan]| {
            v.iter()
                .map(|s| format!("L{}-{}:{}", s.start, s.end, s.header))
                .collect::<Vec<_>>()
        };

        // 1. Universal large-file structural outlining (large_window = (1500, 48 KiB), 500L head + <=3.5 KiB outline,
        //    plus explicit ranged/windowed reads returning verbatim text and appending remainder outline when capped).
        assert_eq!(lw_caps.outline_limits(64_000), (1_500, 48 * 1024));
        let mut big_rs = String::new();
        for i in 0..140 {
            let _ = writeln!(big_rs, "pub(crate) fn stage_{i:03}(x: usize) -> usize {{");
            for j in 0..9 {
                let _ = writeln!(
                    big_rs,
                    "    let v_{j} = x + {i} + {j}; // filler padding for 48KiB threshold"
                );
            }
            big_rs.push_str("    x\n}\n");
        }
        assert!(big_rs.lines().count() > 1_500 && big_rs.len() > 48 * 1024);
        std::fs::write(root.join("src/big.rs"), &big_rs).unwrap();
        let r_unranged =
            read_file_for_test(&root, &json!({"path": "src/big.rs"}), lw_caps, &cancel);
        assert!(
            r_unranged.ok
                && r_unranged.output.contains("500 ")
                && !r_unranged.output.contains("\n501 ")
        );
        let ol_idx = r_unranged
            .output
            .find("--- outline (lines 501-")
            .expect("large_window unranged >1500L/>48KiB must outline at 500L");
        assert!(
            r_unranged.output.len() - ol_idx <= OUTLINE_MAX_BYTES + 160,
            "outline must stay <= ~3.5 KiB"
        );
        assert!(
            r_unranged.output[ol_idx..].contains("pub(crate) fn stage_060("),
            "{}",
            &r_unranged.output[ol_idx..]
        );
        let r_explicit = read_file_for_test(
            &root,
            &json!({"path": "src/big.rs", "ranges": [[300, 330]]}),
            lw_caps,
            &cancel,
        );
        assert!(
            r_explicit.ok
                && r_explicit.output.contains("300 ")
                && r_explicit.output.contains("330 ")
                && !r_explicit.output.contains("--- outline (lines ")
        );
        let cap_caps = OutputCaps {
            large_window: true,
            explicit_output_bytes: Some(4_096),
            ..Default::default()
        };
        let r_capped = read_file_for_test(
            &root,
            &json!({"path": "src/big.rs", "ranges": [[1, 900]]}),
            cap_caps,
            &cancel,
        );
        assert!(
            r_capped.ok
                && r_capped.output.contains("… output limit reached")
                && r_capped.output.contains("--- outline (lines "),
            "{}",
            r_capped.output
        );

        // 1b. Multi-language scan_structural_symbols: Rust (pub(crate), macro_rules!, multi-line generic), Python decorated,
        //     TS/JS class methods (async, get/set), C/C++, and Go receiver methods.
        let rust_src = "\
pub(crate) fn helper() -> u32 {\n    1\n}\n\
macro_rules! make_it {\n    () => { 1 };\n}\n\
pub(super) async fn multi_line_generic<\n    T: Clone,\n    U: Send,\n>(\n    a: T,\n    b: U,\n) -> usize\nwhere\n    T: Default,\n{\n    42\n}\n";
        let rs_syms = scan_structural_symbols(&rust_src.lines().collect::<Vec<_>>());
        assert!(rs_syms
            .iter()
            .any(|s| s.header.contains("pub(crate) fn helper")));
        assert!(rs_syms
            .iter()
            .any(|s| s.header.contains("macro_rules! make_it")));
        assert!(
            rs_syms
                .iter()
                .any(|s| s.header.contains("multi_line_generic") && s.start == 7 && s.end == 18),
            "{:?}",
            fmt_syms(&rs_syms)
        );

        let py_src = "@dataclass\nclass Engine:\n    x: int = 1\n\n    @cache\n    def compute(self, n):\n        return n + self.x\n";
        let py_syms = scan_structural_symbols(&py_src.lines().collect::<Vec<_>>());
        assert!(
            py_syms
                .iter()
                .any(|s| s.start == 1 && s.header.contains("class Engine")),
            "{:?}",
            fmt_syms(&py_syms)
        );
        assert!(
            py_syms
                .iter()
                .any(|s| s.start == 5 && s.header.contains("def compute")),
            "{:?}",
            fmt_syms(&py_syms)
        );

        let ts_src = "export class Svc {\n  async fetchData(id: string) {\n    return id;\n  }\n  get count() {\n    return 1;\n  }\n  set count(v: number) {\n    void v;\n  }\n}\n";
        let ts_syms = scan_structural_symbols(&ts_src.lines().collect::<Vec<_>>());
        assert!(
            ts_syms.iter().any(|s| s.header.contains("async fetchData")),
            "{:?}",
            fmt_syms(&ts_syms)
        );
        assert!(
            ts_syms.iter().any(|s| s.header.contains("get count")),
            "{:?}",
            fmt_syms(&ts_syms)
        );
        assert!(
            ts_syms.iter().any(|s| s.header.contains("set count")),
            "{:?}",
            fmt_syms(&ts_syms)
        );

        let cpp_src = "int main(int argc, char** argv) {\n    return argc;\n}\nvoid Engine::run() const {\n    return;\n}\n";
        let cpp_syms = scan_structural_symbols(&cpp_src.lines().collect::<Vec<_>>());
        assert!(
            cpp_syms.iter().any(|s| s.header.contains("int main(")),
            "{:?}",
            fmt_syms(&cpp_syms)
        );
        assert!(
            cpp_syms.iter().any(|s| s.header.contains("Engine::run()")),
            "{:?}",
            fmt_syms(&cpp_syms)
        );

        let go_src = "func (s *Srv) Handle(w int) {\n    _ = w\n}\n";
        let go_syms = scan_structural_symbols(&go_src.lines().collect::<Vec<_>>());
        assert!(
            go_syms
                .iter()
                .any(|s| s.header.contains("func (s *Srv) Handle")),
            "{:?}",
            fmt_syms(&go_syms)
        );

        // 2. Enclosing-symbol grep + expanded sparse auto-body (10 hits / 6 files) + ReadCache population.
        for i in 1..=5 {
            let extra = if i <= 3 {
                "\n    let second = SPARSE_NEEDLE + 1;"
            } else {
                ""
            };
            std::fs::write(
                root.join(format!("src/g{i}.rs")),
                format!("fn worker_{i}() {{\n    let first = SPARSE_NEEDLE;{extra}\n    let tail = first + 2;\n}}\n"),
            ).unwrap();
        }
        let mut grc = ReadCache::with_caps(&root, lw_caps);
        let g_sparse_args = json!({"pattern": "SPARSE_NEEDLE", "path": "src"});
        let mut g_sparse = grep_tool(&root, &g_sparse_args); // 8 hits across 5 files
        assert!(
            g_sparse.ok && g_sparse.read_snapshots.len() == 5,
            "8 hits/5 files must use sparse auto-body: {}",
            g_sparse.output
        );
        assert!(
            g_sparse.output.contains("let tail = first + 2;"),
            "sparse must include full enclosing fn body"
        );
        grc.observe("grep", &g_sparse_args, &mut g_sparse, false);
        assert!(
            grc.debug_entry_in_context(&root.join("src/g1.rs")),
            "sparse grep must populate ReadCache"
        );
        assert!(
            grc.lookup("read_file", &json!({"path": "src/g1.rs"}))
                .is_some(),
            "sparse grep full-file body must hit ReadCache on immediate repeat read"
        );

        let dense_body: String = (1..=6)
            .map(|k| format!("fn alpha_{k}() {{\n    let x = DENSE_TOK;\n}}\n"))
            .collect();
        std::fs::write(root.join("src/dense1.rs"), &dense_body).unwrap();
        std::fs::write(root.join("src/dense2.rs"), &dense_body).unwrap();
        let g_dense = grep_tool(&root, &json!({"pattern": "DENSE_TOK", "path": "src"})); // 12 hits across 2 files
        assert!(g_dense.ok && g_dense.read_snapshots.is_empty());
        assert!(
            g_dense.output.contains("[in fn alpha_1() { (L1-L3)]"),
            "dense grep must group under enclosing symbol: {}",
            g_dense.output
        );

        // 3. Multi-file compiler/test failure clustering + edit_file/write_file verify auto-context + spilled log scan.
        let mk_lines = |tag: &str| -> String {
            (1..=40)
                .map(|i| format!("// {tag} line {i:02} filler\n"))
                .collect()
        };
        std::fs::write(root.join("src/a.rs"), mk_lines("rust_a")).unwrap();
        std::fs::write(root.join("src/b.ts"), mk_lines("ts_b")).unwrap();
        std::fs::write(root.join("src/c.py"), mk_lines("py_c")).unwrap();
        std::fs::write(root.join("src/d.go"), mk_lines("go_d")).unwrap();
        std::fs::write(root.join("src/e.cpp"), mk_lines("cpp_e")).unwrap();
        std::fs::write(
            root.join("tests/test_c.py"),
            "def test_boom():\n    assert False  # py_test_marker\n",
        )
        .unwrap();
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
        let mut multi_out = frc
            .run_checked(
                &reg, "bash", &multi_cmd, &core, lw_caps, &cancel, None, false,
            )
            .await;
        assert!(!multi_out.ok);
        assert!(
            multi_out.output.contains("[failure summary: "),
            "{}",
            multi_out.output
        );
        let ctx_cnt = multi_out.output.matches("[error context: ").count();
        assert_eq!(
            ctx_cnt, 5,
            "must attach up to 5 distinct workspace files: {}",
            multi_out.output
        );
        // src/ prioritized + first failing test guaranteed slot; ±12 radius around line 15 includes lines 3 and 27.
        assert!(
            multi_out.output.contains("[error context: src/a.rs:15]")
                && multi_out.output.contains("3 // rust_a line 03")
                && multi_out.output.contains("27 // rust_a line 27")
        );
        assert!(multi_out.output.contains("[error context: src/b.ts:20]"));
        assert!(
            multi_out
                .output
                .contains("[error context: tests/test_c.py:1]")
                && multi_out.output.contains("py_test_marker")
        );
        assert!(multi_out.output.contains("- FAIL TestRun"));
        assert!(multi_out.read_snapshots.len() == 5);
        // Observe snapshots into ReadCache -> immediate re-run skips already-fresh context spans!
        frc.observe("bash", &multi_cmd, &mut multi_out, true);
        let second_out = frc
            .run_checked(
                &reg, "bash", &multi_cmd, &core, lw_caps, &cancel, None, false,
            )
            .await;
        assert!(
            !second_out.output.contains("[error context: src/a.rs:15]"),
            "fresh ReadCache spans must be skipped"
        );

        // Spilled log scan: error frame hidden in middle of 50 KiB output must be recovered from disk spill!
        let spill_rc = ReadCache::with_caps(&root, lw_caps);
        let spill_cmd = json!({"command": "python3 -c 'print(\"X\"*80 + \"\\n\", end=\"\") for _ in range(300)' 2>/dev/null; \
            for i in $(seq 1 320); do printf 'filler_head_%04d %060d\\n' \"$i\" 0; done; \
            printf 'src/b.ts(25,3): error TS2322: spilled_middle_error\\n'; \
            for i in $(seq 1 320); do printf 'filler_tail_%04d %060d\\n' \"$i\" 0; done; exit 1"});
        let spill_out = spill_rc
            .run_checked(
                &reg, "bash", &spill_cmd, &core, lw_caps, &cancel, None, false,
            )
            .await;
        assert!(!spill_out.ok && spill_out.spill_log.is_some());
        assert!(
            spill_out.output.contains("[error context: src/b.ts:25]"),
            "spilled log frame must be recovered: {}",
            spill_out.output
        );

        // edit_file.verify and write_file.verify auto-context (and permissions / skip_err_ctx gating).
        let vrc = ReadCache::with_caps(&root, lw_caps);
        std::fs::write(root.join("src/ver.rs"), "fn ok() -> i32 { 1 }\n").unwrap();
        let ev_args = json!({
            "path": "src/ver.rs", "old_string": "fn ok() -> i32 { 1 }", "new_string": "fn ok() -> i32 { 2 }",
            "verify": "printf 'src/d.go:22:4: verify_boom\\n'; exit 1"
        });
        let ev_out = vrc
            .run_checked(
                &reg,
                "edit_file",
                &ev_args,
                &core,
                lw_caps,
                &cancel,
                None,
                false,
            )
            .await;
        assert!(
            ev_out.ok && ev_out.output.contains("[error context: src/d.go:22]"),
            "edit_file.verify must attach auto-context: {}",
            ev_out.output
        );
        let wv_args = json!({
            "path": "src/ver2.rs", "content": "fn two() {}\n",
            "verify": "printf 'src/e.cpp:19:2: error: write_verify_boom\\n'; exit 1"
        });
        let wv_out = vrc
            .run_checked(
                &reg,
                "write_file",
                &wv_args,
                &core,
                lw_caps,
                &cancel,
                None,
                false,
            )
            .await;
        assert!(
            wv_out.ok && wv_out.output.contains("[error context: src/e.cpp:19]"),
            "write_file.verify must attach auto-context: {}",
            wv_out.output
        );
        let wv_hooked = vrc
            .run_checked(
                &reg,
                "write_file",
                &wv_args,
                &core,
                lw_caps,
                &cancel,
                None,
                true,
            )
            .await;
        assert!(
            !wv_hooked.output.contains("[error context:"),
            "skip_err_ctx must block verify auto-context"
        );

        // 4. 100%-first-retry edit_file recovery (start-6..end+6 <=2800B, ws markers, 5x+-6 ambiguous, ReadCache snap)
        //    + edit-aware ReadCache delta (whole-file stub, ranged reads always verbatim).
        let mut ed_src = String::new();
        for i in 1..=30 {
            let _ = writeln!(ed_src, "    let line_{i:02} = {i};");
        }
        std::fs::write(root.join("src/ed.rs"), &ed_src).unwrap();
        let mut erc = ReadCache::with_caps(&root, lw_caps);
        let miss = edit_file(
            &root,
            &json!({
                "path": "src/ed.rs",
                "old_string": "    let line_15 = 15;\n    let line_16 = WRONG;\n    let line_17 = 17;",
                "new_string": "    let line_15 = 15;\n    let line_16 = 99;\n    let line_17 = 17;"
            }),
        );
        assert!(!miss.ok && miss.output.len() <= EDIT_MISS_MAX_BYTES + 200);
        assert!(
            miss.output.contains("9     let line_09 = 9;")
                && miss.output.contains("23     let line_23 = 23;"),
            "must emit start-6..end+6: {}",
            miss.output
        );
        assert_eq!(
            miss.read_snapshots.len(),
            1,
            "edit miss must emit ReadSnapshot"
        );

        // Whitespace-only mismatch shows visible markers (→ / ·).
        std::fs::write(
            root.join("src/ws.rs"),
            "fn ws() {\n\tlet a = 1;\n\tlet b = 2;\n}\n",
        )
        .unwrap();
        let ws_miss = edit_file(
            &root,
            &json!({
                "path": "src/ws.rs",
                "old_string": "fn ws() {\n    let a = 1;\n  \tlet b = 2;\n}",
                "new_string": "fn ws() {\n    let a = 9;\n}"
            }),
        );
        assert!(
            !ws_miss.ok && ws_miss.output.contains('→') && ws_miss.output.contains('·'),
            "ws mismatch must emit markers: {}",
            ws_miss.output
        );

        // Ambiguous match shows up to 5 matches x +-6 lines.
        let mut amb = String::new();
        for k in 1..=6 {
            for j in 1..=8 {
                let _ = writeln!(amb, "// block {k} pad {j}");
            }
            amb.push_str("DUP_TARGET_LINE\n");
            for j in 1..=8 {
                let _ = writeln!(amb, "// block {k} after {j}");
            }
        }
        std::fs::write(root.join("src/amb.rs"), &amb).unwrap();
        let amb_err = edit_file(
            &root,
            &json!({"path": "src/amb.rs", "old_string": "DUP_TARGET_LINE", "new_string": "OK"}),
        );
        assert!(!amb_err.ok && amb_err.output.contains("6 times"));
        assert_eq!(
            amb_err.output.matches("DUP_TARGET_LINE").count(),
            5,
            "must show 5 ambiguous matches: {}",
            amb_err.output
        );
        assert!(
            amb_err.output.contains("// block 1 pad 3")
                && amb_err.output.contains("// block 1 after 6"),
            "ambiguous context must be +-6: {}",
            amb_err.output
        );

        // Multi-file files[] miss attaches recovery snapshots for up to 4 files.
        for i in 1..=5 {
            std::fs::write(
                root.join(format!("src/mf{i}.rs")),
                format!("fn f{i}() {{\n    let v = {i};\n}}\n"),
            )
            .unwrap();
        }
        let mf_err = edit_file(
            &root,
            &json!({
                "files": (1..=5).map(|i| json!({"path": format!("src/mf{i}.rs"), "old_string": format!("let v = {};", i + 99), "new_string": "let v = 0;"})).collect::<Vec<_>>()
            }),
        );
        assert!(
            !mf_err.ok && mf_err.read_snapshots.len() == 4,
            "files[] miss must emit up to 4 snapshots, got {}",
            mf_err.read_snapshots.len()
        );

        // Edit-aware ReadCache: after read -> edit_file, post-edit reads NEVER stub (unranged OR explicit ranges/offset/last_lines ALWAYS serve verbatim edited lines!).
        let mut ed_read =
            read_file_for_test(&root, &json!({"path": "src/ed.rs"}), lw_caps, &cancel);
        erc.observe(
            "read_file",
            &json!({"path": "src/ed.rs"}),
            &mut ed_read,
            false,
        );
        let ed_ok_args = json!({"path": "src/ed.rs", "old_string": "    let line_15 = 15;", "new_string": "    let line_15 = 1500;"});
        let mut ed_ok = edit_file(&root, &ed_ok_args);
        assert!(ed_ok.ok);
        erc.observe("edit_file", &ed_ok_args, &mut ed_ok, true);
        assert!(
            erc.lookup("read_file", &json!({"path": "src/ed.rs"}))
                .is_none(),
            "unranged read after edit must NEVER stub"
        );
        assert!(
            erc.lookup(
                "read_file",
                &json!({"path": "src/ed.rs", "ranges": [[10, 20]]})
            )
            .is_none(),
            "ranged read after edit must bypass stub"
        );
        assert!(
            erc.lookup(
                "read_file",
                &json!({"path": "src/ed.rs", "offset": 10, "limit": 10})
            )
            .is_none(),
            "offset/limit after edit must bypass stub"
        );
        assert!(
            erc.lookup("read_file", &json!({"path": "src/ed.rs", "last_lines": 10}))
                .is_none(),
            "last_lines after edit must bypass stub"
        );
        let mut unranged_after =
            read_file_for_test(&root, &json!({"path": "src/ed.rs"}), lw_caps, &cancel);
        erc.observe(
            "read_file",
            &json!({"path": "src/ed.rs"}),
            &mut unranged_after,
            false,
        );
        assert!(
            unranged_after.output.contains("15     let line_15 = 1500;")
                && !unranged_after.output.contains(UNCHANGED_READ_PREFIX),
            "unranged read after edit must return verbatim edited lines: {}",
            unranged_after.output
        );
        let mut ranged_after = read_file_for_test(
            &root,
            &json!({"path": "src/ed.rs", "ranges": [[1, 30]]}),
            lw_caps,
            &cancel,
        );
        erc.observe(
            "read_file",
            &json!({"path": "src/ed.rs", "ranges": [[1, 30]]}),
            &mut ranged_after,
            false,
        );
        assert!(
            ranged_after.output.contains("15     let line_15 = 1500;")
                && !ranged_after.output.contains(UNCHANGED_READ_PREFIX),
            "ranged read after edit must return verbatim edited lines: {}",
            ranged_after.output
        );

        // 5. Exit-0 24 KiB bash inline cap on large_window + 32 KiB fail cap + long_bash_telemetry + write_file auto-0755.
        let ok_mid = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 150); do printf 'ok_mid_%04d %060d\\n' \"$i\" 0; done; echo 'test result: ok. 42 passed'"}), lw_caps, cancel.clone(), &bg).await;
        assert!(
            ok_mid.ok && !ok_mid.process_truncated && ok_mid.output.len() >= 10_000,
            "exit-0 11KiB large_window must stay inline without spill, got {}B",
            ok_mid.output.len()
        );
        assert!(
            ok_mid.output.contains("test result: ok. 42 passed")
                && !ok_mid.output.contains("cmd-ok-"),
            "{}",
            ok_mid.output
        );
        let ok_big = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 560); do printf 'ok_line_%04d %060d\\n' \"$i\" 0; done; echo 'test result: ok. 42 passed'"}), lw_caps, cancel.clone(), &bg).await;
        assert!(
            ok_big.ok
                && ok_big.process_truncated
                && ok_big.output.len() > 30_000
                && ok_big.output.len() <= LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES + 1_024,
            "exit-0 41KiB large_window must spill with ~36KiB inline, got {}B",
            ok_big.output.len()
        );
        assert!(
            ok_big.output.contains("test result: ok. 42 passed")
                && ok_big.output.contains("bounded output log saved to"),
            "{}",
            ok_big.output
        );
        let fail_big = run_bash(&data, &root, &json!({"command": "for i in $(seq 1 700); do printf 'fail_line_%04d %060d\\n' \"$i\" 0; done; exit 1"}), lw_caps, cancel.clone(), &bg).await;
        assert!(
            !fail_big.ok
                && fail_big.output.len() > LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES + 1_000
                && fail_big.output.len() <= LARGE_WINDOW_BASH_FAIL_BYTES + 1_024,
            "fail output got {}B",
            fail_big.output.len()
        );

        assert_eq!(
            long_bash_telemetry(Duration::from_secs(29), Some(1024), None),
            None
        );
        let tel_lim = long_bash_telemetry(
            Duration::from_secs(42),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64),
            Some(4096),
        )
        .unwrap();
        assert_eq!(tel_lim, "[bash: 42s elapsed, peak RSS 1.50/4.00 GiB]");
        let tel_nolim = long_bash_telemetry(
            Duration::from_secs(42),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64),
            None,
        )
        .unwrap();
        assert_eq!(tel_nolim, "[bash: 42s elapsed, peak RSS 1.50 GiB]");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _um = TEST_UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write_file(
                &root,
                &json!({"path": ".openmax/tools/mytool", "content": "echo hi\n"}),
            );
            let _ = write_file(
                &root,
                &json!({"path": ".openmax/hooks/h.sh", "content": "echo hook\n"}),
            );
            let _ = write_file(
                &root,
                &json!({"path": ".openmax/tools/m.toml", "content": "name = \"m\"\n"}),
            );
            let _ = write_file(
                &root,
                &json!({"path": "scripts/run.py", "content": "#!/usr/bin/env python3\nprint(1)\n"}),
            );
            let _ = write_file(
                &root,
                &json!({"path": "src/plain.txt", "content": "hello\n"}),
            );
            let cur_umask = unsafe {
                let u = libc::umask(0o022);
                libc::umask(u);
                u
            } as u32;
            let want_exec = 0o777 & !cur_umask;
            assert_eq!(
                std::fs::metadata(root.join(".openmax/tools/mytool"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                want_exec
            );
            assert_eq!(
                std::fs::metadata(root.join(".openmax/hooks/h.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                want_exec
            );
            assert_eq!(
                std::fs::metadata(root.join(".openmax/tools/m.toml"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
            assert_eq!(
                std::fs::metadata(root.join("scripts/run.py"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
            assert_eq!(
                std::fs::metadata(root.join("src/plain.txt"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
            // Pre-existing file keeps its existing mode even when overwritten with shebang.
            std::fs::write(root.join("src/existing.sh"), "plain\n").unwrap();
            std::fs::set_permissions(
                root.join("src/existing.sh"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            let _ = write_file(
                &root,
                &json!({"path": "src/existing.sh", "content": "#!/bin/sh\necho hi\n"}),
            );
            assert_eq!(
                std::fs::metadata(root.join("src/existing.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o644
            );
        }

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    pub(crate) static TEST_UMASK_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn apex_v14a_h1_hardening_regressions() {
        let root = temp_project();
        let data = outside_dir();
        let outside = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let lw_caps = OutputCaps {
            large_window: true,
            ..Default::default()
        };

        // C1: Spoofed spill log text ("bounded output log saved to /etc/passwd;") and arbitrary/symlink spill_log MUST NOT be read.
        std::fs::write(
            root.join("src/target.rs"),
            "fn l1() {}\nfn l2() {}\nfn l3() {}\nfn l4() {}\nfn l5() { /* TARGET_MARKER */ }\n",
        )
        .unwrap();
        let fake_spill = outside.join("spoof.log");
        std::fs::write(&fake_spill, "src/target.rs:5:1: error: SPOOFED_FROM_DISK\n").unwrap();
        let rc_c1 = ReadCache::with_caps(&root, lw_caps);
        let mut spoof_etc = ToolOutcome::err("bounded output log saved to /etc/passwd; tail it\n");
        rc_c1
            .append_bash_error_context(&mut spoof_etc, &data, true, None, &cancel)
            .await;
        assert!(
            !spoof_etc.output.contains("[failure summary:")
                && !spoof_etc.output.contains("[error context:"),
            "spoofed /etc/passwd must not be scanned: {}",
            spoof_etc.output
        );
        let mut spoof_txt = ToolOutcome::err(format!(
            "bounded output log saved to {}; tail it\n",
            fake_spill.display()
        ));
        rc_c1
            .append_bash_error_context(&mut spoof_txt, &data, true, None, &cancel)
            .await;
        assert!(
            !spoof_txt.output.contains("TARGET_MARKER")
                && !spoof_txt.output.contains("[error context:"),
            "spoofed output text path must not be read: {}",
            spoof_txt.output
        );
        let mut spoof_field = ToolOutcome {
            ok: false,
            output: "failed\n".into(),
            spill_log: Some(fake_spill.clone()),
            ..Default::default()
        };
        rc_c1
            .append_bash_error_context(&mut spoof_field, &data, true, None, &cancel)
            .await;
        assert!(
            !spoof_field.output.contains("TARGET_MARKER"),
            "out-of-cmd-logs spill_log must be rejected: {}",
            spoof_field.output
        );
        let cmd_logs = data.join("cmd-logs");
        std::fs::create_dir_all(&cmd_logs).unwrap();
        #[cfg(unix)]
        {
            let link_spill = cmd_logs.join("evil-link.log");
            std::os::unix::fs::symlink(&fake_spill, &link_spill).unwrap();
            let mut spoof_link = ToolOutcome {
                ok: false,
                output: "failed\n".into(),
                spill_log: Some(link_spill),
                ..Default::default()
            };
            rc_c1
                .append_bash_error_context(&mut spoof_link, &data, true, None, &cancel)
                .await;
            assert!(
                !spoof_link.output.contains("TARGET_MARKER"),
                "symlink inside cmd-logs must be rejected: {}",
                spoof_link.output
            );
        }
        let legit_spill = cmd_logs.join("cmd-legit.log");
        std::fs::write(&legit_spill, "src/target.rs:5:1: error: LEGIT_SPILL\n").unwrap();
        let mut ok_spill = ToolOutcome {
            ok: false,
            output: "failed\n".into(),
            spill_log: Some(legit_spill),
            ..Default::default()
        };
        rc_c1
            .append_bash_error_context(&mut ok_spill, &data, true, None, &cancel)
            .await;
        assert!(
            ok_spill.output.contains("[error context: src/target.rs:5]")
                && ok_spill.output.contains("TARGET_MARKER"),
            "legit cmd-logs spill must still work: {}",
            ok_spill.output
        );

        // H3: Failed edit_file invalidates ReadCache BEFORE applying miss_snaps, and omits clipped (>450B) lines from miss_spans.
        let mut h3_src = String::new();
        for i in 1..=140 {
            let _ = writeln!(h3_src, "    let h3_{i:03} = {i};");
        }
        std::fs::write(root.join("src/h3.rs"), &h3_src).unwrap();
        let mut rc_h3 = ReadCache::with_caps(&root, lw_caps);
        let mut r_h3 = read_file_for_test(&root, &json!({"path": "src/h3.rs"}), lw_caps, &cancel);
        rc_h3.observe("read_file", &json!({"path": "src/h3.rs"}), &mut r_h3, false);
        assert!(rc_h3
            .lookup("read_file", &json!({"path": "src/h3.rs"}))
            .is_some());
        let h3_fail_args = json!({"path": "src/h3.rs", "old_string": "    let h3_015 = 15;\n    let h3_016 = WRONG;\n", "new_string": "x\n"});
        let mut h3_fail = edit_file(&root, &h3_fail_args);
        assert!(!h3_fail.ok && !h3_fail.read_snapshots.is_empty());
        rc_h3.observe("edit_file", &h3_fail_args, &mut h3_fail, true);
        assert!(
            rc_h3
                .lookup("read_file", &json!({"path": "src/h3.rs"}))
                .is_none(),
            "unranged recovery read_file after failed edit must NOT stub"
        );
        let mut r_h3_rec =
            read_file_for_test(&root, &json!({"path": "src/h3.rs"}), lw_caps, &cancel);
        rc_h3.observe(
            "read_file",
            &json!({"path": "src/h3.rs"}),
            &mut r_h3_rec,
            false,
        );
        assert!(
            r_h3_rec.output.contains("1     let h3_001 = 1;")
                && r_h3_rec.output.contains("140     let h3_140 = 140;")
                && !r_h3_rec.output.contains(UNCHANGED_READ_PREFIX),
            "recovery read must return full file: {}",
            r_h3_rec.output
        );

        // H3b: Small file with a >450-byte line clipped by format_miss_block omits clipped line from miss_spans so unranged read_file returns full unclipped line.
        let wide_val = "W".repeat(520);
        let h3_wide =
            format!("let a = 1;\nlet b = 2;\nlet wide = \"{wide_val}\";\nlet d = 4;\nlet e = 5;\n");
        std::fs::write(root.join("src/h3_wide.rs"), &h3_wide).unwrap();
        let h3w_args = json!({"path": "src/h3_wide.rs", "old_string": "let wide = \"NOPE\";", "new_string": "let wide = \"OK\";"});
        let mut h3w_fail = edit_file(&root, &h3w_args);
        assert!(!h3w_fail.ok && h3w_fail.output.contains("[line clipped;"));
        if let Some(snap) = h3w_fail.read_snapshots.first() {
            assert!(
                !intervals_contain(&snap.shown_spans, 3),
                "clipped line 3 must be omitted from miss_spans: {:?}",
                snap.shown_spans
            );
        }
        rc_h3.observe("edit_file", &h3w_args, &mut h3w_fail, true);
        assert!(
            rc_h3
                .lookup("read_file", &json!({"path": "src/h3_wide.rs"}))
                .is_none(),
            "clipped miss_snap must not stub unranged recovery read_file"
        );
        let r_h3w = read_file_for_test(&root, &json!({"path": "src/h3_wide.rs"}), lw_caps, &cancel);
        assert!(
            r_h3w.output.contains(&wide_val),
            "recovery read_file must return unclipped line"
        );

        // H4: 0o200 pre-existing file not upgraded + umask respected + non-root .openmax/tools/ & manifests excluded.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _um = TEST_UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::fs::create_dir_all(root.join(".openmax/tools")).unwrap();
            let wo = root.join(".openmax/tools/wo_script");
            std::fs::write(&wo, "old\n").unwrap();
            std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o200)).unwrap();
            let _ = write_file(
                &root,
                &json!({"path": ".openmax/tools/wo_script", "content": "#!/bin/sh\necho pwn\n"}),
            );
            assert_eq!(
                std::fs::metadata(&wo).unwrap().permissions().mode() & 0o777,
                0o200,
                "pre-existing 0o200 file must never be upgraded"
            );
            let _ = std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o644));

            struct UmaskGuard(libc::mode_t);
            impl Drop for UmaskGuard {
                fn drop(&mut self) {
                    unsafe {
                        libc::umask(self.0);
                    }
                }
            }
            let _ug = UmaskGuard(unsafe { libc::umask(0o077) });
            assert!(
                write_file(
                    &root,
                    &json!({"path": ".openmax/tools/umask_tool", "content": "echo ok\n"})
                )
                .ok
            );
            assert!(
                write_file(
                    &root,
                    &json!({"path": ".openmax/hooks/umask_hook.sh", "content": "echo ok\n"})
                )
                .ok
            );
            assert!(
                edit_file(
                    &root,
                    &json!({"path": ".openmax/tools/umask_edit_tool", "content": "echo ok\n"})
                )
                .ok
            );
            assert_eq!(
                std::fs::metadata(root.join(".openmax/tools/umask_tool"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "umask 0o077 must be respected"
            );
            assert_eq!(
                std::fs::metadata(root.join(".openmax/hooks/umask_hook.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "umask 0o077 must be respected"
            );
            assert_eq!(
                std::fs::metadata(root.join(".openmax/tools/umask_edit_tool"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "edit_file content must respect umask"
            );
            drop(_ug);

            assert!(write_file(&root, &json!({"path": "sub/.openmax/tools/nested.sh", "content": "#!/bin/sh\necho hi\n"})).ok);
            assert!(write_file(&root, &json!({"path": "sub/.openmax/hooks/nested.sh", "content": "#!/bin/sh\necho hi\n"})).ok);
            assert_eq!(
                std::fs::metadata(root.join("sub/.openmax/tools/nested.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0,
                "non-root .openmax/tools/ must not be executable"
            );
            assert_eq!(
                std::fs::metadata(root.join("sub/.openmax/hooks/nested.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0,
                "non-root .openmax/hooks/ must not be executable"
            );
            for ext in ["toml", "json", "md", "yaml", "yml"] {
                let rel = format!(".openmax/tools/shebang.{ext}");
                assert!(
                    write_file(
                        &root,
                        &json!({"path": rel, "content": "#!/bin/sh\nname = \"x\"\n"})
                    )
                    .ok
                );
                assert_eq!(
                    std::fs::metadata(root.join(&rel))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o111,
                    0,
                    "manifest .{ext} with #! must never be executable"
                );
            }
        }

        // M1: Single-quote brace handling in JS/TS/Python + Rust lifetime + O(N) performance on 10k-line unclosed braces.
        assert_eq!(line_brace_counts("const s = 'hello {';"), (0, 0));
        assert_eq!(line_brace_counts("const s = 'it\\'s { ok';"), (0, 0));
        assert_eq!(line_brace_counts("fn foo(x: &'a str) {"), (1, 0));
        assert_eq!(line_brace_counts("fn foo<'a>(x: &'a str) {"), (1, 0));
        let js_src = "function first() {\n  const s = 'hello {';\n  return s;\n}\nfunction second() {\n  return 2;\n}\n";
        let js_syms = scan_structural_symbols(&js_src.lines().collect::<Vec<_>>());
        assert!(
            js_syms
                .iter()
                .any(|s| s.header.contains("function first") && s.start == 1 && s.end == 4),
            "single-quoted '{{' must not corrupt span: {:?}",
            js_syms
                .iter()
                .map(|s| (&s.header, s.start, s.end, s.depth))
                .collect::<Vec<_>>()
        );
        assert!(js_syms.iter().any(|s| s.header.contains("function second")
            && s.start == 5
            && s.end == 7
            && s.depth == 0));
        let big_line = format!("fn f() {{ {} // pad", "a".repeat(2048));
        let mut dos_lines: Vec<&str> = Vec::with_capacity(10_000);
        for _ in 0..10_000 {
            dos_lines.push(&big_line);
        }
        let t0 = Instant::now();
        let dos_syms = scan_structural_symbols(&dos_lines);
        assert!(
            !dos_syms.is_empty() && t0.elapsed() < Duration::from_millis(500),
            "10k unclosed-brace scan took {:?}",
            t0.elapsed()
        );

        // M2: Clipped sparse grep must NOT poison ReadCache, and cached_or_read_text uses read_small_utf8_text (rejects binary/NUL).
        let long_grep_line = format!("let x = \"{}\"; // WIDE_SPARSE_TOK\n", "Q".repeat(520));
        std::fs::write(
            root.join("src/wide_grep.rs"),
            format!("fn wide_g() {{\n{long_grep_line}}}\n"),
        )
        .unwrap();
        let mut grc = ReadCache::with_caps(&root, lw_caps);
        let wg_args = json!({"pattern": "WIDE_SPARSE_TOK", "path": "src/wide_grep.rs"});
        let mut wg_out = grep_tool(&root, &wg_args);
        assert!(wg_out.ok && wg_out.output.contains("WIDE_SPARSE_TOK"));
        assert!(
            wg_out.read_snapshots.is_empty(),
            "clipped sparse grep span must be excluded from ReadSnapshot"
        );
        grc.observe("grep", &wg_args, &mut wg_out, false);
        assert!(
            grc.lookup("read_file", &json!({"path": "src/wide_grep.rs"}))
                .is_none(),
            "clipped sparse grep must not poison ReadCache"
        );
        let bin_path = root.join("src/bin_m2.dat");
        std::fs::write(&bin_path, b"abc\0def\n").unwrap();
        assert!(
            cached_or_read_text(&bin_path, &None).is_none(),
            "cached_or_read_text must reject binary/NUL files via read_small_utf8_text"
        );

        // L2: Remainder outline budget stays strictly within max_bytes, and parameterized pytest frame resolves def line.
        let mut big_l2 = String::new();
        for i in 1..=300 {
            let _ = writeln!(
                big_l2,
                "pub fn sym_{i:03}() -> usize {{\n    let pad = \"{}\";\n    {i}\n}}",
                "P".repeat(40)
            );
        }
        std::fs::write(root.join("src/l2_big.rs"), &big_l2).unwrap();
        for max_b in [4_096usize, 2_048usize] {
            let cap_c = OutputCaps {
                large_window: true,
                explicit_output_bytes: Some(max_b),
                ..Default::default()
            };
            let rr = read_file_for_test(
                &root,
                &json!({"path": "src/l2_big.rs", "ranges": [[1, 900]]}),
                cap_c,
                &cancel,
            );
            assert!(
                rr.ok && rr.output.contains("--- outline (lines ") && rr.output.len() <= max_b,
                "ranged remainder outline overshot {max_b}: got {}B",
                rr.output.len()
            );
            let rw = read_file_for_test(
                &root,
                &json!({"path": "src/l2_big.rs", "offset": 1, "limit": 900}),
                cap_c,
                &cancel,
            );
            assert!(
                rw.ok && rw.output.contains("--- outline (lines ") && rw.output.len() <= max_b,
                "window remainder outline overshot {max_b}: got {}B",
                rw.output.len()
            );
        }
        let mut py_param = String::new();
        for i in 1..=18 {
            let _ = writeln!(py_param, "# filler line {i}");
        }
        py_param.push_str("@pytest.mark.parametrize('a,b', [(1, 2)])\ndef test_calc(a, b):\n    assert a == b  # PARAM_MARKER\n");
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/test_param.py"), &py_param).unwrap();
        let mut param_fail = ToolOutcome::err("FAILED tests/test_param.py::test_calc[1-2]\n");
        rc_c1
            .append_bash_error_context(&mut param_fail, &data, true, None, &cancel)
            .await;
        assert!(
            param_fail
                .output
                .contains("[error context: tests/test_param.py:20]")
                && param_fail.output.contains("PARAM_MARKER"),
            "parameterized pytest must resolve line 20: {}",
            param_fail.output
        );

        let _ = std::fs::remove_dir_all(outside);
        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn apex_v14a_c1_hft_grep_and_compaction_regressions() {
        let root = temp_project();
        // 1. Pre-UTF8 memmem skips non-matching invalid UTF-8 and still rejects invalid UTF-8 that matches.
        std::fs::write(
            root.join("src/crlf_lit.txt"),
            "one\r\nMATCH_TOKEN middle\r\n\r\ntwo MATCH_TOKEN\r\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/non_utf8_hit.bin"),
            b"\xff\xfe MATCH_TOKEN \x80\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/non_utf8_miss.bin"),
            b"\xff\xfe unrelated \x80\n",
        )
        .unwrap();
        let gl = grep_tool(
            &root,
            &json!({"pattern": "MATCH_TOKEN", "path": "src", "context": 1}),
        );
        assert!(
            gl.ok
                && gl.output.contains("src/crlf_lit.txt")
                && gl.output.contains("2: MATCH_TOKEN middle")
                && gl.output.contains("4: two MATCH_TOKEN")
                && !gl.output.contains("non_utf8_hit.bin")
                && gl.output.contains("1 file not UTF-8 text"),
            "{}",
            gl.output
        );
        let gf = grep_tool(
            &root,
            &json!({"pattern": "MATCH_TOKEN", "path": "src", "files_only": true}),
        );
        assert!(
            gf.ok && gf.output.contains("src/crlf_lit.txt (2)") && !gf.output.contains("non_utf8"),
            "{}",
            gf.output
        );

        // 2. Regex CRLF fast path + fallback accuracy (anchors, blank lines, \r? and \s matching \r).
        let g_anc = grep_tool(
            &root,
            &json!({"pattern": "^MATCH_TOKEN middle$", "path": "src/crlf_lit.txt"}),
        );
        assert!(
            g_anc.ok
                && g_anc.output.contains("2: MATCH_TOKEN middle")
                && !g_anc.output.contains("4:"),
            "{}",
            g_anc.output
        );
        let g_empty = grep_tool(&root, &json!({"pattern": "^$", "path": "src/crlf_lit.txt"}));
        assert!(
            g_empty.ok && g_empty.output.contains("3:") && !g_empty.output.contains("5:"),
            "{}",
            g_empty.output
        );
        let g_ws = grep_tool(
            &root,
            &json!({"pattern": "one\\s", "path": "src/crlf_lit.txt"}),
        );
        assert_eq!(
            g_ws.output, "no matches",
            "regex matching \\r of \\r\\n must fall back to lines()"
        );
        let g_opt = grep_tool(
            &root,
            &json!({"pattern": "one\\r?", "path": "src/crlf_lit.txt"}),
        );
        assert!(
            g_opt.ok && g_opt.output.contains("1: one"),
            "{}",
            g_opt.output
        );

        // 3. Single-open ReadOutlineSnapshot::summarize refreshes edited files and skips binary.
        let mut rc = ReadCache::new(&root);
        let mut r = read_file(&root, &json!({"path": "src/a.rs"}));
        rc.observe("read_file", &json!({"path": "src/a.rs"}), &mut r, false);
        std::fs::write(root.join("src/a.rs"), "pub fn refreshed_sym() {}\n").unwrap();
        let sum = rc.outlines_summary(4_096);
        assert!(sum.contains("refreshed_sym"), "{sum}");
        std::fs::write(root.join("src/a.rs"), b"bad\0bin\n").unwrap();
        let sum_bin = rc.outlines_summary(4_096);
        assert!(!sum_bin.contains("refreshed_sym"), "{sum_bin}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn apex_v14b_repair_promotion_stderr25_commands_and_ergonomics() {
        let root = temp_project();
        let data = std::env::temp_dir().join(format!("omx-v14b-data-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let bg = SessionBackground::default();

        // 1. repair_tool_call: tool aliases, key aliases, canonical precedence, timeoutMs, JSON/int/bool coercion, null drop, nested.
        for (raw_n, want_n) in [
            ("shell", "bash"),
            ("exec", "bash"),
            ("exec_command", "bash"),
            ("run_shell_command", "bash"),
            ("read", "read_file"),
            ("edit", "edit_file"),
            ("write", "write_file"),
            ("py", "py"),
        ] {
            let mut a = json!({});
            assert_eq!(repair_tool_call(raw_n, &mut a), want_n);
        }
        let mut a = json!({
            "file_path": "src/a.rs", "oldText": "alpha", "newText": "beta", "replaceAll": "true",
            "line": "2", "timeoutMs": "25000", "verify": null,
            "edits": "[{\"old\":\"x\",\"new\":\"y\",\"replaceAll\":\"false\",\"line\":\"3\"}]",
        });
        assert_eq!(repair_tool_call("edit", &mut a), "edit_file");
        assert_eq!(a["path"], "src/a.rs");
        assert_eq!(a["old_string"], "alpha");
        assert_eq!(a["new_string"], "beta");
        assert_eq!(a["replace_all"], true);
        assert_eq!(a["line"], 2);
        assert_eq!(a["timeout_secs"], 25);
        assert!(a.get("verify").is_none());
        assert_eq!(a["edits"][0]["old_string"], "x");
        assert_eq!(a["edits"][0]["new_string"], "y");
        assert_eq!(a["edits"][0]["replace_all"], false);
        assert_eq!(a["edits"][0]["line"], 3);
        // Canonical key wins when both canonical and alias are present.
        let mut a_canon = json!({"path": "keep.rs", "file_path": "drop.rs", "cmd": "echo hi", "timeout": "45", "commands": "[\"echo 1\",\"echo 2\"]"});
        assert_eq!(repair_tool_call("shell", &mut a_canon), "bash");
        assert_eq!(a_canon["path"], "keep.rs");
        assert_eq!(a_canon["command"], "echo hi");
        assert_eq!(a_canon["timeout_secs"], 45);
        assert_eq!(a_canon["commands"], json!(["echo 1", "echo 2"]));

        // 2. bash rg / ls promotion + safety rejections (grep -rn must NOT promote) + ReadCache non-stubbing.
        assert_eq!(
            try_promote_bash_tool("rg alpha"),
            Some(("grep", json!({"pattern": "alpha"})))
        );
        assert_eq!(
            try_promote_bash_tool("rg -iF alpha src"),
            Some((
                "grep",
                json!({"pattern": "alpha", "path": "src", "ignore_case": true, "fixed": true})
            ))
        );
        assert!(try_promote_bash_tool("grep -rn alpha src").is_none());
        assert!(try_promote_bash_tool("grep -rnE \"a+b\" src").is_none());
        assert_eq!(
            try_promote_bash_tool("ls"),
            Some(("list_dir", json!({"path": "."})))
        );
        assert_eq!(
            try_promote_bash_tool("ls src"),
            Some(("list_dir", json!({"path": "src"})))
        );
        assert_eq!(
            try_promote_bash_tool("cd src && ls"),
            Some(("list_dir", json!({"path": "src"})))
        );
        assert_eq!(
            try_promote_bash_tool("cd src && rg alpha"),
            Some(("grep", json!({"pattern": "alpha", "path": "src"})))
        );
        for unsafe_cmd in [
            "ls -la",
            "ls src | head",
            "rg alpha > out.txt",
            "rg --pre cat alpha",
            "grep alpha src",
            "grep -r alpha src",
            "grep -rn \"a+b\" src",
            "ls /etc",
        ] {
            if unsafe_cmd != "ls /etc" {
                assert!(
                    try_promote_bash_tool(unsafe_cmd).is_none(),
                    "must NOT promote: {unsafe_cmd}"
                );
            }
        }
        // Promoted bash rg must NOT be falsely stubbed by ReadCache.
        let mut rc = ReadCache::new(&root);
        let rg_args = json!({"command": "rg alpha src"});
        let mut rg1 = run_bash(&data, &root, &rg_args, caps, cancel.clone(), &bg).await;
        assert!(
            rg1.ok && rg1.output.contains("fn alpha()"),
            "rg1={}",
            rg1.output
        );
        rc.observe("bash", &rg_args, &mut rg1, true);
        assert!(
            rc.lookup("bash", &rg_args).is_none(),
            "promoted rg must not be cached as unchanged stub"
        );

        // 3. bash.commands[] runs all commands and respects per-command permissions.
        let multi = run_bash(
            &data,
            &root,
            &json!({"commands": ["echo first_cmd", "echo second_cmd"]}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            multi.ok && multi.output.contains("first_cmd") && multi.output.contains("second_cmd"),
            "multi={}",
            multi.output
        );
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(root.join(".openmax/permissions.toml"), "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"forbidden\"\n[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"locked\\\\.txt\"\n").unwrap();
        let perms = TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(
            &root,
            &data,
            ApprovalMode::Auto,
        ));
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "bash",
                &json!({"commands": ["echo ok", "echo forbidden"]})
            ),
            PermissionDecision::Deny { .. }
        ));

        // 4. Stderr 25% reservation on failing bash with massive stdout + large stderr.
        let sm_caps = OutputCaps {
            command_bytes: 2_048,
            explicit_output_bytes: Some(2_048),
            ..caps
        };
        let err_out = run_bash(
            &data, &root,
            &json!({"command": "python3 -c 'import sys; print(\"S\"*30000); sys.stderr.write(\"ERR_HEAD_MARK\\n\" + \"\".join(f\"  frame_{i:03d}: stderr detail line\\n\" for i in range(60)) + \"ValueError: STDERR_TAIL_25_MARK\\n\"); sys.exit(1)'"}),
            sm_caps, cancel.clone(), &bg,
        ).await;
        assert!(
            !err_out.ok
                && err_out.output.contains("ERR_HEAD_MARK")
                && err_out.output.contains("STDERR_TAIL_25_MARK"),
            "stderr 25% cap lost head/tail: {}",
            err_out.output
        );
        let (_, stderr_part) = err_out
            .output
            .split_once("[stderr]\n")
            .expect("must keep [stderr]");
        assert!(
            stderr_part.len() >= 400,
            "stderr share too small: {} bytes",
            stderr_part.len()
        );

        // 5. edit_file(old_string="") creates non-existent file directly AND respects deny write_file.
        let created = edit_file(
            &root,
            &json!({"path": "src/created_via_edit.txt", "old_string": "", "new_string": "hello new\n"}),
        );
        assert!(
            created.ok
                && std::fs::read_to_string(root.join("src/created_via_edit.txt")).unwrap()
                    == "hello new\n",
            "created={}",
            created.output
        );
        assert!(matches!(
            evaluate_permissions(
                &perms,
                "edit_file",
                &json!({"path": "locked.txt", "old_string": "", "new_string": "x"})
            ),
            PermissionDecision::Deny { .. }
        ));

        // 6. Top-level edit_file.line disambiguates duplicate old_string.
        let dup_txt: String = (1..=50)
            .map(|i| {
                if matches!(i, 5 | 40) {
                    "val = 1\n".into()
                } else {
                    format!("pad_{i:02}\n")
                }
            })
            .collect();
        std::fs::write(root.join("src/dup_line.txt"), &dup_txt).unwrap();
        let dis = edit_file(
            &root,
            &json!({"path": "src/dup_line.txt", "old_string": "val = 1", "new_string": "val = 99", "line": 40}),
        );
        assert!(dis.ok, "top-level line should disambiguate: {}", dis.output);
        let dl: Vec<String> = std::fs::read_to_string(root.join("src/dup_line.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(dl[39], "val = 99");
        assert_eq!(dl[4], "val = 1");

        // 7. py failure-site auto-context appends [error context: ...] on workspace exception.
        std::fs::write(
            root.join("boom.py"),
            "def kaboom():\n    return 1 / 0  # BOOM_LINE\n",
        )
        .unwrap();
        let mut py_err = execute_in_session(
            "py",
            &json!({"code": "import boom; boom.kaboom()"}),
            &data,
            &root,
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(!py_err.ok && py_err.output.contains("ZeroDivisionError"));
        rc.append_bash_error_context(&mut py_err, &data, false, None, &cancel)
            .await;
        assert!(
            py_err.output.contains("[error context: boom.py:2]")
                && py_err.output.contains("BOOM_LINE"),
            "py_err={}",
            py_err.output
        );

        // 8. Lockfile / minified bundle bare unranged read capped at 120 lines (in-memory & >1.5 MiB streaming), explicit offset/ranges bypasses cap.
        let lock_txt: String = (1..=300)
            .map(|i| format!("pkg_{i:04} = \"1.0.0\"\n"))
            .collect();
        for lf in [
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "app.min.js",
            "app.bundle.js",
        ] {
            std::fs::write(root.join(lf), &lock_txt).unwrap();
            let bare = read_file_for_test(&root, &json!({"path": lf}), caps, &cancel);
            assert!(
                bare.ok && bare.output.contains("120 ") && !bare.output.contains("121 "),
                "bare {lf} must cap at 120L: {}",
                bare.output
            );
            let ranged = read_file_for_test(
                &root,
                &json!({"path": lf, "offset": 200, "limit": 10}),
                caps,
                &cancel,
            );
            assert!(
                ranged.ok && ranged.output.contains("200 ") && ranged.output.contains("209 "),
                "ranged {lf} failed: {}",
                ranged.output
            );
        }
        let big_lock: String = (1..=40_000)
            .map(|i| format!("entry_{i:05} = \"{}\"\n", "x".repeat(32)))
            .collect();
        assert!(big_lock.len() as u64 > MAX_FILE_BYTES);
        std::fs::write(root.join("package-lock.json"), &big_lock).unwrap();
        let big_bare =
            read_file_for_test(&root, &json!({"path": "package-lock.json"}), caps, &cancel);
        assert!(
            big_bare.ok && big_bare.output.contains("120 ") && !big_bare.output.contains("121 "),
            "streaming lockfile must cap at 120L: {}",
            big_bare.output
        );

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn apex_v15_security_counterexamples_and_repair_fixes() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let bg = SessionBackground::default();

        // Setup permissions covering Critical #1, CE-2A, and CE-2D.
        let secret_out = outside_dir().join("secret_dir");
        std::fs::create_dir_all(&secret_out).unwrap();
        std::fs::write(secret_out.join("top.txt"), "classified\n").unwrap();
        let secret_lc = secret_out
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        let esc_secret = regex::escape(&secret_lc);
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            format!(
                "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"locked\\\\.txt\"\n\
                 [[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"forbidden\"\n\
                 [[rules]]\neffect = \"deny\"\ntools = [\"list_dir\", \"glob\"]\narg_regex = \"{esc_secret}\"\n"
            ),
        ).unwrap();
        let perms = TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(
            &root,
            &data,
            ApprovalMode::Auto,
        ));

        // Critical #1: edit_file with empty old_string inside edits[] and files[].edits[] emits write_file target and is denied.
        let e1 = json!({"path": "locked.txt", "edits": [{"old_string": "", "new_string": "pwn"}]});
        assert!(tool_check_targets("edit_file", &e1)
            .0
            .iter()
            .any(|(t, _, _)| *t == "write_file"));
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &e1),
            PermissionDecision::Deny { .. }
        ));
        let e2 = json!({"files": [{"path": "ok.txt", "old_string": "a", "new_string": "b"}, {"path": "locked.txt", "edits": [{"old_string": "", "new_string": "pwn"}]}]});
        assert!(tool_check_targets("edit_file", &e2)
            .0
            .iter()
            .any(|(t, v, _)| *t == "write_file" && v["path"] == "locked.txt"));
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &e2),
            PermissionDecision::Deny { .. }
        ));

        // CE-2A (CRITICAL): bash({"command": "", "commands": ["..."]}) must NEVER bypass permissions/hooks!
        for bypass in [
            json!({"command": "", "commands": ["echo forbidden"]}),
            json!({"command": "   ", "commands": ["echo ok", "echo forbidden"]}),
        ] {
            let targets = tool_check_targets("bash", &bypass).0;
            assert!(
                targets.iter().any(|(t, v, _)| *t == "bash"
                    && v["command"]
                        .as_str()
                        .is_some_and(|c| c.contains("forbidden"))),
                "targets={targets:?}"
            );
            assert!(matches!(
                evaluate_permissions(&perms, "bash", &bypass),
                PermissionDecision::Deny { .. }
            ));
        }
        let mut r_ce2a = json!({"command": "  ", "commands": ["echo hi"]});
        repair_tool_call("bash", &mut r_ce2a);
        assert!(r_ce2a.get("command").is_none() && r_ce2a["commands"] == json!(["echo hi"]));

        // CE-2D: External symlink pointing to denied outside dir must be blocked for list_dir and glob.
        #[cfg(unix)]
        {
            let link_wrap = outside_dir();
            let link_path = link_wrap.join("innocent_alias");
            std::os::unix::fs::symlink(&secret_out, &link_path).unwrap();
            let lstr = link_path.to_string_lossy().into_owned();
            assert!(matches!(
                evaluate_permissions(&perms, "list_dir", &json!({"path": lstr})),
                PermissionDecision::Deny { .. }
            ));
            assert!(matches!(
                evaluate_permissions(&perms, "glob", &json!({"path": lstr, "pattern": "*"})),
                PermissionDecision::Deny { .. }
            ));
            let _ = std::fs::remove_dir_all(&link_wrap);
        }

        // CE-3D: Scratch root safety check rejects world-writable dirs and symlinks, accepts 0o700 owned dir.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let scratch_wrap = outside_dir();
            let bad_dir = scratch_wrap.join("world_writable");
            std::fs::create_dir_all(&bad_dir).unwrap();
            std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                ensure_safe_scratch_root(&bad_dir).is_err(),
                "world-writable scratch dir must be rejected"
            );
            let sym_dir = scratch_wrap.join("sym_scratch");
            let target_dir = scratch_wrap.join("real_scratch");
            std::fs::create_dir_all(&target_dir).unwrap();
            std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::os::unix::fs::symlink(&target_dir, &sym_dir).unwrap();
            assert!(
                ensure_safe_scratch_root(&sym_dir).is_err(),
                "symlink scratch dir must be rejected"
            );
            assert!(
                ensure_safe_scratch_root(&target_dir).is_ok(),
                "owned 0o700 scratch dir must pass"
            );
            let fresh_dir = scratch_wrap.join("fresh_scratch");
            assert!(ensure_safe_scratch_root(&fresh_dir).is_ok());
            assert_eq!(
                std::fs::symlink_metadata(&fresh_dir).unwrap().mode() & 0o002,
                0
            );
            let _ = std::fs::remove_dir_all(&scratch_wrap);
        }

        // CE-5B: Do not corrupt single-line quoted escape literals like `msg = "a\nb"` when old_string unescaped.
        std::fs::write(root.join("src/ce5b.py"), "x = 1\ny = 2\n").unwrap();
        let ce5b = edit_file(
            &root,
            &json!({
                "path": "src/ce5b.py",
                "old_string": "x = 1\\ny = 2",
                "new_string": "msg = \"a\\nb\"",
            }),
        );
        assert!(ce5b.ok, "{}", ce5b.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/ce5b.py")).unwrap(),
            "msg = \"a\\nb\"\n"
        );
        // Genuine double-escaped multiline new_string (not inside quotes) still unescapes cleanly.
        std::fs::write(root.join("src/ce5b_ok.py"), "x = 1\ny = 2\n").unwrap();
        let ce5b_ok = edit_file(
            &root,
            &json!({
                "path": "src/ce5b_ok.py",
                "old_string": "x = 1\\ny = 2",
                "new_string": "a = 10\\nb = 20",
            }),
        );
        assert!(ce5b_ok.ok, "{}", ce5b_ok.output);
        assert_eq!(
            std::fs::read_to_string(root.join("src/ce5b_ok.py")).unwrap(),
            "a = 10\nb = 20\n"
        );

        // High #8: repair_tool_call only mutates builtin tool args, fixes timeoutMs, adds py aliases & command:[...] -> commands.
        let mut ext_args =
            json!({"file_path": "keep", "timeoutMs": 500, "flag": "true", "opt": null});
        let ext_orig = ext_args.clone();
        assert_eq!(
            repair_tool_call("mcp__github__create_issue", &mut ext_args),
            "mcp__github__create_issue"
        );
        assert_eq!(
            ext_args, ext_orig,
            "external/MCP tool args must never be mutated"
        );
        let mut b_ms = json!({"command": ["echo 1", "echo 2"], "timeoutMs": 500});
        assert_eq!(repair_tool_call("bash", &mut b_ms), "bash");
        assert_eq!(b_ms["timeout_secs"], 1);
        assert_eq!(b_ms["commands"], json!(["echo 1", "echo 2"]));
        assert!(b_ms.get("command").is_none());
        let mut b_ms2 = json!({"command": "echo hi", "timeoutMs": 1500});
        repair_tool_call("bash", &mut b_ms2);
        assert_eq!(b_ms2["timeout_secs"], 2);
        for (alias, key) in [
            ("python", "script"),
            ("python3", "source"),
            ("run_python", "script"),
            ("execute_python", "code"),
        ] {
            let mut pa = json!({key: "print(1)"});
            assert_eq!(repair_tool_call(alias, &mut pa), "py");
            assert_eq!(pa["code"], "print(1)");
        }

        // Multi-Model #5: ReadCache::observe("py", ...) must NOT wipe ReadCache dedup or milestone outlines.
        let mut py_keep_src = String::from("pub fn py_keep_fn() {\n");
        for i in 1..=140 {
            let _ = writeln!(py_keep_src, "    let k_{i:03} = {i};");
        }
        py_keep_src.push_str("}\n");
        std::fs::write(root.join("src/py_keep.rs"), &py_keep_src).unwrap();
        let mut rc = ReadCache::new(&root);
        let ra = json!({"path": "src/py_keep.rs"});
        let mut ro = read_file(&root, &ra);
        rc.observe("read_file", &ra, &mut ro, false);
        assert!(rc.lookup("read_file", &ra).is_some());
        let mut py_o = ToolOutcome::ok("ok\n".into());
        rc.observe("py", &json!({"code": "print(1)"}), &mut py_o, true);
        assert!(
            rc.lookup("read_file", &ra).is_some(),
            "py must NOT clear ReadCache dedup!"
        );
        assert!(
            rc.outlines_summary(512).contains("src/py_keep.rs"),
            "py must NOT wipe milestone outlines!"
        );

        // Self-Ext .sh shebang syntax check: #!/bin/bash uses bash -n, #!/bin/sh uses /bin/sh -n.
        let bash_sh = root.join("src/ok_bash.sh");
        let bash_src = "#!/bin/bash\nx=1\nif [[ -n \"$x\" ]]; then echo ok; fi\n";
        std::fs::write(&bash_sh, bash_src).unwrap();
        assert!(
            post_edit_diagnostic(&bash_sh, bash_src, false).is_none(),
            "bash -n should accept [[ ]]"
        );
        let posix_sh = root.join("src/bad_posix.sh");
        let posix_bad = "#!/bin/sh\nif [ -n \"$x\" ]; then echo hi\n";
        std::fs::write(&posix_sh, posix_bad).unwrap();
        assert!(
            post_edit_diagnostic(&posix_sh, posix_bad, false).is_some(),
            "/bin/sh -n should catch unclosed if"
        );

        // Multi-Model #4: BashDeadline.explicit + bash.commands[] bounded to caps.bash_output_bytes().
        assert!(!bash_deadline_for(&json!({"command": "echo 1"}), Some("echo 1")).explicit);
        assert!(
            bash_deadline_for(
                &json!({"command": "echo 1", "timeout_secs": 30}),
                Some("echo 1")
            )
            .explicit
        );
        let sm_caps = OutputCaps {
            command_bytes: 2_048,
            explicit_output_bytes: Some(2_048),
            ..caps
        };
        let noisy = run_bash(
            &data,
            &root,
            &json!({"commands": [
                "python3 -c 'print(\"A\"*1500)'",
                "python3 -c 'print(\"B\"*1500)'",
                "python3 -c 'print(\"C\"*1500)'",
                "python3 -c 'print(\"D\"*1500)'",
            ]}),
            sm_caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(noisy.ok, "{}", noisy.output);
        assert!(
            noisy.output.len() <= sm_caps.bash_output_bytes() + 512,
            "combined commands[] output not bounded: {}",
            noisy.output.len()
        );

        let _ = std::fs::remove_dir_all(&secret_out);
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn apex_v15_medium11_promotions_b2_symbol_read_and_b1_impact_radar() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let bg = SessionBackground::default();

        // Medium #11: Safe promotions (rg -C/-A/-B/-g, wc -l/-c, stat, pwd), no grep -rn/-R, safe ls gating.
        assert!(try_promote_bash_tool("grep -R alpha src").is_none());
        assert!(try_promote_bash_tool("grep -rn alpha src").is_none());
        assert_eq!(
            try_promote_bash_tool("rg -C 2 -g '*.rs' alpha src"),
            Some((
                "grep",
                json!({"pattern": "alpha", "path": "src", "glob": "*.rs", "context": 2})
            ))
        );
        assert_eq!(
            try_promote_bash_tool("rg -A 1 -B 3 alpha src"),
            Some((
                "grep",
                json!({"pattern": "alpha", "path": "src", "before_context": 3, "after_context": 1})
            ))
        );
        assert_eq!(
            try_promote_bash_tool("pwd"),
            Some(("pwd", json!({"path": "."})))
        );
        assert_eq!(
            try_promote_bash_tool("wc -l src/a.rs"),
            Some((
                "wc",
                json!({"mode": "l", "files": ["src/a.rs"], "labels": ["src/a.rs"]})
            ))
        );
        assert_eq!(
            try_promote_bash_tool("wc -c src/a.rs"),
            Some((
                "wc",
                json!({"mode": "c", "files": ["src/a.rs"], "labels": ["src/a.rs"]})
            ))
        );
        assert_eq!(
            try_promote_bash_tool("stat src/a.rs"),
            Some(("stat", json!({"path": "src/a.rs", "label": "src/a.rs"})))
        );

        // Promoted rg returns exit-code-1-like error on no matches and supports -A/-B context.
        let rg_miss = run_bash(
            &data,
            &root,
            &json!({"command": "rg zzz_no_such_symbol_zzz src"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            !rg_miss.ok && rg_miss.output.contains("exit code 1"),
            "rg_miss={}",
            rg_miss.output
        );
        std::fs::write(
            root.join("src/ctx.rs"),
            "before_mark\ntarget_beta\nafter_mark\n",
        )
        .unwrap();
        let rg_ctx = run_bash(
            &data,
            &root,
            &json!({"command": "rg -A 1 -B 1 target_beta src"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            rg_ctx.ok
                && rg_ctx.output.contains("before_mark")
                && rg_ctx.output.contains("target_beta")
                && rg_ctx.output.contains("after_mark"),
            "rg_ctx={}",
            rg_ctx.output
        );

        // Promoted pwd, wc -l/-c, stat return faithful output.
        let pwd_out = run_bash(
            &data,
            &root,
            &json!({"command": "pwd"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            pwd_out.ok && pwd_out.output.trim() == root.canonicalize().unwrap().to_string_lossy(),
            "pwd={}",
            pwd_out.output
        );
        let wc_l = run_bash(
            &data,
            &root,
            &json!({"command": "wc -l src/a.rs"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            wc_l.ok && wc_l.output.contains("2 src/a.rs"),
            "wc_l={}",
            wc_l.output
        );
        let wc_c = run_bash(
            &data,
            &root,
            &json!({"command": "wc -c src/a.rs"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        let expected_b = std::fs::metadata(root.join("src/a.rs")).unwrap().len();
        assert!(
            wc_c.ok && wc_c.output.contains(&format!("{expected_b} src/a.rs")),
            "wc_c={}",
            wc_c.output
        );
        let st_out = run_bash(
            &data,
            &root,
            &json!({"command": "stat src/a.rs"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            st_out.ok
                && st_out.output.contains("src/a.rs")
                && st_out.output.contains(&format!("Size: {expected_b}")),
            "stat={}",
            st_out.output
        );

        // ls with node_modules / dotfiles must NOT be mis-promoted to list_dir (real ls shows node_modules!).
        std::fs::create_dir_all(root.join("ls_dir/node_modules")).unwrap();
        std::fs::write(root.join("ls_dir/plain.txt"), "hi\n").unwrap();
        let ls_out = run_bash(
            &data,
            &root,
            &json!({"command": "ls ls_dir"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            ls_out.ok && ls_out.output.contains("node_modules"),
            "ls in dir with node_modules must fall back to real ls: {}",
            ls_out.output
        );

        // [B2] Symbol-addressed read_file(symbol=...) + compact schemas + ReadCache integration.
        let schemas = tool_schemas().as_array().unwrap();
        let rf = schemas
            .iter()
            .find(|t| t["function"]["name"] == "read_file")
            .unwrap();
        assert!(
            rf["function"]["parameters"]["properties"]
                .get("symbol")
                .is_some(),
            "read_file schema must include symbol"
        );
        assert!(
            rf["function"]["parameters"]["properties"]["files"]["items"]["properties"]["symbol"]
                .is_object()
        );
        let ef = schemas
            .iter()
            .find(|t| t["function"]["name"] == "edit_file")
            .unwrap();
        assert!(
            ef["function"]["parameters"]["properties"]["files"]["items"]["properties"]["edits"]
                .is_object()
        );

        let sym_rs = "\
// top
/// Computes the total score.
pub fn compute_total(a: i32, b: i32) -> i32 {
    a + b
}

pub struct Server;

impl Server {
    /// Handles one request.
    pub fn handle(&self, req: &str) -> usize {
        req.len()
    }
}

impl Worker {
    pub fn run(&self) {}
}

impl Runner {
    pub fn run(&self) {}
}
";
        std::fs::write(root.join("src/sym.rs"), sym_rs).unwrap();
        let r_fn = read_file_for_test(
            &root,
            &json!({"path": "src/sym.rs", "symbol": "compute_total"}),
            caps,
            &cancel,
        );
        assert!(
            r_fn.ok
                && r_fn.output.contains("Computes the total score")
                && r_fn.output.contains("pub fn compute_total")
                && !r_fn.output.contains("pub fn handle"),
            "r_fn={}",
            r_fn.output
        );
        // Nested Class::method includes enclosing impl header + doc comment + method body!
        let r_nested = read_file_for_test(
            &root,
            &json!({"path": "src/sym.rs", "symbol": "Server::handle"}),
            caps,
            &cancel,
        );
        assert!(
            r_nested.ok
                && r_nested.output.contains("impl Server")
                && r_nested.output.contains("Handles one request")
                && r_nested.output.contains("req.len()"),
            "r_nested={}",
            r_nested.output
        );
        // Unique suffix match works.
        let r_sfx = read_file_for_test(
            &root,
            &json!({"path": "src/sym.rs", "symbol": "handle"}),
            caps,
            &cancel,
        );
        assert!(
            r_sfx.ok && r_sfx.output.contains("pub fn handle"),
            "r_sfx={}",
            r_sfx.output
        );
        // Ambiguous symbol returns compact matching line-ranges.
        let r_amb = read_file_for_test(
            &root,
            &json!({"path": "src/sym.rs", "symbol": "run"}),
            caps,
            &cancel,
        );
        assert!(
            r_amb.ok
                && r_amb.output.contains("ambiguous symbol")
                && r_amb.output.contains("L17-17")
                && r_amb.output.contains("L21-21"),
            "r_amb={}",
            r_amb.output
        );
        // Batch files[] supports per-entry symbol.
        let r_batch = read_file_for_test(
            &root,
            &json!({"files": [{"path": "src/sym.rs", "symbol": "compute_total"}, {"path": "src/a.rs"}]}),
            caps,
            &cancel,
        );
        assert!(
            r_batch.ok
                && r_batch.output.contains("pub fn compute_total")
                && r_batch.output.contains("fn alpha"),
            "r_batch={}",
            r_batch.output
        );
        // ReadCache caches symbol read (for a symbol > READ_CACHE_NARROW_LINES so stubbing kicks in).
        let mut big_sym =
            String::from("pub fn filler() {}\n/// Big handler\npub fn big_handler() -> usize {\n");
        for i in 0..90 {
            let _ = writeln!(big_sym, "    let x_{i} = {i};");
        }
        big_sym.push_str("    42\n}\n");
        std::fs::write(root.join("src/big_sym.rs"), &big_sym).unwrap();
        let mut rc = ReadCache::new(&root);
        let sym_args = json!({"path": "src/big_sym.rs", "symbol": "big_handler"});
        let mut s1 = read_file_for_test(&root, &sym_args, caps, &cancel);
        assert!(s1.ok && s1.output.contains("pub fn big_handler"));
        rc.observe("read_file", &sym_args, &mut s1, false);
        assert!(
            rc.lookup("read_file", &sym_args).is_some(),
            "repeat symbol read must hit ReadCache"
        );

        // Post-edit output omits speculative `[test: ...]` and `[impact: ...]` nudges while preserving Tier-1 syntax diagnostics.
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("src/calc.py"),
            "def compute_price(x: int) -> int:\n    return x + 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/caller.py"),
            "from calc import compute_price\nval = compute_price(5)\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests/test_calc.py"),
            "from calc import compute_price\ndef test_basic():\n    assert compute_price(1) == 2\n",
        )
        .unwrap();
        let e_body = edit_file(
            &root,
            &json!({"path": "src/calc.py", "old_string": "return x + 1", "new_string": "return x + 2"}),
        );
        assert!(
            e_body.ok && !e_body.output.contains("[test:") && !e_body.output.contains("[impact:"),
            "body edit must not emit speculative test/impact nudges: {}",
            e_body.output
        );
        let e_sig = edit_file(
            &root,
            &json!({"path": "src/calc.py", "old_string": "def compute_price(x: int) -> int:", "new_string": "def compute_price(x: int, tax: int) -> int:"}),
        );
        assert!(
            e_sig.ok && !e_sig.output.contains("[impact:") && !e_sig.output.contains("[test:"),
            "signature edit must not emit speculative test/impact nudges: {}",
            e_sig.output
        );
        // Tier-1 syntax diagnostics still surface on broken edits!
        let e_bad = edit_file(
            &root,
            &json!({"path": "src/calc.py", "old_string": "return x + 2", "new_string": "return (x + 2"}),
        );
        assert!(
            e_bad.ok && e_bad.output.contains("[diag:") && !e_bad.output.contains("[impact:") && !e_bad.output.contains("[test:"),
            "Tier-1 syntax diagnostics must remain intact: {}",
            e_bad.output
        );

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn apex_v15_b3_polyglot_failure_context_and_hft_speedups() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let bg = SessionBackground::default();

        // [B3] 1. Monorepo subdir header (`Entering directory`) + compiled dist/*.js -> src/*.ts + unique basename fallback.
        std::fs::create_dir_all(root.join("packages/api/src")).unwrap();
        std::fs::write(
            root.join("packages/api/src/handler.ts"),
            "export function handle() {\n  const x = 1;\n  throw new Error('BOOM_API');\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("packages/api/src/util.ts"),
            "export function helper() {\n  return 42; // SRC_TS_MAPPED\n}\n",
        )
        .unwrap();
        let log_mono = "\
make: Entering directory 'packages/api'
src/handler.ts:3:9: error: BOOM_API
dist/util.js:2:5: error: compiled map test
";
        let (ctx_mono, _) = build_failure_context(
            vec![(log_mono.into(), None)],
            (
                root.clone(),
                root.canonicalize().unwrap(),
                data.join("cmd-logs"),
            ),
            None,
            HashMap::new(),
            4_096,
            cancel.clone(),
        );
        assert!(
            ctx_mono.contains("[error context: packages/api/src/handler.ts:3]")
                && ctx_mono.contains("BOOM_API"),
            "ctx_mono={ctx_mono}"
        );
        assert!(
            ctx_mono.contains("[error context: packages/api/src/util.ts:2]")
                && ctx_mono.contains("SRC_TS_MAPPED"),
            "dist->src map failed: {ctx_mono}"
        );

        // [B3] 2. Go `--- FAIL: TestAdd` auto-inlines even when NO file:line frames exist!
        std::fs::create_dir_all(root.join("pkg/math")).unwrap();
        std::fs::write(
            root.join("pkg/math/math_test.go"),
            "package math\n\nfunc TestAdd(t *testing.T) {\n\t// GO_INLINE_MARKER\n\tt.Fail()\n}\n",
        )
        .unwrap();
        let log_go =
            "--- FAIL: TestAdd (0.00s)\nFAIL\nFAIL\tgithub.com/acme/repo/pkg/math\t0.002s\n";
        let (ctx_go, _) = build_failure_context(
            vec![(log_go.into(), None)],
            (
                root.clone(),
                root.canonicalize().unwrap(),
                data.join("cmd-logs"),
            ),
            None,
            HashMap::new(),
            4_096,
            cancel.clone(),
        );
        assert!(
            ctx_go.contains("[error context: pkg/math/math_test.go:3]")
                && ctx_go.contains("GO_INLINE_MARKER"),
            "Go TestX auto-inline failed: {ctx_go}"
        );

        // [B3] 3. Multi-line assertion-diff blocks in select_failure_highlights (up to 3 blocks, <= 1.2 KiB).
        let diff_log = "\
running 3 tests
Expected: 42
Received: 41
  at Object.check (a.test.ts:10)

left: `foo_bar`
right: `foo_baz`

E   assert res == expected
E   + where res = compute(3)
E   + and   expected = 99

--- expected
+++ actual
-alpha
+beta
";
        let hl = select_failure_highlights(diff_log, "", "", 2_400)
            .expect("must extract assertion diffs");
        assert!(
            hl.contains("Expected: 42") && hl.contains("Received: 41"),
            "hl={hl}"
        );
        assert!(
            hl.contains("left: `foo_bar`") && hl.contains("right: `foo_baz`"),
            "hl={hl}"
        );
        assert!(
            hl.contains("E   assert res == expected")
                && hl.contains("E   + where res = compute(3)"),
            "hl={hl}"
        );

        // HFT 1: SIMD strip_ansi zero-copy + CSI/OSC parity.
        assert!(matches!(
            strip_ansi("plain utf8 ✓ text"),
            Cow::Borrowed("plain utf8 ✓ text")
        ));
        assert_eq!(
            strip_ansi("\x1b[31;1mERR\x1b[0m \x1b]0;title\x07ok"),
            "ERR ok"
        );

        // HFT 2: 8-byte chunked common_prefix_len / common_suffix_len parity.
        for n in [0usize, 1, 7, 8, 9, 15, 16, 17, 33] {
            let a = format!("{}Xtail{}", "a".repeat(n), "z".repeat(n));
            let b = format!("{}Ytail{}", "a".repeat(n), "z".repeat(n));
            assert_eq!(common_prefix_len(a.as_bytes(), b.as_bytes()), n);
            assert_eq!(common_suffix_len(a.as_bytes(), b.as_bytes()), 4 + n);
        }

        // HFT 3: regex::bytes::Regex skips invalid UTF-8 non-matching files cleanly and matches valid files.
        std::fs::write(
            root.join("src/invalid_utf8.dat"),
            b"\xff\xfe\xfdno_match_here\n",
        )
        .unwrap();
        let gr = grep_tool(
            &root,
            &json!({"pattern": "fn (alpha|alpha_three)", "path": "src"}),
        );
        assert!(
            gr.ok && gr.output.contains("fn alpha()") && gr.output.contains("fn alpha_three()"),
            "gr={}",
            gr.output
        );

        // HFT 4: Direct execve shell-bypass accepts simple external binaries, rejects metachars/builtins/openmax/env-assign.
        assert!(try_direct_execve("uname -s", &root).is_some());
        assert!(try_direct_execve("git --version", &root).is_some());
        for no_bypass in [
            "echo hi",
            "cd src",
            "export FOO=1",
            "openmax --version",
            "FOO=1 uname -s",
            "uname -s | cat",
            "uname $HOME",
            "uname -s > out.txt",
            "uname -s && uname -r",
        ] {
            assert!(
                try_direct_execve(no_bypass, &root).is_none(),
                "must NOT direct-execve: {no_bypass}"
            );
        }
        let de = run_bash(
            &data,
            &root,
            &json!({"command": "uname -s"}),
            caps,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(de.ok && !de.output.trim().is_empty(), "de={}", de.output);

        // HFT 5: FD stamp on ReadSnapshot + single-entry STAT_CACHE eviction.
        let wf = write_file(
            &root,
            &json!({"path": "src/fd_stamp.txt", "content": "hello fd stamp\n"}),
        );
        assert!(wf.ok && wf.read_snapshots.len() == 1);
        let snap = &wf.read_snapshots[0];
        #[cfg(unix)]
        assert!(snap.fd_stamp.is_some() && snap.from_mutation);
        assert!(snap_matches_disk(snap));
        std::fs::write(root.join("src/fd_stamp.txt"), "mutated on disk now\n").unwrap();
        assert!(
            !snap_matches_disk(snap),
            "fd_stamp must invalidate immediately on disk change"
        );
        // Single-entry eviction on STAT_CACHE preserves the other 511 entries.
        let fake_st = StatStamp {
            dev: 99,
            ino: 1,
            len: 1,
            mtime: (1, 0),
            ctime: (1, 0),
        };
        let fake_sha = sha256_bytes(b"x");
        for i in 0..515usize {
            cache_stat(
                &PathBuf::from(format!("/__test_stat_cache_evict_{i}")),
                Some(fake_st),
                fake_sha,
            );
        }
        {
            let g = lock(STAT_CACHE.get_or_init(Default::default));
            assert_eq!(
                g.len(),
                512,
                "STAT_CACHE must evict single entries, not wipe all 512"
            );
        }
        // Clean up our synthetic STAT_CACHE keys.
        for i in 0..515usize {
            cache_stat(
                &PathBuf::from(format!("/__test_stat_cache_evict_{i}")),
                None,
                fake_sha,
            );
        }

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v15_adaptive_output_caps_scaled_for_prompt() {
        let lw = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        assert_eq!(lw.command_bytes, 24 * 1024);
        assert_eq!(lw.bash_output_bytes(), 40 * 1024);

        // Exact scaling breakpoints on large-window caps (intact <100k; 20_480 / 14_336 / 10_240 floor).
        for (used, exp_cmd, exp_bash) in [
            (0usize, 24 * 1024, 40 * 1024),
            (40_000, 24 * 1024, 40 * 1024),
            (99_999, 24 * 1024, 40 * 1024),
            (100_000, 20_480, 20_480),
            (159_999, 20_480, 20_480),
            (160_000, 14_336, 14_336),
            (219_999, 14_336, 14_336),
            (220_000, 10_240, 10_240),
            (1_000_000, 10_240, 10_240),
        ] {
            let s = lw.scaled_for_prompt(used, 200_000, None);
            assert_eq!(s.command_bytes, exp_cmd, "used={used} command_bytes");
            assert_eq!(
                s.bash_output_bytes(),
                exp_bash,
                "used={used} bash_output_bytes"
            );
            assert_eq!(s.explicit_output_bytes, None);
        }

        // Small-window caps never grow and clamp cleanly at the 10_240 floor.
        let sm = OutputCaps::from_settings(&crate::config::Settings::default(), Some(24_000));
        assert_eq!(sm.command_bytes, 9_000);
        assert_eq!(sm.scaled_for_prompt(99_999, 24_000, None).command_bytes, 9_000);
        assert_eq!(sm.scaled_for_prompt(100_000, 24_000, None).command_bytes, 9_000);
        assert_eq!(sm.scaled_for_prompt(160_000, 24_000, None).command_bytes, 9_000);
        assert_eq!(sm.scaled_for_prompt(220_000, 24_000, None).command_bytes, 9_000);
        let md = OutputCaps::from_settings(&crate::config::Settings::default(), Some(48_000));
        assert_eq!(md.command_bytes, 18_000);
        assert_eq!(md.scaled_for_prompt(99_999, 48_000, None).command_bytes, 18_000);
        assert_eq!(md.scaled_for_prompt(100_000, 48_000, None).command_bytes, 18_000);
        assert_eq!(md.scaled_for_prompt(160_000, 48_000, None).command_bytes, 14_336);
        assert_eq!(md.scaled_for_prompt(220_000, 48_000, None).command_bytes, 10_240);

        // Explicit user max_output_bytes is NEVER overridden.
        for explicit in [2_048usize, 20_000, 65_536] {
            let settings = crate::config::Settings {
                max_output_bytes: Some(explicit),
                ..Default::default()
            };
            let exp_caps = OutputCaps::from_settings(&settings, Some(200_000));
            for used in [0, 100_000, 160_000, 220_000, 500_000] {
                let s = exp_caps.scaled_for_prompt(used, 200_000, None);
                assert_eq!(s.command_bytes, explicit, "explicit={explicit} used={used}");
                assert_eq!(s.explicit_output_bytes, Some(explicit));
                assert_eq!(s.bash_output_bytes(), explicit);
            }
        }

        // Scaled bash output truncates at 10_240 floor AND still writes a readable spill log on disk!
        let tag = uuid::Uuid::new_v4();
        let (data, root) = (
            std::env::temp_dir().join(format!("omx-v15-caps-d-{tag}")),
            std::env::temp_dir().join(format!("omx-v15-caps-r-{tag}")),
        );
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let bg = SessionBackground::default();
        let cancel = Arc::new(CancelToken::default());
        let tight = lw.scaled_for_prompt(220_000, 200_000, None);
        assert_eq!(tight.command_bytes, 10_240);
        assert_eq!(tight.bash_output_bytes(), 10_240);
        let out = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'for i in range(400): print(f\"line_{i:04}_\" + \"x\"*40)'"}),
            tight,
            cancel,
            &bg,
        )
        .await;
        assert!(
            out.ok && out.process_truncated,
            "expected truncated ok output: {}",
            out.output
        );
        assert!(
            out.output.len() <= 10_240 + 800,
            "scaled bash output exceeded ~10KiB budget: len={}",
            out.output.len()
        );
        let spill = out
            .spill_log
            .as_deref()
            .expect("spill log must be written on truncation");
        assert!(
            spill.is_file(),
            "spill log missing on disk: {}",
            spill.display()
        );
        let spill_text = std::fs::read_to_string(spill).unwrap();
        assert!(
            spill_text.contains("line_0399_"),
            "full tail must be inspectable on disk"
        );
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v15_blind_challenger_b2_separator_suffix_and_b1_impact_hardening() {
        use crate::permissions::{Permissions, TurnPermissions};
        use crate::registry::Registry;
        use crate::state::Core;

        let root = temp_project();
        let data = outside_dir();
        let outside = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();

        // #8 [B2]: read_file(symbol=...) MUST NOT match arbitrary non-boundary substrings!
        std::fs::write(
            root.join("src/budget.rs"),
            "pub fn budget() -> i32 {\n    100\n}\npub fn main() {\n    let _ = budget();\n}\n",
        )
        .unwrap();
        let r_get = read_file_for_test(
            &root,
            &json!({"path": "src/budget.rs", "symbol": "get"}),
            caps,
            &cancel,
        );
        assert!(
            !r_get.ok && r_get.output.contains("not found"),
            "symbol='get' must NOT match fn budget(): {}",
            r_get.output
        );
        let r_in = read_file_for_test(
            &root,
            &json!({"path": "src/budget.rs", "symbol": "in"}),
            caps,
            &cancel,
        );
        assert!(
            !r_in.ok && r_in.output.contains("not found"),
            "symbol='in' must NOT match fn main(): {}",
            r_in.output
        );

        // Separator-bounded matches (`Class.method`, `Type::method`, underscore suffix) MUST still resolve!
        std::fs::write(
            root.join("src/cls.py"),
            "class Service:\n    def handle(self):\n        return 1\n",
        )
        .unwrap();
        let r_py_cls = read_file_for_test(
            &root,
            &json!({"path": "src/cls.py", "symbol": "Service.handle"}),
            caps,
            &cancel,
        );
        assert!(
            r_py_cls.ok && r_py_cls.output.contains("def handle"),
            "Service.handle must resolve: {}",
            r_py_cls.output
        );
        std::fs::write(
            root.join("src/types.rs"),
            "pub fn compute_total() -> i32 { 3 }\nimpl Client {\n    pub fn fetch(&self) -> i32 { 2 }\n}\n",
        ).unwrap();
        let r_rs_ty = read_file_for_test(
            &root,
            &json!({"path": "src/types.rs", "symbol": "Client::fetch"}),
            caps,
            &cancel,
        );
        assert!(
            r_rs_ty.ok && r_rs_ty.output.contains("pub fn fetch"),
            "Client::fetch must resolve: {}",
            r_rs_ty.output
        );
        let r_us = read_file_for_test(
            &root,
            &json!({"path": "src/types.rs", "symbol": "total"}),
            caps,
            &cancel,
        );
        assert!(
            r_us.ok && r_us.output.contains("pub fn compute_total"),
            "underscore-bounded 'total' must resolve: {}",
            r_us.output
        );
        let r_bad_par = read_file_for_test(
            &root,
            &json!({"path": "src/types.rs", "symbol": "nt::fetch"}),
            caps,
            &cancel,
        );
        assert!(
            !r_bad_par.ok && r_bad_par.output.contains("not found"),
            "non-boundary parent suffix 'nt::fetch' must NOT match Client::fetch: {}",
            r_bad_par.output
        );

        // #14 [B1]: Comment / single-line body edits MUST NOT trigger false-positive `[impact: ...]`.
        std::fs::write(
            root.join("src/price.py"),
            "def compute(x): # USD\n    return x + 1\n\ndef single_py(x): return x + 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/arrow.js"),
            "const arrow_fn = (x) => x + 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/use_all.py"),
            "v1 = compute(1)\nv2 = single_py(2)\nv3 = arrow_fn(3)\n",
        )
        .unwrap();

        let e_py_body = edit_file(
            &root,
            &json!({"path": "src/price.py", "old_string": "    return x + 1", "new_string": "    return x + 2"}),
        );
        assert!(
            e_py_body.ok && !e_py_body.output.contains("[impact:"),
            "body edit under `def compute(x): # USD` must emit ZERO [impact:]: {}",
            e_py_body.output
        );
        let e_py_cmt = edit_file(
            &root,
            &json!({"path": "src/price.py", "old_string": "def compute(x): # USD", "new_string": "def compute(x): # EUR"}),
        );
        assert!(
            e_py_cmt.ok && !e_py_cmt.output.contains("[impact:"),
            "trailing # comment edit must emit ZERO [impact:]: {}",
            e_py_cmt.output
        );
        let e_py_1l = edit_file(
            &root,
            &json!({"path": "src/price.py", "old_string": "def single_py(x): return x + 1", "new_string": "def single_py(x): return x + 2"}),
        );
        assert!(
            e_py_1l.ok && !e_py_1l.output.contains("[impact:"),
            "single-line Python body edit must emit ZERO [impact:]: {}",
            e_py_1l.output
        );
        let e_js_1l = edit_file(
            &root,
            &json!({"path": "src/arrow.js", "old_string": "const arrow_fn = (x) => x + 1;", "new_string": "const arrow_fn = (x) => x + 2;"}),
        );
        assert!(
            e_js_1l.ok && !e_js_1l.output.contains("[impact:"),
            "single-line arrow body edit must emit ZERO [impact:]: {}",
            e_js_1l.output
        );

        // #14 [B1]: `.env*`, symlink escapes, and `read_file`-denied files MUST NEVER leak into `[impact: ...]`!
        std::fs::write(root.join(".env"), "SECRET_CALL=compute(1)\n").unwrap();
        std::fs::write(root.join(".env.local"), "LOCAL_CALL=compute(2)\n").unwrap();
        std::fs::write(root.join("src/denied_caller.py"), "x = compute(99)\n").unwrap();
        std::fs::write(outside.join("outside_secret.py"), "y = compute(77)\n").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(
            outside.join("outside_secret.py"),
            root.join("src/escape_link.py"),
        );
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\narg_regex = \"denied_caller\\\\.py\"\n",
        ).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, ApprovalMode::Auto).unwrap();
        core.set_project_approval_mode(&root, ApprovalMode::Auto)
            .unwrap();
        let perms = TurnPermissions::new(Permissions::discover_for_mode(
            &root,
            &data,
            ApprovalMode::Auto,
        ));
        let reg = Registry::build(&data, &root);
        let rc = ReadCache::new(&root);
        let e_sig = rc.run_checked(
            &reg,
            "edit_file",
            &json!({"path": "src/price.py", "old_string": "def compute(x): # EUR", "new_string": "def compute(x, cur): # EUR"}),
            &core,
            caps,
            &cancel,
            Some(&perms),
            false,
        ).await;
        assert!(e_sig.ok, "e_sig failed: {}", e_sig.output);
        assert!(
            !e_sig.output.contains("[impact:") && !e_sig.output.contains("[test:"),
            "speculative [impact:]/[test:] nudges must be absent: {}",
            e_sig.output
        );
        assert!(
            !e_sig.output.contains(".env"),
            ".env must NEVER leak: {}",
            e_sig.output
        );
        assert!(
            !e_sig.output.contains("denied_caller.py"),
            "read_file-denied file must NEVER leak: {}",
            e_sig.output
        );
        assert!(
            !e_sig.output.contains("escape_link.py") && !e_sig.output.contains("outside_secret.py"),
            "symlink escape must NEVER leak: {}",
            e_sig.output
        );

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v19_b1_caps_reads_cache_radar_and_descriptions() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();
        let lw = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let sw = OutputCaps::default();
        assert!(lw.large_window && !sw.large_window);

        // 1. Large-window exit-0 bash returns up to 24 KiB inline without spill, spills >24 KiB keeping ~24 KiB inline,
        //    failing bash keeps up to 32 KiB inline, while small windows stay capped at 6 KiB.
        let ok_20k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'for i in range(400): print(f\"ok20_{i:04}_\" + \"a\"*40)'"}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            ok_20k.ok
                && !ok_20k.process_truncated
                && ok_20k.spill_log.is_none()
                && ok_20k.output.len() >= 20_000
                && ok_20k.output.contains("ok20_0000_")
                && ok_20k.output.contains("ok20_0399_"),
            "large-window 20KiB ok must return completely inline: len={} trunc={}",
            ok_20k.output.len(),
            ok_20k.process_truncated
        );

        let ok_39k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'for i in range(760): print(f\"ok39_{i:04}_\" + \"b\"*40)'"}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        let ok_39k_log = ok_39k
            .output
            .split("bounded output log saved to ")
            .nth(1)
            .and_then(|r| r.split(';').next())
            .expect("39KiB ok output must report spill log path");
        assert!(
            ok_39k.ok
                && ok_39k.process_truncated
                && Path::new(ok_39k_log).is_file()
                && ok_39k_log.contains("cmd-ok-")
                && ok_39k.output.len() > 30_000
                && ok_39k.output.len() <= LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES + 1_024,
            "large-window 39KiB ok must spill AND keep ~36KiB inline (not crushed to 10KiB): len={}",
            ok_39k.output.len()
        );
        assert!(
            std::fs::read_to_string(ok_39k_log)
                .unwrap()
                .contains("ok39_0759_"),
            "39KiB spill log must preserve full output on disk"
        );

        let fail_28k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'import sys; [print(f\"fail28_{i:04}_\" + \"f\"*40) for i in range(560)]; sys.exit(1)'"}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            !fail_28k.ok && !fail_28k.process_truncated && fail_28k.output.len() >= 28_000,
            "large-window 28KiB fail must stay inline up to 40KiB: len={} trunc={}",
            fail_28k.output.len(),
            fail_28k.process_truncated
        );

        let sw_10k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'for i in range(200): print(f\"sw10_{i:04}_\" + \"s\"*40)'"}),
            sw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            sw_10k.ok
                && sw_10k.process_truncated
                && sw_10k.output.len() <= BASH_OK_INLINE_CAP_BYTES + 512,
            "small-window 10KiB ok must keep 6KiB cap: len={}",
            sw_10k.output.len()
        );

        // 2. scaled_for_prompt keeps caps intact below 100k tokens and scales at 100k / 160k / 220k on <400k windows.
        assert_eq!(lw.scaled_for_prompt(99_999, 200_000, None).bash_output_bytes(), 40 * 1024);
        assert_eq!(lw.scaled_for_prompt(100_000, 200_000, None).bash_output_bytes(), 20_480);
        assert_eq!(lw.scaled_for_prompt(159_999, 200_000, None).bash_output_bytes(), 20_480);
        assert_eq!(lw.scaled_for_prompt(160_000, 200_000, None).bash_output_bytes(), 14_336);
        assert_eq!(lw.scaled_for_prompt(219_999, 200_000, None).bash_output_bytes(), 14_336);
        assert_eq!(lw.scaled_for_prompt(220_000, 200_000, None).bash_output_bytes(), 10_240);

        // 3. Large-window read_file returns 600L/25KiB complete without 250L outline truncation,
        //    and outlines >1500L/>48KiB with 500L head (small window still outlines 600L at 250L head).
        let mut f600 = String::new();
        for i in 0..60 {
            let _ = writeln!(f600, "pub fn mid_fn_{i:02}(x: usize) -> usize {{");
            for j in 0..7 {
                let _ = writeln!(f600, "    let slot_{j} = x + {i} + {j}; // pad_25kb_filler_text");
            }
            f600.push_str("    x\n}\n");
        }
        assert_eq!(f600.lines().count(), 600);
        assert!(f600.len() >= 24_000 && f600.len() <= 32_000, "len={}", f600.len());
        std::fs::write(root.join("src/mid600.rs"), &f600).unwrap();
        let r_lw_600 = read_file_for_test(&root, &json!({"path": "src/mid600.rs"}), lw, &cancel);
        assert!(
            r_lw_600.ok
                && !r_lw_600.output.contains("--- outline (lines ")
                && r_lw_600.output.contains("pub fn mid_fn_00(")
                && r_lw_600.output.contains("pub fn mid_fn_59(")
                && r_lw_600.output.contains("600 }"),
            "large-window 600L/25KiB read must return complete without outline"
        );
        let r_sw_600 = read_file_for_test(&root, &json!({"path": "src/mid600.rs"}), sw, &cancel);
        assert!(
            r_sw_600.ok && r_sw_600.output.contains("--- outline (lines 251-"),
            "small-window 600L/25KiB read must still outline at 250L"
        );

        let mut f1600 = String::new();
        for i in 0..160 {
            let _ = writeln!(f1600, "pub fn huge_fn_{i:03}(x: usize) -> usize {{");
            for j in 0..7 {
                let _ = writeln!(f1600, "    let slot_{j} = x + {i} + {j}; // pad_64kb_file_text");
            }
            f1600.push_str("    x\n}\n");
        }
        assert!(f1600.lines().count() == 1600 && f1600.len() > 48 * 1024);
        std::fs::write(root.join("src/huge1600.rs"), &f1600).unwrap();
        let mut rc_huge = ReadCache::with_caps(&root, lw);
        let huge_args = json!({"path": "src/huge1600.rs"});
        let mut r_huge = read_file_for_test(&root, &huge_args, lw, &cancel);
        assert!(
            r_huge.ok
                && r_huge.output.contains("500 ")
                && !r_huge.output.contains("\n501 ")
                && r_huge.output.contains("--- outline (lines 501-")
                && r_huge.output.contains("pub fn huge_fn_060("),
            "large-window >1500L/>48KiB file must outline with 500L head"
        );
        rc_huge.observe("read_file", &huge_args, &mut r_huge, false);
        let huge_stub = rc_huge
            .lookup("read_file", &huge_args)
            .expect("repeat outlined read within 4 rounds stubs");
        assert!(
            huge_stub.output.contains("lines 1-500 + outline"),
            "ReadCache stub must reflect 500L head: {}",
            huge_stub.output
        );

        // 4. ReadCache never stubs post-edit reads and expires exact duplicate stubs after 4 rounds.
        let mut rc = ReadCache::with_caps(&root, lw);

        let big_160: String = (1..=160)
            .map(|i| format!("let big_{i:03} = {i}; // padding_for_cache\n"))
            .collect();
        std::fs::write(root.join("src/big160.rs"), &big_160).unwrap();
        let big_args = json!({"path": "src/big160.rs"});
        let mut b1 = read_file_for_test(&root, &big_args, lw, &cancel);
        rc.observe("read_file", &big_args, &mut b1, false);
        // 3 rounds later still stubs; 4 rounds later expires.
        for _ in 0..3 {
            rc.next_round();
        }
        assert!(
            rc.lookup("read_file", &big_args).is_some(),
            "3 rounds later must still stub >120L file"
        );
        rc.next_round();
        assert!(
            rc.lookup("read_file", &big_args).is_none(),
            "4 rounds later must expire stub"
        );
        // Re-read fresh, then edit -> post-edit read must NEVER stub in lookup OR observe!
        let mut b2 = read_file_for_test(&root, &big_args, lw, &cancel);
        rc.observe("read_file", &big_args, &mut b2, false);
        assert!(rc.lookup("read_file", &big_args).is_some());
        let ed_args = json!({"path": "src/big160.rs", "old_string": "let big_050 = 50;", "new_string": "let big_050 = 5000;"});
        let mut ed = edit_file(&root, &ed_args);
        assert!(ed.ok);
        rc.observe("edit_file", &ed_args, &mut ed, true);
        assert!(
            rc.lookup("read_file", &big_args).is_none(),
            "post-edit unranged lookup must NEVER stub"
        );
        let mut b_post = read_file_for_test(&root, &big_args, lw, &cancel);
        rc.observe("read_file", &big_args, &mut b_post, false);
        assert!(
            !b_post.output.starts_with(UNCHANGED_READ_PREFIX)
                && b_post.output.contains("50 let big_050 = 5000;"),
            "post-edit observe must return verbatim edited file: {}",
            b_post.output
        );

        // 5. edit_file omits [impact:]/[test:] nudges while keeping Tier-1 syntax diagnostics,
        //    and builtin tool descriptions match de-cryptified specs.
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("src/widget.py"),
            "def render_widget(x: int) -> int:\n    return x + 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/app.py"),
            "from widget import render_widget\nres = render_widget(7)\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests/test_widget.py"),
            "from widget import render_widget\ndef test_w(): assert render_widget(1) == 2\n",
        )
        .unwrap();
        let e_sig = edit_file(
            &root,
            &json!({"path": "src/widget.py", "old_string": "def render_widget(x: int) -> int:", "new_string": "def render_widget(x: int, y: int) -> int:"}),
        );
        assert!(
            e_sig.ok && !e_sig.output.contains("[impact:") && !e_sig.output.contains("[test:"),
            "edit_file must not emit [impact:] or [test:]: {}",
            e_sig.output
        );
        let e_syntax = edit_file(
            &root,
            &json!({"path": "src/widget.py", "old_string": "return x + 1", "new_string": "return (x + 1"}),
        );
        assert!(
            e_syntax.ok
                && e_syntax.output.contains("[diag:")
                && !e_syntax.output.contains("[impact:")
                && !e_syntax.output.contains("[test:"),
            "Tier-1 syntax error must still appear: {}",
            e_syntax.output
        );

        let desc_of = |name: &str| -> String {
            tool_schemas()
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == name)
                .unwrap()["function"]["description"]
                .as_str()
                .unwrap_or("")
                .to_string()
        };
        assert_eq!(desc_of("list_dir"), "dir tree");
        assert_eq!(desc_of("read_file"), "1-based; batch files[]");
        assert_eq!(
            READ_FILE_IMAGE_DESCRIPTION,
            "read text (1-based) or view images (png/jpg/webp/gif); batch files[]"
        );
        assert_eq!(desc_of("write_file"), "write file; prefer edit_file");
        assert_eq!(
            desc_of("edit_file"),
            "patch file(s): old_string/new_string, edits[], files[], or unified/Begin-Patch patch; optional verify"
        );
        assert_eq!(desc_of("glob"), "find paths by glob");
        assert_eq!(desc_of("grep"), "search file contents");
        assert_eq!(desc_of("bash"), BASH_DESCRIPTION);
        assert_eq!(
            desc_of("py"),
            "persistent py3 REPL (rd/rg/sh/par/patch/Path/re/json kept); combine search+read+patch+check in 1 turn"
        );

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v19_p2_edit_file_patch_codex_and_unified_atomic() {
        let root = temp_project();
        let data = outside_dir();
        let outside = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();

        // 0. Schema check: explicit items.properties on read_file.files[] and edit_file.files[], plus edit_file.patch.
        let schemas = tool_schemas().as_array().unwrap();
        let params_of = |name: &str| {
            &schemas
                .iter()
                .find(|t| t["function"]["name"] == name)
                .unwrap()["function"]["parameters"]["properties"]
        };
        let rf_item_props = &params_of("read_file")["files"]["items"]["properties"];
        for k in ["path", "symbol", "ranges", "offset", "limit", "last_lines"] {
            assert!(rf_item_props[k].is_object(), "read_file.files missing {k}");
        }
        let ef_item_props = &params_of("edit_file")["files"]["items"]["properties"];
        for k in [
            "path",
            "old_string",
            "new_string",
            "edits",
            "line",
            "replace_all",
            "content",
        ] {
            assert!(ef_item_props[k].is_object(), "edit_file.files missing {k}");
        }
        assert_eq!(params_of("edit_file")["patch"]["type"], "string");
        assert!(APPROVAL_DETAIL_KEYS.contains(&"patch"));

        // 1. Codex *** Begin Patch (Add + Update + Move + Delete) + edit_target_paths + permissions + ReadCache + verify.
        let codex_patch = "\
*** Begin Patch
*** Add File: src/added_dir/new_mod.rs
+pub fn created() -> i32 {
+    42
+}
*** Update File: src/a.rs
@@
-fn alpha() {}
+fn alpha_v2() {}
 fn alpha_two() {}
*** Update File: src/deep/b.rs
*** Move to: src/deep/b_moved.rs
@@
-fn alpha_three() {}
+fn alpha_three_moved() {}
*** Delete File: docs/c.md
*** End Patch
";
        let patch_args = json!({"patch": codex_patch, "verify": "echo patch_verified"});
        assert_eq!(
            edit_target_paths(&patch_args),
            vec![
                "src/added_dir/new_mod.rs",
                "src/a.rs",
                "src/deep/b.rs",
                "src/deep/b_moved.rs",
                "docs/c.md",
            ]
        );
        let sum = summarize_call("edit_file", &patch_args);
        assert!(
            sum.contains("src/added_dir/new_mod.rs")
                && sum.contains("src/deep/b_moved.rs")
                && sum.contains("docs/c.md")
                && sum.contains("verify: echo patch_verified"),
            "sum={sum}"
        );

        // Permissions check: deny write_file on newly added path blocks edit_file.patch.
        std::fs::create_dir_all(root.join(".openmax")).unwrap();
        std::fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"locked_add\\\\.rs\"\n",
        )
        .unwrap();
        let perms = TurnPermissions::new(crate::permissions::Permissions::discover_for_mode(
            &root,
            &data,
            ApprovalMode::Auto,
        ));
        let denied_patch = json!({"patch": "*** Begin Patch\n*** Add File: locked_add.rs\n+x\n*** End Patch\n"});
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &denied_patch),
            PermissionDecision::Deny { .. }
        ));

        // Seed ReadCache with docs/c.md and src/deep/b.rs before applying patch so we verify eviction.
        let mut rc = ReadCache::new(&root);
        for p in ["docs/c.md", "src/deep/b.rs"] {
            let ra = json!({"path": p});
            let mut ro = read_file(&root, &ra);
            rc.observe("read_file", &ra, &mut ro, false);
        }

        let mut res = execute_in_session(
            "edit_file",
            &patch_args,
            &data,
            &root,
            OutputCaps::default(),
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            res.ok && res.output.contains("patch_verified"),
            "codex patch failed: {}",
            res.output
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/added_dir/new_mod.rs")).unwrap(),
            "pub fn created() -> i32 {\n    42\n}\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.rs")).unwrap(),
            "fn alpha_v2() {}\nfn alpha_two() {}\n"
        );
        assert!(!root.join("src/deep/b.rs").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("src/deep/b_moved.rs")).unwrap(),
            "fn alpha_three_moved() {}\n"
        );
        assert!(!root.join("docs/c.md").exists());
        rc.observe("edit_file", &patch_args, &mut res, true);
        assert!(rc.lookup("read_file", &json!({"path": "docs/c.md"})).is_none());
        assert!(rc.lookup("read_file", &json!({"path": "src/deep/b.rs"})).is_none());

        // 2. Standard Unified Diff: multi-hunk update + /dev/null add + /dev/null delete + shifted line hint.
        let multi_src: String = (1..=30).map(|i| format!("line_{i:02}\n")).collect();
        std::fs::write(root.join("src/u_edit.txt"), &multi_src).unwrap();
        std::fs::write(root.join("src/u_del.txt"), "goodbye\n").unwrap();
        let unified = "\
--- a/src/u_edit.txt
+++ b/src/u_edit.txt
@@ -2,3 +2,3 @@
 line_02
-line_03
+line_03_updated
 line_04
@@ -25,3 +25,4 @@
 line_25
-line_26
+line_26_updated
+line_26_extra
 line_27
--- /dev/null
+++ b/src/u_added.txt
@@ -0,0 +1,2 @@
+hello unified
+world unified
--- a/src/u_del.txt
+++ /dev/null
@@ -1 +0,0 @@
-goodbye
";
        let u_args = json!({"patch": unified});
        assert_eq!(
            edit_target_paths(&u_args),
            vec!["src/u_edit.txt", "src/u_added.txt", "src/u_del.txt"]
        );
        let u_res = edit_file(&root, &u_args);
        assert!(u_res.ok, "unified patch failed: {}", u_res.output);
        let u_edited = std::fs::read_to_string(root.join("src/u_edit.txt")).unwrap();
        assert!(
            u_edited.contains("line_03_updated\nline_04\n")
                && u_edited.contains("line_26_updated\nline_26_extra\nline_27\n"),
            "u_edited={u_edited}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/u_added.txt")).unwrap(),
            "hello unified\nworld unified\n"
        );
        assert!(!root.join("src/u_del.txt").exists());

        // 3. All-or-nothing atomicity: 1st file Add + 2nd file valid hunk + 3rd file bad hunk -> ZERO disk changes!
        let before_a = std::fs::read_to_string(root.join("src/a.rs")).unwrap();
        let atomic_fail = "\
*** Begin Patch
*** Add File: src/must_not_exist.rs
+fn ghost() {}
*** Update File: src/a.rs
@@
-fn alpha_v2() {}
+fn alpha_v3() {}
*** Update File: src/u_added.txt
@@
-THIS_LINE_DOES_NOT_EXIST
+boom
*** End Patch
";
        let af_res = edit_file(&root, &json!({"patch": atomic_fail}));
        assert!(!af_res.ok, "expected failure on bad 3rd file hunk");
        assert!(!root.join("src/must_not_exist.rs").exists());
        assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), before_a);

        // 4. Root confinement & symlink safety: ../escape rejected, symlink delete rejected, escaping symlink rejected.
        for bad_patch in [
            "*** Begin Patch\n*** Add File: ../escape.txt\n+pwn\n*** End Patch\n",
            "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: ../escape_move.rs\n@@\n-fn alpha_v2() {}\n+fn x() {}\n*** End Patch\n",
            "--- /dev/null\n+++ b/../escape_u.txt\n@@ -0,0 +1 @@\n+pwn\n",
        ] {
            let r = edit_file(&root, &json!({"patch": bad_patch}));
            assert!(!r.ok && r.output.contains("escapes"), "expected confinement error: {}", r.output);
            assert_eq!(std::fs::read_to_string(root.join("src/a.rs")).unwrap(), before_a);
        }
        #[cfg(unix)]
        {
            std::fs::write(outside.join("secret.txt"), "top_secret\n").unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("esc_link.txt")).unwrap();
            std::os::unix::fs::symlink(root.join("src/a.rs"), root.join("internal_link.rs")).unwrap();
            let esc_del = edit_file(&root, &json!({"patch": "*** Begin Patch\n*** Delete File: esc_link.txt\n*** End Patch\n"}));
            assert!(!esc_del.ok, "escaping symlink delete must fail: {}", esc_del.output);
            assert!(outside.join("secret.txt").exists());
            let int_del = edit_file(&root, &json!({"patch": "*** Begin Patch\n*** Delete File: internal_link.rs\n*** End Patch\n"}));
            assert!(!int_del.ok && int_del.output.contains("symlink"), "internal symlink delete must fail: {}", int_del.output);
            assert!(root.join("src/a.rs").exists() && root.join("internal_link.rs").symlink_metadata().is_ok());
        }

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v19_p2_bash_commands_waterfill_and_parallel_ro() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();
        let lw = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));

        // 1. Water-filling (no pre-division): 3 tiny commands + 1 20 KiB command keeps FULL 20 KiB inline!
        let big20: String = (0..400).map(|i| format!("wf20_{i:04}_{}\n", "x".repeat(40))).collect();
        assert!(big20.len() >= 20_000 && big20.len() < 24_000);
        std::fs::write(root.join("wf20.txt"), &big20).unwrap();
        let wf_full = run_bash(
            &data,
            &root,
            &json!({"commands": ["echo tiny_1", "echo tiny_2", "echo tiny_3", "cd . && /bin/cat wf20.txt"]}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            wf_full.ok
                && !wf_full.process_truncated
                && wf_full.output.contains("tiny_1")
                && wf_full.output.contains("tiny_2")
                && wf_full.output.contains("tiny_3")
                && wf_full.output.contains("wf20_0000_")
                && wf_full.output.contains("wf20_0399_")
                && wf_full.output.len() >= 20_000,
            "3 tiny + 1 20KiB must keep full 20KiB inline: ok={} trunc={} len={}",
            wf_full.ok,
            wf_full.process_truncated,
            wf_full.output.len()
        );

        // 2. Water-filling under contention (>40 KiB total): tiny outputs keep 100% and donate spare budget to large outputs!
        let big30: String = (0..600).map(|i| format!("wf30_{i:04}_{}\n", "y".repeat(40))).collect();
        std::fs::write(root.join("wf30.txt"), &big30).unwrap();
        let wf_cont = run_bash(
            &data,
            &root,
            &json!({"commands": ["echo t1", "echo t2", "echo t3", "cd . && /bin/cat wf30.txt", "cd . && /bin/cat wf20.txt"]}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            wf_cont.ok
                && wf_cont.process_truncated
                && wf_cont.output.contains("t1\n")
                && wf_cont.output.contains("t2\n")
                && wf_cont.output.contains("t3\n")
                && wf_cont.output.len() <= LARGE_WINDOW_BASH_OUTPUT_BYTES + 256
                && wf_cont.output.len() > 35_000,
            "water-filling must donate tiny spare budget to large commands: len={}",
            wf_cont.output.len()
        );

        // 3. Safe parallel RO execution: deterministic FIFO rendezvous proves cmd 2 runs concurrently with cmd 1 AND output preserves order!
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt;
            let f1 = root.join("ro_fifo_1");
            let f2 = root.join("ro_fifo_2");
            for f in [&f1, &f2] {
                let c = CString::new(f.to_string_lossy().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
            let cmd1 = "cd . && cat ro_fifo_1";
            let cmd2 = "cd . && cat ro_fifo_2";
            assert!(
                crate::batch::is_safe_parallel_ro_bash(cmd1)
                    && crate::batch::is_safe_parallel_ro_bash(cmd2)
            );
            let (f1_w, f2_w) = (f1.clone(), f2.clone());
            let feeder = tokio::task::spawn_blocking(move || {
                // Only succeeds if cmd2 already opened ro_fifo_2 for reading while cmd1 is waiting on ro_fifo_1!
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut w2 = loop {
                    match fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&f2_w)
                    {
                        Ok(f) => break f,
                        Err(_) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("cmd2 did not open ro_fifo_2 concurrently with cmd1: {e}"),
                    }
                };
                w2.write_all(b"second_ro_output\n").unwrap();
                drop(w2);
                let mut w1 = fs::OpenOptions::new().write(true).open(&f1_w).unwrap();
                w1.write_all(b"first_ro_output\n").unwrap();
            });
            let par = run_bash(
                &data,
                &root,
                &json!({"commands": [cmd1, cmd2]}),
                lw,
                cancel.clone(),
                &bg,
            )
            .await;
            feeder.await.unwrap();
            assert!(par.ok, "parallel RO failed: {}", par.output);
            let p1 = par.output.find("first_ro_output").expect("missing first_ro_output");
            let p2 = par.output.find("second_ro_output").expect("missing second_ro_output");
            assert!(p1 < p2, "parallel RO must preserve original command order: {}", par.output);
        }

        // 4. Non-RO commands preserve exact sequential && short-circuit semantics (stop on first failure).
        let seq = run_bash(
            &data,
            &root,
            &json!({"commands": ["touch seq_1.txt", "false", "touch seq_3_skipped.txt"]}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(!seq.ok, "expected failure on false");
        assert!(root.join("seq_1.txt").exists(), "cmd 1 must have executed");
        assert!(
            !root.join("seq_3_skipped.txt").exists(),
            "cmd 3 must be skipped after cmd 2 failed"
        );

        // 5. Large-window 36 KiB ok inline cap & 40 KiB fail inline cap.
        let ok_32k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'for i in range(640): print(f\"ok32_{i:04}_\" + \"a\"*40)'"}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            ok_32k.ok && !ok_32k.process_truncated && ok_32k.output.len() >= 32_000,
            "32KiB exit-0 must stay completely inline under 36KiB cap: len={} trunc={}",
            ok_32k.output.len(),
            ok_32k.process_truncated
        );
        let fail_38k = run_bash(
            &data,
            &root,
            &json!({"command": "python3 -c 'import sys; [print(f\"f38_{i:04}_\" + \"f\"*40) for i in range(760)]; sys.exit(1)'"}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(
            !fail_38k.ok && !fail_38k.process_truncated && fail_38k.output.len() >= 38_000,
            "38KiB fail must stay completely inline under 40KiB cap: len={} trunc={}",
            fail_38k.output.len(),
            fail_38k.process_truncated
        );

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn v19_p2_greptile_patch_perms_stale_del_unterminated_nl_and_clipped_snaps() {
        let root = temp_project();
        let data = outside_dir();
        let cancel = Arc::new(CancelToken::default());
        let bg = SessionBackground::default();

        // 1. Moved files preserve source permissions (both 0755 executable and 0600 private).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let s_exec = root.join("run.sh");
            let s_priv = root.join("secret.key");
            std::fs::write(&s_exec, "#!/bin/sh\necho hi\n").unwrap();
            std::fs::write(&s_priv, "top-secret\n").unwrap();
            std::fs::set_permissions(&s_exec, fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&s_priv, fs::Permissions::from_mode(0o600)).unwrap();
            let mv = edit_file(
                &root,
                &json!({"patch": "*** Begin Patch\n*** Update File: run.sh\n*** Move to: bin/run2.sh\n@@\n #!/bin/sh\n-echo hi\n+echo hello\n*** Update File: secret.key\n*** Move to: vault/secret2.key\n@@\n-top-secret\n+top-secret-v2\n*** End Patch\n"}),
            );
            assert!(mv.ok, "move patch failed: {}", mv.output);
            assert_eq!(fs::metadata(root.join("bin/run2.sh")).unwrap().permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::metadata(root.join("vault/secret2.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // 2. Stale unified delete patch fails closed and keeps newer work intact; exact unified delete succeeds.
        std::fs::write(root.join("keep.txt"), "newer-line-1\nnewer-line-2\n").unwrap();
        let stale_del = edit_file(
            &root,
            &json!({"patch": "--- a/keep.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-old-line-1\n-old-line-2\n"}),
        );
        assert!(!stale_del.ok && root.join("keep.txt").is_file(), "stale unified delete must refuse: {}", stale_del.output);
        let partial_del = edit_file(
            &root,
            &json!({"patch": "--- a/keep.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-newer-line-1\n"}),
        );
        assert!(!partial_del.ok && root.join("keep.txt").is_file(), "partial unified delete must refuse: {}", partial_del.output);
        let exact_del = edit_file(
            &root,
            &json!({"patch": "--- a/keep.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-newer-line-1\n-newer-line-2\n"}),
        );
        assert!(exact_del.ok && !root.join("keep.txt").exists(), "exact unified delete must succeed: {}", exact_del.output);

        // 3. Deleting final unterminated line preserves the preceding line's newline (`a\nfoo` -> `a\n`).
        std::fs::write(root.join("unterm.txt"), "a\nfoo").unwrap();
        let unterm = edit_file(
            &root,
            &json!({"patch": "--- a/unterm.txt\n+++ b/unterm.txt\n@@ -2,1 +2,0 @@\n-foo\n\\ No newline at end of file\n"}),
        );
        assert!(unterm.ok, "unterm patch failed: {}", unterm.output);
        assert_eq!(std::fs::read_to_string(root.join("unterm.txt")).unwrap(), "a\n");

        // 4. Clipped promoted `cat` commands in `bash.commands[]` drop ReadSnapshots so hidden lines never stub as read.
        let big_a: String = (1..=450).map(|i| format!("a_line_{i:04}_{}\n", "x".repeat(55))).collect();
        let big_b: String = (1..=450).map(|i| format!("b_line_{i:04}_{}\n", "y".repeat(55))).collect();
        std::fs::write(root.join("big_a.txt"), &big_a).unwrap();
        std::fs::write(root.join("big_b.txt"), &big_b).unwrap();
        let lw = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let mut out = run_bash(
            &data,
            &root,
            &json!({"commands": ["cat big_a.txt", "cat big_b.txt"]}),
            lw,
            cancel.clone(),
            &bg,
        )
        .await;
        assert!(out.ok && out.process_truncated, "two 30KiB cats must waterfill-clip under 40KiB");
        assert!(out.read_snapshots.is_empty(), "clipped commands must drop ReadSnapshots so hidden lines never stub as read");
        let mut rc = ReadCache::with_caps(&root, lw);
        rc.observe("bash", &json!({"commands": ["cat big_a.txt", "cat big_b.txt"]}), &mut out, false);
        assert!(rc.lookup("read_file", &json!({"path": "big_a.txt"})).is_none());
        assert!(rc.lookup("read_file", &json!({"path": "big_b.txt"})).is_none());

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v21_parse_tool_args_repairs_and_cliff_read_caps() {
        // 1. parse_tool_args recovers double-encoded JSON, fenced JSON, and trailing commas while preserving strings.
        assert_eq!(
            parse_tool_args(r#""{\"path\":\"a.rs\",\"offset\":1}""#).unwrap(),
            json!({"path": "a.rs", "offset": 1})
        );
        assert_eq!(
            parse_tool_args("```json\n{\"path\": \"a.rs\", \"arr\": [1, 2,],}\n```").unwrap(),
            json!({"path": "a.rs", "arr": [1, 2]})
        );
        assert_eq!(
            parse_tool_args(r#"{"code": "a = [1, ]", "x": 1,}"#).unwrap(),
            json!({"code": "a = [1, ]", "x": 1})
        );
        // Genuinely broken JSON returns the original serde_json::Error column.
        let bad = r#"{"path": bad}"#;
        assert_eq!(
            parse_tool_args(bad).unwrap_err().column(),
            serde_json::from_str::<Value>(bad).unwrap_err().column()
        );

        // 2. repair_tool_call alias expansion and non-destructive timeout_ms fallback.
        let mut a = json!({
            "file": "a.rs",
            "old_text": "foo",
            "new_text": "bar",
            "timeoutMs": "bad",
            "timeout_ms": 2500
        });
        assert_eq!(repair_tool_call("edit_file", &mut a), "edit_file");
        assert_eq!(a["path"], "a.rs");
        assert_eq!(a["old_string"], "foo");
        assert_eq!(a["new_string"], "bar");
        assert_eq!(a["timeout_secs"], 3);
        assert_eq!(a["timeoutMs"], "bad");

        let mut ls_a = json!({"dir": "src"});
        repair_tool_call("grep", &mut ls_a);
        assert_eq!(ls_a["path"], "src");
        let mut ls_b = json!({"directory": "crates"});
        repair_tool_call("grep", &mut ls_b);
        assert_eq!(ls_b["path"], "crates");

        // 3. OutputCaps tightens read_bytes/batch_read_bytes near 220k+ prompt pressure on cliff models.
        let base = OutputCaps::from_settings(&crate::config::Settings::default(), Some(1_000_000));
        assert_eq!(base.read_bytes(), 64 * 1024);
        assert_eq!(base.batch_read_bytes(), 128 * 1024);
        let below = base.scaled_for_prompt(180_000, 1_000_000, Some(272_000));
        assert_eq!(below.read_bytes(), 64 * 1024);
        let cliff = base.scaled_for_prompt(225_000, 1_000_000, Some(272_000));
        assert_eq!(cliff.read_bytes(), 32 * 1024);
        assert_eq!(cliff.batch_read_bytes(), 64 * 1024);
    }

    #[test]
    fn v22_small_file_long_lines_and_numeric_telemetry_distill() {
        // 1. Small file (<=16 KiB) with 3,600-char FASTA lines returns complete lines without 2,000-char clip.
        let dir = std::env::temp_dir().join(format!("omx-v22-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let seq = "acgt".repeat(900); // 3,600 chars
        std::fs::write(dir.join("seq.fasta"), format!(">input\n{seq}\n>output\n{seq}\n")).unwrap();
        let out = read_single_file(
            &dir,
            &json!({"path": "seq.fasta"}),
            (OutputCaps::default(), MAX_READ_BYTES),
            ReadImageLimits::single(),
            &CancelToken::default(),
        )
        .unwrap();
        assert!(out.ok && out.output.contains(&seq) && !out.output.contains("truncated"), "{}", out.output);
        let _ = std::fs::remove_dir_all(&dir);

        // 2. Repetitive numeric telemetry (>12 KiB, >=180 lines, >=150 matching float/multi-num skeleton) collapses cleanly.
        let mut dump = String::from("time 1.8 queries 405363 jumps 3000\nclusters: 883\n");
        for i in 0..883 {
            let _ = writeln!(dump, "size={:4} best_cos=1.000000", 115usize.saturating_sub(i / 8));
        }
        let d = distill_process_text(&dump, true);
        assert!(d.len() < 2_000 && d.contains("similar numeric lines collapsed"), "len={}", d.len());
        assert!(d.contains("clusters: 883") && d.contains("size= 115 best_cos=1.000000"));

        // 3. Two-integer rotation loop (GLM-5.3 dna-insert T14) collapses cleanly; 1-number synthetic lines stay intact.
        let mut rots = String::from("linear top length: 3630\n");
        for i in 0..600 {
            let _ = writeln!(rots, "rot {i} first mismatch at {}", i % 3);
        }
        let dr = distill_process_text(&rots, true);
        assert!(dr.len() < 2_000 && dr.contains("similar numeric lines collapsed"), "len={}", dr.len());
        let mut one_num = String::new();
        for i in 0..400 {
            let _ = writeln!(one_num, "line {i:05} {}", "x".repeat(40));
        }
        assert_eq!(distill_process_text(&one_num, true).as_ref(), one_num.as_str());

        // 4. Long single-line numeric array (GLM-5.3 dna-insert T06) collapses while DNA, diff, and error lines stay intact.
        let mut arr = String::from("output len=3630\ndiff positions: ");
        for i in 215..2566 {
            let _ = write!(arr, "{i} ");
        }
        let dna = "acgt".repeat(900);
        let _ = writeln!(arr, "\ninput: {dna}\nprefix match: yes");
        let da = distill_process_text(&arr, true);
        assert!(da.len() < 6_000 && da.contains("bytes of numeric array collapsed") && da.contains(&dna), "len={}", da.len());
        let diff_num = format!("+{}\n", "12345 ".repeat(2_200));
        assert_eq!(distill_process_text(&diff_num, true).as_ref(), diff_num.as_str());
        let err_num = format!("{} ERROR {}\n", "12345 ".repeat(1_100), "67890 ".repeat(1_100));
        assert_eq!(distill_process_text(&err_num, true).as_ref(), err_num.as_str());

        // 5. Large-window 20KiB numeric table saves full uncollapsed output to cmd-ok-*.log and cites its path.
        let bdir = temp_project();
        let mut big_num = String::new();
        for i in 0..800 {
            let _ = writeln!(big_num, "size={:4} best_cos={:.6}", 115usize.saturating_sub(i / 8), 1.0 - (i as f64) * 1e-6);
        }
        let po = rendered_output(
            execution::CapturedStream { head: big_num.as_bytes().to_vec(), tail: Vec::new(), total_bytes: big_num.len() as u64 },
            execution::CapturedStream::default(),
            None,
            false,
        );
        let (rendered, tr) = render_process_output_for(&po, LARGE_WINDOW_BASH_OUTPUT_BYTES, false, Some((LARGE_WINDOW_BASH_OK_INLINE_CAP_BYTES, &bdir)));
        assert!(tr && rendered.len() < 3_000 && rendered.contains("numeric output collapsed; full output saved to "), "{rendered}");
        let log = bdir.join("cmd-logs");
        let saved = fs::read_dir(&log).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::read_to_string(saved).unwrap(), big_num);
        let _ = fs::remove_dir_all(&bdir);

        // 6. Moderate 90-line frame table (<12 KiB) and error lines stay 100% preserved.
        let mut frames = String::new();
        for f in 0..90 {
            let _ = writeln!(frames, "({f}, np.int32(242), (10, 133, 36, 17, 24.4, 142.9))");
        }
        assert_eq!(distill_process_text(&frames, true).as_ref(), frames.as_str());
    }

    #[tokio::test]
    async fn v24_track_c_caps_vision_rss_and_py_exit_context() {
        // 1. scaled_for_prompt: 1M non-cliff scales at 500k/650k/800k, never choking at 100k-499k;
        //    272k tariff cliff preserves 100k/160k/220k breakpoints.
        let m1 = OutputCaps::from_settings(&crate::config::Settings::default(), Some(1_000_000));
        for used in [0, 100_000, 225_000, 499_999] {
            let s = m1.scaled_for_prompt(used, 1_000_000, None);
            assert_eq!(s.bash_output_bytes(), 40 * 1024, "1M non-cliff used={used}");
            assert_eq!(s.read_bytes(), 64 * 1024, "1M non-cliff read used={used}");
            assert_eq!(s.batch_read_bytes(), 128 * 1024);
        }
        for (used, exp_bash, exp_read) in [
            (500_000usize, 20_480usize, 64 * 1024),
            (649_999, 20_480, 64 * 1024),
            (650_000, 14_336, 64 * 1024),
            (799_999, 14_336, 64 * 1024),
            (800_000, 10_240, 32 * 1024),
        ] {
            let s = m1.scaled_for_prompt(used, 1_000_000, None);
            assert_eq!(s.bash_output_bytes(), exp_bash, "1M used={used}");
            assert_eq!(s.read_bytes(), exp_read, "1M read used={used}");
        }
        for (used, exp_bash, exp_read) in [
            (99_999usize, 40 * 1024, 64 * 1024),
            (100_000, 20_480, 64 * 1024),
            (160_000, 14_336, 64 * 1024),
            (220_000, 10_240, 32 * 1024),
        ] {
            let s = m1.scaled_for_prompt(used, 1_000_000, Some(272_000));
            assert_eq!(s.bash_output_bytes(), exp_bash, "272k cliff used={used}");
            assert_eq!(s.read_bytes(), exp_read, "272k cliff read used={used}");
        }
        assert_eq!(m1.scaled_for_prompt(28_000, 1_000_000, Some(200_000)).bash_output_bytes(), 20_480);
        assert_eq!(m1.scaled_for_prompt(148_000, 1_000_000, Some(200_000)).bash_output_bytes(), 10_240);

        // 2. Vision ergonomics: image_input=false actionable error + extreme strip downscale hint.
        let dir = temp_project();
        let cancel = Arc::new(CancelToken::default());
        let png64 = encode_png_rgb(&synthetic_rgb(64, 48));
        fs::write(dir.join("chart.png"), &png64).unwrap();
        fs::write(dir.join("trunc.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(dir.join("blob.bin"), [0x00u8, 0xFF, 0xFE, 0x01, 0x02]).unwrap();
        let text_only = OutputCaps { images: false, ..OutputCaps::default() };
        let e_img = read_single_file(&dir, &json!({"path": "chart.png"}), (text_only, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).err().unwrap();
        assert_eq!(
            e_img,
            "chart.png is an image (image/png, 64x48); image viewing is disabled for this model — inspect pixels programmatically"
        );
        let e_trunc = read_single_file(&dir, &json!({"path": "trunc.png"}), (text_only, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).err().unwrap();
        assert_eq!(
            e_trunc,
            "trunc.png is an image (image/png); image viewing is disabled for this model — inspect pixels programmatically"
        );
        let e_bin = read_single_file(&dir, &json!({"path": "blob.bin"}), (text_only, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).err().unwrap();
        assert_eq!(e_bin, "blob.bin is not a UTF-8 text file");

        let vis_caps = OutputCaps { images: true, ..OutputCaps::default() };
        let strip_png = encode_png_rgb(&synthetic_rgb(2048, 80)); // -> 1024x40 (short edge < 64)
        fs::write(dir.join("strip.png"), &strip_png).unwrap();
        let o_strip = read_single_file(&dir, &json!({"path": "strip.png"}), (vis_caps, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).unwrap();
        assert!(
            o_strip.ok
                && o_strip.output.contains("resized from 2048x80; severe downscale; tile as a 2D grid or crop for legibility")
                && o_strip.output.ends_with(", shown to you as an image"),
            "strip={}",
            o_strip.output
        );
        let big4x_png = encode_png_rgb(&synthetic_rgb(4200, 400)); // -> 1024x97 (>4x scale reduction)
        fs::write(dir.join("wide4x.png"), &big4x_png).unwrap();
        let o_4x = read_single_file(&dir, &json!({"path": "wide4x.png"}), (vis_caps, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).unwrap();
        assert!(
            o_4x.ok && o_4x.output.contains("severe downscale; tile as a 2D grid or crop for legibility"),
            "wide4x={}",
            o_4x.output
        );
        let mild_png = encode_png_rgb(&synthetic_rgb(1600, 800)); // -> 1024x512 (mild resize, no warning)
        fs::write(dir.join("mild.png"), &mild_png).unwrap();
        let o_mild = read_single_file(&dir, &json!({"path": "mild.png"}), (vis_caps, MAX_READ_BYTES), ReadImageLimits::single(), &cancel).unwrap();
        assert!(
            o_mild.ok && o_mild.output.contains("(resized from 1600x800)") && !o_mild.output.contains("severe downscale"),
            "mild={}",
            o_mild.output
        );

        // 3. Actionable high-RSS OOM warning when peak_rss * 2 >= mem_limit.
        let warn_msg = "[warn: peak RSS >=50% of container RAM — stream/chunk data to avoid OOM on larger inputs]";
        let hi_long = long_bash_telemetry(Duration::from_secs(48), Some((1.23 * 1024.0 * 1024.0 * 1024.0) as u64), Some(2048)).unwrap();
        assert!(hi_long.contains("[bash: 48s elapsed, peak RSS 1.23/2.00 GiB]") && hi_long.contains(warn_msg), "{hi_long}");
        let exact_50 = long_bash_telemetry(Duration::from_secs(30), Some(1024 * 1024 * 1024), Some(2048)).unwrap();
        assert!(exact_50.contains(warn_msg), "{exact_50}");
        let under_50 = long_bash_telemetry(Duration::from_secs(48), Some(1024 * 1024 * 1024 - 1), Some(2048)).unwrap();
        assert!(!under_50.contains(warn_msg), "{under_50}");
        let hi_fast = long_bash_telemetry(Duration::from_secs(10), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64), Some(2048)).unwrap();
        assert!(hi_fast.contains("[bash: 10s elapsed, peak RSS 1.50/2.00 GiB]") && hi_fast.contains(warn_msg), "{hi_fast}");
        assert_eq!(long_bash_telemetry(Duration::from_secs(10), Some(512 * 1024 * 1024), Some(2048)), None);

        // 4. py [exit N] from _sh() triggers append_bash_error_context even when py outcome.ok == true!
        let data = temp_project();
        fs::write(dir.join("broken_mod.py"), "def run():\n    assert False, 'FAIL_MARKER_V24'\nrun()\n").unwrap();
        let (core, _rx) = crate::state::Core::new(data.clone()).unwrap();
        let reg = crate::registry::Registry::builtin_only();
        let rc = ReadCache::with_caps(&dir, OutputCaps::default());
        for code in [
            "print(sh('python3 broken_mod.py'))",
            "sh('python3 broken_mod.py')",
        ] {
            let out = rc
                .run(
                    &reg,
                    "py",
                    &json!({"code": code}),
                    &core,
                    OutputCaps::default(),
                    &cancel,
                )
                .await;
            assert!(
                out.ok
                    && out.output.contains("[exit ")
                    && out.output.contains("[error context: broken_mod.py:2]")
                    && out.output.contains("FAIL_MARKER_V24"),
                "code={code} out={}",
                out.output
            );
        }
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn h06_h15_h16_m07_security_regressions() {
        use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        // H-06: PatchOp::Update with move_to checks write_file on source path as well as destination.
        let patch = "*** Begin Patch\n*** Update File: protected.txt\n*** Move to: moved.txt\n@@\n-old\n+new\n*** End Patch";
        let args = json!({"patch": patch});
        let (targets, _) = tool_check_targets("edit_file", &args);
        assert!(
            targets
                .iter()
                .any(|(t, v, _)| *t == "write_file" && v["path"] == "protected.txt"),
            "move_to must check write_file on source path: {targets:?}"
        );
        assert!(
            targets
                .iter()
                .any(|(t, v, _)| *t == "write_file" && v["path"] == "moved.txt"),
            "move_to must check write_file on dest path: {targets:?}"
        );
        let root = temp_project();
        fs::create_dir_all(root.join(".openmax")).unwrap();
        fs::write(
            root.join(".openmax/permissions.toml"),
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"^protected\\.txt$\"\n",
        )
        .unwrap();
        let data = temp_project();
        let perms = TurnPermissions::new(Permissions::discover(&root, &data));
        assert!(matches!(
            evaluate_permissions(&perms, "edit_file", &args),
            PermissionDecision::Deny { .. }
        ));

        // H-15: write_file / write_regular breaks hardlinks safely when !allow_outside_root
        // so outside-root hardlinked target is never clobbered in-place; write_in_place caps backup read.
        let outside = outside_dir();
        let secret = outside.join("outside_secret.txt");
        fs::write(&secret, "original outside\n").unwrap();
        let alias = root.join("alias.txt");
        fs::hard_link(&secret, &alias).unwrap();
        assert_eq!(fs::metadata(&secret).unwrap().nlink(), 2);
        let out = write_file(&root, &json!({"path": "alias.txt", "content": "updated inside\n"}));
        assert!(out.ok, "{}", out.output);
        assert_eq!(fs::read_to_string(&alias).unwrap(), "updated inside\n");
        assert_eq!(fs::read_to_string(&secret).unwrap(), "original outside\n");
        assert_eq!(fs::metadata(&alias).unwrap().nlink(), 1);
        assert_eq!(fs::metadata(&secret).unwrap().nlink(), 1);

        let huge = root.join("huge.bin");
        let f_huge = fs::File::create(&huge).unwrap();
        f_huge.set_len(17 * 1024 * 1024).unwrap();
        drop(f_huge);
        let f_wr = fs::OpenOptions::new().write(true).open(&huge).unwrap();
        let m_huge = f_wr.metadata().unwrap();
        assert!(write_in_place(&huge, f_wr, &m_huge, "huge.bin", b"small").is_err());

        // H-16: write_ok_spill_log creates cmd-logs/ 0o700 and log file 0o600.
        let proc_out = rendered_output(
            stream(12, b"hello world\n", b""),
            stream(0, b"", b""),
            None,
            false,
        );
        let spill = write_ok_spill_log(&data, &proc_out).expect("expected spill log");
        assert_eq!(
            fs::metadata(data.join("cmd-logs")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(&spill).unwrap().permissions().mode() & 0o777, 0o600);

        // M-07: scratch_root_metadata_ok rejects group-writable (0o770) directories.
        let grp_dir = root.join("grp_scratch");
        fs::create_dir(&grp_dir).unwrap();
        fs::set_permissions(&grp_dir, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!scratch_root_metadata_ok(&fs::symlink_metadata(&grp_dir).unwrap()));
        fs::set_permissions(&grp_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(scratch_root_metadata_ok(&fs::symlink_metadata(&grp_dir).unwrap()));

        // M-07: prepare_images uses open_regular (rejects symlinks & FIFOs without blocking).
        let img_real = outside.join("real.png");
        fs::write(&img_real, b"\x89PNG\r\n\x1a\n").unwrap();
        let img_lnk = root.join("lnk.png");
        std::os::unix::fs::symlink(&img_real, &img_lnk).unwrap();
        let img_fifo = root.join("fifo.png");
        let cf = std::ffi::CString::new(img_fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cf.as_ptr(), 0o600) }, 0);
        let (imgs, omitted) = prepare_images(
            &[
                ("lnk.png".into(), img_lnk),
                ("fifo.png".into(), img_fifo),
            ],
            &mut None,
        );
        assert!(imgs.is_empty() && omitted.len() == 2);

        // M-07: WalkEntry::read_bounded refuses symlink (when !is_lnk) and FIFO, and visit_dir_with_fd refuses symlink when nofollow=true.
        let dir_lnk = root.join("dir_lnk");
        std::os::unix::fs::symlink(&outside, &dir_lnk).unwrap();
        assert!(visit_dir_raw(&dir_lnk, |_, _, _, _| true).is_none());
        let cname_lnk = std::ffi::CString::new("lnk.png").unwrap();
        let cname_fifo = std::ffi::CString::new("fifo.png").unwrap();
        let dir_c = std::ffi::CString::new(root.as_os_str().as_bytes()).unwrap();
        let dfd = unsafe { libc::open(dir_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        assert!(dfd >= 0);
        let mut buf = Vec::new();
        let we_lnk = WalkEntry {
            dir: &root,
            dfd,
            nb: b"lnk.png",
            c_ptr: cname_lnk.as_ptr(),
            is_lnk: false,
        };
        assert!(we_lnk.read_bounded(&mut buf).is_err());
        let we_fifo = WalkEntry {
            dir: &root,
            dfd,
            nb: b"fifo.png",
            c_ptr: cname_fifo.as_ptr(),
            is_lnk: false,
        };
        assert!(we_fifo.read_bounded(&mut buf).is_err());
        unsafe { libc::close(dfd) };

        // H-19: resolve_cached_path_exe drops empty and relative PATH entries.
        let abs_bin = root.join("abs_bin");
        fs::create_dir(&abs_bin).unwrap();
        let exe_path = abs_bin.join("omx_probe_exe");
        fs::write(&exe_path, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_exe_in_path("omx_probe_exe", OsStr::new(".:")), None);
        assert_eq!(
            resolve_exe_in_path(
                "omx_probe_exe",
                &std::ffi::OsString::from(format!(":.:{}", abs_bin.display()))
            ),
            Some(exe_path)
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&data);
    }
}
