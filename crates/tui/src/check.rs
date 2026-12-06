use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt},
    io::AsRawFd,
};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime};

use open_max_core::config::{ApprovalMode, ReasoningEffort, Settings};
use open_max_core::permissions::{PermissionDecision, Permissions};
use open_max_core::state::{CancelToken, Core};
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use open_max_core::{hooks, providers, sessions, templates, tools};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::headless::{
    format_cap_stop_line, run_session, run_session_with_options, HeadlessArgs, OutputSpool,
    RunOptions,
};

#[derive(Clone, Debug)]
pub struct CheckOptions {
    pub effort: Option<Option<ReasoningEffort>>,
    pub recovery: bool,
}
impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            effort: None,
            recovery: true,
        }
    }
}

pub(crate) const MAX_FILES: usize = 50_000;
const CHECK_MAX_ROUNDS: usize = 3;
const CHECK_VERDICT_ROUNDS: usize = 1;
const CHECKER_CANCEL_WAIT: Duration = Duration::from_secs(5);
const CHECKER_BRAKE_FLOOR: usize = 4_096;
const CHECKER_MIN_TOKENS: usize = 2_048;
const CHECKER_MAX_TOKENS: usize = 16_384;
const CHECKER_VERDICT_RESERVE: usize = 512;
const HIGH_RISK_REPLY_CUTS: usize = 4;
const MAX_OBJECTIONS: usize = 5;
const MARKER: &str = "OPENMAX_CHECK";
const VENDOR: &str = ".git node_modules .venv venv __pycache__ target .pnpm-store .yarn .mypy_cache .pytest_cache .tox .gradle .next .nuxt";
const MUTATE: &str = "rm mv cp mkdir touch chmod chown ln tee patch dd install truncate rsync tar unzip rmdir";
const SHELLS: &str = "sh bash dash zsh ksh ash csh tcsh fish";
const PASSIVE: &str =
    "ls pwd cat head tail echo printf wc stat file which whoami id date true cd tree find";
const PIPE_FEEDER: &str = "echo printf";
const LOOKUP_PROBE: &str = "grep egrep fgrep rg pgrep";
const REDIR_OPS: &[&str] = &[
    "&>>", "&>", "<<<", "<<-", "<<", ">>", ">|", "<>", ">&", "<&", ">", "<",
];
const PYTEST_ARG_OPTS: &str = "-k -m -o -c -n -p -W -r --rootdir --confcutdir --maxfail --tb --junitxml --cov --ignore --ignore-glob --deselect --basetemp";

fn has_word(list: &str, w: &str) -> bool {
    !w.is_empty() && list.split(' ').any(|x| x == w)
}

fn dir_entries(p: impl AsRef<Path>) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(p).into_iter().flatten().flatten()
}

fn json_events(log: &str) -> impl Iterator<Item = Value> + '_ {
    log.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
}

fn mode(m: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    return m.permissions().mode();
    #[cfg(not(unix))]
    {
        let _ = m;
        0
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(dir)
}

// Copy via `io::copy` + `fchmod` to avoid macOS `copyfile`/`clonefile` metadata issues.
fn copy_file_mode(from: &Path, to: &Path, m: u32) -> std::io::Result<()> {
    if let Some(p) = to.parent() {
        fs::create_dir_all(p)?;
    }
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    o.mode(0o600);
    let mut dst = o.open(to)?;
    std::io::copy(&mut File::open(from)?, &mut dst)?;
    #[cfg(unix)]
    let _ = dst.set_permissions(fs::Permissions::from_mode(m));
    Ok(())
}

fn remove_path(path: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(path) else {
        return true;
    };
    if m.is_dir() && fs::remove_dir_all(path).is_err() {
        let _ = set_dir_mode(path, 0o700);
        let _ = fs::remove_dir_all(path);
    } else if !m.is_dir() {
        let _ = fs::remove_file(path);
    }
    fs::symlink_metadata(path).is_err()
}

fn trim_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    format!("[…]\n{}", &s[i..])
}

struct SnapGuard(Option<PathBuf>);
impl Drop for SnapGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            remove_path(&p);
        }
    }
}

struct MarkGuard(Option<File>);
impl Drop for MarkGuard {
    fn drop(&mut self) {
        self.0.take();
        std::env::remove_var(MARKER);
    }
}

#[derive(Clone)]
struct ProcMark {
    tag: String,
    file: PathBuf,
}

impl ProcMark {
    fn new(tag: String, file: PathBuf) -> Self {
        Self { tag, file }
    }

    fn hold(&self) -> MarkGuard {
        std::env::set_var(MARKER, &self.tag);
        if let Some(p) = self.file.parent() {
            let _ = ensure_private_dir(p);
        }
        let mut o = OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        o.mode(0o600);
        let file = o.open(&self.file).ok();
        #[cfg(unix)]
        if let Some(ref f) = file {
            // SAFETY: clears FD_CLOEXEC so descendants inherit this marker fd across exec/setsid.
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFD, 0) };
        }
        MarkGuard(file)
    }

    #[cfg(unix)]
    fn pids(&self) -> Vec<i32> {
        let (env, me) = (format!("{MARKER}={}", self.tag), std::process::id() as i32);
        let flag = open_max_core::execution::LIFELINE_FLAG;
        let suf = format!("/{me}.groups");
        let is_lifeline = |s: &str| s.contains(flag) && s.contains(&suf);
        let mut pids: Vec<i32> = if cfg!(target_os = "linux") {
            let canon = fs::canonicalize(&self.file).unwrap_or_else(|_| self.file.clone());
            let del = OsString::from(format!("{} (deleted)", canon.display()));
            dir_entries("/proc")
                .filter_map(|e| {
                    let p: i32 = e.file_name().to_str()?.parse().ok().filter(|&p| p != me)?;
                    let env_hit = fs::read(format!("/proc/{p}/environ"))
                        .is_ok_and(|b| b.split(|&c| c == 0).any(|v| v == env.as_bytes()));
                    let fd_hit = !env_hit
                        && dir_entries(format!("/proc/{p}/fd")).any(|f| {
                            fs::read_link(f.path())
                                .is_ok_and(|t| t == self.file || t == canon || t.as_os_str() == del)
                        });
                    let cmd = (env_hit || fd_hit)
                        .then(|| fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default())?;
                    (!is_lifeline(&String::from_utf8_lossy(&cmd))).then_some(p)
                })
                .collect()
        } else {
            let run = |prog: &str, args: &[&OsStr]| -> String {
                Command::new(prog)
                    .args(args)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .map_or_else(
                        |_| String::new(),
                        |o| String::from_utf8_lossy(&o.stdout).into(),
                    )
            };
            let ps = run(
                "ps",
                &["axeww", "-o", "pid=", "-o", "command="].map(OsStr::new),
            );
            let lsof = run(
                "lsof",
                &[OsStr::new("-t"), OsStr::new("--"), self.file.as_os_str()],
            );
            let shown = ps.lines().filter_map(|l| {
                let mut ws = l.split_whitespace();
                let p: i32 = ws.next()?.parse().ok()?;
                (ws.any(|w| w == env) && !is_lifeline(l)).then_some(p)
            });
            let holding = lsof.lines().filter_map(|l| l.trim().parse::<i32>().ok());
            shown.chain(holding).filter(|&p| p != me).collect()
        };
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    fn stop(&self) -> Vec<i32> {
        #[cfg(unix)]
        {
            let mut stopped = Vec::new();
            for r in 0..30 {
                let pids = self.pids();
                if pids.is_empty() {
                    break;
                }
                let sig = if r < 5 { libc::SIGTERM } else { libc::SIGKILL };
                for pid in pids {
                    // SAFETY: signals a descendant carrying this check's marker env or inherited fd.
                    unsafe { libc::kill(pid, sig) };
                    if !stopped.contains(&pid) {
                        stopped.push(pid);
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            stopped
        }
        #[cfg(not(unix))]
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CleanSkipAudit {
    workspace_mutated: bool,
    verified_after_last_edit: bool,
    substantive_verify_after_last_edit: bool,
    clean_stop: bool,
    unresolved_failure: bool,
    compaction_reset: bool,
    reply_cuts: usize,
}
impl CleanSkipAudit {
    fn base_clean(&self) -> bool {
        self.workspace_mutated
            && self.verified_after_last_edit
            && self.clean_stop
            && !self.unresolved_failure
    }
    fn can_skip(&self) -> bool {
        self.base_clean() && self.high_risk_bypass_reason().is_none()
    }
    fn high_risk_bypass_reason(&self) -> Option<&'static str> {
        if !self.base_clean() {
            None
        } else if self.compaction_reset {
            Some("compaction_reset")
        } else if self.reply_cuts >= HIGH_RISK_REPLY_CUTS {
            Some("heavy_reply_cuts")
        } else if !self.substantive_verify_after_last_edit {
            Some("tmp_scratch_verify_only")
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BashEffect {
    pub(crate) mutated: bool,
    pub(crate) verified_after_last_mutation: bool,
    pub(crate) substantive_verification: bool,
    pub(crate) passive_lookup: bool,
}
impl BashEffect {
    const fn unverified(mutated: bool) -> Self {
        Self {
            mutated,
            verified_after_last_mutation: false,
            substantive_verification: false,
            passive_lookup: false,
        }
    }
}

fn has_shell_expansion(p: &str) -> bool {
    p.bytes().any(|b| b"\0${}`~\\()!*?[]".contains(&b))
}

fn is_safe_subpath(s: &str) -> bool {
    !has_shell_expansion(s)
        && s.split('/').all(|c| c != "..")
        && s.split('/').any(|c| !c.is_empty() && c != ".")
}

fn is_safe_temp_path(p: &str) -> bool {
    p.strip_prefix("/tmp/")
        .or_else(|| p.strip_prefix("/var/tmp/"))
        .is_some_and(is_safe_subpath)
}

fn is_safe_temp_target(p: &str, in_temp: bool) -> bool {
    is_safe_temp_path(p) || (in_temp && !p.starts_with('/') && is_safe_subpath(p))
}

fn is_temp_path_ref(p: &str, in_temp: bool) -> bool {
    let t = p.trim_end_matches('/');
    !t.is_empty()
        && (matches!(t, "/tmp" | "/var/tmp")
            || t.starts_with("/tmp/")
            || t.starts_with("/var/tmp/")
            || (in_temp && !t.starts_with('/') && t.split('/').all(|c| c != "..")))
}

fn is_safe_cache_path(p: &str) -> bool {
    let t = p.trim_end_matches('/');
    !t.is_empty()
        && !has_shell_expansion(t)
        && t.split('/').all(|c| c != "..")
        && t.split('/')
            .any(|c| matches!(c, "__pycache__" | ".pytest_cache" | ".mypy_cache"))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'+')
}

pub(crate) fn strip_shell_literals(cmd: &str) -> Option<(String, Vec<String>)> {
    let b = cmd.as_bytes();
    let (mut out, mut pending, mut lits) = (
        String::with_capacity(cmd.len()),
        Vec::<(String, bool, bool)>::new(),
        Vec::<String>::new(),
    );
    let (mut i, mut ws) = (0, true);
    let next_ch = |i: &mut usize| -> Option<char> {
        let ch = cmd.get(*i..)?.chars().next()?;
        *i += ch.len_utf8();
        Some(ch)
    };
    let eol = |k: usize| match b.get(k) {
        Some(b'\n') => Some(k + 1),
        Some(b'\r') if b.get(k + 1) == Some(&b'\n') => Some(k + 2),
        _ => None,
    };
    let scan_sq = |i: &mut usize| -> Option<&str> {
        let s = *i + 1;
        *i = s + cmd[s..].find('\'')? + 1;
        Some(&cmd[s..*i - 1])
    };
    let scan_esc = |i: &mut usize, q: char, mut dst: Option<&mut String>| -> Option<()> {
        loop {
            let c = match next_ch(i)? {
                c if c == q => return Some(()),
                '\\' => next_ch(i)?,
                c => c,
            };
            if let Some(d) = dst.as_deref_mut() {
                d.push(c);
            }
        }
    };
    let push_lit = |out: &mut String, lits: &mut Vec<String>, prefix: &str, s: &str| {
        let idx = lits.len();
        lits.push(s.to_owned());
        let _ = write!(out, "{prefix}{idx}");
    };
    let emit = |out: &mut String, lits: &mut Vec<String>, s: &str, ws: bool| {
        if !s.is_empty() && s.bytes().all(is_word_byte) {
            out.push_str(s);
        } else if ws && is_safe_temp_path(s) {
            out.push_str("/tmp/_");
        } else {
            push_lit(out, lits, "$q", s);
        }
    };
    while i < b.len() {
        match b[i] {
            b'\n' => {
                i += 1;
                let had = !pending.is_empty();
                for (delim, strip_tabs, quoted) in pending.drain(..) {
                    loop {
                        if i >= b.len() {
                            return None;
                        }
                        let end = cmd[i..].find('\n').map_or(b.len(), |p| i + p);
                        let raw = &cmd[i..end];
                        let line = raw.strip_suffix('\r').unwrap_or(raw);
                        i = (end + 1).min(b.len());
                        let cand = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line
                        };
                        if cand == delim {
                            break;
                        }
                        if !quoted {
                            let (lb, mut j) = (line.as_bytes(), 0);
                            while j < lb.len() {
                                if lb[j] == b'\\' {
                                    j += 2;
                                } else if lb[j] == b'`' || lb.get(j..j + 2) == Some(b"$(") {
                                    out.push_str(" $(subst)");
                                    break;
                                } else {
                                    j += 1;
                                }
                            }
                        }
                    }
                }
                if !had || i < b.len() {
                    out.push('\n');
                }
                ws = true;
            }
            b'#' if ws => i += cmd[i..].find('\n').unwrap_or(b.len() - i),
            b'\\' if i + 1 < b.len() => {
                if let Some(n) = eol(i + 1) {
                    i = n;
                } else {
                    i += 1;
                    let c = next_ch(&mut i)?;
                    let ok = c.is_ascii() && is_word_byte(c as u8);
                    out.push(if ok { c } else { '_' });
                    ws = false;
                }
            }
            b'$' if b.get(i + 1) == Some(&b'\'') => {
                i += 2;
                let mut unesc = String::new();
                scan_esc(&mut i, '\'', Some(&mut unesc))?;
                push_lit(&mut out, &mut lits, "$q", &unesc);
                ws = false;
            }
            b'\'' => {
                let s = scan_sq(&mut i)?;
                emit(&mut out, &mut lits, s, ws);
                ws = false;
            }
            b'"' => {
                i += 1;
                let (mut unesc, mut subst, mut param) = (String::new(), false, false);
                loop {
                    match next_ch(&mut i)? {
                        '"' => break,
                        '\\' if i < b.len() => {
                            if let Some(n) = eol(i) {
                                i = n;
                            } else if matches!(b[i], b'$' | b'`' | b'"' | b'\\') {
                                unesc.push(next_ch(&mut i)?);
                            } else {
                                unesc.push('\\');
                            }
                        }
                        '`' => subst = true,
                        '$' if b.get(i) == Some(&b'(') => {
                            subst = true;
                            i += 1;
                        }
                        '$' => {
                            param = true;
                            unesc.push('$');
                        }
                        ch => unesc.push(ch),
                    }
                }
                match (subst, param) {
                    (true, _) => out.push_str("$(subst)"),
                    (_, true) => push_lit(&mut out, &mut lits, "$v", &unesc),
                    _ => emit(&mut out, &mut lits, &unesc, ws),
                }
                ws = false;
            }
            b'<' if b.get(i..i + 3) == Some(b"<<<") => {
                out.push_str("<<<");
                i += 3;
                ws = false;
            }
            b'<' if b.get(i..i + 2) == Some(b"<<") => {
                i += 2;
                let strip_tabs = b.get(i) == Some(&b'-');
                i += usize::from(strip_tabs);
                while matches!(b.get(i), Some(b' ' | b'\t')) {
                    i += 1;
                }
                let (mut delim, mut quoted) = (String::new(), false);
                while i < b.len() && !b" \t\n\r;&|()<>".contains(&b[i]) {
                    match b[i] {
                        b'\'' => delim.push_str(scan_sq(&mut i)?),
                        b'"' => {
                            i += 1;
                            scan_esc(&mut i, '"', Some(&mut delim))?;
                        }
                        b'\\' if b.get(i + 1).is_some_and(|&c| c != b'\n') => {
                            i += 1;
                            delim.push(next_ch(&mut i)?);
                        }
                        _ => {
                            delim.push(next_ch(&mut i)?);
                            continue;
                        }
                    }
                    quoted = true;
                }
                if delim.is_empty() {
                    return None;
                }
                pending.push((delim, strip_tabs, quoted));
                out.push(' ');
                ws = false;
            }
            byte => {
                out.push(next_ch(&mut i)?);
                ws = b" \t\r;&|()".contains(&byte);
            }
        }
    }
    pending.is_empty().then_some((out, lits))
}

fn resolve_lits(s: &str, lits: &[String]) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (String::with_capacity(s.len()), 0);
    while i < b.len() {
        if b[i] == b'$' && matches!(b.get(i + 1), Some(b'q' | b'v')) {
            let start = i + 2;
            let mut end = start;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                if let Some(lit) = s[start..end].parse::<usize>().ok().and_then(|idx| lits.get(idx)) {
                    out.push_str(lit);
                    i = end;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellSep {
    And,
    Or,
    Pipe,
    Semi,
    Newline,
    LParen,
    RParen,
    Bg,
}

fn split_shell_ops(stripped: &str) -> Vec<(&str, Option<ShellSep>)> {
    let (b, mut out, mut start, mut i) = (stripped.as_bytes(), Vec::new(), 0, 0);
    while i < b.len() {
        let sep = match b[i] {
            b'\n' => Some((ShellSep::Newline, 1)),
            b';' => Some((ShellSep::Semi, 1)),
            b'(' => Some((ShellSep::LParen, 1)),
            b')' => Some((ShellSep::RParen, 1)),
            b'&' if b.get(i + 1) == Some(&b'&') => Some((ShellSep::And, 2)),
            b'&' if !matches!(b.get(i.wrapping_sub(1)), Some(b'>' | b'<'))
                && b.get(i + 1) != Some(&b'>') =>
            {
                Some((ShellSep::Bg, 1))
            }
            b'|' if b.get(i + 1) == Some(&b'|') => Some((ShellSep::Or, 2)),
            b'|' if b.get(i.wrapping_sub(1)) != Some(&b'>') => Some((ShellSep::Pipe, 1)),
            _ => None,
        };
        if let Some((kind, w)) = sep {
            out.push((stripped[start..i].trim(), Some(kind)));
            i += w;
            start = i;
        } else {
            i += 1;
        }
    }
    let tail = stripped[start..].trim();
    if !tail.is_empty() {
        out.push((tail, None));
    }
    out
}

fn strip_redir_op(s: &str) -> Option<&str> {
    REDIR_OPS.iter().find_map(|op| s.strip_prefix(op))
}

fn stage_command_tokens(stage: &str) -> Vec<&str> {
    let (mut out, mut skip_next) = (Vec::new(), false);
    for tok in stage.split_whitespace() {
        if skip_next {
            skip_next = false;
            continue;
        }
        let after_fd = tok.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(rest) = strip_redir_op(after_fd) {
            if after_fd.len() == tok.len() || !after_fd.starts_with('&') {
                skip_next = rest.is_empty();
                continue;
            }
        }
        if let Some(pos) = tok.find(['>', '<']) {
            let prefix = tok[..pos].trim_end_matches('&');
            if !prefix.is_empty() {
                out.push(prefix);
            }
            skip_next = strip_redir_op(&tok[pos..]).is_some_and(str::is_empty);
            continue;
        }
        out.push(tok);
    }
    out
}

fn is_env_assign(w: &str) -> bool {
    w.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn short_has_flag(w: &str, target: char, arg_chars: &[char]) -> bool {
    w.strip_prefix('-')
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .is_some_and(|s| {
            for c in s.chars() {
                if c == target {
                    return true;
                }
                if arg_chars.contains(&c) {
                    return false;
                }
            }
            false
        })
}

fn short_flag_takes_next(w: &str, arg_chars: &[char]) -> bool {
    w.strip_prefix('-')
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .is_some_and(|s| {
            for (i, c) in s.char_indices() {
                if arg_chars.contains(&c) {
                    return i + c.len_utf8() == s.len();
                }
            }
            false
        })
}

fn skip_wrapper_opts<'a>(
    args: &'a [&'a str],
    takes_arg: &str,
    short_takes_arg: &[char],
    allow_dash: bool,
) -> &'a [&'a str] {
    let mut i = 0;
    while let Some(&a) = args.get(i) {
        if a == "--" {
            return &args[i + 1..];
        }
        if allow_dash && a == "-" {
            i += 1;
        } else if has_word(takes_arg, a) || short_flag_takes_next(a, short_takes_arg) {
            i += 2;
        } else if a.starts_with('-') && a.len() > 1 {
            i += 1;
        } else {
            return &args[i..];
        }
    }
    &[]
}

fn leading_opts_any(
    args: &[&str],
    takes_arg: &str,
    short_takes_arg: &[char],
    allow_dash: bool,
    pred: impl Fn(&str) -> bool,
) -> bool {
    let mut i = 0;
    while let Some(&a) = args.get(i) {
        if a == "--" {
            return false;
        }
        if allow_dash && a == "-" {
            i += 1;
        } else if a.starts_with('-') && a.len() > 1 {
            if pred(a) {
                return true;
            }
            if has_word(takes_arg, a) || short_flag_takes_next(a, short_takes_arg) {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            return false;
        }
    }
    false
}

fn command_slice<'a>(mut slice: &'a [&'a str]) -> &'a [&'a str] {
    loop {
        while let Some((&first, rest)) = slice.split_first() {
            if first == "!" || is_env_assign(first) {
                slice = rest;
            } else {
                break;
            }
        }
        let Some((&first, rest)) = slice.split_first() else {
            return slice;
        };
        slice = match cmd_base(first) {
            "env" => {
                if leading_opts_any(rest, "-u --unset -C --chdir -P", &['u', 'C', 'P'], true, |w| {
                    w == "--split-string"
                        || w.starts_with("--split-string=")
                        || short_has_flag(w, 'S', &['u', 'C', 'P'])
                }) {
                    return slice;
                }
                skip_wrapper_opts(rest, "-u --unset -C --chdir -P", &['u', 'C', 'P'], true)
            }
            "command" => {
                if leading_opts_any(rest, "", &[], false, |w| {
                    short_has_flag(w, 'v', &[]) || short_has_flag(w, 'V', &[])
                }) {
                    return slice;
                }
                skip_wrapper_opts(rest, "", &[], false)
            }
            "sudo" => skip_wrapper_opts(
                rest,
                "-u --user -g --group -h --host -p --prompt -r --role -t --type -C --close-from -D --chdir -R --chroot -T --command-timeout -U --other-user",
                &['u', 'g', 'h', 'p', 'r', 't', 'C', 'D', 'R', 'T', 'U'],
                false,
            ),
            "nohup" => skip_wrapper_opts(rest, "", &[], false),
            "time" => skip_wrapper_opts(rest, "-f --format -o --output", &['f', 'o'], false),
            "nice" => skip_wrapper_opts(rest, "-n --adjustment", &['n'], false),
            "stdbuf" => skip_wrapper_opts(
                rest,
                "-i -o -e --input --output --error",
                &['i', 'o', 'e'],
                false,
            ),
            "timeout" | "gtimeout" => {
                skip_wrapper_opts(rest, "-k --kill-after -s --signal", &['k', 's'], false)
                    .get(1..)
                    .unwrap_or(&[])
            }
            "uv" | "poetry" | "pipenv" | "conda" => {
                let sub = skip_wrapper_opts(
                    rest,
                    "-n --name -p --prefix --python --directory -C --project --config-file --cache-dir --color",
                    &['n', 'p', 'C'],
                    false,
                );
                let Some((&"run", after_run)) = sub.split_first() else {
                    return slice;
                };
                let t = skip_wrapper_opts(
                    after_run,
                    "-n --name -p --prefix --python --with --with-editable --with-requirements --directory -C --project --env-file --group --extra",
                    &['n', 'p', 'C'],
                    false,
                );
                if t.is_empty() {
                    return slice;
                }
                t
            }
            _ => return slice,
        };
    }
}

fn cmd_base(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or("")
}

fn has_short(w: &str, cs: &[char]) -> bool {
    w.strip_prefix('-')
        .is_some_and(|s| !s.starts_with('-') && s.contains(cs))
}

fn stage_cmd_and_args<'a>(tokens: &'a [&'a str]) -> (&'a str, &'a [&'a str]) {
    command_slice(tokens)
        .split_first()
        .map_or(("", &[]), |(first, rest)| (cmd_base(first), rest))
}

fn scan_opts<'a>(
    args: &'a [&'a str],
    takes_arg: &str,
    plus: bool,
    stop: impl Fn(&str) -> bool,
) -> Result<&'a [&'a str], &'a [&'a str]> {
    let mut i = 0;
    while let Some(&a) = args.get(i) {
        if a == "--" {
            return Ok(&args[i + 1..]);
        }
        if stop(a) {
            return Err(&args[i..]);
        }
        if has_word(takes_arg, a) {
            i += 2;
        } else if a.starts_with('-') || (plus && a.starts_with('+')) {
            i += 1;
        } else {
            return Ok(&args[i..]);
        }
    }
    Ok(&[])
}

fn collect_positionals<'a>(args: &'a [&'a str], takes_arg: &str) -> Vec<&'a str> {
    let (mut out, mut it, mut end) = (Vec::new(), args.iter().copied(), false);
    while let Some(a) = it.next() {
        if !end && a == "--" {
            end = true;
        } else if !end && has_word(takes_arg, a) {
            let _ = it.next();
        } else if end || !a.starts_with('-') {
            out.push(a);
        }
    }
    out
}

fn has_flag(args: &[&str], takes_arg: &str, pred: impl Fn(&str) -> bool) -> bool {
    let mut it = args.iter().copied();
    while let Some(w) = it.next() {
        if w == "--" {
            return false;
        }
        if has_word(takes_arg, w) {
            let _ = it.next();
        } else if pred(w) {
            return true;
        }
    }
    false
}

fn git_subcommand<'a>(args: &'a [&'a str]) -> &'a str {
    let opts = "-C -c --git-dir --work-tree --namespace --super-prefix --config-env";
    scan_opts(args, opts, false, |_| false)
        .ok()
        .and_then(|r| r.first())
        .copied()
        .unwrap_or("")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CdTarget {
    SafeTempRoot,
    SafeTempSubdir,
    RelativeInTemp,
    Other,
}

fn classify_cd_stage(tokens: &[&str]) -> Option<CdTarget> {
    let (&first, args) = tokens.split_first()?;
    if !matches!(first, "cd" | "pushd") {
        let (sliced, _) = stage_cmd_and_args(tokens);
        return (first == "popd" || matches!(sliced, "cd" | "pushd" | "popd"))
            .then_some(CdTarget::Other);
    }
    let (mut target, mut end) = (None, false);
    for &a in args {
        if !end && a == "--" {
            end = true;
        } else if (first == "pushd" && a.starts_with('+')) || (!end && a == "-") {
            return Some(CdTarget::Other);
        } else if !end && a.starts_with('-') {
            if first == "pushd" || !a[1..].bytes().all(|b| b"LPe@".contains(&b)) {
                return Some(CdTarget::Other);
            }
        } else if target.replace(a).is_some() {
            return Some(CdTarget::Other);
        }
    }
    Some(match target {
        Some("/tmp" | "/tmp/" | "/var/tmp" | "/var/tmp/") => CdTarget::SafeTempRoot,
        Some(d) if is_safe_temp_path(d) => CdTarget::SafeTempSubdir,
        Some(d) if !d.starts_with('/') && is_safe_subpath(d) => CdTarget::RelativeInTemp,
        _ => CdTarget::Other,
    })
}

fn is_python_cmd(base: &str) -> bool {
    let py_ver = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    matches!(base, "python" | "pypy" | "pypy3")
        || base.strip_prefix("python").is_some_and(py_ver)
}

fn python_inline_code(args: &[&str], lits: &[String]) -> Option<String> {
    let stop = |a: &str| {
        a == "-" || a == "-m" || a.starts_with("-c") || short_has_flag(a, 'c', &['W', 'X'])
    };
    let Err([flag, rest @ ..]) = scan_opts(args, "-W -X --check-hash-based-pycs", false, stop)
    else {
        return None;
    };
    if *flag == "-" || *flag == "-m" {
        return None;
    }
    let after_c = flag.strip_prefix('-')?.split_once('c')?.1;
    let raw = if !after_c.is_empty() {
        after_c
    } else {
        *rest.first()?
    };
    Some(resolve_lits(raw, lits))
}

fn unquote_py_str(tok: &str) -> Option<&str> {
    let s = tok
        .trim()
        .trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B']);
    for q in ["'", "\""] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return Some(inner);
        }
    }
    None
}

fn is_py_write_mode(tok: &str) -> bool {
    let Some(m) = unquote_py_str(tok) else {
        return false;
    };
    if m.is_empty() {
        return false;
    }
    if m.starts_with(['w', 'a', 'x']) && m.contains(':') {
        return true;
    }
    m.len() <= 6
        && m.chars().all(|c| "rwaxbt+U".contains(c))
        && m.chars().any(|c| matches!(c, 'w' | 'a' | 'x' | '+'))
}

fn is_py_readonly_mode(tok: &str) -> bool {
    let Some(m) = unquote_py_str(tok) else {
        return false;
    };
    !m.is_empty()
        && m.len() <= 4
        && m.chars().all(|c| "rbtU".contains(c))
        && m.chars().any(|c| matches!(c, 'r' | 'U'))
}

fn split_py_call_args(call_body: &str) -> Vec<&str> {
    let (mut args, mut start, mut depth, mut quote) = (Vec::new(), 0usize, 0usize, 0u8);
    let b = call_body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
        } else {
            match c {
                b'\'' | b'"' => quote = c,
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => {
                    args.push(&call_body[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = &call_body[start..i.min(b.len())];
    if !tail.trim().is_empty() {
        args.push(tail);
    }
    args
}

fn python_open_call_writes(code: &str, needle: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = code[pos..].find(needle) {
        let idx = pos + rel;
        let prev = code.as_bytes()[..idx].last().copied();
        let ident_before = prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_');
        let args_start = idx + needle.len();
        pos = args_start;
        if ident_before {
            continue;
        }
        let args = split_py_call_args(&code[args_start..]);
        for (i, raw_arg) in args.iter().enumerate() {
            let arg = raw_arg.trim();
            if is_py_write_mode(arg) {
                return true;
            }
            if let Some(val) = arg
                .strip_prefix("mode")
                .and_then(|r| r.trim_start().strip_prefix('='))
            {
                if !is_py_readonly_mode(val) {
                    return true;
                }
            } else if i == 1 && !arg.contains('=') && !is_py_readonly_mode(arg) {
                return true;
            }
        }
    }
    false
}

fn is_python_inline_mutating(code: &str) -> bool {
    const DIRECT: &[&str] = &[
        ".write_text(",
        ".write_bytes(",
        ".unlink(",
        ".mkdir(",
        ".rmdir(",
        ".rename(",
        ".touch(",
        ".chmod(",
        ".symlink_to(",
        ".hardlink_to(",
        ".truncate(",
        ".writelines(",
        ".to_csv(",
        ".savefig(",
        "os.remove(",
        "os.unlink(",
        "os.rename(",
        "os.renames(",
        "os.replace(",
        "os.mkdir(",
        "os.makedirs(",
        "os.rmdir(",
        "os.removedirs(",
        "os.chmod(",
        "os.chown(",
        "os.symlink(",
        "os.link(",
        "os.truncate(",
        "os.utime(",
        "os.write(",
        "O_WRONLY",
        "O_RDWR",
        "O_CREAT",
        "O_TRUNC",
        "O_APPEND",
        "shutil.rmtree(",
        "shutil.move(",
        "shutil.copy",
        "shutil.chown(",
        "shutil.make_archive(",
        "shutil.unpack_archive(",
        "rmtree(",
        "makedirs(",
        "removedirs(",
        "np.save(",
        "numpy.save(",
        "torch.save(",
        "fileinput.input(",
        ".extract(",
        ".extractall(",
    ];
    if DIRECT.iter().any(|p| code.contains(p)) {
        return true;
    }
    if code.contains("open(") || code.contains("ZipFile(") {
        if code.contains(".write(") || code.contains("file=") || code.contains(".dump(") {
            return true;
        }
        if python_open_call_writes(code, "open(") || python_open_call_writes(code, "ZipFile(") {
            return true;
        }
    }
    false
}

fn awk_has_inplace(args: &[&str]) -> bool {
    let is_inplace = |v: &str| {
        let base = cmd_base(v);
        base == "inplace" || base == "inplace.awk"
    };
    let mut it = args.iter().copied();
    while let Some(w) = it.next() {
        if w == "--" {
            return false;
        }
        if has_word("-f --file -F --field-separator -v --assign -E --exec -l --load", w) {
            let _ = it.next();
        } else if w == "-i" || w == "--include" {
            if it.next().is_some_and(is_inplace) {
                return true;
            }
        } else if let Some(v) = w.strip_prefix("-i").filter(|s| !s.is_empty()) {
            if is_inplace(v) {
                return true;
            }
        } else if let Some(v) = w.strip_prefix("--include=") {
            if is_inplace(v) {
                return true;
            }
        }
    }
    false
}

fn wrapper_prefix_effects(prefix: &[&str], in_temp: bool) -> (bool, bool) {
    let (mut mutates, mut eff_in_temp) = (false, in_temp);
    let mut i = 0;
    while let Some(&w) = prefix.get(i) {
        if matches!(
            w,
            "-C" | "--chdir" | "-D" | "--directory" | "--project" | "-R" | "--chroot"
        ) || w.starts_with("--chdir=")
            || w.starts_with("--directory=")
            || w.starts_with("--project=")
            || w.starts_with("--chroot=")
        {
            eff_in_temp = false;
        } else if cmd_base(w) == "time" {
            let mut j = i + 1;
            while let Some(&a) = prefix.get(j) {
                if a == "--" || !a.starts_with('-') {
                    break;
                }
                if matches!(a, "-o" | "--output") {
                    if let Some(&t) = prefix.get(j + 1) {
                        if t != "/dev/null" && !is_safe_temp_target(t, eff_in_temp) {
                            mutates = true;
                        }
                    }
                    j += 2;
                } else if let Some(t) = a.strip_prefix("--output=") {
                    if t != "/dev/null" && !is_safe_temp_target(t, eff_in_temp) {
                        mutates = true;
                    }
                    j += 1;
                } else if matches!(a, "-f" | "--format") {
                    j += 2;
                } else {
                    j += 1;
                }
            }
        }
        i += 1;
    }
    (mutates, eff_in_temp)
}

fn is_cmd_mutating(base: &str, args: &[&str], in_temp: bool, lits: &[String], depth: usize) -> bool {
    if depth > 4 {
        return true;
    }
    let pos = || collect_positionals(args, "");
    match base {
        "rm" => {
            let t = pos();
            t.is_empty()
                || !t
                    .iter()
                    .all(|p| is_safe_temp_target(p, in_temp) || is_safe_cache_path(p))
        }
        "mkdir" | "touch" => {
            let t = pos();
            args.iter().any(|a| matches!(*a, "-m" | "-t" | "-d" | "-r"))
                || t.is_empty()
                || !t.iter().all(|p| is_safe_temp_target(p, in_temp))
        }
        "tee" => !pos()
            .iter()
            .all(|p| *p == "/dev/null" || is_safe_temp_target(p, in_temp)),
        "env" => true,
        b if has_word(MUTATE, b) => true,
        "sed" => has_flag(args, "-e -f", |w| {
            w == "--in-place" || w.starts_with("--in-place=") || has_short(w, &['i'])
        }),
        "perl" => has_flag(args, "-e -E -I -M -m -F", |w| {
            short_has_flag(
                w,
                'i',
                &['e', 'E', 'f', 'I', 'M', 'm', 'd', 'D', 'F', 'l', '0', 'x', 'C', 'V'],
            )
        }),
        "ruby" => has_flag(
            args,
            "-e -I -r -C -F -K -E -W --encoding --external-encoding --internal-encoding",
            |w| {
                w == "--in-place"
                    || w.starts_with("--in-place=")
                    || short_has_flag(w, 'i', &['e', 'I', 'r', 'C', 'F', 'K', 'E', 'W', 'x', '0', 'T'])
            },
        ),
        "awk" | "gawk" | "mawk" | "nawk" => awk_has_inplace(args),
        b if is_python_cmd(b) => {
            python_inline_code(args, lits).is_some_and(|c| is_python_inline_mutating(&c))
        }
        "git" => has_word(
            "apply checkout reset clean mv rm restore add commit switch merge rebase cherry-pick revert stash am pull",
            git_subcommand(args),
        ),
        "find" => {
            if args.contains(&"-delete") {
                return true;
            }
            for (idx, &a) in args.iter().enumerate() {
                if matches!(a, "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let rest = &args[idx + 1..];
                    let end = rest
                        .iter()
                        .position(|&t| matches!(t, ";" | "+"))
                        .unwrap_or(rest.len());
                    let sub = &rest[..end];
                    let (eb, ea) = stage_cmd_and_args(sub);
                    if eb.is_empty()
                        || has_word(SHELLS, eb)
                        || has_word(MUTATE, eb)
                        || is_cmd_mutating(eb, ea, false, lits, depth + 1)
                    {
                        return true;
                    }
                }
            }
            false
        }
        "xargs" => {
            let target = skip_wrapper_opts(
                args,
                "-I -L -n -P -s -d -a -E -e --max-args --max-procs --max-lines --delimiter --arg-file --replace",
                &['I', 'L', 'n', 'P', 's', 'd', 'a', 'E', 'e'],
                false,
            );
            let (tb, ta) = stage_cmd_and_args(target);
            has_word(SHELLS, tb) || is_cmd_mutating(tb, ta, in_temp, lits, depth + 1)
        }
        _ => false,
    }
}

fn is_stage_mutating_in_cwd(stage: &str, tokens: &[&str], in_temp: bool, lits: &[String]) -> bool {
    let mut i = 0;
    while let Some(rel) = stage[i..].find('>') {
        i += rel + 1;
        let after = &stage[i..];
        let is_amp = after.starts_with('&');
        let rest = if is_amp || after.starts_with(['>', '|']) {
            i += 1;
            &after[1..]
        } else {
            after
        };
        let target = rest
            .trim_start()
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '>'))
            .next()
            .unwrap_or("");
        let d = target.strip_suffix('-').unwrap_or(target);
        let fd_dup =
            is_amp && (target == "-" || (!d.is_empty() && d.bytes().all(|c| c.is_ascii_digit())));
        if !fd_dup && target != "/dev/null" && !is_safe_temp_target(target, in_temp) {
            return true;
        }
    }
    let inner = command_slice(tokens);
    let prefix = &tokens[..tokens.len() - inner.len()];
    let (wrapper_mut, eff_in_temp) = wrapper_prefix_effects(prefix, in_temp);
    if wrapper_mut {
        return true;
    }
    let Some((&first, args)) = inner.split_first() else {
        return false;
    };
    is_cmd_mutating(cmd_base(first), args, eff_in_temp, lits, 0)
}

fn all_temp_pos(args: &[&str], opts: &str, in_temp: bool, strip_node: bool) -> bool {
    let t = collect_positionals(args, opts);
    if t.is_empty() {
        return in_temp;
    }
    t.iter().all(|p| {
        let path = if strip_node {
            p.split("::").next().unwrap_or(p)
        } else {
            p
        };
        is_temp_path_ref(path, in_temp)
    })
}

fn is_tmp_scratch_script_stage<'a>(slice: &'a [&'a str], in_temp: bool) -> bool {
    let Some((&first, args)) = command_slice(slice).split_first() else {
        return false;
    };
    if first.contains('/') && is_temp_path_ref(first, in_temp) {
        return true;
    }
    let base = cmd_base(first);
    if is_python_cmd(base) {
        let stop = |a: &str| a.starts_with("-c") || matches!(a, "-" | "-m");
        return match scan_opts(args, "-W -X --check-hash-based-pycs", false, stop) {
            Ok([s, ..]) => *s != "-" && is_temp_path_ref(s, in_temp),
            Err(["-m", m, rest @ ..]) if matches!(*m, "pytest" | "unittest") => {
                all_temp_pos(rest, PYTEST_ARG_OPTS, in_temp, true)
            }
            Err(["-m", _, rest @ ..]) => {
                let p = collect_positionals(rest, "");
                !p.is_empty() && p.iter().all(|s| is_temp_path_ref(s, in_temp))
            }
            _ => false,
        };
    }
    let first_temp = |r: &[&str]| r.first().is_some_and(|&s| is_temp_path_ref(s, in_temp));
    let script_temp = |opts, plus, eval: fn(&str) -> bool| {
        scan_opts(args, opts, plus, eval)
            .ok()
            .is_some_and(first_temp)
    };
    match base {
        "pytest" | "py.test" => all_temp_pos(args, PYTEST_ARG_OPTS, in_temp, true),
        "sh" | "bash" | "zsh" | "dash" | "ksh" => {
            script_temp("-o +o", true, |a| has_short(a, &['c']))
        }
        b if has_word("node ruby perl php lua Rscript julia tsx ts-node", b) => script_temp(
            "-r --require --import --loader -I --conditions",
            false,
            |a| matches!(a, "-e" | "-E" | "-p" | "--eval" | "--print"),
        ),
        "deno" | "bun" => match args.split_first() {
            Some((&"run", sub)) => first_temp(&collect_positionals(sub, "")),
            Some((&"test", sub)) => all_temp_pos(sub, "", in_temp, false),
            Some((&sub, _)) => !sub.starts_with('-') && is_temp_path_ref(sub, in_temp),
            None => false,
        },
        _ => false,
    }
}

fn is_passive_cmd(b: &str, args: &[&str]) -> bool {
    match b {
        "" | "command" => true,
        "git" => has_word(
            "status diff log show branch rev-parse",
            git_subcommand(args),
        ),
        "find" => !args
            .iter()
            .any(|w| matches!(*w, "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete")),
        "sed" => args
            .iter()
            .any(|w| matches!(*w, "-n" | "--quiet" | "--silent")),
        _ => has_word(PASSIVE, b),
    }
}

fn apply_set_options(args: &[&str], errexit: &mut bool, pipefail: &mut bool) {
    let mut it = args.iter().copied();
    while let Some(t) = it.next() {
        if matches!(t, "--" | "-") {
            break;
        }
        let parsed = t
            .strip_prefix('-')
            .map(|f| (true, f))
            .or_else(|| t.strip_prefix('+').map(|f| (false, f)));
        let Some((en, flags)) = parsed else { continue };
        if let Some((before, after)) = flags.split_once('o') {
            if before.contains('e') {
                *errexit = en;
            }
            match (!after.is_empty()).then_some(after).or_else(|| it.next()) {
                Some("pipefail") => *pipefail = en,
                Some("errexit") => *errexit = en,
                _ => {}
            }
        } else if flags.contains('e') {
            *errexit = en;
        }
    }
}

pub(crate) fn analyze_bash_command(cmd: &str) -> BashEffect {
    const NON_VERIFY: &str =
        "rm mkdir touch tee set export unset ulimit umask shopt alias unalias : exit return sleep wait uname hostname env printenv type hash dirs jobs seq basename dirname realpath readlink test [ [[";
    const QUIET_LONG: &str = "--quiet --silent --files-with-matches --files-without-match";
    let Some((stripped, lits)) = strip_shell_literals(cmd) else {
        return BashEffect::unverified(true);
    };
    let has_subst = stripped.contains("$(") || stripped.contains('`');
    let ops = split_shell_ops(&stripped);
    let (mut mutated, mut verify_ok) = (has_subst, !has_subst && !ops.is_empty());
    let (mut in_temp, mut uncond_tmp, mut errexit, mut pipefail, mut cdpath) =
        (false, false, false, false, false);
    let (mut ctrl_depth, mut stack, mut prev_sep) = (0usize, Vec::new(), None);
    let (mut verified, mut substantive, mut has_probe, mut lookup_ok) =
        (false, false, false, !has_subst);
    let (mut at_line_start, mut saw_line, mut saw_and, mut all_set, mut need_last) =
        (true, false, false, true, false);
    let mut pipe: Vec<(bool, bool, bool, bool)> = Vec::new();

    for &(stage, sep) in &ops {
        if at_line_start && stage.is_empty() && sep == Some(ShellSep::Newline) {
            in_temp &= uncond_tmp;
            prev_sep = sep;
            continue;
        }
        saw_line = true;
        let bad_sep = matches!(
            sep,
            Some(ShellSep::Or | ShellSep::Bg | ShellSep::LParen | ShellSep::RParen)
        );
        if need_last || stage.is_empty() || bad_sep {
            verify_ok = false;
        }
        if !stage.is_empty() {
            let tokens = stage_command_tokens(stage);
            let (mut saw_ctrl, mut kw) = (false, 0);
            while let Some(&t) = tokens.get(kw) {
                match t {
                    "!" => {}
                    "if" | "for" | "while" | "until" | "case" | "select" | "{" => ctrl_depth += 1,
                    "fi" | "done" | "esac" | "}" => ctrl_depth = ctrl_depth.saturating_sub(1),
                    "then" | "else" | "elif" | "do" | "function" => {}
                    _ => break,
                }
                saw_ctrl |= t != "!";
                kw += 1;
            }
            let (base, args) = stage_cmd_and_args(&tokens[kw..]);
            let opaque = matches!(base, "builtin" | "eval" | "source" | ".");
            if saw_ctrl || opaque {
                (in_temp, uncond_tmp) = (false, false);
                errexit &= !opaque;
            }
            cdpath |= tokens.iter().any(|t| t.starts_with("CDPATH="));
            let st_mut = is_stage_mutating_in_cwd(stage, &tokens[kw..], in_temp, &lits);
            mutated |= st_mut;
            if lookup_ok {
                if saw_ctrl || st_mut {
                    lookup_ok = false;
                } else if has_word(LOOKUP_PROBE, base) {
                    let (takes, shorts): (_, &[char]) = if base == "pgrep" {
                        ("", &['q'])
                    } else {
                        ("-e -f -m -A -B -C --regexp --file", &['q', 'l', 'L'])
                    };
                    let quiet = has_flag(args, takes, |w| {
                        has_word(QUIET_LONG, w) || has_short(w, shorts)
                    });
                    lookup_ok = !quiet;
                    has_probe |= !quiet;
                } else if !is_passive_cmd(base, args) && base != "set" {
                    lookup_ok = false;
                }
            }
            let in_pipe = prev_sep == Some(ShellSep::Pipe) || sep == Some(ShellSep::Pipe);
            let uncond = ctrl_depth == 0
                && !saw_ctrl
                && !matches!(prev_sep, Some(ShellSep::And | ShellSep::Or));
            if verify_ok {
                let plain_set = !stage.starts_with('!') && tokens.first() == Some(&"set");
                if stage.starts_with('!') || saw_ctrl {
                    verify_ok = false;
                } else if sep == Some(ShellSep::Semi) {
                    verify_ok = !saw_and && pipe.is_empty() && !st_mut && plain_set;
                } else {
                    let v = !is_passive_cmd(base, args) && !has_word(NON_VERIFY, base);
                    let sub = v && !is_tmp_scratch_script_stage(&tokens[kw..], in_temp);
                    pipe.push((
                        st_mut,
                        v,
                        sub,
                        !stage.contains('<') && has_word(PIPE_FEEDER, base),
                    ));
                    if sep != Some(ShellSep::Pipe) {
                        all_set &= pipe.len() == 1 && plain_set;
                        let p_mut = pipe.iter().any(|s| s.0);
                        if pipefail || pipe.len() == 1 {
                            if p_mut {
                                (verified, substantive) = (false, false);
                            } else {
                                verified |= pipe.iter().any(|s| s.1);
                                substantive |= pipe.iter().any(|s| s.2);
                            }
                        } else {
                            let (&(_, v, sub, _), up) = pipe.split_last().unwrap();
                            if !p_mut && v && up.iter().all(|s| s.3) {
                                (verified, substantive) = (true, substantive | sub);
                            } else {
                                verify_ok = false;
                            }
                        }
                        pipe.clear();
                        saw_and |= sep == Some(ShellSep::And);
                    }
                }
            }
            if base == "set" {
                let (mut ne, mut np) = (errexit, pipefail);
                apply_set_options(args, &mut ne, &mut np);
                errexit = ne
                    && (errexit
                        || (!in_pipe
                            && tokens.first() == Some(&"set")
                            && (uncond || (verify_ok && all_set))));
                pipefail = np && (pipefail || (!in_pipe && verify_ok));
            } else if !in_pipe && prev_sep != Some(ShellSep::Or) {
                if let Some(mut target) = classify_cd_stage(&tokens) {
                    if cdpath && target == CdTarget::RelativeInTemp {
                        target = CdTarget::Other;
                    }
                    let guarded = sep == Some(ShellSep::And)
                        || (errexit
                            && uncond
                            && matches!(sep, Some(ShellSep::Semi | ShellSep::Newline)));
                    let uncond_ok = uncond
                        && !matches!(sep, Some(ShellSep::And | ShellSep::Or))
                        && (errexit || target == CdTarget::SafeTempRoot);
                    (in_temp, uncond_tmp) = if ctrl_depth > 0 || saw_ctrl {
                        (false, false)
                    } else {
                        match target {
                            CdTarget::SafeTempRoot => (true, uncond_ok),
                            CdTarget::SafeTempSubdir => (guarded, guarded && uncond_ok),
                            CdTarget::RelativeInTemp => {
                                let n = in_temp && guarded;
                                (n, n && uncond_tmp && uncond_ok)
                            }
                            CdTarget::Other => (false, false),
                        }
                    };
                }
            }
        }
        at_line_start = sep == Some(ShellSep::Newline);
        match sep {
            Some(ShellSep::Newline) => {
                in_temp &= uncond_tmp;
                need_last |= !all_set && (saw_and || !errexit);
                (saw_and, all_set) = (false, true);
            }
            Some(ShellSep::Semi) => in_temp &= uncond_tmp,
            Some(ShellSep::LParen) => stack.push((in_temp, uncond_tmp, errexit, ctrl_depth)),
            Some(ShellSep::RParen) => {
                if stack.last().is_some_and(|s| s.3 == ctrl_depth) {
                    (in_temp, uncond_tmp, errexit, _) = stack.pop().unwrap();
                } else {
                    (in_temp, uncond_tmp) = (false, false);
                }
            }
            Some(ShellSep::Or | ShellSep::Bg) => (in_temp, uncond_tmp) = (false, false),
            _ => {}
        }
        prev_sep = sep;
    }
    let ok = verify_ok
        && saw_line
        && pipe.is_empty()
        && !matches!(
            prev_sep,
            Some(ShellSep::Semi | ShellSep::And | ShellSep::Pipe)
        );
    BashEffect {
        mutated,
        verified_after_last_mutation: ok && verified,
        substantive_verification: ok && verified && substantive,
        passive_lookup: !mutated && lookup_ok && has_probe,
    }
}

#[cfg(test)]
fn is_mutating_bash(cmd: &str) -> bool {
    analyze_bash_command(cmd).mutated
}

#[cfg(test)]
pub(crate) fn is_unmasked_verification_bash(cmd: &str) -> bool {
    analyze_bash_command(cmd).verified_after_last_mutation
}

fn strip_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn has_compaction_milestone(m: &ChatMessage) -> bool {
    open_max_core::is_compaction_digest(m)
        || (m.harness_note
            && m.content
                .as_deref()
                .is_some_and(|s| strip_ci(s, "[epoch ").is_some()))
}

fn evaluate_clean_skip(events_log: &str, workspace_changed: bool) -> CleanSkipAudit {
    let mut pending: HashMap<String, (String, Value)> = HashMap::new();
    let (mut mut_, mut ver, mut sub_ver, mut unres, mut err) = (false, false, false, false, false);
    let (mut compacted, mut reply_cuts, mut stop) = (false, 0usize, None);
    for ev in json_events(events_log) {
        let s = |k| ev[k].as_str().unwrap_or("");
        match ev["type"].as_str() {
            Some("compacted") if ev["compacted_messages"].as_u64().unwrap_or(1) > 0 => {
                compacted = true
            }
            Some("harness_note") => {
                reply_cuts += usize::from(s("text").starts_with("[reply cut:"));
                compacted |= strip_ci(s("text"), "[epoch ").is_some();
            }
            Some("tool_start") => {
                pending.insert(s("call_id").into(), (s("name").into(), ev["args"].clone()));
            }
            Some("tool_end") => {
                let (ok, out) = (ev["ok"].as_bool().unwrap_or(false), s("output"));
                if !ok && out.starts_with("Not run: your reply reached the output limit") {
                    reply_cuts += 1;
                }
                let Some((name, args)) = pending.remove(s("call_id")) else {
                    unres |= !ok;
                    continue;
                };
                match name.as_str() {
                    "edit_file" | "write_file" => {
                        (mut_, ver, sub_ver, unres) = (mut_ || ok, false, false, !ok);
                        if let (true, Some(c), Some((_, r))) = (
                            ok,
                            tools::verify_command(&args),
                            out.rsplit_once("\n[verify "),
                        ) {
                            let h = r.lines().next().unwrap_or("");
                            if h == "exit 0]" {
                                let eff = analyze_bash_command(c);
                                if eff.verified_after_last_mutation {
                                    (ver, sub_ver) = (true, eff.substantive_verification);
                                } else {
                                    unres = true;
                                }
                            } else if !h.starts_with("skipped:") {
                                unres = true;
                            }
                        }
                    }
                    "bash" => {
                        let cmds = tools::parse_bash_commands(&args).unwrap_or_default();
                        if !ok {
                            let miss = ver
                                && parse_exit_code(false, out) == Some(1)
                                && !cmds.is_empty()
                                && cmds.iter().all(|c| analyze_bash_command(c).passive_lookup);
                            if !miss {
                                (ver, sub_ver, unres) = (false, false, true);
                            }
                        } else {
                            for c in &cmds {
                                let eff = analyze_bash_command(c);
                                if eff.mutated {
                                    (mut_, ver, sub_ver, unres) = (
                                        true,
                                        eff.verified_after_last_mutation,
                                        eff.substantive_verification,
                                        false,
                                    );
                                } else if eff.verified_after_last_mutation {
                                    ver = ver || mut_ || workspace_changed;
                                    sub_ver |= ver && eff.substantive_verification;
                                    unres = false;
                                }
                            }
                        }
                    }
                    "read_file" | "glob" | "grep" | "list_dir" => {}
                    _ => {
                        (ver, sub_ver) = (false, false);
                        unres |= !ok;
                    }
                }
            }
            Some("error") if !s("message").starts_with("warning:") => err = true,
            Some("done") => stop = ev["stop_reason"].as_str().map(str::to_string),
            _ => {}
        }
    }
    CleanSkipAudit {
        workspace_mutated: mut_ || workspace_changed,
        verified_after_last_edit: ver,
        substantive_verify_after_last_edit: ver && sub_ver,
        clean_stop: !err && stop.as_deref() == Some("stop"),
        unresolved_failure: unres || !pending.is_empty(),
        compaction_reset: compacted,
        reply_cuts,
    }
}

fn run_git(root: &Path, args: &[&str], path: Option<&Path>) -> Option<Vec<u8>> {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")]);
    if let Some(p) = path {
        c.arg(p);
    }
    let o = c.output().ok()?;
    o.status.success().then_some(o.stdout)
}

fn is_git_root(root: &Path) -> bool {
    run_git(root, &["rev-parse", "--show-toplevel"], None).is_some_and(|o| {
        fs::canonicalize(root).ok() == fs::canonicalize(String::from_utf8_lossy(&o).trim()).ok()
    })
}

fn git_head(root: &Path) -> Option<String> {
    let s = String::from_utf8_lossy(&run_git(root, &["rev-parse", "--verify", "HEAD"], None)?)
        .trim()
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn bytes_to_rel_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    let p = PathBuf::from(OsStr::from_bytes(bytes));
    #[cfg(not(unix))]
    let p = PathBuf::from(std::str::from_utf8(bytes).ok()?);
    (!p.as_os_str().is_empty()
        && !p.is_absolute()
        && !p.components().any(|c| matches!(c, Component::ParentDir)))
    .then_some(p)
}

fn git_status_map_with(root: &Path, include_ignored: bool) -> Option<BTreeMap<PathBuf, [u8; 2]>> {
    let mut args = vec!["status", "--porcelain=v1", "-z", "-uall"];
    if include_ignored {
        args.push("--ignored=matching");
    }
    let raw = run_git(root, &args, None)?;
    let (mut out, mut it) = (BTreeMap::new(), raw.split(|&b| b == 0));
    while let Some(e) = it.next() {
        if e.len() >= 4 && e[2] == b' ' {
            if let Some(rel) = bytes_to_rel_path(&e[3..]) {
                out.insert(rel, [e[0], e[1]]);
            }
            if matches!(e[0], b'R' | b'C') || matches!(e[1], b'R' | b'C') {
                let _ = it.next();
            }
        }
    }
    Some(out)
}

fn git_status_map(root: &Path) -> Option<BTreeMap<PathBuf, [u8; 2]>> {
    git_status_map_with(root, false)
}

pub(crate) type Stamp = (u64, u32, Option<SystemTime>);
fn file_hash(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    Some(bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ x as u64).wrapping_mul(0x100_0000_01b3)
    }))
}

enum StartState {
    Git(Option<String>, BTreeMap<PathBuf, ([u8; 2], Option<u64>)>),
    NonGit(BTreeMap<PathBuf, Stamp>),
}

fn canon_location(abs: &Path) -> PathBuf {
    match (abs.parent(), abs.file_name()) {
        (Some(p), Some(n)) => fs::canonicalize(p)
            .map(|p| p.join(n))
            .unwrap_or_else(|_| abs.into()),
        _ => fs::canonicalize(abs).unwrap_or_else(|_| abs.into()),
    }
}

pub(crate) fn canonical_skips(skip: &[PathBuf]) -> Vec<PathBuf> {
    skip.iter()
        .flat_map(|s| {
            [
                canon_location(s),
                fs::canonicalize(s).unwrap_or_else(|_| s.clone()),
            ]
        })
        .collect()
}

pub(crate) fn matches_skipped(abs: &Path, skip: &[PathBuf], cskip: &[PathBuf], contains: bool) -> bool {
    let hit = |a: &Path, b: &Path| {
        if contains {
            b.starts_with(a)
        } else {
            a.starts_with(b)
        }
    };
    skip.iter().any(|s| hit(abs, s)) || cskip.iter().any(|s| hit(&canon_location(abs), s))
}

pub(crate) type TreeScan = (BTreeMap<PathBuf, Stamp>, BTreeMap<PathBuf, u32>, bool, bool);

fn scan_tree(root: &Path, skip: &[PathBuf]) -> TreeScan {
    scan_tree_limited(root, skip, MAX_FILES)
}

pub(crate) fn scan_tree_limited(root: &Path, skip: &[PathBuf], limit: usize) -> TreeScan {
    let cskip = canonical_skips(skip);
    let (mut files, mut dirs, mut stack) = (BTreeMap::new(), BTreeMap::new(), vec![PathBuf::new()]);
    let (mut trunc_f, mut trunc_d) = (false, false);
    while let Some(dir) = stack.pop() {
        for e in dir_entries(root.join(&dir)) {
            let name = e.file_name();
            let rel = dir.join(&name);
            let abs = root.join(&rel);
            let Ok(m) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if m.is_dir() {
                let vend = name.to_str().is_some_and(|n| has_word(VENDOR, n));
                if !vend && !matches_skipped(&abs, skip, &cskip, false) {
                    if dirs.len() < limit {
                        dirs.insert(rel.clone(), mode(&m));
                        stack.push(rel);
                    } else {
                        trunc_d = true;
                    }
                }
            } else if files.len() < limit {
                files.insert(rel, (m.len(), mode(&m), m.modified().ok()));
            } else {
                trunc_f = true;
            }
        }
    }
    (files, dirs, trunc_f, trunc_d)
}

fn capture_start_state(root: &Path, skip: &[PathBuf]) -> StartState {
    if !is_git_root(root) {
        return StartState::NonGit(scan_tree(root, skip).0);
    }
    let m = git_status_map(root)
        .unwrap_or_default()
        .into_iter()
        .map(|(r, xy)| (r.clone(), (xy, file_hash(&root.join(&r)))))
        .collect();
    StartState::Git(git_head(root), m)
}

fn summarize_author_changes(
    root: &Path,
    start: &StartState,
    skip: &[PathBuf],
) -> (Vec<PathBuf>, String) {
    let (mut touched, mut stat) = (BTreeSet::new(), String::new());
    match start {
        StartState::Git(sh, s_map) => {
            for (rel, xy) in git_status_map(root).unwrap_or_default() {
                if s_map.get(&rel) != Some(&(xy, file_hash(&root.join(&rel)))) {
                    touched.insert(rel);
                }
            }
            if let Some(a) = sh.as_deref() {
                if git_head(root).as_deref() != Some(a) {
                    let raw =
                        run_git(root, &["diff", "--name-only", "-z", a], None).unwrap_or_default();
                    touched.extend(raw.split(|&c| c == 0).filter_map(bytes_to_rel_path));
                }
                if let Some(b) = run_git(root, &["diff", "--stat", "--no-ext-diff", a], None) {
                    stat = trim_tail(String::from_utf8_lossy(&b).trim(), 4_096);
                }
            }
        }
        StartState::NonGit(before) => {
            let after = scan_tree(root, skip).0;
            touched.extend(
                after
                    .iter()
                    .filter(|(r, st)| before.get(*r) != Some(*st))
                    .map(|(r, _)| r.clone()),
            );
            touched.extend(before.keys().filter(|r| !after.contains_key(*r)).cloned());
        }
    }
    (touched.into_iter().collect(), stat)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SavedEntry {
    Missing,
    File(u32),
    Symlink(PathBuf),
    Dir(u32),
}

fn set_dir_mode(path: &Path, m: u32) -> bool {
    #[cfg(unix)]
    return fs::set_permissions(path, fs::Permissions::from_mode(m & 0o7777)).is_ok();
    #[cfg(not(unix))]
    {
        let _ = (path, m);
        true
    }
}

fn is_vendor_rel(rel: &Path) -> bool {
    rel.components().any(
        |c| matches!(c, Component::Normal(s) if s.to_str().is_some_and(|n| has_word(VENDOR, n))),
    )
}

fn dir_label(d: &Path) -> String {
    if d.as_os_str().is_empty() {
        ".".into()
    } else {
        d.display().to_string()
    }
}

fn restore_file_if_changed(bak: &Path, dst: &Path, m: u32, rm_first: bool) -> Option<bool> {
    let same = fs::symlink_metadata(dst).is_ok_and(|c| c.is_file() && mode(&c) == m)
        && fs::read(dst).ok() == fs::read(bak).ok();
    if same {
        return None;
    }
    if rm_first {
        remove_path(dst);
    }
    Some(copy_file_mode(bak, dst, m).is_ok())
}

fn restore_dir_mode_if_changed(abs: &Path, m: u32) -> Option<bool> {
    let cur = fs::symlink_metadata(abs).ok()?;
    (cur.is_dir() && (mode(&cur) & 0o7777) != (m & 0o7777)).then(|| set_dir_mode(abs, m))
}

struct WorkspaceSnapshot {
    copy: PathBuf,
    head: Option<Option<String>>,
    git_index: Option<(PathBuf, Option<u32>)>,
    entries: BTreeMap<PathBuf, SavedEntry>,
    dirs: BTreeMap<PathBuf, u32>,
    dirs_complete: bool,
    complete: bool,
}

impl WorkspaceSnapshot {
    fn capture(
        root: &Path,
        skip: &[PathBuf],
        changed: &[PathBuf],
        copy: PathBuf,
    ) -> Result<Self, String> {
        ensure_private_dir(&copy).map_err(|e| format!("snapshot dir: {e}"))?;
        let (mut entries, mut head, mut git_index) = (BTreeMap::new(), None, None);
        let (cskip, files_root) = (canonical_skips(skip), copy.join("files"));
        let (tree_files, mut dirs, trunc_f, trunc_d) = scan_tree(root, skip);
        if let Ok(m) = fs::symlink_metadata(root) {
            dirs.insert(PathBuf::new(), mode(&m));
        }
        let dirs_complete = !trunc_d;
        let (mut rem, mut complete) = (64u64 << 20, dirs_complete);
        let mut save = |rel: PathBuf, budgeted: bool| -> Result<bool, String> {
            if entries.contains_key(&rel) {
                return Ok(true);
            }
            let abs = root.join(&rel);
            let entry = match fs::symlink_metadata(&abs) {
                Ok(m) if m.file_type().is_symlink() => {
                    SavedEntry::Symlink(fs::read_link(&abs).map_err(|e| e.to_string())?)
                }
                Ok(m) if m.is_file() => {
                    if budgeted {
                        if m.len() > rem {
                            return Ok(false);
                        }
                        rem -= m.len();
                    }
                    copy_file_mode(&abs, &files_root.join(&rel), 0o600)
                        .map_err(|e| e.to_string())?;
                    SavedEntry::File(mode(&m))
                }
                Ok(m) if m.is_dir() => SavedEntry::Dir(mode(&m)),
                _ => SavedEntry::Missing,
            };
            entries.insert(rel, entry);
            Ok(true)
        };
        if is_git_root(root) {
            head = Some(git_head(root));
            if let Some(rel) = run_git(root, &["rev-parse", "--git-path", "index"], None)
                .map(|raw| String::from_utf8_lossy(&raw).trim().to_string())
                .filter(|r| !r.is_empty())
            {
                let idx = root.join(rel);
                git_index = match fs::symlink_metadata(&idx) {
                    Ok(m) if m.is_file() => {
                        copy_file_mode(&idx, &copy.join("git-index"), 0o600)
                            .map_err(|e| e.to_string())?;
                        Some((idx, Some(mode(&m))))
                    }
                    Ok(_) => None,
                    Err(_) => Some((idx, None)),
                };
            }
            for (rel, xy) in git_status_map_with(root, true).unwrap_or_default() {
                let abs = root.join(&rel);
                if matches_skipped(&abs, skip, &cskip, false) {
                    continue;
                }
                if &xy == b"!!" {
                    if is_vendor_rel(&rel) {
                        continue;
                    }
                    let Ok(m) = fs::symlink_metadata(&abs) else {
                        continue;
                    };
                    if m.is_dir() {
                        let (sub_files, _, sf, sd) = scan_tree(&abs, skip);
                        complete &= !(sf || sd);
                        for full in sub_files.into_keys().map(|s| rel.join(s)) {
                            if !matches_skipped(&root.join(&full), skip, &cskip, false) {
                                complete &= save(full, true)?;
                            }
                        }
                    } else {
                        complete &= save(rel, true)?;
                    }
                } else {
                    save(rel, false)?;
                }
            }
        } else {
            complete &= !trunc_f;
            for rel in changed.iter().cloned().chain(tree_files.into_keys()) {
                complete &= save(rel, true)?;
            }
        }
        Ok(Self {
            copy,
            head,
            git_index,
            entries,
            dirs,
            dirs_complete,
            complete,
        })
    }

    fn prune_extra(
        &self,
        root: &Path,
        base: &Path,
        include_self: bool,
        skip: &[PathBuf],
        cskip: &[PathBuf],
        rec: &mut impl FnMut(bool, String),
    ) {
        let (nf, nd, trunc_f, trunc_d) = scan_tree(&root.join(base), skip);
        if trunc_f || trunc_d {
            rec(false, format!("{} (scan truncated)", base.display()));
        }
        let mut drop_extra = |full: PathBuf, contains: bool| {
            let abs = root.join(&full);
            if fs::symlink_metadata(&abs).is_ok() && !matches_skipped(&abs, skip, cskip, contains) {
                rec(remove_path(&abs), full.display().to_string());
            }
        };
        for full in nf.into_keys().map(|s| base.join(s)) {
            if !self.entries.contains_key(&full) {
                drop_extra(full, false);
            }
        }
        for full in nd
            .into_keys()
            .rev()
            .map(|s| base.join(s))
            .chain(include_self.then(|| base.to_path_buf()))
        {
            if !self.dirs.contains_key(&full) {
                drop_extra(full, true);
            }
        }
    }

    fn restore(&self, root: &Path, skip: &[PathBuf]) -> (Vec<String>, Vec<String>) {
        let (mut fixed, mut failed, cskip) = (BTreeSet::new(), Vec::new(), canonical_skips(skip));
        let mut rec = |ok: bool, lbl: String| {
            if ok {
                fixed.insert(lbl);
            } else {
                failed.push(lbl);
            }
        };
        for d in self.dirs.keys() {
            let abs = root.join(d);
            if let Ok(m) = fs::symlink_metadata(&abs) {
                if m.is_dir() && (mode(&m) & 0o700) != 0o700 {
                    let _ = set_dir_mode(&abs, mode(&m) | 0o700);
                }
            }
        }
        if let Some(head) = &self.head {
            if let Some(h) = head
                .as_deref()
                .filter(|&h| git_head(root).as_deref() != Some(h))
            {
                rec(
                    run_git(root, &["reset", "--mixed", "-q", h], None).is_some(),
                    "HEAD".into(),
                );
            }
            for (rel, xy) in git_status_map_with(root, true).unwrap_or_default() {
                let abs = root.join(&rel);
                if self.entries.contains_key(&rel) || matches_skipped(&abs, skip, &cskip, false) {
                    continue;
                }
                if &xy == b"!!" {
                    if !self.complete || is_vendor_rel(&rel) {
                        continue;
                    }
                    match fs::symlink_metadata(&abs) {
                        Ok(m) if m.is_dir() => {
                            self.prune_extra(root, &rel, true, skip, &cskip, &mut rec)
                        }
                        Ok(_) => rec(remove_path(&abs), rel.display().to_string()),
                        Err(_) => {}
                    }
                    continue;
                }
                let ok = if &xy == b"??" || head.is_none() {
                    remove_path(&abs)
                } else {
                    let _ = run_git(root, &["reset", "-q", "HEAD", "--"], Some(&rel));
                    remove_path(&abs);
                    run_git(root, &["checkout", "-q", "HEAD", "--"], Some(&rel)).is_some()
                };
                rec(ok, rel.display().to_string());
            }
        } else {
            for d in self.dirs.keys() {
                let abs = root.join(d);
                if !fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir()) {
                    remove_path(&abs);
                    rec(fs::create_dir_all(&abs).is_ok(), dir_label(d));
                }
            }
            if self.complete {
                self.prune_extra(root, Path::new(""), false, skip, &cskip, &mut rec);
            }
        }
        for (rel, saved) in &self.entries {
            let abs = root.join(rel);
            let res = match saved {
                SavedEntry::Missing => fs::symlink_metadata(&abs)
                    .is_ok()
                    .then(|| remove_path(&abs)),
                SavedEntry::File(m) => {
                    restore_file_if_changed(&self.copy.join("files").join(rel), &abs, *m, true)
                }
                SavedEntry::Symlink(target) => (fs::read_link(&abs).ok().as_ref() != Some(target))
                    .then(|| {
                        remove_path(&abs);
                        if let Some(p) = abs.parent() {
                            let _ = fs::create_dir_all(p);
                        }
                        #[cfg(unix)]
                        return symlink(target, &abs).is_ok();
                        #[cfg(not(unix))]
                        false
                    }),
                SavedEntry::Dir(m) => restore_dir_mode_if_changed(&abs, *m),
            };
            if let Some(ok) = res {
                rec(ok, rel.display().to_string());
            }
        }
        if let Some((idx, saved_mode)) = &self.git_index {
            let res = match saved_mode {
                Some(m) => restore_file_if_changed(&self.copy.join("git-index"), idx, *m, false),
                None => fs::symlink_metadata(idx).is_ok().then(|| remove_path(idx)),
            };
            if let Some(ok) = res {
                rec(ok, ".git/index".into());
            }
        }
        if self.head.is_some() && self.dirs_complete {
            let (_, cur_dirs, _, _) = scan_tree(root, skip);
            for d in cur_dirs.into_keys().rev() {
                if self.dirs.contains_key(&d) {
                    continue;
                }
                let abs = root.join(&d);
                if matches_skipped(&abs, skip, &cskip, false)
                    || matches_skipped(&abs, skip, &cskip, true)
                {
                    continue;
                }
                if fs::read_dir(&abs).is_ok_and(|mut it| it.next().is_none()) {
                    let ok = fs::remove_dir(&abs).is_ok() || {
                        if let Some(parent) = abs.parent().filter(|p| *p != root) {
                            if let Ok(m) = fs::symlink_metadata(parent) {
                                if m.is_dir() && (mode(&m) & 0o700) != 0o700 {
                                    let _ = set_dir_mode(parent, mode(&m) | 0o700);
                                }
                            }
                        }
                        fs::remove_dir(&abs).is_ok()
                    };
                    rec(ok, dir_label(&d));
                }
            }
        }
        for (d, m) in self.dirs.iter().rev() {
            if let Some(ok) = restore_dir_mode_if_changed(&root.join(d), *m) {
                rec(ok, dir_label(d));
            }
        }
        (fixed.into_iter().collect(), failed)
    }

    fn non_empty_files(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter(|(p, e)| {
                matches!(e, SavedEntry::File(_))
                    && fs::symlink_metadata(self.copy.join("files").join(p))
                        .is_ok_and(|m| m.len() > 0)
            })
            .map(|(p, _)| p.clone())
            .collect()
    }
}

fn checker_token_budget(author_out: u64) -> usize {
    (author_out / 6).clamp(CHECKER_MIN_TOKENS as u64, CHECKER_MAX_TOKENS as u64) as usize
}

fn fork_checker_prefix(core: &Core, author_id: &str) -> Option<String> {
    let prefix: Vec<ChatMessage> = sessions::load_messages(core, author_id)
        .ok()??
        .into_iter()
        .take_while(|m| m.role != "assistant")
        .collect();
    if prefix.first().is_none_or(|m| m.role != "system") {
        return None;
    }
    let child = sessions::fork(core, author_id, sessions::ForkAt::End).ok()?;
    let _ = fs::remove_file(
        core.data_dir
            .join("sessions")
            .join(format!("{}.compaction.jsonl", child.id)),
    );
    let mut n = 0;
    if !sessions::save_messages(core, &child.id, &prefix, &mut n, true) {
        let _ = sessions::delete(core, &child.id);
        return None;
    }
    Some(child.id)
}

fn resolve_checker_effort(
    core: &Core,
    req: Option<Option<ReasoningEffort>>,
) -> Option<Option<ReasoningEffort>> {
    use ReasoningEffort as E;
    let mut s = core.settings.lock().unwrap().clone();
    let target = match req {
        Some(e) => e,
        None if matches!(s.reasoning_effort, Some(E::High | E::XHigh | E::Max)) => Some(E::Medium),
        None => return None,
    };
    if target == s.reasoning_effort {
        return None;
    }
    s.reasoning_effort = target;
    providers::resolve_endpoint(&s, &core.data_dir)
        .ok()
        .map(|_| target)
}

struct SettingsGuard<'a> {
    core: &'a Core,
    was: (usize, Option<ReasoningEffort>, usize),
    cap: Option<(usize, Arc<AtomicUsize>)>,
    eff: Option<ReasoningEffort>,
    spent: Arc<AtomicUsize>,
}
impl<'a> SettingsGuard<'a> {
    fn enter(
        core: &'a Core,
        rounds: usize,
        budget: usize,
        eff: Option<Option<ReasoningEffort>>,
    ) -> Self {
        Self::enter_shared(core, rounds, budget, eff, &Arc::new(AtomicUsize::new(0)))
    }
    fn enter_shared(
        core: &'a Core,
        rounds: usize,
        budget: usize,
        eff: Option<Option<ReasoningEffort>>,
        spent: &Arc<AtomicUsize>,
    ) -> Self {
        let mut s = core.settings.lock().unwrap();
        let was = (s.max_agent_iterations, s.reasoning_effort, s.max_tokens);
        let cap = s.max_agent_output_tokens.take();
        s.max_agent_iterations = was.0.clamp(1, rounds);
        if let Some(t) = eff {
            s.reasoning_effort = t;
        }
        let default_max = Settings::default().max_tokens;
        let rem = budget.saturating_sub(spent.load(Ordering::Relaxed)).max(1);
        // Keep the default 4096 cognitive brake active whenever remaining budget allows.
        s.max_tokens = if was.2 == default_max && rem >= CHECKER_BRAKE_FLOOR {
            default_max
        } else {
            was.2.min(rem)
        };
        s.max_agent_output_tokens = Some((budget, spent.clone()));
        Self {
            core,
            was,
            cap,
            eff: s.reasoning_effort,
            spent: spent.clone(),
        }
    }
}
impl Drop for SettingsGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.core.settings.lock().unwrap();
        (s.max_agent_iterations, s.reasoning_effort, s.max_tokens) = self.was;
        s.max_agent_output_tokens = self.cap.take();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCmd {
    id: usize,
    command: String,
    ok: bool,
    exit_code: Option<i32>,
    output_tail: String,
}

fn parse_exit_code(ok: bool, out: &str) -> Option<i32> {
    if ok {
        return Some(0);
    }
    out.strip_prefix("exit code ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn collect_checker_commands(events_log: &str) -> Vec<RecordedCmd> {
    let (mut pending, mut next_id, mut out) = (HashMap::new(), 1usize, Vec::new());
    for ev in json_events(events_log) {
        let cid = ev["call_id"].as_str().unwrap_or("");
        match ev["type"].as_str() {
            Some("tool_start") if ev["name"].as_str() == Some("bash") => {
                let cmd = tools::parse_bash_commands(&ev["args"])
                    .map(|v| v.join(" && "))
                    .unwrap_or_default();
                pending.insert(cid.to_string(), (next_id, cmd));
                next_id += 1;
            }
            Some("tool_end") => {
                let Some((id, command)) = pending.remove(cid) else {
                    continue;
                };
                let (ok, txt) = (
                    ev["ok"].as_bool().unwrap_or(false),
                    ev["output"].as_str().unwrap_or(""),
                );
                out.push(RecordedCmd {
                    id,
                    command,
                    ok,
                    exit_code: parse_exit_code(ok, txt),
                    output_tail: trim_tail(txt, 1_500),
                });
            }
            _ => {}
        }
    }
    out.sort_by_key(|c| c.id);
    out
}

fn parse_cmd_objections(reply: &str) -> Vec<(usize, String)> {
    reply
        .lines()
        .filter_map(|line| {
            let s = line
                .trim()
                .trim_start_matches(['-', '*', '>', ' '])
                .trim()
                .trim_start_matches("**");
            let rest = strip_ci(s, "OBJECTION")?.trim_start();
            let (tag, after) = rest.strip_prefix('[')?.split_once(']')?;
            let id: usize = strip_ci(tag.trim(), "CMD_")?.trim().parse().ok()?;
            let a = after
                .trim_start()
                .trim_start_matches("**")
                .trim_start()
                .strip_prefix(':')?;
            let reason = a.trim().trim_start_matches("**").trim();
            (id > 0 && !reason.is_empty()).then(|| (id, reason.to_string()))
        })
        .collect()
}

fn verify_objections(
    parsed: &[(usize, String)],
    cmds: &[RecordedCmd],
) -> (Vec<(RecordedCmd, String)>, Vec<Value>) {
    let by_id: HashMap<usize, &RecordedCmd> = cmds.iter().map(|c| (c.id, c)).collect();
    let (mut seen, mut kept, mut verdicts) = (BTreeSet::new(), Vec::new(), Vec::new());
    for (id, reason) in parsed {
        let v = if !seen.insert(*id) {
            "dropped: duplicate CMD_ID"
        } else if kept.len() >= MAX_OBJECTIONS {
            "dropped: past max objections"
        } else {
            match by_id.get(id) {
                None => "dropped: unknown CMD_ID",
                Some(c) if c.command.trim().is_empty() => "dropped: empty command",
                Some(c) if c.ok => "dropped: CMD exited 0",
                Some(c) => {
                    kept.push(((*c).clone(), reason.clone()));
                    "kept"
                }
            }
        };
        verdicts.push(json!({ "cmd_id": format!("CMD_{id}"), "reason": reason, "verdict": v }));
    }
    (kept, verdicts)
}

async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(mut reader: Option<R>, cap: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let Some(r) = reader.as_mut() else {
        return Vec::new();
    };
    let (mut keep, mut buf) = (Vec::new(), [0u8; 4096]);
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            break;
        }
        keep.extend_from_slice(&buf[..n]);
        if keep.len() > cap {
            keep.drain(..keep.len() - cap);
        }
    }
    keep
}

async fn rerun_cmd(
    p: &Path,
    command: &str,
    mark: &ProcMark,
    q: &Notify,
) -> Option<(bool, Option<i32>, String)> {
    const MAX_STREAM_BYTES: usize = 32 * 1024;
    let sh = if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "bash"
    };
    let mut cmd = tokio::process::Command::new(sh);
    cmd.args(["-c", command])
        .current_dir(p)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs([
            (MARKER, mark.tag.as_str()),
            ("OPENMAX_SESSION", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ])
        .env_remove("OPENMAX_HUMAN_ATTEST");
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = {
        let _held = mark.hold();
        cmd.spawn().ok()
    }?;
    let (pid, stdout, stderr) = (child.id(), child.stdout.take(), child.stderr.take());
    let run = async {
        let (st, out, err) = tokio::join!(
            child.wait(),
            drain_tail(stdout, MAX_STREAM_BYTES),
            drain_tail(stderr, MAX_STREAM_BYTES),
        );
        st.ok().map(|s| (s, out, err))
    };
    let res = tokio::select! {
        out = run => out,
        _ = tokio::time::sleep(Duration::from_secs(120)) => None,
        () = q.notified() => None,
    };
    #[cfg(unix)]
    if let (None, Some(pid)) = (&res, pid) {
        // SAFETY: signals the isolated process group of this timed-out child.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
    let (st, out, err) = (!crate::signalled()).then_some(res).flatten()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    Some((st.success(), st.code(), trim_tail(&combined, 1_500)))
}

async fn rerun_if_allowed(
    core: &Core,
    p: &Path,
    sess: &str,
    cmd: &str,
    mark: &ProcMark,
    q: &Notify,
) -> Option<Option<(bool, Option<i32>, String)>> {
    core.refresh_saved_approval_modes();
    let args = json!({ "command": cmd });
    let perm = Permissions::discover_for_mode(p, &core.data_dir, ApprovalMode::Auto);
    let denied = matches!(
        perm.evaluate("bash", &args),
        PermissionDecision::Deny { .. } | PermissionDecision::Ask
    );
    if core.approval_mode(p) != ApprovalMode::Auto || crate::signalled() || denied {
        return None;
    }
    let cancel = Arc::new(CancelToken::default());
    let res = {
        let _held = mark.hold();
        let h = hooks::Hooks::discover_for_mode(p, &core.data_dir, ApprovalMode::Auto);
        tokio::select! {
            r = h.pre_tool_use(sess, "bash", &args, p, &cancel) => Some(r),
            () = q.notified() => { cancel.cancel(); None }
        }
    };
    core.refresh_saved_approval_modes();
    let ok = !crate::signalled()
        && core.approval_mode(p) == ApprovalMode::Auto
        && matches!(res, Some(hooks::PreToolResult::Allow));
    if ok {
        Some(rerun_cmd(p, cmd, mark, q).await)
    } else {
        None
    }
}

fn format_checker_prompt(task: Option<&str>, paths: &[String], diff_stat: &str) -> String {
    let head = task.map_or_else(String::new, |t| {
        format!("The request:\n{}\n\n", t.trim_end())
    });
    let list = if paths.is_empty() {
        "(none)".into()
    } else {
        paths.join("\n")
    };
    let stat = match diff_stat.trim_end() {
        "" => String::new(),
        s => format!("\nDiff stat:\n{s}\n"),
    };
    format!(
        "{head}You are an independent spec-first verifier. Check the finished workspace against the literal request above.\n\
         Rules:\n\
         - Up to 3 tool rounds: do not edit project files; run targeted read-only `bash` checks, then emit your final verdict in plain text.\n\
         - Each `bash` call is numbered `CMD_1`, `CMD_2`, ... in call order.\n\
         - Cite observed non-zero failures one per line as: OBJECTION [CMD_N]: <concise defect, expected vs observed>\n\
         - Only cite a `CMD_N` that exited non-zero. If everything passes, reply `LGTM`.\n\n\
         Changed files:\n{list}\n{stat}"
    )
}

fn last_assistant_text(msgs: &[ChatMessage], no_calls: bool) -> Option<String> {
    msgs.iter().rev().find_map(|m| {
        let ok = !no_calls || m.tool_calls.as_deref().is_none_or(<[_]>::is_empty);
        (m.role == "assistant" && ok)
            .then_some(m.content.as_deref())?
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    })
}

fn final_checker_verdict(msgs: &[ChatMessage]) -> Option<String> {
    let i = msgs
        .iter()
        .rposition(|m| m.role == "tool")
        .map_or(0, |k| k + 1);
    last_assistant_text(&msgs[i..], true)
}

fn needs_checker_verdict_turn(msgs: &[ChatMessage], cmds: &[RecordedCmd]) -> bool {
    final_checker_verdict(msgs).is_none() && cmds.iter().any(|c| !c.ok)
}

fn exit_label(code: Option<i32>) -> String {
    code.map_or_else(|| "non-zero".into(), |e| format!("exit {e}"))
}

fn format_verdict_followup_prompt(cmds: &[RecordedCmd]) -> String {
    let mut msg = String::from(
        "Tool rounds finished. Do NOT call any tools. Emit your final plain-text verdict now.\n\
         Non-zero command(s) observed in this check:\n",
    );
    for c in cmds.iter().filter(|c| !c.ok) {
        let line = c.command.trim().lines().next().unwrap_or("");
        let preview: String = line.chars().take(120).collect();
        let _ = writeln!(
            msg,
            "- CMD_{} ({}): `{preview}`",
            c.id,
            exit_label(c.exit_code)
        );
    }
    msg.push_str(
        "\nReply ONLY with:\n\
         - One or more lines of `OBJECTION [CMD_N]: <concise defect, expected vs observed>` citing genuine spec defects from the failing CMD_N list above, OR\n\
         - `LGTM` if the non-zero exits were benign probes or false alarms.",
    );
    msg
}

fn format_handback_prompt(objs: &[(RecordedCmd, String)]) -> String {
    let mut msg =
        String::from("An independent spec-first verification found concrete failing check(s):\n");
    for (i, (c, reason)) in objs.iter().enumerate() {
        let (lbl, cmd, tail) = (
            exit_label(c.exit_code),
            c.command.trim(),
            c.output_tail.trim_end(),
        );
        let _ = writeln!(
            msg,
            "\n{}. [CMD_{}] ({lbl}): {reason}\nCommand: `{cmd}`\nOutput:\n```\n{tail}\n```",
            i + 1,
            c.id
        );
    }
    msg.push_str("\nFix the root cause directly and re-run each failing command to confirm exit 0 before stopping.");
    msg
}

fn is_live_file(project: &Path, rel: &Path) -> bool {
    fs::symlink_metadata(project.join(rel)).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn is_dead_tree(project: &Path, pre: &[PathBuf], passed: usize) -> bool {
    !fs::symlink_metadata(project).is_ok_and(|m| m.is_dir())
        || (passed == 0 && !pre.is_empty() && !pre.iter().any(|r| is_live_file(project, r)))
}

fn turn(
    args: &HeadlessArgs,
    prompt: String,
    session: Option<String>,
    checker: bool,
) -> HeadlessArgs {
    HeadlessArgs {
        prompts: vec![prompt],
        project: args.project.clone(),
        continue_session: session.is_some(),
        session,
        json: args.json,
        second_look: false,
        check_options: CheckOptions::default(),
        internal_checker: checker,
        quit: args.quit.clone(),
    }
}

fn events_path(core: &Core, sid: &str) -> PathBuf {
    core.data_dir
        .join("sessions")
        .join(format!("{sid}.events.jsonl"))
}

fn read_events(core: &Core, sid: &str) -> String {
    fs::read_to_string(events_path(core, sid)).unwrap_or_default()
}

#[cfg(test)]
fn last_session_stop_reason(events_log: &str) -> Option<String> {
    json_events(events_log)
        .filter(|ev| ev["type"].as_str() == Some("done"))
        .last()
        .and_then(|ev| ev["stop_reason"].as_str().map(str::to_string))
}

fn done_json_line(session_id: &str, stop_reason: &str) -> Option<String> {
    AgentEventEnvelope {
        session_id: session_id.into(),
        event: AgentEvent::Done {
            stop_reason: stop_reason.into(),
        },
    }
    .to_json_line()
    .ok()
}

fn emit_json_done(session_id: &str, stop_reason: &str) {
    if let Some(line) = done_json_line(session_id, stop_reason) {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

fn handback_done_reason(
    promoted: bool,
    out_code: i32,
    hb_stop_reason: Option<&str>,
) -> &str {
    let fallback = if out_code == 4 {
        "max_iterations"
    } else {
        "error"
    };
    (promoted || out_code == 0)
        .then_some("stop")
        .or(hb_stop_reason)
        .unwrap_or(fallback)
}

async fn wait_checker_stopped(core: &Core, sid: &str, quit: &Notify, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let notified = quit.notified();
    tokio::pin!(notified);
    while core.is_running(sid) {
        if crate::signalled() {
            return false;
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return false;
        }
        tokio::select! {
            biased;
            () = &mut notified => return false,
            () = tokio::time::sleep(rem.min(Duration::from_millis(25))) => {}
        }
    }
    true
}

fn promote_last_done_event(events_log: &str, session_id: &str) -> Option<String> {
    let trimmed = events_log.trim_end_matches(['\r', '\n']);
    let last_nl = trimmed.rfind('\n').map_or(0, |i| i + 1);
    let ev = serde_json::from_str::<Value>(&trimmed[last_nl..]).ok()?;
    let cap = matches!(
        ev["stop_reason"].as_str(),
        Some("max_iterations" | "budget_exhausted" | "length" | "unverified")
    );
    if ev["type"].as_str() != Some("done") || ev["session_id"].as_str() != Some(session_id) || !cap
    {
        return None;
    }
    Some(format!(
        "{}{}\n",
        &trimmed[..last_nl],
        done_json_line(session_id, "stop")?
    ))
}

async fn blocking<T: Send + 'static>(
    quit: &Notify,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    crate::until_stopped(quit.notified(), &mut None, f)
        .await
        .filter(|_| !crate::signalled())
}

async fn load_checker_state(
    core: &Arc<Core>,
    sid: &str,
    quit: &Notify,
) -> Option<(Vec<ChatMessage>, Vec<RecordedCmd>)> {
    let (c, s) = (core.clone(), sid.to_string());
    blocking(quit, move || {
        let msgs = sessions::load_messages(&c, &s)
            .ok()
            .flatten()
            .unwrap_or_default();
        (msgs, collect_checker_commands(&read_events(&c, &s)))
    })
    .await
}

async fn stop_mark(mark: &ProcMark) {
    let m = mark.clone();
    let _ = tokio::task::spawn_blocking(move || m.stop()).await;
}

async fn stop_restore(
    mark: &ProcMark,
    r: &Path,
    s: &Arc<WorkspaceSnapshot>,
    sk: &[PathBuf],
) -> (Vec<i32>, Vec<String>, Vec<String>) {
    let (m, r, s, sk) = (mark.clone(), r.to_path_buf(), s.clone(), sk.to_vec());
    let (p, (fx, fl)) = tokio::task::spawn_blocking(move || (m.stop(), s.restore(&r, &sk)))
        .await
        .unwrap_or_default();
    (p, fx, fl)
}

#[cold]
#[inline(never)]
pub(crate) fn run(
    core: Arc<Core>,
    rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: HeadlessArgs,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = i32>>> {
    Box::pin(run_inner(core, rx, args))
}

#[cold]
#[inline(never)]
async fn run_inner(
    core: Arc<Core>,
    mut rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: HeadlessArgs,
) -> i32 {
    let project = args.project.clone();
    let checks_tmp = std::env::temp_dir().join("openmax-check");
    let skip = vec![core.data_dir.clone(), checks_tmp.clone()];
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let id = format!("{}-{nanos}", std::process::id());
    let kept = core.data_dir.join("checks").join(&id);
    let cmark = ProcMark::new(id.clone(), kept.join("checker.mark"));
    let amark = ProcMark::new(format!("{id}-author"), kept.join("author.mark"));
    let _marks = (
        SnapGuard(Some(cmark.file.clone())),
        SnapGuard(Some(amark.file.clone())),
    );
    let finish = |c: i32, rec: Option<&Value>| {
        if let Some(r) = rec {
            let _ = ensure_private_dir(&kept);
            let _ = sessions::write_atomic(
                &kept.join("record.json"),
                serde_json::to_vec_pretty(r).unwrap_or_default(),
            );
        }
        crate::stopped_by_a_signal()
            .then(crate::quit_status)
            .unwrap_or(c)
    };

    let start = if core.approval_mode(&project) == ApprovalMode::Auto {
        let (r, sk) = (project.clone(), skip.clone());
        let Some(s) = blocking(&args.quit, move || capture_start_state(&r, &sk)).await else {
            return crate::quit_status();
        };
        Some(s)
    } else {
        None
    };

    let defer_author_done = args.json && start.is_some();
    let mut author = None;
    let (code, author_stop_reason) = {
        let _a_held = start.is_some().then(|| amark.hold());
        run_session_with_options(
            &core,
            &mut rx,
            &args,
            Some(&mut author),
            None,
            RunOptions {
                defer_done: defer_author_done,
            },
        )
        .await
    };
    let flush_author_done = |sid: Option<&str>, sr: Option<&str>| {
        if defer_author_done && !crate::signalled() {
            if let (Some(sid), Some(sr)) = (sid, sr) {
                emit_json_done(sid, sr);
            }
        }
    };
    let Some(author) = author else {
        return code;
    };
    if code != 0 || crate::signalled() {
        flush_author_done(Some(&author), author_stop_reason.as_deref());
        return code;
    }
    core.refresh_saved_approval_modes();
    let live = core.approval_mode(&project);
    let (Some(start), ApprovalMode::Auto) = (start, live) else {
        let m = live.as_str();
        eprintln!("openmax: check skipped: the approval mode is {m}, and the check runs commands only in auto");
        flush_author_done(Some(&author), author_stop_reason.as_deref());
        return code;
    };

    let (touched, stat) = summarize_author_changes(&project, &start, &skip);
    let paths: Vec<_> = touched
        .iter()
        .take(60)
        .map(|p| p.display().to_string())
        .collect();
    let usage = sessions::load_usage(&core, &author);
    let reqs = usage.len().max(1);
    let out_toks: u64 = usage.iter().map(|u| u.completion_tokens).sum();
    let _ = args.check_options.recovery;
    let mut rec = json!({
        "author_session": author, "author_requests": reqs, "paths": paths,
        "second_look_ran": false, "second_look_skipped_clean": false,
        "second_look_handback": false, "second_look_objections": 0,
    });
    let mut clean = evaluate_clean_skip(&read_events(&core, &author), !touched.is_empty());
    if args.check_options.effort.is_none() && clean.can_skip() {
        let (c, a) = (core.clone(), author.clone());
        let Some(compacted) = blocking(&args.quit, move || {
            sessions::last_compaction(&c, &a).is_some()
                || sessions::load_messages(&c, &a)
                    .ok()
                    .flatten()
                    .is_some_and(|ms| ms.iter().any(has_compaction_milestone))
        })
        .await
        else {
            return finish(code, None);
        };
        clean.compaction_reset = compacted;
        if !compacted {
            rec["skipped"] = json!("clean_verified");
            rec["second_look_skipped_clean"] = json!(true);
            eprintln!("openmax: check: skipping clean verified run ({reqs} reqs)");
            flush_author_done(Some(&author), author_stop_reason.as_deref());
            return finish(code, Some(&rec));
        }
    }
    if let Some(reason) = clean.high_risk_bypass_reason() {
        rec["clean_skip_bypass"] = json!(reason);
    }

    let snap_dir = kept.join("checker-snap");
    let mut snap_guard = SnapGuard(Some(snap_dir.clone()));
    let (c, r, sk, a, t) = (
        core.clone(),
        project.clone(),
        skip.clone(),
        author.clone(),
        touched.clone(),
    );
    let Some(res) = blocking(&args.quit, move || {
        Ok::<_, String>((
            Arc::new(WorkspaceSnapshot::capture(&r, &sk, &t, snap_dir)?),
            fork_checker_prefix(&c, &a),
        ))
    })
    .await
    else {
        return finish(code, None);
    };
    let (snap, forked) = match res {
        Ok(v) => v,
        Err(why) => {
            eprintln!("openmax: check skipped: {why}");
            flush_author_done(Some(&author), author_stop_reason.as_deref());
            return code;
        }
    };

    let _ = ensure_private_dir(&checks_tmp.join(&id));
    let budget = checker_token_budget(out_toks);
    let task = templates::expand_user_input(&core.data_dir, &project, &args.prompts.concat());
    let prompt = format_checker_prompt(forked.is_none().then_some(task.as_str()), &paths, &stat);
    rec["second_look_ran"] = json!(true);
    rec["checker_requests"] = json!(CHECK_MAX_ROUNDS);
    rec["checker_max_tokens"] = json!(budget);
    rec["checker_prefix_forked"] = json!(forked.is_some());
    eprintln!(
        "openmax: check: a new session checks the work; the harness's record is in {}",
        kept.display()
    );

    let mut cid = forked.clone();
    let eff = resolve_checker_effort(&core, args.check_options.effort);
    let spent_c = Arc::new(AtomicUsize::new(0));
    let main_budget = budget.saturating_sub(CHECKER_VERDICT_RESERVE).max(1);
    let mut loaded = None;
    {
        let _c_held = cmark.hold();
        {
            let g =
                SettingsGuard::enter_shared(&core, CHECK_MAX_ROUNDS, main_budget, eff, &spent_c);
            if let Some(e) = g.eff {
                rec["checker_effort"] = json!(e.as_str());
            }
            let t = turn(&args, prompt, forked, true);
            run_session(&core, &mut rx, &t, Some(&mut cid)).await;
        }
        if !crate::signalled() {
            if let Some(sid) = cid.as_deref().filter(|s| !core.is_running(s)) {
                if let Some((msgs, cmds)) = load_checker_state(&core, sid, &args.quit).await {
                    if needs_checker_verdict_turn(&msgs, &cmds)
                        && spent_c.load(Ordering::Relaxed) < budget
                    {
                        rec["checker_verdict_followup"] = json!(true);
                        let _g = SettingsGuard::enter_shared(
                            &core,
                            CHECK_VERDICT_ROUNDS,
                            budget,
                            eff,
                            &spent_c,
                        );
                        let t = turn(
                            &args,
                            format_verdict_followup_prompt(&cmds),
                            Some(sid.into()),
                            true,
                        );
                        run_session(&core, &mut rx, &t, None).await;
                    } else {
                        loaded = Some((msgs, cmds));
                    }
                }
            }
        }
    }
    if let Some(sid) = cid.as_deref().filter(|s| core.is_running(s)) {
        core.cancel(sid);
        stop_mark(&cmark).await;
        wait_checker_stopped(&core, sid, &args.quit, CHECKER_CANCEL_WAIT).await;
    }

    let (stopped, fixed, failed) = stop_restore(&cmark, &project, &snap, &skip).await;
    if !failed.is_empty() {
        snap_guard.0 = None;
    }
    if !stopped.is_empty() {
        let (k, es) = (stopped.len(), if stopped.len() == 1 { "" } else { "es" });
        eprintln!("openmax: check: stopped {k} process{es} the checker started");
    }
    if !fixed.is_empty() {
        eprintln!(
            "openmax: check: put back {} path(s) the checker changed",
            fixed.len()
        );
    }
    rec["checker"] = json!({ "stopped": stopped, "put_back": fixed, "not_put_back": failed });
    rec["checker_session"] = json!(cid);
    if crate::signalled() {
        return finish(code, Some(&rec));
    }

    let (mut verified, mut verdicts) = match cid.as_deref() {
        None => Default::default(),
        Some(sid) => {
            let state = match loaded {
                Some(v) => v,
                None => match load_checker_state(&core, sid, &args.quit).await {
                    Some(v) => v,
                    None => return finish(code, Some(&rec)),
                },
            };
            let reply = final_checker_verdict(&state.0)
                .or_else(|| last_assistant_text(&state.0, false))
                .unwrap_or_default();
            verify_objections(&parse_cmd_objections(&reply), &state.1)
        }
    };
    if !fixed.is_empty() && !verified.is_empty() {
        let mut confirmed = Vec::new();
        for (mut cmd, reason) in verified {
            let res =
                rerun_if_allowed(&core, &project, &author, &cmd.command, &cmark, &args.quit).await;
            let _ = stop_restore(&cmark, &project, &snap, &skip).await;
            if let Some(Some((false, ec, tail))) = res {
                (cmd.exit_code, cmd.output_tail) = (ec, tail);
                confirmed.push((cmd, reason));
            } else {
                let why = if res.is_none() {
                    "dropped: refused on clean rerun"
                } else {
                    "dropped: passed on clean author tree"
                };
                verdicts.push(json!({ "cmd_id": format!("CMD_{}", cmd.id), "verdict": why }));
            }
        }
        verified = confirmed;
    }
    rec["objections"] = json!(verdicts);
    rec["second_look_objections"] = json!(verified.len());
    let (nv, nt) = (verified.len(), verdicts.len());
    eprintln!("openmax: check: {nv} of {nt} objection(s) verified");
    if crate::signalled() || verified.is_empty() {
        if !crate::signalled() {
            eprintln!("openmax: check: the work stands as the author left it");
            let (c, a) = (core.clone(), author.clone());
            let _ = blocking(&args.quit, move || sessions::touch(&c, &a)).await;
            flush_author_done(Some(&author), author_stop_reason.as_deref());
        }
        return finish(code, Some(&rec));
    }

    let mut live_pre: Vec<_> = touched
        .into_iter()
        .filter(|r| is_live_file(&project, r))
        .collect();
    if live_pre.is_empty() {
        live_pre = snap.non_empty_files();
    }
    let hb_prompt = format_handback_prompt(&verified);
    let (n, s) = (verified.len(), if verified.len() == 1 { "" } else { "s" });
    eprintln!("openmax: check: handing {n} objection{s} back to the author");
    rec["second_look_handback"] = json!(true);
    rec["handed_back"] = json!(hb_prompt);

    let tmp_spool = std::env::temp_dir().join(format!("openmax-hb-{id}.spool"));
    let mut spool = OutputSpool::create(kept.join("handback-stdout.spool"))
        .or_else(|_| OutputSpool::create(tmp_spool))
        .ok();
    let (hb_code, hb_stop_reason, spent, deferred_cap_stderr) = {
        let _hb_held = amark.hold();
        let g = SettingsGuard::enter(&core, 8, 16_384, None);
        // Defer hand-back Done/cap-stderr until recheck decides whether a cap pass promotes to 0.
        let hb = turn(&args, hb_prompt, Some(author.clone()), false);
        let opts = RunOptions { defer_done: true };
        let (c, sr) =
            run_session_with_options(&core, &mut rx, &hb, None, spool.as_mut(), opts).await;
        let cap = (!args.json && c == 4).then(|| {
            let r = sr.as_deref().unwrap_or("max_iterations");
            format_cap_stop_line(&core, r).unwrap_or_else(|| format!("openmax: stopped ({r})"))
        });
        (c, sr, g.spent.load(Ordering::Relaxed), cap)
    };
    if spent > 0 {
        rec["handback_output_tokens"] = json!(spent);
    }
    if crate::signalled() {
        return finish(hb_code, Some(&rec));
    }

    let (mut passed, mut rows) = (0usize, Vec::new());
    if hb_code == 0 || hb_code == 4 {
        for (c, _) in &verified {
            let res =
                rerun_if_allowed(&core, &project, &author, &c.command, &cmark, &args.quit).await;
            let ok = matches!(res, Some(Some((true, _, _))));
            stop_mark(&cmark).await;
            passed += usize::from(ok);
            rows.push(
                json!({ "cmd_id": format!("CMD_{}", c.id), "command": c.command, "passes": ok }),
            );
        }
    }
    rec["handback_recheck"] = json!(rows);

    let dead = is_dead_tree(&project, &live_pre, passed);
    let promoted = !dead && hb_code == 4 && passed == n;
    let rollback = dead || (hb_code != 0 && !promoted);
    let out_code = if promoted { 0 } else { hb_code };
    if promoted {
        rec["handback_promoted_cap_exit"] = json!(true);
        let ev_path = events_path(&core, &author);
        if let Some(updated) = fs::read_to_string(&ev_path)
            .ok()
            .and_then(|r| promote_last_done_event(&r, &author))
        {
            let _ = sessions::write_atomic(&ev_path, updated.into_bytes());
        }
    }
    if !rollback || (!dead && hb_code == 4) {
        if let Some(sp) = spool.as_mut() {
            let _ = sp.write_to_stdout();
        }
    }
    if !crate::signalled() {
        if args.json {
            let reason = handback_done_reason(promoted, out_code, hb_stop_reason.as_deref());
            emit_json_done(&author, reason);
        } else if let Some(line) = deferred_cap_stderr.filter(|_| out_code == 4) {
            eprintln!("{line}");
        }
    }
    if rollback {
        let reason = if dead { "dead_tree" } else { "handback_error" };
        let (_, _, rfail) = stop_restore(&amark, &project, &snap, &skip).await;
        if !rfail.is_empty() {
            snap_guard.0 = None;
            rec["handback_restore_failed"] = json!(rfail);
        }
        rec["handback_rolled_back"] = json!(true);
        rec["handback_rollback_reason"] = json!(reason);
        eprintln!("openmax: check: hand-back rolled back to pre-handback snapshot ({reason})");
    } else {
        eprintln!("openmax: check: after the author's second end, {passed} of {n} command{s} pass");
    }
    finish(out_code, Some(&rec))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tdir(tag: &str) -> PathBuf {
        let d = crate::test_temp_dir(&format!("check-{tag}"));
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn snap_for(d: &Path) -> PathBuf {
        let n = d.file_name().unwrap().to_string_lossy();
        d.parent().unwrap().join(format!("{n}-snap"))
    }
    fn write_all(d: &Path, fs_in: &[(&str, &str)]) {
        for &(f, c) in fs_in { fs::write(d.join(f), c).unwrap(); }
    }
    fn read_s(d: &Path, f: &str) -> String { fs::read_to_string(d.join(f)).unwrap() }
    fn git(d: &Path, args: &[&str]) {
        let mut c = Command::new("git");
        c.args(args).current_dir(d);
        for k in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] { c.env(k, "t"); }
        for k in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] { c.env(k, "t@e"); }
        assert!(c.output().unwrap().status.success(), "git {args:?}");
    }
    fn ev_lines(evs: &[Value]) -> String {
        evs.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")
    }
    fn call(id: &str, name: &str, args: Value, ok: bool, out: &str) -> [Value; 2] {
        [
            json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
            json!({"type": "tool_end", "call_id": id, "ok": ok, "output": out}),
        ]
    }
    fn ed(id: &str) -> [Value; 2] { call(id, "edit_file", json!({"path": "a.py"}), true, "ok") }
    fn sh(id: &str, cmd: &str, ok: bool, out: &str) -> [Value; 2] {
        call(id, "bash", json!({"command": cmd}), ok, out)
    }
    fn audit(calls: &[[Value; 2]], extra: &[Value], stop: &str, muts: bool) -> CleanSkipAudit {
        let mut evs: Vec<Value> = calls.iter().flatten().cloned().collect();
        evs.extend_from_slice(extra);
        evs.push(json!({"type": "done", "stop_reason": stop}));
        evaluate_clean_skip(&ev_lines(&evs), muts)
    }
    fn ok_skip(calls: &[[Value; 2]]) -> bool { audit(calls, &[], "stop", true).can_skip() }
    fn eb(cmd: &str, ok: bool, out: &str) -> CleanSkipAudit {
        audit(&[ed("e1"), sh("b1", cmd, ok, out)], &[], "stop", true)
    }
    fn evb(cmd: &str, ok: bool, out: &str) -> CleanSkipAudit {
        audit(&[ed("e1"), sh("b1", "pytest -q", true, "ok"), sh("b2", cmd, ok, out)], &[], "stop", true)
    }

    #[test]
    fn clean_skip_lifecycle_and_high_risk_bypasses() {
        assert!(eb("pytest -q", true, "3 passed").can_skip());
        let ver = call("e1", "edit_file", json!({"path": "a.rs", "verify": "cargo test"}), true, "ok\n[verify exit 0]");
        assert!(ok_skip(&[ver]));
        assert!(ok_skip(&[sh("1", "printf x > out.txt", true, ""), sh("2", "grep -q x out.txt", true, "")]));
        assert!(ok_skip(&[sh("0", "pytest", false, "exit code 1"), ed("1"), sh("2", "pytest", true, "ok")]));
        let multi = call("1", "bash", json!({"commands": ["python3 -m py_compile a.py", "pytest -q"]}), true, "ok");
        let warn = [json!({"type": "error", "message": "warning: minor"})];
        assert!(audit(&[ed("w"), multi], &warn, "stop", true).can_skip());

        assert!(!ok_skip(&[ed("w")]));
        assert!(!ok_skip(&[ed("1"), sh("2", "cargo test", true, "ok"), ed("3")]));
        assert!(!ok_skip(&[sh("1", "printf x > out.txt", true, "")]));
        assert!(!eb("pytest", false, "exit code 1").can_skip());
        let pair = [ed("w"), sh("b", "pytest", true, "ok")];
        assert!(!audit(&pair, &[], "max_iterations", true).can_skip());
        let err = [json!({"type": "error", "message": "timeout"})];
        assert!(!audit(&pair, &err, "stop", true).can_skip());
        assert!(!audit(&[sh("b", "pytest", true, "ok")], &[], "stop", false).can_skip());
        let dang = [json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "sleep 9"}})];
        assert!(!audit(&pair, &dang, "stop", true).can_skip());

        let r1 = call("r", "read_file", json!({"path": "m"}), false, "no");
        let g1 = call("g", "glob", json!({"pattern": "*.x"}), false, "no");
        let s1 = call("s", "grep", json!({"pattern": "X"}), false, "no");
        let d1 = call("d", "list_dir", json!({"path": "m"}), false, "no");
        assert!(ok_skip(&[ed("e"), r1, sh("b", "pytest -q", true, "ok"), g1, s1, d1]));
        for p in ["grep -rn \"TODO\" src/", "rg \"FIXME\" src/", "pgrep -f daemon"] {
            assert!(evb(p, false, "exit code 1").can_skip());
        }
        assert!(!evb("grep -q x missing", false, "exit code 2").can_skip());
        assert!(ok_skip(&[sh("b", "sed -i 's/a/b/' x.rs && cargo test", true, "ok")]));
        assert!(!ok_skip(&[sh("b", "cargo test && sed -i 's/a/b/' x.rs", true, "ok")]));

        let c_ev = [json!({"type": "compacted", "tokens_before": 90000, "tokens_after": 20000, "compacted_messages": 12})];
        let comp = audit(&pair, &c_ev, "stop", true);
        assert!(!comp.can_skip() && comp.compaction_reset);
        assert_eq!(comp.high_risk_bypass_reason(), Some("compaction_reset"));
        let c0 = [json!({"type": "compacted", "tokens_before": 4000, "tokens_after": 4000, "compacted_messages": 0})];
        assert!(audit(&pair, &c0, "stop", true).can_skip());
        let hn = |s: &str| ChatMessage { harness_note: true, ..ChatMessage::user(s) };
        assert!(has_compaction_milestone(&hn("[epoch milestone 1 | folded 8 msgs]")));
        assert!(has_compaction_milestone(&hn("[Epoch 1] s")));
        assert!(!has_compaction_milestone(&ChatMessage::user("[Epoch 1] train")));

        let cuts = |n| {
            let note = json!({"type": "harness_note", "call_id": "", "text": "[reply cut: max_tokens]"});
            audit(&pair, &vec![note; n], "stop", true)
        };
        let c4 = cuts(4);
        assert!(cuts(3).can_skip() && !c4.can_skip() && c4.reply_cuts == 4);
        assert_eq!(c4.high_risk_bypass_reason(), Some("heavy_reply_cuts"));

        let tmp = "python3 /tmp/s/verify.py§pytest /tmp/s/t.py§python3 -m pytest /tmp/s/t.py::ok§bash /tmp/s/check.sh§/tmp/s/run_check§uv run python /tmp/s/v.py§timeout 30 python3 /tmp/c.py§gtimeout 30 python3 /tmp/c.py";
        for c in tmp.split('§').chain(["cd /tmp/s && cat > v.py <<'PY' && python3 v.py\nassert True\nPY"]) {
            let a = eb(c, true, "ok");
            assert!(!a.can_skip() && a.verified_after_last_edit && !a.substantive_verify_after_last_edit);
            assert_eq!(a.high_risk_bypass_reason(), Some("tmp_scratch_verify_only"));
        }
        let sub = "pytest -q§cargo test --lib§make test > /tmp/s/t.log 2>&1§python3 /app/foo.py§python3 /app/cli.py --output /tmp/r.json§cd /tmp/s && python3 /app/foo.py§./solver --check§uv run pytest -q";
        for c in sub.split('§') {
            let a = eb(c, true, "ok");
            assert!(a.can_skip() && a.substantive_verify_after_last_edit, "{c}");
        }
    }

    #[test]
    fn clean_skip_bash_analyzer_security_and_bypass_matrix() {
        let valid = "pytest -q§cargo test --lib§set -o pipefail && cargo test | tail -n 20§set -euo pipefail && cargo test | grep ok§grep -q one out.txt && echo OK§python3 -m unittest 2>&1§cd sub && cargo test§python3 -c \"import a; assert x > 0\"§cd /app && rm -rf __pycache__ && pytest§rm -rf src/__pycache__ .pytest_cache .mypy_cache /tmp/check.py && pytest§make test > /tmp/openmax-scratch/tests.log 2>&1§echo '(+ 7 8)' | python3 interp.py§set -o pipefail; cat input.in | python3 solve.py§python3 interp.py <<< '(+ 7 8)'§set -o pipefail && pytest 2>&1 | tee /tmp/test.log§make test > \"/tmp/my dir/tests.log\" 2>&1§python3 -c 'print(\"$(not_a_subst)\")'§pytest -q 2>&-§pytest -q 2>&1-§pytest -q 2>&10§pytest -q >&/dev/null§pytest -q >&/tmp/test.log§pytest -q >&1>/dev/null";
        let v_ml = [
            "python3 -c \"\nimport a\nassert f(1) == 2\n\"",
            "python3 - <<'EOF'\nimport a\nassert a.ok()\nEOF",
            "python3 - <<-'EOF'\n\tassert 1 > 0\n\tEOF",
            "python3 - <<EOF\nimport a\nassert a.ok()\nEOF",
            "cat > /tmp/check.py <<'EOF' && python3 /tmp/check.py\nassert a.ok()\nEOF",
            "set -e\ncargo test\npytest",
            "set -euo pipefail\ncargo test | tail -n 20\npytest",
            "python3 - <<'EOF'\nprint(\"$(not_a_subst)\")\nEOF",
        ];
        for c in valid.split('§').chain(v_ml) {
            assert!(!is_mutating_bash(c) && is_unmasked_verification_bash(c), "valid: {c}");
        }

        let rej = "pytest || true§pytest || :§pytest; true§pytest || exit 0§cargo test | tail -n 20§cat out.txt§git status§git diff§ls && cat out.txt§cargo test || echo failed§cargo test; echo done§cargo test | grep pipefail§! cargo test§set -o pipefail§set -o pipefail && git status§set +o pipefail && cargo test | grep ok§echo $(cargo test)§echo \"$(cargo test)\"§echo \"`cargo test`\"§echo '(+ 7 8)' | python3 interp.py | grep 15§echo hi | cat§pytest 2>&1 | tee /tmp/test.log§set -o pipefail && cargo test | tee out.log§set -o pipefail && set +o pipefail && cargo test | grep ok§cargo test && sed -i 's/a/b/' x.rs§rm -rf __pycache__§export PYTHONPATH=.§:§python3 -c \"unterminated§cat missing.in | python3 solve.py§head -n 10 data.csv | python3 validate.py§jq '.[]' data.json | python3 validate.py§echo hi < missing.in | python3 solve.py§set -o pipefail; cargo test; echo done§set -e; cat missing.in | python3 solve.py";
        let r_ml = [
            "cat <<EOF\n$(cargo test)\nEOF",
            "set -e\ncargo test && echo ok\necho done",
            "set -e\nset +e\ncargo test\necho done",
            "set -e\nif cargo test\nthen\necho ok\nfi",
            "cat > out.txt <<'EOF'\nhello\nEOF",
            "patch -p1 <<'EOF'\n--- a\n+++ b\nEOF",
            "cat > /tmp/check.py <<'EOF'\nassert 1 == 1\nEOF",
            "cargo test\necho done",
            "cargo test\npytest",
            "python3 - <<'EOF'\nunterminated",
        ];
        for c in rej.split('§').chain(r_ml) {
            assert!(!is_unmasked_verification_bash(c), "reject: {c}");
        }

        let bad_tmp = "/tmp/$VAR /tmp/${VAR} /var/tmp/$OUT /tmp/{a,../src} /tmp/`id` /tmp/$(id) /tmp/* /tmp/.?/src /tmp/[.][.]/src /tmp/. /tmp/// /tmp/a\\b /tmp/~root";
        for p in bad_tmp.split_whitespace() { assert!(!is_safe_temp_path(p), "{p}"); }
        assert!(is_safe_temp_path("/tmp/check.py") && is_safe_temp_path("/tmp/my dir/tests.log"));
        assert!(is_safe_temp_path("/var/tmp/s/run.log"));
        let bad_cache = "__pycache__/$VAR src/__pycache__/$VAR $DIR/__pycache__ __pycache__/{a,../src} __pycache__/`id` __pycache__/* ~/.pytest_cache";
        for p in bad_cache.split_whitespace() { assert!(!is_safe_cache_path(p), "{p}"); }
        assert!(is_safe_cache_path("__pycache__") && is_safe_cache_path("src/__pycache__/mod.pyc"));
        assert!(is_safe_cache_path(".pytest_cache/"));

        let muts = "echo hi > out.txt\nrm -f tmp.txt\nsed -i 's/a/b/' file.txt\ncd sub && rm -f foo.rs\nmake test > /tmp/../out.log\nrm -rf /tmp/../foo.rs\nrm -rf __pycache__/../src\nrm -rf __pycache__ foo.rs\nrm -rf /tmp/\n\\rm -f foo.rs\n'rm' -f foo.rs\ngit \"reset\" --hard\ngit -C sub reset --hard\nsed '-i' 's/a/b/' file.txt\npytest &> out.log\npytest >| out.txt\nrm -rf /tmp/$VAR\nrm -rf \"/tmp/$VAR\"\nrm -rf '/tmp/$VAR'\nrm -rf /tmp/{a,../src}\nrm -rf __pycache__/$VAR\nmake test > /tmp/$OUT\nset -o pipefail && pytest 2>&1 | tee /tmp/$LOG\nrm -rf /tmp/$'\\x2e\\x2e/src'\nrm -rf /tmp/'/../foo bar'\nrm -rf /tmp/..\"\"/src\nrm -rf \"/tmp/foo bar\"/../src\nrm -rf /tmp/.\nrm -rf /tmp/*\nrm -rf __pycache__/*\necho \"$(rm -rf src/a.py)\"\necho \"`rm src/a.py`\"\npython3 -c \"print(1)\" && echo \"$(touch evil.txt)\"\npython3 gen.py >&1_out.py\npython3 gen.py >&-out.py\npython3 gen.py >&--\npython3 gen.py >&1-out.py\npython3 gen.py >& 1_out.py\npython3 gen.py >&\npython3 gen.py 2>&1>out.txt";
        for c in muts.lines().chain(["cat <<EOF\n$(rm -rf src/a.py)\nEOF"]) {
            assert!(is_mutating_bash(c) && !is_unmasked_verification_bash(c), "mut: {c}");
        }
        assert!(!evb("echo \"$(rm -rf src/a.py)\"", true, "").can_skip());
        assert!(!evb("python3 gen.py >&1_out.py", true, "").can_skip());

        for c in [
            "cd /tmp/s && cat > v.py <<'PY'\nassert True\nPY",
            "cd /tmp && cat > scratch.log",
            "cd /tmp; cat > a.log; cat > b.log",
            "mkdir -p /tmp/s && cd /tmp/s && mkdir -p sub && cd sub && cat > r.py <<'PY'\nprint(1)\nPY",
            "set -e\ncd /tmp/s\ncat > v.py <<'PY'\nassert 1 == 1\nPY\npython3 v.py",
            "cd /var/tmp/openmax-check && touch note.txt && rm -f note.txt",
        ] {
            assert!(!is_mutating_bash(c), "temp-cwd: {c}");
        }
        let esc = "cd /tmp && cat > ../workspace/x\ncd /tmp/s && cat > ../../app/out.txt\ncd /tmp/s && cat > /app/out.txt\ncd /tmp/s && cd .. && cat > out.txt\ncd /tmp/s && cd /app && cat > out.txt\ncd /tmp/s && cd - && cat > out.txt\ncd /tmp/s && cd && cat > out.txt\ncd $DIR && cat > out.txt\ncd \"$TMPDIR\" && cat > out.txt\ncd /tmp/nonexistent; cat > out.txt\ncd /tmp/s && cat > a.py; cat > leak.txt\n(cd /tmp && cat > a.py); cat > ws.txt\ncd /tmp | cat > ws.txt\ncd /tmp || cat > ws.txt\ncd /tmp && rm -rf .\ncd /tmp && rm -rf ../app\n! cd /tmp/nonexistent && cat > evil.txt\nenv cd /tmp && cat > evil.txt\nsudo cd /tmp && cat > evil.txt\ncd /tmp && CDPATH=/workspace cd sub && cat > evil.txt\nCDPATH=/workspace; cd /tmp && cd sub && cat > evil.txt\npushd /tmp && pushd +1 && cat > evil.txt\npushd -n /tmp && cat > evil.txt\ncd /tmp && builtin cd /workspace && cat > evil.txt\ncd /tmp; { cd /workspace; }; cat > evil.txt\ncd /tmp; eval 'cd /workspace'; cat > evil.txt\ncd /tmp; source /tmp/switch.sh; cat > evil.txt\ncd /tmp; . /tmp/switch.sh; cat > evil.txt\nfalse && cd /tmp; cat > evil.txt\ncase x in y) cd /tmp;; esac; cat > evil.txt\nfalse && set -e; cd /tmp/nonexistent; cat > evil.txt\n(set -e); cd /tmp/nonexistent; cat > evil.txt";
        let esc_ml = [
            "if false; then\ncd /tmp\nfi\ncat > evil.txt",
            "set -e\ncd /tmp/nonexistent && true\ncat > evil.txt",
        ];
        for c in esc.lines().chain(esc_ml) { assert!(is_mutating_bash(c), "esc: {c}"); }
        assert!(evb("cd /tmp/s && cat > v.py <<'PY'\nassert True\nPY", true, "").can_skip());
        let fails = "diff -q a b§cmp a b§test -f r§[ -f r ]§[[ -f r ]]§grep -q x r§grep -iq x r§grep --quiet x r§grep -l x r§rg -q x r§pgrep -q d";
        for c in fails.split('§') {
            let a = evb(c, false, "exit code 1");
            assert!(!a.can_skip() && !a.verified_after_last_edit && a.unresolved_failure, "{c}");
        }
    }

    #[test]
    fn settings_guard_objections_verdict_prefix_and_truncation() {
        assert_eq!(checker_token_budget(0), 2_048);
        assert_eq!(checker_token_budget(18_000), 3_000);
        assert_eq!(checker_token_budget(500_000), 16_384);
        assert_eq!(parse_exit_code(true, "x"), Some(0));
        assert_eq!(parse_exit_code(false, "exit code 127\n"), Some(127));
        assert_eq!(parse_exit_code(false, "signal 9"), None);
        assert!(bytes_to_rel_path(b"").is_none() && bytes_to_rel_path(b"/etc/passwd").is_none());
        assert!(bytes_to_rel_path(b"../x").is_none());
        assert_eq!(bytes_to_rel_path(b"src/lib.rs"), Some(PathBuf::from("src/lib.rs")));
        assert!(trim_tail(&"héllo ".repeat(100), 25).starts_with("[…]\n"));

        let dir = tdir("guard");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let def = Settings::default().max_tokens;
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = "http://127.0.0.1:1/v1".into();
            s.api_key = Some("k".into());
            s.model = "m".into();
            s.context_tokens = Some(128_000);
            s.max_agent_iterations = 300;
            s.max_tokens = def;
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
        assert_eq!(resolve_checker_effort(&core, None), Some(Some(ReasoningEffort::Medium)));
        assert_eq!(resolve_checker_effort(&core, Some(Some(ReasoningEffort::High))), None);
        let low = Some(ReasoningEffort::Low);
        assert_eq!(resolve_checker_effort(&core, Some(low)), Some(low));
        for (b, want) in [(4_096, def), (16_384, def), (3_000, 3_000)] {
            let eff = Some(Some(ReasoningEffort::Medium));
            let _g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, b, eff);
            let s = core.settings.lock().unwrap();
            assert_eq!((s.max_agent_iterations, s.max_tokens), (3, want));
            assert_eq!(s.max_agent_output_tokens.as_ref().map(|(c, _)| *c), Some(b));
        }
        assert!(core.settings.lock().unwrap().max_agent_output_tokens.is_none());
        {
            let mut s = core.settings.lock().unwrap();
            (s.max_agent_iterations, s.max_tokens) = (2, 1_024);
        }
        {
            let _g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, 6_000, None);
            let s = core.settings.lock().unwrap();
            assert_eq!((s.max_agent_iterations, s.max_tokens), (2, 1_024));
        }

        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "r1", "name": "read_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "r1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "echo ok"}}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "grep -q 2 o"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 1\nmiss"}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
        ]);
        let cmds = collect_checker_commands(&log);
        assert!(cmds.len() == 2 && cmds[0].ok && !cmds[1].ok && cmds[1].exit_code == Some(1));
        let ob_txt = "OBJECTION [CMD_2]: bad\n- **OBJECTION [CMD_3]:** miss\nobjection [cmd_4]: err\nOBJECTION [CMD_0]: z\nOBJECTION [CMD_5]:  ";
        assert_eq!(parse_cmd_objections(ob_txt), [(2, "bad".into()), (3, "miss".into()), (4, "err".into())]);
        let obs = [(1, "p".into()), (99, "n".into()), (2, "r".into()), (2, "d".into())];
        let (kept, vs) = verify_objections(&obs, &cmds);
        let vstr: Vec<_> = vs.iter().map(|v| v["verdict"].as_str().unwrap()).collect();
        assert_eq!((kept.len(), kept[0].0.id), (1, 2));
        assert_eq!(vstr, ["dropped: CMD exited 0", "dropped: unknown CMD_ID", "kept", "dropped: duplicate CMD_ID"]);
        let rec = |id, c: &str| RecordedCmd {
            id, command: c.into(), ok: false, exit_code: Some(1), output_tail: String::new(),
        };
        assert!(verify_objections(&[(1, "x".into())], &[rec(1, "  ")]).0.is_empty());
        let (many, reqs): (Vec<_>, Vec<_>) = (1..=8).map(|i| (rec(i, &format!("f{i}")), (i, format!("e{i}")))).unzip();
        let (k2, v2) = verify_objections(&reqs, &many);
        assert_eq!(k2.len(), MAX_OBJECTIONS);
        assert_eq!(v2[MAX_OBJECTIONS]["verdict"], "dropped: past max objections");

        let tf = open_max_core::types::ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"false"}"#.into() };
        let tc = open_max_core::types::ToolCall { id: "c1".into(), kind: "function".into(), function: tf, extra_content: None };
        let mut msgs = vec![
            ChatMessage::system("s"), ChatMessage::user("u"),
            ChatMessage::assistant(Some("n".into()), Some(vec![tc])), ChatMessage::tool("c1", "exit code 1"),
        ];
        assert!(final_checker_verdict(&msgs).is_none() && needs_checker_verdict_turn(&msgs, &cmds));
        assert!(!needs_checker_verdict_turn(&msgs, &cmds[..1]));
        msgs.push(ChatMessage::assistant(Some("OBJECTION [CMD_2]: fail".into()), None));
        assert!(!needs_checker_verdict_turn(&msgs, &cmds[1..]));
        assert!(format_verdict_followup_prompt(&cmds).contains("CMD_2"));

        let hdr = "{\"openmax_events\":1}\n";
        let de = |sid: &str, r: &str| json!({"session_id": sid, "type": "done", "stop_reason": r});
        for r in ["max_iterations", "budget_exhausted", "length", "unverified"] {
            let l = format!("{hdr}{}\n{}\n", de("s1", "stop"), de("s1", r));
            let u = promote_last_done_event(&l, "s1").unwrap();
            assert_eq!(last_session_stop_reason(&u).as_deref(), Some("stop"));
        }
        assert!(promote_last_done_event(&format!("{hdr}{}\n", de("s1", "error")), "s1").is_none());
        assert!(promote_last_done_event(&format!("{hdr}{}\n", de("s2", "length")), "s1").is_none());

        let author = sessions::create(&core, dir.display().to_string()).unwrap();
        let man = open_max_core::registry::Registry::builtin_only().to_manifest();
        sessions::save_manifest(&core, &author.id, &man);
        let am = [ChatMessage::system("S"), ChatMessage::user("T"), ChatMessage::assistant(Some("M".into()), None)];
        assert!(sessions::save_messages(&core, &author.id, &am, &mut 0, true));
        let child = fork_checker_prefix(&core, &author.id).unwrap();
        let rid = sessions::meta(&core, &child).unwrap().forked_from.and_then(|f| f.root_id);
        assert_eq!(rid.as_deref(), Some(author.id.as_str()));
        assert!(sessions::load_manifest(&core, &child).is_some());
        assert_eq!(sessions::load_messages(&core, &child).unwrap().unwrap().len(), 2);

        assert!(is_dead_tree(&dir.join("missing"), &[], 1));
        fs::write(dir.join("out.txt"), "ok\n").unwrap();
        let pre = [PathBuf::from("out.txt")];
        assert!(!is_dead_tree(&dir, &pre, 0));
        fs::write(dir.join("out.txt"), "").unwrap();
        assert!(is_dead_tree(&dir, &pre, 0) && !is_dead_tree(&dir, &pre, 1));
        let (s1, s2) = (dir.join("s1"), dir.join("s2"));
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();
        drop(SnapGuard(Some(s1.clone())));
        let mut g = SnapGuard(Some(s2.clone()));
        g.0 = None;
        drop(g);
        assert!(!s1.exists() && s2.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn git_and_nongit_snapshots_isolate_mutations_index_modes_and_symlinks() {
        let dir = tdir("git-iso");
        let sd = snap_for(&dir);
        git(&dir, &["init", "-q"]);
        write_all(&dir, &[(".gitignore", "node_modules/\n"), ("tracked.txt", "orig\n"), ("author.txt", "v1\n"), ("drop.txt", "drop\n")]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::write(dir.join("node_modules/pkg/big.bin"), vec![42u8; 4096]).unwrap();
        assert!(is_git_root(&dir) && !is_git_root(&dir.join("node_modules")));

        let start = capture_start_state(&dir, &[]);
        write_all(&dir, &[("author.txt", "v2\n"), ("new.txt", "c\n")]);
        fs::remove_file(dir.join("drop.txt")).unwrap();
        let (touched, stat) = summarize_author_changes(&dir, &start, &[]);
        assert!(touched.contains(&PathBuf::from("author.txt")) && stat.contains("author.txt"));
        let snap = WorkspaceSnapshot::capture(&dir, &[], &touched, sd.clone()).unwrap();
        assert!(!sd.join("files/tracked.txt").exists() && !sd.join("files/node_modules").exists());
        write_all(&dir, &[("tracked.txt", "bad"), ("author.txt", "bad"), ("drop.txt", "back"), ("junk.txt", "j")]);
        fs::remove_file(dir.join("new.txt")).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "rogue"]);
        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(failed.is_empty() && fixed.contains(&"HEAD".to_string()));
        for (f, w) in [("tracked.txt", "orig\n"), ("author.txt", "v2\n"), ("new.txt", "c\n")] {
            assert_eq!(read_s(&dir, f), w);
        }
        assert!(!dir.join("drop.txt").exists() && !dir.join("junk.txt").exists());
        assert_eq!(snap.restore(&dir, &[]), (vec![], vec![]));
        let s2 = capture_start_state(&dir, &[]);
        fs::write(dir.join("tracked.txt"), "cm\n").unwrap();
        git(&dir, &["add", "tracked.txt"]);
        git(&dir, &["commit", "-q", "-m", "a"]);
        assert!(summarize_author_changes(&dir, &s2, &[]).0.contains(&PathBuf::from("tracked.txt")));
        git(&dir, &["mv", "tracked.txt", "renamed.txt"]);
        assert!(git_status_map(&dir).unwrap().contains_key(Path::new("renamed.txt")));
        let _ = (fs::remove_dir_all(&sd), fs::remove_dir_all(&dir));

        let ub = tdir("git-unborn");
        let us = snap_for(&ub);
        git(&ub, &["init", "-q"]);
        fs::write(ub.join("a.txt"), "author\n").unwrap();
        let snap = WorkspaceSnapshot::capture(&ub, &[], &[PathBuf::from("a.txt")], us.clone()).unwrap();
        write_all(&ub, &[("a.txt", "bad"), ("extra.txt", "j")]);
        assert!(snap.restore(&ub, &[]).1.is_empty() && read_s(&ub, "a.txt") == "author\n");
        assert!(!ub.join("extra.txt").exists());
        let _ = (fs::remove_dir_all(&us), fs::remove_dir_all(&ub));

        #[cfg(unix)]
        {
            let dir = tdir("git-idx");
            let sd = snap_for(&dir);
            git(&dir, &["init", "-q"]);
            fs::create_dir(dir.join("sub")).unwrap();
            write_all(&dir, &[(".gitignore", ".env\nout/\n.openmax/\n"), ("tracked.txt", "base\n"), ("clean.txt", "clean\n"), ("sub/a.txt", "a\n")]);
            git(&dir, &["add", "."]);
            git(&dir, &["commit", "-q", "-m", "init"]);
            fs::write(dir.join("tracked.txt"), "staged\n").unwrap();
            git(&dir, &["add", "tracked.txt"]);
            fs::create_dir_all(dir.join(".openmax/sessions")).unwrap();
            fs::create_dir(dir.join("out")).unwrap();
            write_all(&dir, &[("tracked.txt", "work\n"), ("git-index", "pf\n"), (".env", "S=1\n"), ("out/d.txt", "a\n"), (".openmax/sessions/s1.jsonl", "{}\n")]);
            let skip = vec![dir.join(".openmax")];
            assert!(set_dir_mode(&dir.join("sub"), 0o750));
            let snap = WorkspaceSnapshot::capture(&dir, &skip, &[], sd.clone()).unwrap();
            fs::remove_file(dir.join("clean.txt")).unwrap();
            symlink(dir.join(".openmax/sessions/s1.jsonl"), dir.join("clean.txt")).unwrap();
            write_all(&dir, &[(".env", "BAD"), ("out/rogue.txt", "x")]);
            let _ = fs::remove_file(dir.join("out/d.txt"));
            assert!(set_dir_mode(&dir.join("sub"), 0o777));
            git(&dir, &["add", "tracked.txt"]);
            git(&dir, &["commit", "-q", "-m", "rogue"]);
            assert!(snap.restore(&dir, &skip).1.is_empty());
            assert!(!fs::symlink_metadata(dir.join("clean.txt")).unwrap().file_type().is_symlink());
            let idx_b = run_git(&dir, &["show", ":tracked.txt"], None).unwrap();
            assert_eq!(String::from_utf8(idx_b).unwrap(), "staged\n");
            let expect = [("tracked.txt", "work\n"), ("clean.txt", "clean\n"), ("git-index", "pf\n"), (".openmax/sessions/s1.jsonl", "{}\n"), (".env", "S=1\n"), ("out/d.txt", "a\n")];
            for (f, w) in expect { assert_eq!(read_s(&dir, f), w, "{f}"); }
            assert!(!dir.join("out/rogue.txt").exists());
            assert_eq!(mode(&fs::symlink_metadata(dir.join("sub")).unwrap()) & 0o777, 0o750);
            let _ = (fs::remove_dir_all(&sd), fs::remove_dir_all(&dir));

            let ng = tdir("nongit");
            let ns = snap_for(&ng);
            fs::create_dir(ng.join("sub")).unwrap();
            write_all(&ng, &[("out.txt", "ans\n"), ("empty.txt", ""), ("target.txt", "hi"), ("sub/k.txt", "k\n")]);
            symlink("target.txt", ng.join("link.txt")).unwrap();
            let p755 = fs::Permissions::from_mode(0o755);
            File::open(ng.join("out.txt")).unwrap().set_permissions(p755).unwrap();
            let st = capture_start_state(&ng, &[]);
            let snap = WorkspaceSnapshot::capture(&ng, &[], &[], ns.clone()).unwrap();
            let ne = snap.non_empty_files();
            assert!(ne.contains(&PathBuf::from("out.txt")) && !ne.contains(&PathBuf::from("empty.txt")));
            write_all(&ng, &[("out.txt", "bad"), ("extra.txt", "x")]);
            fs::remove_file(ng.join("link.txt")).unwrap();
            fs::remove_dir_all(ng.join("sub")).unwrap();
            symlink(std::env::temp_dir(), ng.join("sub")).unwrap();
            assert!(summarize_author_changes(&ng, &st, &[]).0.contains(&PathBuf::from("out.txt")));
            assert!(snap.restore(&ng, &[]).1.is_empty());
            assert_eq!(read_s(&ng, "out.txt"), "ans\n");
            assert_eq!(mode(&fs::symlink_metadata(ng.join("out.txt")).unwrap()) & 0o777, 0o755);
            assert!(fs::symlink_metadata(ng.join("sub")).unwrap().is_dir());
            assert_eq!(fs::read_link(ng.join("link.txt")).unwrap(), Path::new("target.txt"));
            assert!(!ng.join("extra.txt").exists());
            let _ = (fs::remove_dir_all(&ns), fs::remove_dir_all(&ng));
        }
    }

    #[tokio::test]
    async fn rerun_cmd_and_checker_verdict_followup_e2e() {
        let dir = tdir("rerun");
        let (quit, mark) = (Notify::new(), ProcMark::new("t".into(), dir.join(".m")));
        let (ok, c1, o1) = rerun_cmd(&dir, "echo hi_ok", &mark, &quit).await.unwrap();
        let (ok2, c2, o2) = rerun_cmd(&dir, "echo fail_msg >&2; exit 7", &mark, &quit).await.unwrap();
        assert!(ok && c1 == Some(0) && o1.contains("hi_ok"));
        assert!(!ok2 && c2 == Some(7) && o2.contains("fail_msg"));
        let _ = fs::remove_dir_all(dir);

        let sse = |cs: &[Value]| {
            cs.iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n"
        };
        let b_sse = |id: &str, cmd: &str, out: u64| {
            let a = json!({"command": cmd}).to_string();
            let tc = json!([{"index":0,"id":id,"type":"function","function":{"name":"bash","arguments":a}}]);
            let c1 = json!({"choices":[{"delta":{"tool_calls":tc},"finish_reason":null}]});
            let c2 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
            let c3 = json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":out}});
            sse(&[c1, c2, c3])
        };
        let t_sse = |t: &str, out: u64| {
            let c1 = json!({"choices":[{"delta":{"content":t},"finish_reason":null}]});
            let c2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
            let c3 = json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":out}});
            sse(&[c1, c2, c3])
        };
        async fn run_mock(tag: &str, prompt: &str, resps: Vec<String>, eff: Option<ReasoningEffort>) -> (i32, PathBuf, Vec<Value>, Value) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = ln.local_addr().unwrap();
            let sent = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
            let q = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(resps)));
            let (sc, qc) = (sent.clone(), q.clone());
            tokio::spawn(async move {
                while let Ok((mut s, _)) = ln.accept().await {
                    let (rec, q) = (sc.clone(), qc.clone());
                    tokio::spawn(async move {
                        let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
                        let end = loop {
                            let n = s.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 { return; }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
                        };
                        let hdr = String::from_utf8_lossy(&buf[..end]);
                        let cl = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                        }).unwrap_or(0usize);
                        while buf.len() < end + cl {
                            let n = s.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 { break; }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        if let Ok(v) = serde_json::from_slice(&buf[end..]) { rec.lock().unwrap().push(v); }
                        let b = q.lock().unwrap().pop_front().unwrap_or_default();
                        let r = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                        let _ = s.write_all(r.as_bytes()).await;
                    });
                }
            });
            let root = tdir(tag);
            let (data, proj) = (root.join("data"), root.join("proj"));
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(&proj).unwrap();
            let (core, rx) = Core::new(data.clone()).unwrap();
            {
                let mut s = core.settings.lock().unwrap();
                s.base_url = format!("http://{addr}/v1");
                s.api_key = Some("k".into());
                s.model = "m".into();
                s.context_tokens = Some(131_072);
                s.max_tokens = Settings::default().max_tokens;
                s.reasoning_effort = eff;
            }
            open_max_core::trust::trust_project(&data, &proj).unwrap();
            core.set_project_approval_mode(&proj, ApprovalMode::Auto).unwrap();
            let args = HeadlessArgs {
                prompts: vec![prompt.into()], project: proj, continue_session: false, session: None,
                json: true, second_look: true, check_options: CheckOptions::default(),
                internal_checker: false, quit: Arc::new(Notify::new()),
            };
            let code = run(core, rx, args).await;
            let entries = fs::read_dir(data.join("checks")).unwrap().flatten();
            let rp = entries.map(|e| e.path().join("record.json")).find(|p| p.exists()).unwrap();
            let rec: Value = serde_json::from_str(&fs::read_to_string(rp).unwrap()).unwrap();
            let reqs = sent.lock().unwrap().clone();
            (code, root, reqs, rec)
        }

        let r1 = vec![
            b_sse("a1", "printf 'one\\n' > out.txt", 119_950), t_sse("wrote", 50),
            b_sse("c1", "true", 100), b_sse("c2", "grep -q two out.txt", 100), b_sse("c3", "ls out.txt", 100),
            t_sse("OBJECTION [CMD_2]: out.txt holds one instead of two", 60),
            b_sse("h1", "printf 'two\\n' > out.txt", 80), t_sse("fixed", 40),
        ];
        let (code, root, reqs, rec) = run_mock("vf", "Write 'two' to out.txt", r1, Some(ReasoningEffort::High)).await;
        assert_eq!((code, reqs.len()), (0, 8));
        assert_eq!(read_s(&root, "proj/out.txt"), "two\n");
        assert_eq!((&reqs[2]["max_tokens"], &reqs[2]["reasoning_effort"]), (&json!(15_872), &json!("medium")));
        assert!(reqs[5]["messages"].to_string().contains("CMD_2"));
        assert!(rec["checker_verdict_followup"] == true && rec["checker_max_tokens"] == 16_384);
        assert!(rec["second_look_objections"] == 1 && rec["handback_recheck"][0]["passes"] == true);
        let _ = fs::remove_dir_all(root);

        let r2 = vec![
            b_sse("a1", "printf 'one\\n' > out.txt", 2_000), t_sse("ok", 50),
            b_sse("c1", "true", 100), b_sse("c2", "true", 100), b_sse("c3", "true", 100),
        ];
        let (c2, root2, reqs2, rec2) = run_mock("vs", "Write 'one' to out.txt", r2, None).await;
        assert!(c2 == 0 && reqs2.len() == 5 && rec2.get("checker_verdict_followup").is_none());
        assert_eq!(rec2["second_look_objections"], 0);
        let _ = fs::remove_dir_all(root2);
    }

    #[test]
    fn scan_tree_limited_reports_file_and_dir_truncation() {
        let root = tdir("scan-trunc");
        fs::create_dir_all(root.join("d1")).unwrap();
        fs::create_dir_all(root.join("d2")).unwrap();
        write_all(&root, &[("d1/a.txt", "a"), ("d2/b.txt", "b")]);
        let (f, d, tf, td) = scan_tree_limited(&root, &[], 10);
        assert_eq!((f.len(), d.len(), tf, td), (2, 2, false, false));
        let (_, d1, _, td1) = scan_tree_limited(&root, &[], 1);
        assert_eq!((d1.len(), td1), (1, true));
        fs::write(root.join("c.txt"), "c").unwrap();
        let (f2, _, tf2, td2) = scan_tree_limited(&root, &[], 2);
        assert_eq!((f2.len(), tf2, td2), (2, true, false));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn clean_skip_wrapper_flags_mutators_and_trivial_builtins() {
        // 1. Wrappers with flags/args must unwrap consistently into mutator detection.
        let wrapped_muts = [
            "env -u FOO rm -f a.rs",
            "env -i rm -f a.rs",
            "env -0 -- rm -f a.rs",
            "env -u FOO -i -- VAR=1 rm -f a.rs",
            "env -S 'rm -f a.rs'",
            "cd /tmp/s && env -C /workspace rm -f a.rs",
            "command -p rm -f a.rs",
            "command -- rm -f a.rs",
            "command -p -- rm -f a.rs",
            "sudo -n rm -f a.rs",
            "sudo -E -u root rm -f a.rs",
            "sudo -u root -- rm -f a.rs",
            "nohup rm -f a.rs",
            "time rm -f a.rs",
            "time -o out.log pytest",
            "nice -n 10 rm -f a.rs",
            "stdbuf -oL rm -f a.rs",
            "stdbuf -o L rm -f a.rs",
            "timeout 10 rm -f a.rs",
            "gtimeout 10 rm -f a.rs",
            "uv run rm -f a.rs",
            "uv --project . run rm -f a.rs",
            "env -u FOO timeout 10 sudo -n rm -f a.rs",
            "if true; then rm -f a.rs; fi",
        ];
        for c in wrapped_muts {
            let eff = analyze_bash_command(c);
            assert!(eff.mutated && !eff.verified_after_last_mutation, "wrapped mut: {c}");
        }

        // Wrappers with flags/args must also unwrap into tmp-scratch detection.
        let wrapped_tmp = [
            "env -u FOO python3 /tmp/s/v.py",
            "env -i -- python3 /tmp/s/v.py",
            "command -p python3 /tmp/s/v.py",
            "sudo -n -u root python3 /tmp/s/v.py",
            "nohup python3 /tmp/s/v.py",
            "time python3 /tmp/s/v.py",
            "nice -n 5 python3 /tmp/s/v.py",
            "stdbuf -oL python3 /tmp/s/v.py",
            "uv run --with pytest python3 /tmp/s/v.py",
        ];
        for c in wrapped_tmp {
            let a = eb(c, true, "ok");
            assert!(
                !a.can_skip() && a.verified_after_last_edit && !a.substantive_verify_after_last_edit,
                "wrapped tmp: {c}"
            );
            assert_eq!(a.high_risk_bypass_reason(), Some("tmp_scratch_verify_only"), "{c}");
        }

        // `command -v`/`-V` is a query, never verification; `command -p pytest -v` executes pytest.
        for q in ["command -v pytest", "command -V pytest", "command -pv pytest"] {
            let eff = analyze_bash_command(q);
            assert!(!eff.mutated && !eff.verified_after_last_mutation && !eff.substantive_verification, "{q}");
        }
        for ok in ["command -p pytest -v", "command pytest -v", "env -u FOO pytest -q"] {
            let eff = analyze_bash_command(ok);
            assert!(!eff.mutated && eff.verified_after_last_mutation && eff.substantive_verification, "{ok}");
        }

        // 2. Missing mutators: dd, install, truncate, rsync, tar, unzip, perl/ruby/awk -i,
        //    inline python* -c file writers, git mutating subcommands, find -exec shells/mutators.
        let mutators = [
            "dd if=/dev/zero of=out.bin bs=1 count=1",
            "install -m 755 a b",
            "truncate -s 0 out.txt",
            "rsync -a src/ dst/",
            "tar -xf archive.tar",
            "unzip archive.zip",
            "perl -i -pe 's/a/b/' file.txt",
            "perl -pi.bak -e 's/a/b/' file.txt",
            "ruby -i -pe 'gsub(/a/, \"b\")' file.txt",
            "ruby -pi -e 'gsub(/a/, \"b\")' file.txt",
            "awk -i inplace '{print}' file.txt",
            "gawk -iinplace '{print}' file.txt",
            "awk --include=inplace '{print}' file.txt",
            "python3 -c \"open('out.txt', 'w').write('x')\"",
            "python3 -c \"open('out.txt', mode='wb').close()\"",
            "python -c \"with open('out.txt', 'a') as f: print('x', file=f)\"",
            "python3 -c 'from pathlib import Path; Path(\"out.txt\").write_text(\"x\")'",
            "python3.12 -u -c \"import os; os.remove('out.txt')\"",
            "python3 -c \"import shutil; shutil.rmtree('build')\"",
            "git switch main",
            "git merge feature",
            "git rebase main",
            "git cherry-pick abc123",
            "git revert HEAD",
            "git stash",
            "git am patch.mbox",
            "git pull",
            "find . -exec sh -c 'rm -f a' \\;",
            "find . -exec /bin/bash -c 'echo x > a' +",
            "find . -execdir dash -c 'true' \\;",
            "find . -exec zsh -c 'true' \\;",
            "find . -exec env -i sed -i 's/a/b/' {} \\;",
        ];
        for c in mutators {
            let eff = analyze_bash_command(c);
            assert!(eff.mutated && !eff.verified_after_last_mutation, "mutator: {c}");
        }

        // Non-mutating reads/tests with perl/ruby/python/find must still pass cleanly.
        for ok in [
            "perl -Ilib -Mstrict test.pl",
            "ruby -Ilib -rminitest test.rb",
            "python3 -c \"with open('out.txt', 'r') as f: assert f.read() == 'ok'\"",
            "python3 -c \"with open('out.txt', encoding='utf-8') as f: assert f.read()\"",
            "find . -exec grep -q ok {} +",
        ] {
            let eff = analyze_bash_command(ok);
            assert!(!eff.mutated && eff.substantive_verification, "non-mutating: {ok}");
        }

        // 3. Trivial / non-verifying builtins must never satisfy verification.
        let trivial = [
            "exit 0",
            "return 0",
            "sleep 0",
            "wait",
            "uname -a",
            "hostname",
            "env",
            "env -0",
            "printenv PATH",
            "type pytest",
            "hash",
            "dirs",
            "jobs",
            "seq 10",
            "basename src/lib.rs",
            "dirname src/lib.rs",
            "realpath .",
            "readlink -f .",
            "test 1 = 1",
            "[ 1 = 1 ]",
            "[[ 1 == 1 ]]",
            "time sleep 0",
            "env -i exit 0",
            "timeout 5 test 1 = 1",
        ];
        for c in trivial {
            let eff = analyze_bash_command(c);
            assert!(
                !eff.verified_after_last_mutation && !eff.substantive_verification,
                "trivial must not verify: {c}"
            );
            assert!(!eb(c, true, "").can_skip(), "clean-skip must reject: {c}");
        }
    }

    #[test]
    fn clean_skip_external_tools_clear_verify_and_verify_trailer_uses_rsplit() {
        // Any non-readonly external/MCP/py tool after verification clears ver and sub_ver.
        for tool in ["mcp_notes", "py", "custom_tool"] {
            let ext = call("x1", tool, json!({}), true, "ok");
            let a = audit(&[ed("e1"), sh("b1", "pytest -q", true, "ok"), ext], &[], "stop", true);
            assert!(
                !a.can_skip() && !a.verified_after_last_edit && !a.substantive_verify_after_last_edit,
                "tool {tool} must invalidate prior verification"
            );
        }

        // Diff containing a literal `\n[verify exit 0]` before a failing real trailer must NOT pass.
        let forged_fail = call(
            "e1",
            "edit_file",
            json!({"path": "check.rs", "verify": "cargo test"}),
            true,
            "edited check.rs\n+    assert!(out.contains(\"\\n[verify exit 0]\"));\n[verify exit 0]\n[verify exit code 1]\nfailed",
        );
        let a_fail = audit(&[forged_fail], &[], "stop", true);
        assert!(!a_fail.can_skip() && !a_fail.verified_after_last_edit && a_fail.unresolved_failure);

        // Conversely, a real trailing `\n[verify exit 0]` after an earlier `\n[verify exit code 1]` in diff passes.
        let real_ok = call(
            "e1",
            "edit_file",
            json!({"path": "check.rs", "verify": "cargo test"}),
            true,
            "edited check.rs\n[verify exit code 1]\n[verify exit 0]",
        );
        assert!(ok_skip(&[real_ok]));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_checker_stopped_bounds_cancel_wait_and_honors_quit() {
        let dir = tdir("cancel-bound");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        core.running.lock().unwrap().insert("stuck".into());

        // Bounds wait by timeout when session remains stuck.
        let quit = Notify::new();
        let stopped = wait_checker_stopped(&core, "stuck", &quit, Duration::from_secs(5)).await;
        assert!(!stopped);

        // Wakes immediately when quit fires.
        let quit = Arc::new(Notify::new());
        let q2 = quit.clone();
        let waiter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            q2.notify_one();
        });
        let start = tokio::time::Instant::now();
        let stopped = wait_checker_stopped(&core, "stuck", &quit, Duration::from_secs(30)).await;
        waiter.await.unwrap();
        assert!(!stopped && start.elapsed() < Duration::from_secs(1));

        // Returns true immediately once session stops running.
        core.running.lock().unwrap().remove("stuck");
        assert!(wait_checker_stopped(&core, "stuck", &quit, Duration::from_secs(5)).await);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn git_restore_prunes_newly_created_empty_dirs_and_preserves_existing() {
        let dir = tdir("git-empty-dirs");
        let sd = snap_for(&dir);
        git(&dir, &["init", "-q"]);
        write_all(&dir, &[(".gitignore", "ignored_dir/\n"), ("a.txt", "orig\n")]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        fs::create_dir(dir.join("keep_empty")).unwrap();

        let snap = WorkspaceSnapshot::capture(&dir, &[], &[], sd.clone()).unwrap();

        // Checker creates pure empty dirs, nested dirs containing an untracked file, and an ignored empty dir.
        fs::create_dir_all(dir.join("new_empty/nested")).unwrap();
        fs::create_dir_all(dir.join("new_with_file/sub")).unwrap();
        fs::write(dir.join("new_with_file/sub/junk.txt"), "x").unwrap();
        fs::create_dir_all(dir.join("ignored_dir/deep")).unwrap();

        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(failed.is_empty(), "failed: {failed:?}");
        assert!(!dir.join("new_empty").exists());
        assert!(!dir.join("new_with_file").exists());
        assert!(!dir.join("ignored_dir").exists());
        assert!(dir.join("keep_empty").is_dir());
        assert!(fixed.iter().any(|p| p == "new_empty"));
        assert_eq!(snap.restore(&dir, &[]), (vec![], vec![]));

        let _ = (fs::remove_dir_all(&sd), fs::remove_dir_all(&dir));
    }

    #[test]
    fn second_look_json_rollback_emits_single_consistent_done() {
        assert_eq!(handback_done_reason(false, 1, Some("error")), "error");
        assert_eq!(handback_done_reason(false, 4, Some("max_iterations")), "max_iterations");
        assert_eq!(handback_done_reason(true, 0, Some("max_iterations")), "stop");

        const TEST: &str = "check::tests::second_look_json_rollback_emits_single_consistent_done";
        const PROBE: &str = "OPENMAX_CHECK_JSON_ROLLBACK_PROBE";
        if std::env::var(PROBE).as_deref() == Ok("1") {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let sse = |cs: &[Value]| {
                    cs.iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n"
                };
                let b_sse = |id: &str, cmd: &str| {
                    let a = json!({"command": cmd}).to_string();
                    let tc = json!([{"index":0,"id":id,"type":"function","function":{"name":"bash","arguments":a}}]);
                    sse(&[
                        json!({"choices":[{"delta":{"tool_calls":tc},"finish_reason":null}]}),
                        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                    ])
                };
                let t_sse = |t: &str| {
                    sse(&[
                        json!({"choices":[{"delta":{"content":t},"finish_reason":null}]}),
                        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                    ])
                };
                let err_sse = "data: {\"error\":{\"message\":\"upstream boom\"}}\n\n".to_string();
                let resps = vec![
                    b_sse("a1", "printf 'one\\n' > out.txt"),
                    t_sse("wrote"),
                    b_sse("c1", "grep -q two out.txt"),
                    t_sse("OBJECTION [CMD_1]: missing two"),
                    b_sse("h1", "printf 'corrupt\\n' > out.txt"),
                    err_sse,
                ];
                let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = ln.local_addr().unwrap();
                let q = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(resps)));
                let qc = q.clone();
                tokio::spawn(async move {
                    while let Ok((mut s, _)) = ln.accept().await {
                        let q = qc.clone();
                        tokio::spawn(async move {
                            let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
                            let end = loop {
                                let n = s.read(&mut tmp).await.unwrap_or(0);
                                if n == 0 { return; }
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
                            };
                            let hdr = String::from_utf8_lossy(&buf[..end]);
                            let cl = hdr.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                            }).unwrap_or(0usize);
                            while buf.len() < end + cl {
                                let n = s.read(&mut tmp).await.unwrap_or(0);
                                if n == 0 { break; }
                                buf.extend_from_slice(&tmp[..n]);
                            }
                            let b = q.lock().unwrap().pop_front().unwrap_or_default();
                            let r = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                            let _ = s.write_all(r.as_bytes()).await;
                        });
                    }
                });
                let root = tdir("json-rb");
                let (data, proj) = (root.join("data"), root.join("proj"));
                fs::create_dir_all(&data).unwrap();
                fs::create_dir_all(&proj).unwrap();
                let (core, rx) = Core::new(data.clone()).unwrap();
                {
                    let mut s = core.settings.lock().unwrap();
                    s.base_url = format!("http://{addr}/v1");
                    s.api_key = Some("k".into());
                    s.model = "m".into();
                    s.context_tokens = Some(131_072);
                }
                open_max_core::trust::trust_project(&data, &proj).unwrap();
                core.set_project_approval_mode(&proj, ApprovalMode::Auto).unwrap();
                let args = HeadlessArgs {
                    prompts: vec!["Write 'two' to out.txt".into()],
                    project: proj.clone(),
                    continue_session: false,
                    session: None,
                    json: true,
                    second_look: true,
                    check_options: CheckOptions::default(),
                    internal_checker: false,
                    quit: Arc::new(Notify::new()),
                };
                let code = run(core, rx, args).await;
                assert_eq!(code, 1);
                assert_eq!(read_s(&proj, "out.txt"), "one\n");
                let _ = fs::remove_dir_all(root);
            });
            return;
        }

        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(PROBE, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let dones: Vec<Value> = json_events(&stdout)
            .filter(|ev| ev["type"].as_str() == Some("done"))
            .collect();
        assert_eq!(
            dones.len(),
            1,
            "rollback must emit exactly one final Done event, got: {dones:?}"
        );
        assert_eq!(dones[0]["stop_reason"], "error");
    }
}
