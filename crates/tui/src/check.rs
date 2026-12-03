//! `--second-look`: OS-grounded clean-skip gate + prefix-forked `CMD_ID` critic.

use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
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
const CHECKER_BRAKE_FLOOR: usize = 4_096;
const HIGH_RISK_REPLY_CUTS: usize = 4;
const MAX_OBJECTIONS: usize = 5;
const MARKER: &str = "OPENMAX_CHECK";
const VENDOR: &str = ".git node_modules .venv venv __pycache__ target .pnpm-store .yarn .mypy_cache .pytest_cache .tox .gradle .next .nuxt";
const MUTATE: &str = "rm mv cp mkdir touch chmod chown ln tee patch";
const PASSIVE: &str =
    "ls pwd cat head tail echo printf wc stat file which whoami id date true cd tree find";
const PIPE_FEEDER: &str = "echo printf";
const LOOKUP_PROBE: &str = "grep egrep fgrep rg pgrep";

fn has_word(list: &str, w: &str) -> bool {
    list.split(' ').any(|x| x == w)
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

/// Copy via `io::copy` + `fchmod` (avoids macOS `copyfile`/`clonefile` imports).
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
        #[cfg(unix)]
        if let Ok(f) = File::open(path) {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o700));
        }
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
    while i < s.len() && !s.is_char_boundary(i) {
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

#[derive(Clone)]
struct ProcMark {
    tag: String,
    file: PathBuf,
}

impl ProcMark {
    fn new(tag: String, file: PathBuf) -> Self {
        Self { tag, file }
    }

    fn hold(&self) -> Option<File> {
        std::env::set_var(MARKER, &self.tag);
        if let Some(p) = self.file.parent() {
            let _ = ensure_private_dir(p);
        }
        #[cfg(unix)]
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.file)
            .ok()?;
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
            .ok()?;
        #[cfg(unix)]
        // SAFETY: clears FD_CLOEXEC on our own descriptor so children inherit it across exec/setsid.
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0);
        }
        Some(file)
    }

    fn release(held: Option<File>) {
        drop(held);
        std::env::remove_var(MARKER);
    }

    #[cfg(unix)]
    fn pids(&self) -> Vec<i32> {
        let env = format!("{MARKER}={}", self.tag);
        let me = std::process::id() as i32;
        let flag = open_max_core::execution::LIFELINE_FLAG;
        let suf = format!("/{me}.groups");
        let life = |s: &str| s.contains(flag) && s.contains(&suf);
        let raw: Vec<i32> = if cfg!(target_os = "linux") {
            let canonical = fs::canonicalize(&self.file).unwrap_or_else(|_| self.file.clone());
            let deleted = OsString::from(format!("{} (deleted)", canonical.display()));
            fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let p: i32 = e.file_name().to_str()?.parse().ok().filter(|&p| p != me)?;
                    let env_hit = fs::read(format!("/proc/{p}/environ"))
                        .is_ok_and(|b| b.split(|&c| c == 0).any(|v| v == env.as_bytes()));
                    let fd_hit = !env_hit
                        && fs::read_dir(format!("/proc/{p}/fd"))
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|fd| {
                                fs::read_link(fd.path()).is_ok_and(|t| {
                                    t == self.file || t == canonical || t.as_os_str() == deleted
                                })
                            });
                    if !(env_hit || fd_hit) {
                        return None;
                    }
                    let c = fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
                    (!life(&String::from_utf8_lossy(&c))).then_some(p)
                })
                .collect()
        } else {
            let lines = |prog: &str, args: &[&OsStr]| -> Vec<String> {
                Command::new(prog)
                    .args(args)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .map_or_else(
                        |_| Vec::new(),
                        |o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .map(str::to_string)
                            .collect()
                    })
            };
            let shown = lines(
                "ps",
                &[
                    "axeww".as_ref(),
                    "-o".as_ref(),
                    "pid=".as_ref(),
                    "-o".as_ref(),
                    "command=".as_ref(),
                ],
            )
            .into_iter()
            .filter_map(|l| {
                let mut ws = l.split_whitespace();
                let p: i32 = ws.next()?.parse().ok()?;
                (ws.any(|w| w == env) && !life(&l)).then_some(p)
            });
            let holding = lines("lsof", &["-t".as_ref(), "--".as_ref(), self.file.as_os_str()])
                .into_iter()
                .filter_map(|l| l.trim().parse::<i32>().ok());
            shown.chain(holding).filter(|&p| p != me).collect()
        };
        let mut pids = raw;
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
                    // SAFETY: signals a descendant carrying this check's env or inherited marker fd.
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
        {
            Vec::new()
        }
    }
}

// ── OS-grounded fast clean-skip gate (quote/heredoc-aware, zero language ASTs)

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
    fn can_skip(&self) -> bool {
        self.workspace_mutated
            && self.verified_after_last_edit
            && self.substantive_verify_after_last_edit
            && self.clean_stop
            && !self.unresolved_failure
            && !self.compaction_reset
            && self.reply_cuts < HIGH_RISK_REPLY_CUTS
    }

    fn high_risk_bypass_reason(&self) -> Option<&'static str> {
        if !(self.workspace_mutated
            && self.verified_after_last_edit
            && self.clean_stop
            && !self.unresolved_failure)
        {
            return None;
        }
        if self.compaction_reset {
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
struct BashEffect {
    mutated: bool,
    verified_after_last_mutation: bool,
    substantive_verification: bool,
}

struct HeredocSpec {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
}

fn has_shell_expansion(p: &str) -> bool {
    p.bytes().any(|b| {
        matches!(
            b,
            b'\0'
                | b'$'
                | b'{'
                | b'}'
                | b'`'
                | b'~'
                | b'\\'
                | b'('
                | b')'
                | b'!'
                | b'*'
                | b'?'
                | b'['
                | b']'
        )
    })
}

fn is_safe_temp_path(p: &str) -> bool {
    let Some(rest) = p
        .strip_prefix("/tmp/")
        .or_else(|| p.strip_prefix("/var/tmp/"))
    else {
        return false;
    };
    if rest.trim_matches('/').is_empty() || has_shell_expansion(p) {
        return false;
    }
    let mut has_real_component = false;
    for comp in rest.split('/') {
        if comp == ".." {
            return false;
        }
        if !comp.is_empty() && comp != "." {
            has_real_component = true;
        }
    }
    has_real_component
}

fn is_safe_temp_root(p: &str) -> bool {
    matches!(p, "/tmp" | "/tmp/" | "/var/tmp" | "/var/tmp/")
}

fn is_safe_relative_subpath(p: &str) -> bool {
    if p.is_empty() || p.starts_with('/') || has_shell_expansion(p) {
        return false;
    }
    let mut has_real_component = false;
    for comp in p.split('/') {
        if comp == ".." {
            return false;
        }
        if !comp.is_empty() && comp != "." {
            has_real_component = true;
        }
    }
    has_real_component
}

fn is_safe_temp_target(p: &str, in_temp_dir: bool) -> bool {
    is_safe_temp_path(p) || (in_temp_dir && is_safe_relative_subpath(p))
}

fn is_temp_path_ref(p: &str, in_temp_dir: bool) -> bool {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "/tmp"
        || trimmed.starts_with("/tmp/")
        || trimmed == "/var/tmp"
        || trimmed.starts_with("/var/tmp/")
    {
        return true;
    }
    in_temp_dir && !trimmed.starts_with('/') && !trimmed.split('/').any(|c| c == "..")
}

fn is_safe_cache_path(p: &str) -> bool {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() || has_shell_expansion(trimmed) {
        return false;
    }
    let mut saw_cache_dir = false;
    for comp in trimmed.split('/') {
        if comp == ".." {
            return false;
        }
        if matches!(comp, "__pycache__" | ".pytest_cache" | ".mypy_cache") {
            saw_cache_dir = true;
        }
    }
    saw_cache_dir
}

fn emit_quoted_literal(out: &mut String, inner: &str, at_word_start: bool) {
    if !inner.is_empty()
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'+'))
    {
        out.push_str(inner);
    } else if at_word_start && is_safe_temp_path(inner) {
        out.push_str("/tmp/_");
    } else {
        out.push_str("$q");
    }
}

fn has_unescaped_cmd_subst(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if b[i] == b'`' || (b[i] == b'$' && b.get(i + 1) == Some(&b'(')) {
            return true;
        }
        i += 1;
    }
    false
}

/// Strip quoted interiors (`'...'`, `"..."`, `$'...'`), comments, line continuations,
/// and heredoc bodies (`<<['"]?WORD['"]?\n...\nWORD`) so shell-operator checks only
/// inspect real top-level shell syntax. Returns `None` on unterminated quotes/heredocs.
fn strip_shell_literals(cmd: &str) -> Option<String> {
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len());
    let mut pending_heredocs: Vec<HeredocSpec> = Vec::new();
    let mut i = 0;
    let mut at_word_start = true;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                i += 1;
                if !pending_heredocs.is_empty() {
                    for hd in pending_heredocs.drain(..) {
                        let mut found = false;
                        while i < bytes.len() {
                            let line_end = bytes[i..]
                                .iter()
                                .position(|&b| b == b'\n')
                                .map_or(bytes.len(), |p| i + p);
                            let raw_line = &cmd[i..line_end];
                            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                            let candidate = if hd.strip_tabs {
                                line.trim_start_matches('\t')
                            } else {
                                line
                            };
                            i = if line_end < bytes.len() {
                                line_end + 1
                            } else {
                                bytes.len()
                            };
                            if candidate == hd.delim {
                                found = true;
                                break;
                            }
                            if !hd.quoted && has_unescaped_cmd_subst(line) {
                                out.push_str(" $(subst)");
                            }
                        }
                        if !found {
                            return None;
                        }
                    }
                    if i < bytes.len() {
                        out.push('\n');
                    }
                } else {
                    out.push('\n');
                }
                at_word_start = true;
            }
            b'#' if at_word_start => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\\' if i + 1 < bytes.len() => {
                let next = bytes[i + 1];
                if next == b'\n' {
                    i += 2;
                } else if next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                    i += 3;
                } else if next.is_ascii_alphanumeric()
                    || matches!(next, b'.' | b'_' | b'/' | b'-' | b'+')
                {
                    out.push(next as char);
                    i += 2;
                    at_word_start = false;
                } else {
                    let ch = cmd[i + 1..].chars().next()?;
                    out.push('_');
                    i += 1 + ch.len_utf8();
                    at_word_start = false;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i += 2;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let ch = cmd[i + 1..].chars().next()?;
                        i += 1 + ch.len_utf8();
                    } else if bytes[i] == b'\'' {
                        closed = true;
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return None;
                }
                out.push_str("$q");
                at_word_start = false;
            }
            b'\'' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                emit_quoted_literal(&mut out, &cmd[start..i], at_word_start);
                i += 1;
                at_word_start = false;
            }
            b'"' => {
                i += 1;
                let mut unescaped = String::new();
                let mut has_subst = false;
                let mut has_param_exp = false;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' if i + 1 < bytes.len() => {
                            let next = bytes[i + 1];
                            if next == b'\n' {
                                i += 2;
                            } else if next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                                i += 3;
                            } else if matches!(next, b'$' | b'`' | b'"' | b'\\') {
                                unescaped.push(next as char);
                                i += 2;
                            } else {
                                unescaped.push('\\');
                                i += 1;
                            }
                        }
                        b'`' => {
                            has_subst = true;
                            i += 1;
                        }
                        b'$' if bytes.get(i + 1) == Some(&b'(') => {
                            has_subst = true;
                            i += 2;
                        }
                        b'$' => {
                            has_param_exp = true;
                            i += 1;
                        }
                        b'"' => {
                            closed = true;
                            i += 1;
                            break;
                        }
                        _ => {
                            let ch = cmd[i..].chars().next()?;
                            unescaped.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                if !closed {
                    return None;
                }
                if has_subst {
                    out.push_str("$(subst)");
                } else if has_param_exp {
                    out.push_str("$var");
                } else {
                    emit_quoted_literal(&mut out, &unescaped, at_word_start);
                }
                at_word_start = false;
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                if bytes.get(i + 2) == Some(&b'<') {
                    out.push_str("<<<");
                    i += 3;
                    at_word_start = false;
                } else {
                    i += 2;
                    let strip_tabs = bytes.get(i) == Some(&b'-');
                    if strip_tabs {
                        i += 1;
                    }
                    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                    let mut delim = String::new();
                    let mut quoted = false;
                    while i < bytes.len()
                        && !matches!(
                            bytes[i],
                            b' ' | b'\t'
                                | b'\n'
                                | b'\r'
                                | b';'
                                | b'&'
                                | b'|'
                                | b'('
                                | b')'
                                | b'<'
                                | b'>'
                        )
                    {
                        match bytes[i] {
                            b'\'' => {
                                quoted = true;
                                i += 1;
                                let start = i;
                                while i < bytes.len() && bytes[i] != b'\'' {
                                    i += 1;
                                }
                                if i >= bytes.len() {
                                    return None;
                                }
                                delim.push_str(&cmd[start..i]);
                                i += 1;
                            }
                            b'"' => {
                                quoted = true;
                                i += 1;
                                let mut closed = false;
                                while i < bytes.len() {
                                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                                        let ch = cmd[i + 1..].chars().next()?;
                                        delim.push(ch);
                                        i += 1 + ch.len_utf8();
                                    } else if bytes[i] == b'"' {
                                        closed = true;
                                        i += 1;
                                        break;
                                    } else {
                                        let ch = cmd[i..].chars().next()?;
                                        delim.push(ch);
                                        i += ch.len_utf8();
                                    }
                                }
                                if !closed {
                                    return None;
                                }
                            }
                            b'\\' if i + 1 < bytes.len() && bytes[i + 1] != b'\n' => {
                                quoted = true;
                                let ch = cmd[i + 1..].chars().next()?;
                                delim.push(ch);
                                i += 1 + ch.len_utf8();
                            }
                            _ => {
                                let ch = cmd[i..].chars().next()?;
                                delim.push(ch);
                                i += ch.len_utf8();
                            }
                        }
                    }
                    if delim.is_empty() {
                        return None;
                    }
                    pending_heredocs.push(HeredocSpec {
                        delim,
                        strip_tabs,
                        quoted,
                    });
                    out.push(' ');
                    at_word_start = false;
                }
            }
            b => {
                let ch = cmd[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
                at_word_start = matches!(
                    b,
                    b' ' | b'\t' | b'\r' | b';' | b'&' | b'|' | b'(' | b')'
                );
            }
        }
    }

    if !pending_heredocs.is_empty() {
        return None;
    }
    Some(out)
}

fn split_shell_stages(stripped: &str) -> Vec<&str> {
    let bytes = stripped.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let is_sep = matches!(b, b'\n' | b';' | b'(' | b')')
            || (b == b'&'
                && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'>' | b'<'))
                && bytes.get(i + 1) != Some(&b'>'))
            || (b == b'|' && bytes.get(i.wrapping_sub(1)) != Some(&b'>'));
        if is_sep {
            let s = stripped[start..i].trim();
            if !s.is_empty() {
                stages.push(s);
            }
            start = i + 1;
        }
    }
    let tail = stripped[start..].trim();
    if !tail.is_empty() {
        stages.push(tail);
    }
    stages
}

fn split_pipe_stages(seg: &str) -> Vec<&str> {
    let bytes = seg.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'|'
            && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'>' | b'|'))
            && bytes.get(i + 1) != Some(&b'|')
        {
            stages.push(seg[start..i].trim());
            start = i + 1;
        }
    }
    stages.push(seg[start..].trim());
    stages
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
    let bytes = stripped.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let sep = match bytes[i] {
            b'\n' => Some((ShellSep::Newline, 1)),
            b';' => Some((ShellSep::Semi, 1)),
            b'(' => Some((ShellSep::LParen, 1)),
            b')' => Some((ShellSep::RParen, 1)),
            b'&' if bytes.get(i + 1) == Some(&b'&') => Some((ShellSep::And, 2)),
            b'&' if !matches!(bytes.get(i.wrapping_sub(1)), Some(b'>' | b'<'))
                && bytes.get(i + 1) != Some(&b'>') =>
            {
                Some((ShellSep::Bg, 1))
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => Some((ShellSep::Or, 2)),
            b'|' if bytes.get(i.wrapping_sub(1)) != Some(&b'>') => Some((ShellSep::Pipe, 1)),
            _ => None,
        };
        if let Some((kind, width)) = sep {
            out.push((stripped[start..i].trim(), Some(kind)));
            i += width;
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

fn has_workspace_redirect_in_cwd(stage: &str, in_temp_dir: bool) -> bool {
    let bytes = stage.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            let after = &stage[i + 1..];
            if let Some(after_amp) = after.strip_prefix('&') {
                let target = after_amp
                    .trim_start()
                    .split(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '>'))
                    .next()
                    .unwrap_or("");
                let is_fd_dup = target == "-"
                    || (!target.is_empty()
                        && (target.bytes().all(|b| b.is_ascii_digit())
                            || target.strip_suffix('-').is_some_and(|d| {
                                !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
                            })));
                if !is_fd_dup && target != "/dev/null" && !is_safe_temp_target(target, in_temp_dir)
                {
                    return true;
                }
                i += 2;
                continue;
            } else {
                let (skip, rest) = if let Some(r) = after.strip_prefix('>') {
                    (2, r)
                } else if let Some(r) = after.strip_prefix('|') {
                    (2, r)
                } else {
                    (1, after)
                };
                let target = rest
                    .trim_start()
                    .split(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '>'))
                    .next()
                    .unwrap_or("");
                if target != "/dev/null" && !is_safe_temp_target(target, in_temp_dir) {
                    return true;
                }
                i += skip;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn strip_redir_op(s: &str) -> Option<&str> {
    for op in [
        "&>>", "&>", "<<<", "<<-", "<<", ">>", ">|", "<>", ">&", "<&", ">", "<",
    ] {
        if let Some(rest) = s.strip_prefix(op) {
            return Some(rest);
        }
    }
    None
}

fn stage_command_tokens(stage: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for tok in stage.split_whitespace() {
        if skip_next {
            skip_next = false;
            continue;
        }
        let after_fd = tok.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(rest) = strip_redir_op(after_fd) {
            let amp_redir_with_fd = after_fd.len() != tok.len() && after_fd.starts_with('&');
            if !amp_redir_with_fd {
                if rest.is_empty() {
                    skip_next = true;
                }
                continue;
            }
        }
        if let Some(pos) = tok.find(['>', '<']) {
            let prefix = tok[..pos].trim_end_matches('&');
            if !prefix.is_empty() {
                out.push(prefix);
            }
            if strip_redir_op(&tok[pos..]).is_some_and(str::is_empty) {
                skip_next = true;
            }
            continue;
        }
        out.push(tok);
    }
    out
}

fn command_slice<'a>(tokens: &'a [&'a str]) -> &'a [&'a str] {
    let skip = tokens
        .iter()
        .take_while(|w| {
            matches!(**w, "!" | "env" | "command" | "sudo")
                || w.split_once('=').is_some_and(|(k, _)| {
                    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
        })
        .count();
    &tokens[skip..]
}

fn stage_cmd_and_args<'a>(tokens: &'a [&'a str]) -> (&'a str, &'a [&'a str]) {
    let slice = command_slice(tokens);
    let Some((first, rest)) = slice.split_first() else {
        return ("", &[]);
    };
    let base = first.rsplit('/').next().unwrap_or("");
    (base, rest)
}

fn git_subcommand<'a>(args: &'a [&'a str]) -> &'a str {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if matches!(
            a,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
        ) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return a;
    }
    ""
}

fn sed_is_in_place(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let w = args[i];
        if w == "--" {
            break;
        }
        if matches!(w, "-e" | "-f") {
            i += 2;
            continue;
        }
        if w == "--in-place" || w.starts_with("--in-place=") || w == "-i" || w.starts_with("-i") {
            return true;
        }
        if w.strip_prefix('-')
            .is_some_and(|short| !short.starts_with('-') && short.contains('i'))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn positional_args<'a>(args: &'a [&'a str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut end_opts = false;
    for &a in args {
        if !end_opts && a == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && a.starts_with('-') {
            continue;
        }
        out.push(a);
    }
    out
}

fn find_exec_mutates(args: &[&str]) -> bool {
    args.windows(2).any(|w| {
        matches!(w[0], "-exec" | "-execdir" | "-ok" | "-okdir")
            && has_word(MUTATE, w[1].rsplit('/').next().unwrap_or(""))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CdTarget {
    SafeTempRoot,
    SafeTempSubdir,
    RelativeInTemp,
    Other,
}

fn classify_cd_stage(stage: &str) -> Option<CdTarget> {
    let tokens = stage_command_tokens(stage);
    let (&first, args) = tokens.split_first()?;
    if !matches!(first, "cd" | "pushd") {
        let (sliced, _) = stage_cmd_and_args(&tokens);
        return (first == "popd" || matches!(sliced, "cd" | "pushd" | "popd"))
            .then_some(CdTarget::Other);
    }
    let mut target: Option<&str> = None;
    let mut end_opts = false;
    for &a in args {
        if !end_opts && a == "--" {
            end_opts = true;
            continue;
        }
        if first == "pushd" && a.starts_with('+') {
            return Some(CdTarget::Other);
        }
        if !end_opts && a == "-" {
            return Some(CdTarget::Other);
        }
        if !end_opts && a.starts_with('-') {
            if first == "pushd"
                || !a[1..]
                    .bytes()
                    .all(|b| matches!(b, b'L' | b'P' | b'e' | b'@'))
            {
                return Some(CdTarget::Other);
            }
            continue;
        }
        if target.is_some() {
            return Some(CdTarget::Other);
        }
        target = Some(a);
    }
    let Some(dir) = target else {
        return Some(CdTarget::Other);
    };
    if is_safe_temp_root(dir) {
        Some(CdTarget::SafeTempRoot)
    } else if is_safe_temp_path(dir) {
        Some(CdTarget::SafeTempSubdir)
    } else if is_safe_relative_subpath(dir) {
        Some(CdTarget::RelativeInTemp)
    } else {
        Some(CdTarget::Other)
    }
}

fn apply_cd_target(
    target: CdTarget,
    in_temp_dir: &mut bool,
    temp_unconditional: &mut bool,
    guarded: bool,
    unconditional_ok: bool,
) {
    match target {
        CdTarget::SafeTempRoot => {
            *in_temp_dir = true;
            *temp_unconditional = unconditional_ok;
        }
        CdTarget::SafeTempSubdir => {
            *in_temp_dir = guarded;
            *temp_unconditional = guarded && unconditional_ok;
        }
        CdTarget::RelativeInTemp => {
            let next = *in_temp_dir && guarded;
            *in_temp_dir = next;
            *temp_unconditional = next && *temp_unconditional && unconditional_ok;
        }
        CdTarget::Other => {
            *in_temp_dir = false;
            *temp_unconditional = false;
        }
    }
}

fn is_stage_mutating_in_cwd(stage: &str, in_temp_dir: bool) -> bool {
    if has_workspace_redirect_in_cwd(stage, in_temp_dir) {
        return true;
    }
    let tokens = stage_command_tokens(stage);
    let (base, args) = stage_cmd_and_args(&tokens);
    match base {
        "rm" => {
            let targets = positional_args(args);
            targets.is_empty()
                || !targets
                    .iter()
                    .all(|p| is_safe_temp_target(p, in_temp_dir) || is_safe_cache_path(p))
        }
        "mkdir" | "touch" => {
            if args.iter().any(|a| matches!(*a, "-m" | "-t" | "-d" | "-r")) {
                return true;
            }
            let targets = positional_args(args);
            targets.is_empty() || !targets.iter().all(|p| is_safe_temp_target(p, in_temp_dir))
        }
        "tee" => {
            let targets = positional_args(args);
            !targets
                .iter()
                .all(|p| *p == "/dev/null" || is_safe_temp_target(p, in_temp_dir))
        }
        b if has_word(MUTATE, b) => true,
        "sed" => sed_is_in_place(args),
        "git" => has_word(
            "apply checkout reset clean mv rm restore add commit",
            git_subcommand(args),
        ),
        "find" => args.contains(&"-delete") || find_exec_mutates(args),
        _ => false,
    }
}

fn has_workspace_mutation_with_cwd(stripped: &str) -> bool {
    let mut in_temp_dir = false;
    let mut temp_unconditional = false;
    let mut errexit = false;
    let mut dummy_pipefail = false;
    let mut cdpath_set = false;
    let mut control_depth: usize = 0;
    let mut subshell_stack: Vec<(bool, bool, bool, usize)> = Vec::new();
    let mut prev_sep: Option<ShellSep> = None;

    for (stage, sep_after) in split_shell_ops(stripped) {
        if !stage.is_empty() {
            let tokens = stage_command_tokens(stage);
            let mut saw_control = false;
            let mut kw_idx = 0;
            while kw_idx < tokens.len() {
                match tokens[kw_idx] {
                    "!" => kw_idx += 1,
                    "if" | "for" | "while" | "until" | "case" | "select" | "{" => {
                        control_depth += 1;
                        saw_control = true;
                        kw_idx += 1;
                    }
                    "fi" | "done" | "esac" | "}" => {
                        control_depth = control_depth.saturating_sub(1);
                        saw_control = true;
                        kw_idx += 1;
                    }
                    "then" | "else" | "elif" | "do" | "function" => {
                        saw_control = true;
                        kw_idx += 1;
                    }
                    _ => break,
                }
            }
            let (base, args) = stage_cmd_and_args(&tokens[kw_idx..]);
            let opaque_builtin = matches!(base, "builtin" | "eval" | "source" | ".");
            if saw_control || opaque_builtin {
                in_temp_dir = false;
                temp_unconditional = false;
                if opaque_builtin {
                    errexit = false;
                }
            }
            if tokens.iter().any(|t| t.starts_with("CDPATH=")) {
                cdpath_set = true;
            }
            if is_stage_mutating_in_cwd(stage, in_temp_dir) {
                return true;
            }
            let in_pipe = matches!(prev_sep, Some(ShellSep::Pipe))
                || matches!(sep_after, Some(ShellSep::Pipe));
            let prev_cond = matches!(prev_sep, Some(ShellSep::And | ShellSep::Or));
            let sep_cond = matches!(sep_after, Some(ShellSep::And | ShellSep::Or));
            let unconditional_stage = control_depth == 0 && !saw_control && !prev_cond;
            if base == "set" {
                let mut next_errexit = errexit;
                apply_set_options(args, &mut next_errexit, &mut dummy_pipefail);
                if !next_errexit {
                    errexit = false;
                } else if !in_pipe && unconditional_stage && tokens.first() == Some(&"set") {
                    errexit = true;
                }
            } else if !in_pipe && !matches!(prev_sep, Some(ShellSep::Or)) {
                if let Some(mut cd_target) = classify_cd_stage(stage) {
                    if cdpath_set && cd_target == CdTarget::RelativeInTemp {
                        cd_target = CdTarget::Other;
                    }
                    if control_depth > 0 || saw_control {
                        in_temp_dir = false;
                        temp_unconditional = false;
                    } else {
                        let guarded = matches!(sep_after, Some(ShellSep::And))
                            || (errexit
                                && unconditional_stage
                                && matches!(sep_after, Some(ShellSep::Semi | ShellSep::Newline)));
                        let unconditional_ok = unconditional_stage
                            && !sep_cond
                            && (errexit || matches!(cd_target, CdTarget::SafeTempRoot));
                        apply_cd_target(
                            cd_target,
                            &mut in_temp_dir,
                            &mut temp_unconditional,
                            guarded,
                            unconditional_ok,
                        );
                    }
                }
            }
        }
        match sep_after {
            Some(ShellSep::And | ShellSep::Pipe) | None => {}
            Some(ShellSep::Semi | ShellSep::Newline) => {
                if !temp_unconditional {
                    in_temp_dir = false;
                }
            }
            Some(ShellSep::LParen) => {
                subshell_stack.push((in_temp_dir, temp_unconditional, errexit, control_depth));
            }
            Some(ShellSep::RParen) => {
                if subshell_stack.last().is_some_and(|s| s.3 == control_depth) {
                    let (t, u, e, _) = subshell_stack.pop().unwrap();
                    (in_temp_dir, temp_unconditional, errexit) = (t, u, e);
                } else {
                    in_temp_dir = false;
                    temp_unconditional = false;
                }
            }
            Some(ShellSep::Or | ShellSep::Bg) => {
                in_temp_dir = false;
                temp_unconditional = false;
            }
        }
        prev_sep = sep_after;
    }
    false
}

fn skip_leading_opts<'a>(args: &'a [&'a str], takes_arg: &[&str]) -> &'a [&'a str] {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "--" {
            return &args[i + 1..];
        }
        if takes_arg.contains(&a) {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    &args[i.min(args.len())..]
}

fn unwrap_exec_wrappers<'a>(mut slice: &'a [&'a str]) -> &'a [&'a str] {
    loop {
        slice = command_slice(slice);
        let Some((&first, rest)) = slice.split_first() else {
            return slice;
        };
        match first.rsplit('/').next().unwrap_or("") {
            "nohup" => slice = rest,
            "time" => slice = skip_leading_opts(rest, &["-f", "--format", "-o", "--output"]),
            "nice" => slice = skip_leading_opts(rest, &["-n", "--adjustment"]),
            "stdbuf" => slice = skip_leading_opts(rest, &["-i", "-o", "-e"]),
            "timeout" | "gtimeout" => {
                let after = skip_leading_opts(rest, &["-k", "--kill-after", "-s", "--signal"]);
                slice = after.get(1..).unwrap_or(&[]);
            }
            "uv" | "poetry" | "pipenv" | "conda" => {
                let Some(run_pos) = rest.iter().position(|&a| a == "run") else {
                    return slice;
                };
                let next = skip_leading_opts(
                    &rest[run_pos + 1..],
                    &[
                        "-n",
                        "--name",
                        "-p",
                        "--prefix",
                        "--python",
                        "--with",
                        "--directory",
                        "-C",
                        "--project",
                    ],
                );
                if next.is_empty() {
                    return slice;
                }
                slice = next;
            }
            _ => return slice,
        }
    }
}

fn is_temp_only_pytest_args(args: &[&str], in_temp_dir: bool) -> bool {
    let mut targets = Vec::new();
    let mut i = 0;
    let mut end_opts = false;
    while i < args.len() {
        let a = args[i];
        if !end_opts && a == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if !end_opts
            && matches!(
                a,
                "-k" | "-m"
                    | "-o"
                    | "-c"
                    | "-n"
                    | "-p"
                    | "-W"
                    | "-r"
                    | "--rootdir"
                    | "--confcutdir"
                    | "--maxfail"
                    | "--tb"
                    | "--junitxml"
                    | "--cov"
                    | "--ignore"
                    | "--ignore-glob"
                    | "--deselect"
                    | "--basetemp"
            )
        {
            i += 2;
            continue;
        }
        if !end_opts && a.starts_with('-') {
            i += 1;
            continue;
        }
        targets.push(a);
        i += 1;
    }
    if targets.is_empty() {
        in_temp_dir
    } else {
        targets
            .iter()
            .all(|t| is_temp_path_ref(t.split("::").next().unwrap_or(t), in_temp_dir))
    }
}

/// True when a verifying bash stage solely invokes a `/tmp/...` (or `/var/tmp/...`,
/// or relative script while `cd`'d into `/tmp/...`) scratch script/test rather than
/// a repo test runner or a workspace deliverable.
fn is_tmp_scratch_script_stage(stage: &str, in_temp_dir: bool) -> bool {
    let tokens = stage_command_tokens(stage);
    let slice = unwrap_exec_wrappers(&tokens);
    let Some((&first, args)) = slice.split_first() else {
        return false;
    };
    if first.contains('/') && is_temp_path_ref(first, in_temp_dir) {
        return true;
    }
    let base = first.rsplit('/').next().unwrap_or("");
    if base == "python"
        || base == "pypy"
        || base == "pypy3"
        || base
            .strip_prefix("python")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    {
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "--" {
                return args
                    .get(i + 1)
                    .is_some_and(|&s| s != "-" && is_temp_path_ref(s, in_temp_dir));
            }
            if a == "-c" || a.starts_with("-c") {
                return false;
            }
            if a == "-m" {
                let Some(&module) = args.get(i + 1) else {
                    return false;
                };
                let mod_args = &args[i + 2..];
                if matches!(module, "pytest" | "unittest") {
                    return is_temp_only_pytest_args(mod_args, in_temp_dir);
                }
                let pos = positional_args(mod_args);
                return !pos.is_empty() && pos.iter().all(|p| is_temp_path_ref(p, in_temp_dir));
            }
            if matches!(a, "-W" | "-X" | "--check-hash-based-pycs") {
                i += 2;
                continue;
            }
            if a == "-" {
                return false;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            return is_temp_path_ref(a, in_temp_dir);
        }
        return false;
    }
    if matches!(base, "pytest" | "py.test") {
        return is_temp_only_pytest_args(args, in_temp_dir);
    }
    if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh") {
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "--" {
                return args
                    .get(i + 1)
                    .is_some_and(|&s| is_temp_path_ref(s, in_temp_dir));
            }
            if a == "-c"
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c'))
            {
                return false;
            }
            if matches!(a, "-o" | "+o") {
                i += 2;
                continue;
            }
            if a.starts_with('-') || a.starts_with('+') {
                i += 1;
                continue;
            }
            return is_temp_path_ref(a, in_temp_dir);
        }
        return false;
    }
    if matches!(
        base,
        "node" | "ruby" | "perl" | "php" | "lua" | "Rscript" | "julia" | "tsx" | "ts-node"
    ) {
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "--" {
                return args
                    .get(i + 1)
                    .is_some_and(|&s| is_temp_path_ref(s, in_temp_dir));
            }
            if matches!(a, "-e" | "-E" | "-p" | "--eval" | "--print") {
                return false;
            }
            if matches!(
                a,
                "-r" | "--require" | "--import" | "--loader" | "-I" | "--conditions"
            ) {
                i += 2;
                continue;
            }
            if a.starts_with('-') {
                i += 1;
                continue;
            }
            return is_temp_path_ref(a, in_temp_dir);
        }
        return false;
    }
    if matches!(base, "deno" | "bun") {
        if let Some((&sub, sub_args)) = args.split_first() {
            if sub == "run" {
                let pos = positional_args(sub_args);
                return pos
                    .first()
                    .is_some_and(|&s| is_temp_path_ref(s, in_temp_dir));
            }
            if sub == "test" {
                let pos = positional_args(sub_args);
                return if pos.is_empty() {
                    in_temp_dir
                } else {
                    pos.iter().all(|p| is_temp_path_ref(p, in_temp_dir))
                };
            }
            if !sub.starts_with('-') && is_temp_path_ref(sub, in_temp_dir) {
                return true;
            }
        }
        return false;
    }
    false
}

fn is_passive_stage(tokens: &[&str]) -> bool {
    let (b, args) = stage_cmd_and_args(tokens);
    if b.is_empty() {
        return true;
    }
    if b == "git" {
        return has_word("status diff log show branch rev-parse", git_subcommand(args));
    }
    if b == "find" {
        return !args
            .iter()
            .any(|w| matches!(*w, "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete"));
    }
    if b == "sed" {
        return args
            .iter()
            .any(|w| matches!(*w, "-n" | "--quiet" | "--silent"));
    }
    has_word(PASSIVE, b)
}

fn is_non_verifying_stage(tokens: &[&str]) -> bool {
    let (b, _) = stage_cmd_and_args(tokens);
    is_passive_stage(tokens)
        || matches!(
            b,
            "rm" | "mkdir"
                | "touch"
                | "tee"
                | "set"
                | "export"
                | "unset"
                | "ulimit"
                | "umask"
                | "shopt"
                | "alias"
                | "unalias"
                | ":"
        )
}

fn is_control_keyword(seg: &str) -> bool {
    matches!(
        seg.split_whitespace().next().unwrap_or(""),
        "if" | "elif"
            | "else"
            | "fi"
            | "while"
            | "until"
            | "then"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "for"
            | "select"
            | "function"
            | "{"
            | "}"
    )
}

fn is_set_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.starts_with('!') {
        return false;
    }
    let stages = split_pipe_stages(seg);
    if stages.len() != 1 {
        return false;
    }
    let tokens = stage_command_tokens(stages[0]);
    tokens.first().copied() == Some("set")
}

fn apply_set_options(args: &[&str], errexit: &mut bool, pipefail: &mut bool) {
    let mut i = 0;
    while i < args.len() {
        let t = args[i];
        if t == "--" || t == "-" {
            break;
        }
        let parsed = t
            .strip_prefix('-')
            .map(|f| (true, f))
            .or_else(|| t.strip_prefix('+').map(|f| (false, f)));
        if let Some((enable, flags)) = parsed {
            if let Some((before_o, after_o)) = flags.split_once('o') {
                if before_o.contains('e') {
                    *errexit = enable;
                }
                let opt = if !after_o.is_empty() {
                    Some(after_o)
                } else {
                    i += 1;
                    args.get(i).copied()
                };
                match opt {
                    Some("pipefail") => *pipefail = enable,
                    Some("errexit") => *errexit = enable,
                    _ => {}
                }
            } else if flags.contains('e') {
                *errexit = enable;
            }
        }
        i += 1;
    }
}

fn has_background_amp(stripped: &str) -> bool {
    let b = stripped.as_bytes();
    b.iter().enumerate().any(|(i, &c)| {
        c == b'&'
            && !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<'))
            && !matches!(b.get(i + 1), Some(b'&' | b'>'))
    })
}

fn analyze_bash_command(cmd: &str) -> BashEffect {
    let Some(stripped) = strip_shell_literals(cmd) else {
        return BashEffect {
            mutated: true,
            verified_after_last_mutation: false,
            substantive_verification: false,
        };
    };
    let mutated = has_workspace_mutation_with_cwd(&stripped)
        || stripped.contains("$(")
        || stripped.contains('`');

    // Reject unquoted fallbacks (`||`), subshells/substitutions, and backgrounding (`&`)
    // that can mask an earlier failing verification command's exit status.
    if stripped.contains("||")
        || stripped.contains("$(")
        || stripped.contains('`')
        || stripped.contains('(')
        || stripped.contains(')')
        || has_background_amp(&stripped)
    {
        return BashEffect {
            mutated,
            verified_after_last_mutation: false,
            substantive_verification: false,
        };
    }

    let lines: Vec<&str> = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return BashEffect {
            mutated,
            verified_after_last_mutation: false,
            substantive_verification: false,
        };
    }

    let mut errexit = false;
    let mut pipefail = false;
    let mut verified = false;
    let mut substantive = false;
    let mut in_temp_dir = false;
    let mut temp_unconditional = false;

    for (line_idx, line) in lines.iter().enumerate() {
        if !temp_unconditional {
            in_temp_dir = false;
        }
        let is_last_line = line_idx + 1 == lines.len();
        // Semicolons are rejected unless every `;`-terminated prefix is a pure, non-mutating
        // `set` builtin (e.g. `set -o pipefail; cat input.in | python3 solve.py`).
        let semi_parts: Vec<&str> = line.split(';').map(str::trim).collect();
        let Some((&tail, leading)) = semi_parts.split_last() else {
            return BashEffect {
                mutated,
                verified_after_last_mutation: false,
                substantive_verification: false,
            };
        };
        for &part in leading {
            if part.contains("&&")
                || !is_set_segment(part)
                || is_stage_mutating_in_cwd(part, in_temp_dir)
            {
                return BashEffect {
                    mutated,
                    verified_after_last_mutation: false,
                    substantive_verification: false,
                };
            }
            let tokens = stage_command_tokens(part);
            apply_set_options(stage_cmd_and_args(&tokens).1, &mut errexit, &mut pipefail);
        }
        let segs: Vec<&str> = tail.split("&&").map(str::trim).collect();
        let all_set = segs.iter().all(|s| is_set_segment(s));
        // Under bash `set -e`, `a && b` on a non-final line suppresses errexit when `a` fails,
        // and any non-final command without `set -e` can fail silently before later lines run.
        if !is_last_line && ((segs.len() > 1 && !all_set) || (!errexit && !all_set)) {
            return BashEffect {
                mutated,
                verified_after_last_mutation: false,
                substantive_verification: false,
            };
        }

        for (seg_idx, seg) in segs.iter().enumerate() {
            if seg.is_empty() || seg.starts_with('!') || is_control_keyword(seg) {
                return BashEffect {
                    mutated,
                    verified_after_last_mutation: false,
                    substantive_verification: false,
                };
            }
            let stages = split_pipe_stages(seg);
            if stages
                .iter()
                .any(|st| st.is_empty() || st.starts_with('!') || is_control_keyword(st))
            {
                return BashEffect {
                    mutated,
                    verified_after_last_mutation: false,
                    substantive_verification: false,
                };
            }
            let seg_mut = stages
                .iter()
                .any(|st| is_stage_mutating_in_cwd(st, in_temp_dir));
            if stages.len() == 1 {
                let tokens = stage_command_tokens(stages[0]);
                let (base, args) = stage_cmd_and_args(&tokens);
                if base == "set" {
                    if seg_mut {
                        verified = false;
                        substantive = false;
                    }
                    apply_set_options(args, &mut errexit, &mut pipefail);
                    continue;
                }
                if seg_mut {
                    verified = false;
                    substantive = false;
                } else if !is_non_verifying_stage(&tokens) {
                    verified = true;
                    if !is_tmp_scratch_script_stage(stages[0], in_temp_dir) {
                        substantive = true;
                    }
                }
                if let Some(cd_target) = classify_cd_stage(stages[0]) {
                    let has_more_and = seg_idx + 1 < segs.len();
                    let guarded = has_more_and || errexit;
                    let unconditional_ok = errexit && !has_more_and && seg_idx == 0;
                    apply_cd_target(
                        cd_target,
                        &mut in_temp_dir,
                        &mut temp_unconditional,
                        guarded,
                        unconditional_ok,
                    );
                }
            } else if pipefail {
                if seg_mut {
                    verified = false;
                    substantive = false;
                } else {
                    let mut saw_ver = false;
                    let mut saw_sub = false;
                    for st in &stages {
                        if !is_non_verifying_stage(&stage_command_tokens(st)) {
                            saw_ver = true;
                            if !is_tmp_scratch_script_stage(st, in_temp_dir) {
                                saw_sub = true;
                            }
                        }
                    }
                    if saw_ver {
                        verified = true;
                        substantive |= saw_sub;
                    }
                }
            } else {
                if seg_mut {
                    return BashEffect {
                        mutated,
                        verified_after_last_mutation: false,
                        substantive_verification: false,
                    };
                }
                let Some((last, upstream)) = stages.split_last() else {
                    return BashEffect {
                        mutated,
                        verified_after_last_mutation: false,
                        substantive_verification: false,
                    };
                };
                let feeders_ok = upstream.iter().all(|st| {
                    if st.contains('<') {
                        return false;
                    }
                    let t = stage_command_tokens(st);
                    has_word(PIPE_FEEDER, stage_cmd_and_args(&t).0)
                });
                let last_active = !is_non_verifying_stage(&stage_command_tokens(last));
                if feeders_ok && last_active {
                    verified = true;
                    if !is_tmp_scratch_script_stage(last, in_temp_dir) {
                        substantive = true;
                    }
                } else {
                    return BashEffect {
                        mutated,
                        verified_after_last_mutation: false,
                        substantive_verification: false,
                    };
                }
            }
        }
    }

    BashEffect {
        mutated,
        verified_after_last_mutation: verified,
        substantive_verification: verified && substantive,
    }
}

#[cfg(test)]
fn is_mutating_bash(cmd: &str) -> bool {
    analyze_bash_command(cmd).mutated
}

#[cfg(test)]
fn is_unmasked_verification_bash(cmd: &str) -> bool {
    analyze_bash_command(cmd).verified_after_last_mutation
}

fn is_assertion_search_args(base: &str, args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let w = args[i];
        if w == "--" {
            break;
        }
        if base != "pgrep"
            && matches!(
                w,
                "-e" | "-f" | "-m" | "-A" | "-B" | "-C" | "--regexp" | "--file"
            )
        {
            i += 2;
            continue;
        }
        if matches!(
            w,
            "--quiet" | "--silent" | "--files-with-matches" | "--files-without-match"
        ) {
            return true;
        }
        if let Some(short) = w.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            let flags: &[char] = if base == "pgrep" {
                &['q']
            } else {
                &['q', 'l', 'L']
            };
            if short.contains(flags) {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn is_passive_lookup_bash(cmd: &str) -> bool {
    let Some(stripped) = strip_shell_literals(cmd) else {
        return false;
    };
    if stripped.contains("$(") || stripped.contains('`') || has_workspace_mutation_with_cwd(&stripped)
    {
        return false;
    }
    let stages = split_shell_stages(&stripped);
    if stages.is_empty() {
        return false;
    }
    let mut has_probe = false;
    for st in stages {
        let tokens = stage_command_tokens(st);
        let (base, args) = stage_cmd_and_args(&tokens);
        if has_word(LOOKUP_PROBE, base) {
            if is_assertion_search_args(base, args) {
                return false;
            }
            has_probe = true;
        } else if !is_passive_stage(&tokens) && base != "set" {
            return false;
        }
    }
    has_probe
}

fn has_compaction_milestone(m: &ChatMessage) -> bool {
    open_max_core::is_compaction_digest(m)
        || (m.harness_note
            && m.content
                .as_deref()
                .and_then(|c| c.get(..7))
                .is_some_and(|p| p.eq_ignore_ascii_case("[epoch ")))
}

fn evaluate_clean_skip(events_log: &str, workspace_changed: bool) -> CleanSkipAudit {
    let mut pending: HashMap<String, (String, Value)> = HashMap::new();
    let (mut mut_, mut ver, mut sub_ver, mut unres, mut err) = (false, false, false, false, false);
    let (mut compacted, mut reply_cuts) = (false, 0usize);
    let mut stop = None;
    for ev in events_log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let cid = ev["call_id"].as_str().unwrap_or("");
        match ev["type"].as_str() {
            Some("compacted") if ev["compacted_messages"].as_u64().unwrap_or(1) > 0 => {
                compacted = true;
            }
            Some("harness_note") => {
                let txt = ev["text"].as_str().unwrap_or("");
                if txt.starts_with("[reply cut:") {
                    reply_cuts += 1;
                } else if txt
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case("[epoch "))
                {
                    compacted = true;
                }
            }
            Some("tool_start") => {
                let nm = ev["name"].as_str().unwrap_or("").into();
                pending.insert(cid.into(), (nm, ev["args"].clone()));
            }
            Some("tool_end") => {
                let ok = ev["ok"].as_bool().unwrap_or(false);
                let out = ev["output"].as_str().unwrap_or("");
                if !ok && out.starts_with("Not run: your reply reached the output limit") {
                    reply_cuts += 1;
                }
                let Some((name, args)) = pending.remove(cid) else {
                    unres |= !ok;
                    continue;
                };
                match name.as_str() {
                    "edit_file" | "write_file" => {
                        (mut_, ver, sub_ver, unres) = (mut_ || ok, false, false, !ok);
                        let vc = tools::verify_command(&args);
                        if let (true, Some(c), Some((_, r))) =
                            (ok, vc, out.split_once("\n[verify "))
                        {
                            let h = r.lines().next().unwrap_or("");
                            if h == "exit 0]" {
                                let eff = analyze_bash_command(c);
                                if eff.verified_after_last_mutation {
                                    ver = true;
                                    sub_ver = eff.substantive_verification;
                                } else {
                                    unres = true;
                                }
                            } else if !h.starts_with("skipped:") {
                                unres = true;
                            }
                        }
                    }
                    "bash" => {
                        let cmds = if !args["commands"].is_null() {
                            tools::parse_bash_commands(&args).unwrap_or_default()
                        } else {
                            args["command"]
                                .as_str()
                                .map_or_else(Vec::new, |s| vec![s.into()])
                        };
                        if !ok {
                            let passive_probe_miss = ver
                                && parse_exit_code(false, out) == Some(1)
                                && !cmds.is_empty()
                                && cmds.iter().all(|c| is_passive_lookup_bash(c));
                            if !passive_probe_miss {
                                (ver, sub_ver, unres) = (false, false, true);
                            }
                        } else {
                            for c in &cmds {
                                let eff = analyze_bash_command(c);
                                if eff.mutated {
                                    mut_ = true;
                                    ver = eff.verified_after_last_mutation;
                                    sub_ver = eff.substantive_verification;
                                    unres = false;
                                } else if eff.verified_after_last_mutation {
                                    let had_edit = ver || mut_ || workspace_changed;
                                    ver = had_edit;
                                    sub_ver =
                                        sub_ver || (had_edit && eff.substantive_verification);
                                    unres = false;
                                }
                            }
                        }
                    }
                    "read_file" | "glob" | "grep" | "list_dir" => {}
                    _ => unres |= !ok,
                }
            }
            Some("error") if !ev["message"].as_str().unwrap_or("").starts_with("warning:") => {
                err = true;
            }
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

// ── Git-native O(changed_files) & bounded non-git snapshot / rollback ───────

fn run_git(root: &Path, args: &[&str], path: Option<&Path>) -> Option<Vec<u8>> {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c.envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")]);
    if let Some(p) = path {
        c.arg(p);
    }
    let o = c.output().ok()?;
    o.status.success().then_some(o.stdout)
}

fn is_git_root(root: &Path) -> bool {
    let Some(o) = run_git(root, &["rev-parse", "--show-toplevel"], None) else {
        return false;
    };
    fs::canonicalize(root).ok() == fs::canonicalize(String::from_utf8_lossy(&o).trim()).ok()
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
    let bad = p.as_os_str().is_empty()
        || p.is_absolute()
        || p.components().any(|c| matches!(c, Component::ParentDir));
    (!bad).then_some(p)
}

fn git_status_map(root: &Path) -> Option<BTreeMap<PathBuf, [u8; 2]>> {
    let raw = run_git(root, &["status", "--porcelain=v1", "-z", "-uall"], None)?;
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

type Stamp = (u64, u32, Option<SystemTime>);
fn file_hash(path: &Path) -> Option<u64> {
    let b = fs::read(path).ok()?;
    Some(b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ x as u64).wrapping_mul(0x100_0000_01b3)
    }))
}

enum StartState {
    Git(Option<String>, BTreeMap<PathBuf, ([u8; 2], Option<u64>)>),
    NonGit(BTreeMap<PathBuf, Stamp>),
}

fn scan_nongit(root: &Path, skip: &[PathBuf]) -> (BTreeMap<PathBuf, Stamp>, BTreeSet<PathBuf>) {
    let cskip: Vec<_> = skip
        .iter()
        .map(|s| fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let (mut files, mut dirs, mut stack) = (BTreeMap::new(), BTreeSet::new(), vec![PathBuf::new()]);
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(root.join(&dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name();
            let rel = if dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir.join(&name)
            };
            let abs = root.join(&rel);
            let Ok(m) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if m.is_dir() {
                let vend = name.to_str().is_some_and(|n| has_word(VENDOR, n));
                let canon = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
                if vend || skip.contains(&abs) || cskip.contains(&canon) {
                    continue;
                }
                dirs.insert(rel.clone());
                stack.push(rel);
            } else if files.len() < MAX_FILES {
                files.insert(rel, (m.len(), mode(&m), m.modified().ok()));
            }
        }
    }
    (files, dirs)
}

fn capture_start_state(root: &Path, skip: &[PathBuf]) -> StartState {
    if !is_git_root(root) {
        return StartState::NonGit(scan_nongit(root, skip).0);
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
            let after = scan_nongit(root, skip).0;
            for (r, st) in &after {
                if before.get(r) != Some(st) {
                    touched.insert(r.clone());
                }
            }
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
    rel.components().any(|c| {
        matches!(c, Component::Normal(s) if s.to_str().is_some_and(|n| has_word(VENDOR, n)))
    })
}

fn git_index_path(root: &Path) -> Option<PathBuf> {
    let raw = run_git(root, &["rev-parse", "--git-path", "index"], None)?;
    let rel = String::from_utf8_lossy(&raw).trim().to_string();
    if rel.is_empty() {
        return None;
    }
    let p = PathBuf::from(rel);
    Some(if p.is_absolute() { p } else { root.join(p) })
}

fn git_status_all_map(root: &Path) -> Option<BTreeMap<PathBuf, [u8; 2]>> {
    let raw = run_git(
        root,
        &["status", "--porcelain=v1", "-z", "-uall", "--ignored=matching"],
        None,
    )?;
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

fn scan_dir_modes(root: &Path, skip: &[PathBuf]) -> BTreeMap<PathBuf, u32> {
    let cskip: Vec<_> = skip
        .iter()
        .map(|s| fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let mut dirs = BTreeMap::new();
    if let Ok(m) = fs::symlink_metadata(root) {
        dirs.insert(PathBuf::new(), mode(&m));
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(root.join(&dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name();
            let rel = if dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                dir.join(&name)
            };
            let abs = root.join(&rel);
            let Ok(m) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if m.is_dir() {
                let vend = name.to_str().is_some_and(|n| has_word(VENDOR, n));
                let canon = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
                if vend || skip.contains(&abs) || cskip.contains(&canon) {
                    continue;
                }
                if dirs.len() < MAX_FILES {
                    dirs.insert(rel.clone(), mode(&m));
                    stack.push(rel);
                }
            }
        }
    }
    dirs
}

struct WorkspaceSnapshot {
    copy: PathBuf,
    head: Option<Option<String>>,
    git_index: Option<(PathBuf, Option<u32>)>,
    entries: BTreeMap<PathBuf, SavedEntry>,
    dirs: BTreeMap<PathBuf, u32>,
    complete: bool,
}

/// Canonicalize `abs`'s parent directory without following a symlink at `abs` itself,
/// so a symlink pointing into a skipped directory is judged by the link's own location.
fn canon_location(abs: &Path) -> PathBuf {
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or_else(|_| abs.to_path_buf()),
        _ => fs::canonicalize(abs).unwrap_or_else(|_| abs.to_path_buf()),
    }
}

fn canonical_skips(skip: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(skip.len() * 2);
    for s in skip {
        let loc = canon_location(s);
        let tgt = fs::canonicalize(s).unwrap_or_else(|_| s.clone());
        out.push(loc);
        if out.last() != Some(&tgt) {
            out.push(tgt);
        }
    }
    out
}

fn is_skipped_path(abs: &Path, skip: &[PathBuf], cskip: &[PathBuf]) -> bool {
    if skip.iter().any(|s| abs == s || abs.starts_with(s)) {
        return true;
    }
    let loc = canon_location(abs);
    cskip.iter().any(|s| loc == *s || loc.starts_with(s))
}

fn contains_skipped_path(abs: &Path, skip: &[PathBuf], cskip: &[PathBuf]) -> bool {
    if skip.iter().any(|s| s == abs || s.starts_with(abs)) {
        return true;
    }
    let loc = canon_location(abs);
    cskip.iter().any(|s| s == &loc || s.starts_with(&loc))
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
        let cskip = canonical_skips(skip);
        let dirs = scan_dir_modes(root, skip);
        let files_root = copy.join("files");
        let save = |rel: &Path| -> Result<SavedEntry, String> {
            match fs::symlink_metadata(root.join(rel)) {
                Ok(m) if m.file_type().is_symlink() => {
                    let target = fs::read_link(root.join(rel)).map_err(|e| e.to_string())?;
                    Ok(SavedEntry::Symlink(target))
                }
                Ok(m) if m.is_file() => {
                    copy_file_mode(&root.join(rel), &files_root.join(rel), 0o600)
                        .map_err(|e| e.to_string())?;
                    Ok(SavedEntry::File(mode(&m)))
                }
                Ok(m) if m.is_dir() => Ok(SavedEntry::Dir(mode(&m))),
                _ => Ok(SavedEntry::Missing),
            }
        };
        let complete = if is_git_root(root) {
            head = Some(git_head(root));
            if let Some(idx_path) = git_index_path(root) {
                if let Ok(m) = fs::symlink_metadata(&idx_path) {
                    if m.is_file() {
                        copy_file_mode(&idx_path, &copy.join("git-index"), 0o600)
                            .map_err(|e| e.to_string())?;
                        git_index = Some((idx_path, Some(mode(&m))));
                    }
                } else {
                    git_index = Some((idx_path, None));
                }
            }
            let (mut rem, mut all_ign) = (64u64 << 20, true);
            for (rel, xy) in git_status_all_map(root).unwrap_or_default() {
                let abs = root.join(&rel);
                if is_skipped_path(&abs, skip, &cskip) {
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
                        let (sub_files, _) = scan_nongit(&abs, skip);
                        if sub_files.len() >= MAX_FILES {
                            all_ign = false;
                        }
                        for sub in sub_files.into_keys() {
                            let full = rel.join(&sub);
                            if is_skipped_path(&root.join(&full), skip, &cskip) {
                                continue;
                            }
                            let sz = fs::symlink_metadata(root.join(&full))
                                .map_or(0, |fm| if fm.is_file() { fm.len() } else { 0 });
                            if sz <= rem {
                                rem -= sz;
                                entries.insert(full.clone(), save(&full)?);
                            } else {
                                all_ign = false;
                            }
                        }
                        continue;
                    }
                    let sz = if m.is_file() { m.len() } else { 0 };
                    if sz <= rem {
                        rem -= sz;
                        entries.insert(rel.clone(), save(&rel)?);
                    } else {
                        all_ign = false;
                    }
                } else {
                    entries.insert(rel.clone(), save(&rel)?);
                }
            }
            all_ign
        } else {
            let (files, _) = scan_nongit(root, skip);
            let (mut rem, mut all) = (64u64 << 20, true);
            for rel in changed.iter().cloned().chain(files.into_keys()) {
                if entries.contains_key(&rel) {
                    continue;
                }
                let sz = fs::symlink_metadata(root.join(&rel))
                    .map_or(0, |m| if m.is_file() { m.len() } else { 0 });
                if sz <= rem {
                    rem -= sz;
                    entries.insert(rel.clone(), save(&rel)?);
                } else {
                    all = false;
                }
            }
            all
        };
        Ok(Self {
            copy,
            head,
            git_index,
            entries,
            dirs,
            complete,
        })
    }

    fn restore(&self, root: &Path, skip: &[PathBuf]) -> (Vec<String>, Vec<String>) {
        let (mut fixed, mut failed) = (BTreeSet::new(), Vec::new());
        let cskip = canonical_skips(skip);
        let mut rec = |ok: bool, lbl: String| {
            if ok {
                fixed.insert(lbl);
            } else {
                failed.push(lbl);
            }
        };
        // Temporarily ensure existing directories are owner-writable/searchable so file restoration succeeds
        // even if the checker ran `chmod 500 dir`. Exact saved modes are restored at the end.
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
            for (rel, xy) in git_status_all_map(root).unwrap_or_default() {
                if self.entries.contains_key(&rel) {
                    continue;
                }
                let abs = root.join(&rel);
                if is_skipped_path(&abs, skip, &cskip) {
                    continue;
                }
                if &xy == b"!!" {
                    if !self.complete || is_vendor_rel(&rel) {
                        continue;
                    }
                    match fs::symlink_metadata(&abs) {
                        Ok(m) if m.is_dir() => {
                            let (nf, nd) = scan_nongit(&abs, skip);
                            for sub in nf.into_keys() {
                                let full = rel.join(&sub);
                                let fabs = root.join(&full);
                                if !self.entries.contains_key(&full)
                                    && !is_skipped_path(&fabs, skip, &cskip)
                                {
                                    rec(remove_path(&fabs), full.display().to_string());
                                }
                            }
                            for sub_d in nd.into_iter().rev() {
                                let full = rel.join(&sub_d);
                                let dabs = root.join(&full);
                                if !self.dirs.contains_key(&full)
                                    && dabs.exists()
                                    && !contains_skipped_path(&dabs, skip, &cskip)
                                {
                                    rec(remove_path(&dabs), full.display().to_string());
                                }
                            }
                            if !self.dirs.contains_key(&rel)
                                && abs.exists()
                                && !contains_skipped_path(&abs, skip, &cskip)
                            {
                                rec(remove_path(&abs), rel.display().to_string());
                            }
                        }
                        Ok(_) => {
                            rec(remove_path(&abs), rel.display().to_string());
                        }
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
                if fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
                remove_path(&abs);
                let lbl = if d.as_os_str().is_empty() {
                    ".".into()
                } else {
                    d.display().to_string()
                };
                rec(fs::create_dir_all(&abs).is_ok(), lbl);
            }
            if self.complete {
                let (nf, nd) = scan_nongit(root, skip);
                let f = nf.keys().filter(|k| !self.entries.contains_key(*k));
                let d = nd.iter().rev().filter(|k| !self.dirs.contains_key(*k));
                for rel in f.chain(d) {
                    let abs = root.join(rel);
                    if fs::symlink_metadata(&abs).is_ok() {
                        rec(remove_path(&abs), rel.display().to_string());
                    }
                }
            }
        }
        for (rel, saved) in &self.entries {
            let (abs, lbl) = (root.join(rel), rel.display().to_string());
            match saved {
                SavedEntry::Missing if fs::symlink_metadata(&abs).is_ok() => {
                    rec(remove_path(&abs), lbl)
                }
                SavedEntry::File(m) => {
                    let bak = self.copy.join("files").join(rel);
                    let same =
                        fs::symlink_metadata(&abs).is_ok_and(|c| c.is_file() && mode(&c) == *m);
                    if !same || fs::read(&abs).ok() != fs::read(&bak).ok() {
                        remove_path(&abs);
                        rec(copy_file_mode(&bak, &abs, *m).is_ok(), lbl);
                    }
                }
                SavedEntry::Symlink(target) => {
                    let same = fs::symlink_metadata(&abs)
                        .is_ok_and(|c| c.file_type().is_symlink())
                        && fs::read_link(&abs).ok().as_ref() == Some(target);
                    if !same {
                        remove_path(&abs);
                        if let Some(p) = abs.parent() {
                            let _ = fs::create_dir_all(p);
                        }
                        #[cfg(unix)]
                        let ok = symlink(target, &abs).is_ok();
                        #[cfg(not(unix))]
                        let ok = false;
                        rec(ok, lbl);
                    }
                }
                SavedEntry::Dir(m) => {
                    if let Ok(cur) = fs::symlink_metadata(&abs) {
                        if cur.is_dir() && (mode(&cur) & 0o7777) != (*m & 0o7777) {
                            rec(set_dir_mode(&abs, *m), lbl);
                        }
                    }
                }
                SavedEntry::Missing => {}
            }
        }
        if let Some((idx_path, saved_mode)) = &self.git_index {
            match saved_mode {
                Some(m) => {
                    let bak = self.copy.join("git-index");
                    let same = fs::symlink_metadata(idx_path)
                        .is_ok_and(|c| c.is_file() && mode(&c) == *m)
                        && fs::read(idx_path).ok() == fs::read(&bak).ok();
                    if !same {
                        rec(copy_file_mode(&bak, idx_path, *m).is_ok(), ".git/index".into());
                    }
                }
                None => {
                    if fs::symlink_metadata(idx_path).is_ok() {
                        rec(remove_path(idx_path), ".git/index".into());
                    }
                }
            }
        }
        // Restore exact directory permissions bottom-up (children before parents, root last).
        for (d, m) in self.dirs.iter().rev() {
            let abs = root.join(d);
            if let Ok(cur) = fs::symlink_metadata(&abs) {
                if cur.is_dir() && (mode(&cur) & 0o7777) != (*m & 0o7777) {
                    let lbl = if d.as_os_str().is_empty() {
                        ".".into()
                    } else {
                        d.display().to_string()
                    };
                    rec(set_dir_mode(&abs, *m), lbl);
                }
            }
        }
        (fixed.into_iter().collect(), failed)
    }

    fn non_empty_files(&self) -> Vec<PathBuf> {
        let ok = |(p, e): (&PathBuf, &SavedEntry)| {
            matches!(e, SavedEntry::File(_))
                && fs::symlink_metadata(self.copy.join("files").join(p)).is_ok_and(|m| m.len() > 0)
        };
        self.entries
            .iter()
            .filter(|kv| ok(*kv))
            .map(|(p, _)| p.clone())
            .collect()
    }
}

// ── Prefix-forked critic session, budget ceiling, and settings guard ────────

const CHECKER_MIN_TOKENS: usize = 2_048;
const CHECKER_MAX_TOKENS: usize = 16_384;
const CHECKER_VERDICT_RESERVE: usize = 512;

fn checker_token_budget(author_out: u64) -> usize {
    (author_out / 6).clamp(CHECKER_MIN_TOKENS as u64, CHECKER_MAX_TOKENS as u64) as usize
}

/// Fork the author's session (sharing `manifest` + `conversation_root` cache key),
/// keeping only leading non-assistant messages (`[system, ..., user(task)]`).
fn fork_checker_prefix(core: &Core, author_id: &str) -> Option<String> {
    let msgs = sessions::load_messages(core, author_id).ok()??;
    let prefix: Vec<ChatMessage> = msgs
        .into_iter()
        .take_while(|m| m.role != "assistant")
        .collect();
    if prefix.first().is_none_or(|m| m.role != "system") {
        return None;
    }
    let child = sessions::fork(core, author_id, sessions::ForkAt::End).ok()?;
    let comp = core
        .data_dir
        .join("sessions")
        .join(format!("{}.compaction.jsonl", child.id));
    let _ = fs::remove_file(comp);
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
    let hi = matches!(s.reasoning_effort, Some(E::High | E::XHigh | E::Max));
    let target = match req {
        Some(e) => e,
        None if hi => Some(E::Medium),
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
        Self::enter_shared(core, rounds, budget, eff, Arc::new(AtomicUsize::new(0)))
    }
    fn enter_shared(
        core: &'a Core,
        rounds: usize,
        budget: usize,
        eff: Option<Option<ReasoningEffort>>,
        spent: Arc<AtomicUsize>,
    ) -> Self {
        let mut s = core.settings.lock().unwrap();
        let was = (s.max_agent_iterations, s.reasoning_effort, s.max_tokens);
        let cap = s.max_agent_output_tokens.take();
        s.max_agent_iterations = was.0.clamp(1, rounds);
        if let Some(t) = eff {
            s.reasoning_effort = t;
        }
        let default_max = Settings::default().max_tokens;
        let rem = budget.saturating_sub(spent.load(std::sync::atomic::Ordering::Relaxed)).max(1);
        // Preserve `Settings::default().max_tokens` whenever remaining budget >= 4,096 so the
        // non-sticky 4,096 cognitive brake stays active on the checker, while
        // `max_agent_output_tokens` enforces the shared cumulative output ceiling.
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
            spent,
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

// ── Zero-escaping CMD_ID tracker, parser, verifier & shell re-runner ────────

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
    for ev in events_log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let cid = ev["call_id"].as_str().unwrap_or("");
        match ev["type"].as_str() {
            Some("tool_start") if ev["name"].as_str() == Some("bash") => {
                let cmd = ev["args"]["command"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        tools::parse_bash_commands(&ev["args"])
                            .map(|v| v.join(" && "))
                            .unwrap_or_default()
                    });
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
    let parse = |line: &str| {
        let s = line
            .trim()
            .trim_start_matches(['-', '*', '>', ' '])
            .trim()
            .trim_start_matches("**");
        let rest = s
            .get(..9)?
            .eq_ignore_ascii_case("OBJECTION")
            .then(|| s[9..].trim_start())?;
        let (tag, after) = rest.strip_prefix('[')?.split_once(']')?;
        let t = tag.trim();
        let id: usize = t
            .get(..4)?
            .eq_ignore_ascii_case("CMD_")
            .then(|| t[4..].trim().parse().ok())??;
        let a = after
            .trim_start()
            .trim_start_matches("**")
            .trim_start()
            .strip_prefix(':')?;
        let reason = a.trim().trim_start_matches("**").trim();
        (id > 0 && !reason.is_empty()).then(|| (id, reason.to_string()))
    };
    reply.lines().filter_map(parse).collect()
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

async fn allowed(core: &Core, p: &Path, sess: &str, cmd: &str, mark: &ProcMark, q: &Notify) -> bool {
    core.refresh_saved_approval_modes();
    let args = json!({ "command": cmd });
    let perm = Permissions::discover_for_mode(p, &core.data_dir, ApprovalMode::Auto);
    let denied = matches!(
        perm.evaluate("bash", &args),
        PermissionDecision::Deny { .. } | PermissionDecision::Ask
    );
    if core.approval_mode(p) != ApprovalMode::Auto || crate::signalled() || denied {
        return false;
    }
    let cancel = Arc::new(CancelToken::default());
    let held = mark.hold();
    let h = hooks::Hooks::discover_for_mode(p, &core.data_dir, ApprovalMode::Auto);
    let res = tokio::select! {
        r = h.pre_tool_use(sess, "bash", &args, p, &cancel) => Some(r),
        () = q.notified() => { cancel.cancel(); None }
    };
    ProcMark::release(held);
    core.refresh_saved_approval_modes();
    !crate::signalled()
        && core.approval_mode(p) == ApprovalMode::Auto
        && matches!(res, Some(hooks::PreToolResult::Allow))
}

async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(mut reader: Option<R>, cap: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let Some(r) = reader.as_mut() else {
        return Vec::new();
    };
    let (mut keep, mut chunk) = (Vec::new(), [0u8; 4096]);
    while let Ok(n) = r.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        if slice.len() >= cap {
            keep.clear();
            keep.extend_from_slice(&slice[slice.len() - cap..]);
        } else {
            if keep.len() + slice.len() > cap {
                let drop = keep.len() + slice.len() - cap;
                keep.drain(..drop);
            }
            keep.extend_from_slice(slice);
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
    let held = mark.hold();
    let mut cmd = tokio::process::Command::new(sh);
    cmd.args(["-c", command]).current_dir(p).kill_on_drop(true);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.envs([
        (MARKER, mark.tag.as_str()),
        ("OPENMAX_SESSION", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ]);
    cmd.env_remove("OPENMAX_HUMAN_ATTEST");
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn().ok();
    ProcMark::release(held);
    let mut child = child?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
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
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
    let (status, out, err) = (!crate::signalled()).then_some(res).flatten()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    Some((status.success(), status.code(), trim_tail(&combined, 1_500)))
}

// ── Prompts & main orchestrator ─────────────────────────────────────────────

fn format_checker_prompt(task: Option<&str>, paths: &[String], diff_stat: &str) -> String {
    let head = task.map_or_else(String::new, |t| {
        format!("The request:\n{}\n\n", t.trim_end())
    });
    let list = if paths.is_empty() {
        "(none)".into()
    } else {
        paths.join("\n")
    };
    let stat = if diff_stat.trim().is_empty() {
        String::new()
    } else {
        format!("\nDiff stat:\n{}\n", diff_stat.trim_end())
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

/// Extract the checker's final plain-text verdict emitted AFTER its last tool result
/// (ignoring pre-tool narration on assistant messages that also carry tool calls).
fn final_checker_verdict(msgs: &[ChatMessage]) -> Option<String> {
    let after_last_tool = msgs
        .iter()
        .rposition(|m| m.role == "tool")
        .map_or(0, |idx| idx + 1);
    msgs[after_last_tool..].iter().rev().find_map(|m| {
        let no_calls = m.tool_calls.as_deref().is_none_or(<[_]>::is_empty);
        (m.role == "assistant" && no_calls)
            .then_some(m.content.as_deref())
            .flatten()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    })
}

fn extract_checker_reply(msgs: &[ChatMessage]) -> String {
    if let Some(verdict) = final_checker_verdict(msgs) {
        return verdict;
    }
    msgs.iter()
        .rev()
        .find_map(|m| {
            (m.role == "assistant")
                .then_some(m.content.as_deref())
                .flatten()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// True when the checker ran at least one non-zero `CMD_N` and ended without emitting
/// a final plain-text verdict after its last tool call (e.g. hit `CHECK_MAX_ROUNDS`
/// mid-tool-use or exhausted its turn budget before synthesizing a reply).
fn needs_checker_verdict_turn(msgs: &[ChatMessage], cmds: &[RecordedCmd]) -> bool {
    final_checker_verdict(msgs).is_none() && cmds.iter().any(|c| !c.ok)
}

fn format_verdict_followup_prompt(cmds: &[RecordedCmd]) -> String {
    let mut msg = String::from(
        "Tool rounds finished. Do NOT call any tools. Emit your final plain-text verdict now.\n\
         Non-zero command(s) observed in this check:\n",
    );
    for c in cmds.iter().filter(|c| !c.ok) {
        let st = c
            .exit_code
            .map_or_else(|| "non-zero".into(), |e| format!("exit {e}"));
        let preview: String = c
            .command
            .trim()
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        msg.push_str(&format!("- CMD_{} ({st}): `{preview}`\n", c.id));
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
        let st = c
            .exit_code
            .map_or_else(|| "non-zero".into(), |e| format!("exit {e}"));
        let (n, id, cmd, tail) = (i + 1, c.id, c.command.trim(), c.output_tail.trim_end());
        msg.push_str(&format!(
            "\n{n}. [CMD_{id}] ({st}): {reason}\nCommand: `{cmd}`\nOutput:\n```\n{tail}\n```\n"
        ));
    }
    msg.push_str("\nFix the root cause directly and re-run each failing command to confirm exit 0 before stopping.");
    msg
}

fn is_dead_tree(project: &Path, pre: &[PathBuf], passed: usize) -> bool {
    let live = |r: &PathBuf| {
        fs::symlink_metadata(project.join(r)).is_ok_and(|m| m.is_file() && m.len() > 0)
    };
    !fs::symlink_metadata(project).is_ok_and(|m| m.is_dir())
        || (passed == 0 && !pre.is_empty() && !pre.iter().any(live))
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

fn save_record(kept: &Path, rec: &Value) {
    let _ = ensure_private_dir(kept);
    let _ = sessions::write_atomic(
        &kept.join("record.json"),
        serde_json::to_vec_pretty(rec).unwrap_or_default(),
    );
}

fn read_events(core: &Core, sid: &str) -> String {
    fs::read_to_string(
        core.data_dir
            .join("sessions")
            .join(format!("{sid}.events.jsonl")),
    )
    .unwrap_or_default()
}

#[cfg(test)]
fn last_session_stop_reason(events_log: &str) -> Option<String> {
    events_log
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|ev| ev["type"].as_str() == Some("done"))
        .and_then(|ev| ev["stop_reason"].as_str().map(str::to_string))
}

fn promote_last_done_event(events_log: &str, session_id: &str) -> Option<String> {
    let trimmed_end = events_log.trim_end_matches(['\r', '\n']);
    let last_nl = trimmed_end.rfind('\n').map_or(0, |idx| idx + 1);
    let last_line = &trimmed_end[last_nl..];
    let ev = serde_json::from_str::<Value>(last_line).ok()?;
    if ev["type"].as_str() != Some("done") || ev["session_id"].as_str() != Some(session_id) {
        return None;
    }
    if !matches!(
        ev["stop_reason"].as_str(),
        Some("max_iterations" | "budget_exhausted" | "length" | "unverified")
    ) {
        return None;
    }
    let promoted = AgentEventEnvelope {
        session_id: session_id.to_string(),
        event: AgentEvent::Done {
            stop_reason: "stop".into(),
        },
    }
    .to_json_line()
    .ok()?;
    let mut out = String::with_capacity(last_nl + promoted.len() + 1);
    out.push_str(&trimmed_end[..last_nl]);
    out.push_str(&promoted);
    out.push('\n');
    Some(out)
}

fn emit_json_done(session_id: &str, stop_reason: &str) {
    let env = AgentEventEnvelope {
        session_id: session_id.to_string(),
        event: AgentEvent::Done {
            stop_reason: stop_reason.to_string(),
        },
    };
    if let Ok(line) = env.to_json_line() {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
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
    let (kept, atag) = (
        core.data_dir.join("checks").join(&id),
        format!("{id}-author"),
    );
    let tmp_dir = checks_tmp.join(&id);
    let cmark = ProcMark::new(id.clone(), kept.join("checker.mark"));
    let amark = ProcMark::new(atag.clone(), kept.join("author.mark"));
    let _cmark_guard = SnapGuard(Some(cmark.file.clone()));
    let _amark_guard = SnapGuard(Some(amark.file.clone()));
    let finish = |c: i32, rec: Option<&Value>| {
        if let Some(r) = rec {
            save_record(&kept, r);
        }
        if crate::stopped_by_a_signal() {
            crate::quit_status()
        } else {
            c
        }
    };

    let start = if core.approval_mode(&project) == ApprovalMode::Auto {
        let (r, sk) = (project.clone(), skip.clone());
        let f = move || capture_start_state(&r, &sk);
        match crate::until_stopped(args.quit.notified(), &mut None, f).await {
            Some(s) if !crate::signalled() => Some(s),
            _ => return crate::quit_status(),
        }
    } else {
        None
    };

    let a_held = if start.is_some() { amark.hold() } else { None };
    let mut author = None;
    let code = run_session(&core, &mut rx, &args, Some(&mut author)).await;
    ProcMark::release(a_held);
    let (Some(author), true) = (author, code == 0 && !crate::signalled()) else {
        return code;
    };
    core.refresh_saved_approval_modes();
    let live = core.approval_mode(&project);
    let (Some(start), ApprovalMode::Auto) = (start, live) else {
        eprintln!("openmax: check skipped: the approval mode is {}, and the check runs commands only in auto", live.as_str());
        return code;
    };

    let (touched, stat) = summarize_author_changes(&project, &start, &skip);
    let paths: Vec<String> = touched
        .iter()
        .take(60)
        .map(|p| p.display().to_string())
        .collect();
    let usage = sessions::load_usage(&core, &author);
    let (reqs, out_toks) = (
        usage.len().max(1),
        usage.iter().map(|u| u.completion_tokens).sum::<u64>(),
    );
    let _ = args.check_options.recovery;
    let mut rec = json!({
        "author_session": author, "author_requests": reqs, "paths": paths,
        "second_look_ran": false, "second_look_skipped_clean": false, "second_look_handback": false, "second_look_objections": 0,
    });
    let mut clean = evaluate_clean_skip(&read_events(&core, &author), !touched.is_empty());
    if !clean.compaction_reset && args.check_options.effort.is_none() && clean.can_skip() {
        let (c, a) = (core.clone(), author.clone());
        let check_compacted = move || {
            sessions::last_compaction(&c, &a).is_some()
                || sessions::load_messages(&c, &a)
                    .ok()
                    .flatten()
                    .is_some_and(|ms| ms.iter().any(has_compaction_milestone))
        };
        match crate::until_stopped(args.quit.notified(), &mut None, check_compacted).await {
            Some(true) if !crate::signalled() => clean.compaction_reset = true,
            Some(false) if !crate::signalled() => {}
            _ => return finish(code, None),
        }
    }
    if args.check_options.effort.is_none() && clean.can_skip() {
        rec["skipped"] = json!("clean_verified");
        rec["second_look_skipped_clean"] = json!(true);
        eprintln!("openmax: check: skipping clean verified run ({reqs} reqs)");
        return finish(code, Some(&rec));
    }
    if let Some(reason) = clean.high_risk_bypass_reason() {
        rec["clean_skip_bypass"] = json!(reason);
    }

    let mut snap_guard = SnapGuard(Some(kept.join("checker-snap")));
    let prep = {
        let (c, r, sk, sd, a, t) = (
            core.clone(),
            project.clone(),
            skip.clone(),
            kept.join("checker-snap"),
            author.clone(),
            touched.clone(),
        );
        let f = move || {
            Ok::<_, String>((
                Arc::new(WorkspaceSnapshot::capture(&r, &sk, &t, sd)?),
                fork_checker_prefix(&c, &a),
            ))
        };
        crate::until_stopped(args.quit.notified(), &mut None, f)
            .await
            .filter(|_| !crate::signalled())
    };
    let (snap, forked) = match prep {
        Some(Ok(v)) => v,
        Some(Err(why)) => {
            eprintln!("openmax: check skipped: {why}");
            return code;
        }
        None => return finish(code, None),
    };

    let _ = ensure_private_dir(&tmp_dir);
    let budget = checker_token_budget(out_toks);
    let task = templates::expand_user_input(&core.data_dir, &project, &args.prompts.concat());
    let prompt = format_checker_prompt(forked.is_none().then_some(task.as_str()), &paths, &stat);
    rec["second_look_ran"] = json!(true);
    rec["checker_requests"] = json!(CHECK_MAX_ROUNDS);
    rec["checker_max_tokens"] = json!(budget);
    rec["checker_prefix_forked"] = json!(forked.is_some());
    let k = kept.display();
    eprintln!("openmax: check: a new session checks the work; the harness's record is in {k}");

    let c_held = cmark.hold();
    let mut cid = forked.clone();
    let eff = resolve_checker_effort(&core, args.check_options.effort);
    let checker_spent = Arc::new(AtomicUsize::new(0));
    let main_budget = budget.saturating_sub(CHECKER_VERDICT_RESERVE).max(1);
    let effort = {
        let g = SettingsGuard::enter_shared(&core, CHECK_MAX_ROUNDS, main_budget, eff, checker_spent.clone());
        let cfg = turn(&args, prompt, forked, true);
        run_session(&core, &mut rx, &cfg, Some(&mut cid)).await;
        g.eff
    };
    if !crate::signalled() {
        if let Some(sid) = cid.as_deref().filter(|s| !core.is_running(s)) {
            let (c, s) = (core.clone(), sid.to_string());
            let loaded = crate::until_stopped(args.quit.notified(), &mut None, move || {
                let msgs = sessions::load_messages(&c, &s).ok().flatten().unwrap_or_default();
                let cmds = collect_checker_commands(&read_events(&c, &s));
                (msgs, cmds)
            }).await;
            if let Some((msgs, cmds)) = loaded.filter(|_| !crate::signalled()) {
                if needs_checker_verdict_turn(&msgs, &cmds)
                    && checker_spent.load(std::sync::atomic::Ordering::Relaxed) < budget
                {
                    rec["checker_verdict_followup"] = json!(true);
                    let verdict_prompt = format_verdict_followup_prompt(&cmds);
                    let _g = SettingsGuard::enter_shared(&core, CHECK_VERDICT_ROUNDS, budget, eff, checker_spent.clone());
                    let cfg = turn(&args, verdict_prompt, Some(sid.to_string()), true);
                    run_session(&core, &mut rx, &cfg, None).await;
                }
            }
        }
    }
    ProcMark::release(c_held);
    if let Some(e) = effort {
        rec["checker_effort"] = json!(e.as_str());
    }
    if let Some(sid) = cid.as_deref().filter(|s| core.is_running(s)) {
        core.cancel(sid);
        let m = cmark.clone();
        let _ = tokio::task::spawn_blocking(move || m.stop()).await;
        while core.is_running(sid) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let (stopped, fixed, failed) = stop_restore(&cmark, &project, &snap, &skip).await;
    if !failed.is_empty() {
        snap_guard.0 = None;
    }
    if !stopped.is_empty() {
        let (n, es) = (stopped.len(), if stopped.len() == 1 { "" } else { "es" });
        eprintln!("openmax: check: stopped {n} process{es} the checker started");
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
            let (c, s) = (core.clone(), sid.to_string());
            match crate::until_stopped(args.quit.notified(), &mut None, move || {
                let msgs = sessions::load_messages(&c, &s).ok().flatten().unwrap_or_default();
                let reply = extract_checker_reply(&msgs);
                verify_objections(&parse_cmd_objections(&reply), &collect_checker_commands(&read_events(&c, &s)))
            }).await {
                Some(v) if !crate::signalled() => v,
                _ => return finish(code, Some(&rec)),
            }
        }
    };
    if !fixed.is_empty() && !verified.is_empty() {
        let mut confirmed = Vec::new();
        for (mut cmd, reason) in verified {
            let ok = allowed(&core, &project, &author, &cmd.command, &cmark, &args.quit).await;
            let res = if ok {
                rerun_cmd(&project, &cmd.command, &cmark, &args.quit).await
            } else {
                None
            };
            let _ = stop_restore(&cmark, &project, &snap, &skip).await;
            if let Some((false, ec, tail)) = res {
                (cmd.exit_code, cmd.output_tail) = (ec, tail);
                confirmed.push((cmd, reason));
            } else {
                let why = if ok {
                    "dropped: passed on clean author tree"
                } else {
                    "dropped: refused on clean rerun"
                };
                verdicts.push(json!({ "cmd_id": format!("CMD_{}", cmd.id), "verdict": why }));
            }
        }
        verified = confirmed;
    }
    rec["objections"] = json!(verdicts);
    rec["second_look_objections"] = json!(verified.len());
    eprintln!(
        "openmax: check: {} of {} objection(s) verified",
        verified.len(),
        verdicts.len()
    );
    if crate::signalled() || verified.is_empty() {
        if !crate::signalled() {
            eprintln!("openmax: check: the work stands as the author left it");
            let (c, a) = (core.clone(), author.clone());
            let _ = crate::until_stopped(args.quit.notified(), &mut None, move || {
                sessions::touch(&c, &a)
            })
            .await;
        }
        return finish(code, Some(&rec));
    }

    let live = |r: &PathBuf| {
        fs::symlink_metadata(project.join(r)).is_ok_and(|m| m.is_file() && m.len() > 0)
    };
    let mut live_pre: Vec<PathBuf> = touched.into_iter().filter(live).collect();
    if live_pre.is_empty() {
        live_pre = snap.non_empty_files();
    }
    let hb_prompt = format_handback_prompt(&verified);
    let (n, s) = (verified.len(), if verified.len() == 1 { "" } else { "s" });
    eprintln!("openmax: check: handing {n} objection{s} back to the author");
    rec["second_look_handback"] = json!(true);
    rec["handed_back"] = json!(hb_prompt);

    let mut spool = OutputSpool::create(kept.join("handback-stdout.spool"))
        .or_else(|_| {
            OutputSpool::create(std::env::temp_dir().join(format!("openmax-hb-{id}.spool")))
        })
        .ok();
    let hb_held = amark.hold();
    let (hb_code, hb_stop_reason, spent, deferred_cap_stderr) = {
        let g = SettingsGuard::enter(&core, 8, 16_384, None);
        // Defer hand-back `Done` and cap-exit stderr until recheck decides
        // whether a capped hand-back passed all checks and promotes to exit 0.
        let hb = turn(&args, hb_prompt, Some(author.clone()), false);
        let (c, stop_reason) = run_session_with_options(
            &core,
            &mut rx,
            &hb,
            None,
            spool.as_mut(),
            RunOptions { defer_done: true },
        )
        .await;
        let cap_stderr = (!args.json && c == 4).then(|| {
            let reason = stop_reason.as_deref().unwrap_or("max_iterations");
            format_cap_stop_line(&core, reason)
                .unwrap_or_else(|| format!("openmax: stopped ({reason})"))
        });
        (c, stop_reason, g.spent.load(Ordering::Relaxed), cap_stderr)
    };
    ProcMark::release(hb_held);
    if spent > 0 {
        rec["handback_output_tokens"] = json!(spent);
    }
    if crate::signalled() {
        return finish(hb_code, Some(&rec));
    }

    let (mut passed, mut rows) = (0usize, Vec::new());
    if hb_code == 0 || hb_code == 4 {
        for (c, _) in &verified {
            let ok = allowed(&core, &project, &author, &c.command, &cmark, &args.quit).await
                && rerun_cmd(&project, &c.command, &cmark, &args.quit)
                    .await
                    .is_some_and(|(p, _, _)| p);
            let m = cmark.clone();
            let _ = tokio::task::spawn_blocking(move || m.stop()).await;
            passed += usize::from(ok);
            rows.push(
                json!({ "cmd_id": format!("CMD_{}", c.id), "command": c.command, "passes": ok }),
            );
        }
    }
    rec["handback_recheck"] = json!(rows);

    let dead = is_dead_tree(&project, &live_pre, passed);
    let promoted_cap_pass = !dead && hb_code == 4 && passed == n;
    let rollback = dead || (hb_code != 0 && !promoted_cap_pass);
    let out_code = if (rollback && dead && hb_code == 0) || promoted_cap_pass {
        0
    } else {
        hb_code
    };
    if promoted_cap_pass {
        rec["handback_promoted_cap_exit"] = json!(true);
        let ev_path = core
            .data_dir
            .join("sessions")
            .join(format!("{author}.events.jsonl"));
        if let Ok(raw) = fs::read_to_string(&ev_path) {
            if let Some(updated) = promote_last_done_event(&raw, &author) {
                let _ = sessions::write_atomic(&ev_path, updated.into_bytes());
            }
        }
    }
    if !rollback || hb_code == 4 {
        if let Some(sp) = spool.as_mut() {
            let _ = sp.write_to_stdout();
        }
    }
    if !crate::signalled() {
        if args.json {
            let stop_reason = if promoted_cap_pass || out_code == 0 {
                "stop"
            } else {
                hb_stop_reason
                    .as_deref()
                    .unwrap_or(if out_code == 4 { "max_iterations" } else { "error" })
            };
            emit_json_done(&author, stop_reason);
        } else if out_code == 4 {
            if let Some(line) = deferred_cap_stderr {
                eprintln!("{line}");
            }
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

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = crate::test_temp_dir(&format!("check-{tag}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn ev_lines(events: &[Value]) -> String {
        events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn clean_skip_fires_after_write_and_unmasked_bash_exit_zero() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "c1", "name": "write_file", "args": {"path": "out.txt"}}),
            json!({"type": "tool_end", "call_id": "c1", "ok": true, "output": "wrote out.txt"}),
            json!({"type": "tool_start", "call_id": "c2", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "c2", "ok": true, "output": "3 passed"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_fires_when_edit_file_embedded_verify_exits_zero() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "lib.rs", "verify": "cargo test"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited\n[verify exit 0]\nok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_rejects_edit_without_post_edit_verification() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "c1", "name": "write_file", "args": {"path": "out.txt"}}),
            json!({"type": "tool_end", "call_id": "c1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        let audit = evaluate_clean_skip(&log, true);
        assert!(!audit.can_skip() && audit.workspace_mutated && !audit.verified_after_last_edit);
    }

    #[test]
    fn clean_skip_rejects_edit_after_passing_verify() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "c1", "name": "edit_file", "args": {"path": "a.rs"}}),
            json!({"type": "tool_end", "call_id": "c1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "c2", "name": "bash", "args": {"command": "cargo test"}}),
            json!({"type": "tool_end", "call_id": "c2", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "c3", "name": "edit_file", "args": {"path": "a.rs"}}),
            json!({"type": "tool_end", "call_id": "c3", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_rejects_bash_redirection_edit_with_no_followup_check() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "printf 'one\\n' > out.txt"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": ""}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_accepts_bash_edit_followed_by_unmasked_verify() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "printf 'one\\n' > out.txt"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": ""}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "grep -q one out.txt"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": true, "output": ""}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_rejects_masked_exit_codes_and_unpiped_passive_sinks() {
        for masked in [
            "pytest || true",
            "pytest || :",
            "pytest; true",
            "pytest || exit 0",
            "cargo test | tail -n 20",
            "pytest | head -n 5",
            "cat out.txt",
            "ls -la",
            "git status",
            "git diff",
        ] {
            assert!(
                !is_unmasked_verification_bash(masked),
                "must reject: {masked}"
            );
        }
        for valid in [
            "pytest -q",
            "cargo test --lib",
            "set -o pipefail && cargo test | tail -n 20",
            "grep -q one out.txt && echo OK",
            "python3 -m unittest 2>&1",
        ] {
            assert!(is_unmasked_verification_bash(valid), "must accept: {valid}");
        }
    }

    #[test]
    fn clean_skip_rejects_failed_bash_unresolved_error_or_non_stop_reason() {
        let failed_bash = ev_lines(&[
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": false, "output": "exit code 1"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&failed_bash, true).can_skip());

        let non_stop = ev_lines(&[
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "max_iterations"}),
        ]);
        assert!(!evaluate_clean_skip(&non_stop, true).can_skip());

        let with_error = ev_lines(&[
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "error", "message": "timeout"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&with_error, true).can_skip());
    }

    #[test]
    fn clean_skip_allows_earlier_resolved_failure_before_passing_verify() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b0", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b0", "ok": false, "output": "exit code 1"}),
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_rejects_no_workspace_mutation_and_unfinished_tool_calls() {
        let no_edit = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&no_edit, false).can_skip());

        let dangling = ev_lines(&[
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "sleep 9"}}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&dangling, true).can_skip());
    }

    #[test]
    fn clean_skip_ignores_non_fatal_warning_errors() {
        let log = ev_lines(&[
            json!({"type": "error", "message": "warning: minor persistence hiccup"}),
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn clean_skip_handles_bash_commands_array() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "w1", "name": "write_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "w1", "ok": true, "output": "ok"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"commands": ["python3 -m py_compile a.py", "pytest -q"]}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&log, true).can_skip());
    }

    #[test]
    fn checker_token_budget_clamps_author_output_sixth_between_2048_and_16384() {
        assert_eq!(checker_token_budget(0), 2_048);
        assert_eq!(checker_token_budget(6_000), 2_048);
        assert_eq!(checker_token_budget(18_000), 3_000);
        assert_eq!(checker_token_budget(24_576), 4_096);
        assert_eq!(checker_token_budget(36_000), 6_000);
        assert_eq!(checker_token_budget(49_152), 8_192);
        assert_eq!(checker_token_budget(98_304), 16_384);
        assert_eq!(checker_token_budget(500_000), 16_384);
    }

    #[test]
    fn settings_guard_preserves_default_cognitive_brake_while_enforcing_output_budget() {
        let dir = temp_dir("settings-guard");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let def = Settings::default().max_tokens;
        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_iterations = 300;
            s.max_tokens = def;
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
        // Budget == 4,096: keeps default max_tokens (4,096 cognitive brake active) + output cap 4,096.
        {
            let _g = SettingsGuard::enter(
                &core,
                CHECK_MAX_ROUNDS,
                4_096,
                Some(Some(ReasoningEffort::Medium)),
            );
            let s = core.settings.lock().unwrap();
            assert_eq!(
                (s.max_agent_iterations, s.max_tokens, s.reasoning_effort),
                (3, def, Some(ReasoningEffort::Medium))
            );
            assert_eq!(
                s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap),
                Some(4_096)
            );
        }
        // Budget == 16,384: STILL keeps default max_tokens (does NOT bypass 4,096 brake!) while capping cumulative output at 16,384.
        {
            let _g = SettingsGuard::enter(
                &core,
                CHECK_MAX_ROUNDS,
                16_384,
                Some(Some(ReasoningEffort::Medium)),
            );
            let s = core.settings.lock().unwrap();
            assert_eq!(
                (s.max_agent_iterations, s.max_tokens, s.reasoning_effort),
                (3, def, Some(ReasoningEffort::Medium))
            );
            assert_eq!(
                s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap),
                Some(16_384)
            );
        }
        // Budget < 4,096: clamps max_tokens down to budget.
        {
            let _g = SettingsGuard::enter(
                &core,
                CHECK_MAX_ROUNDS,
                3_000,
                Some(Some(ReasoningEffort::Medium)),
            );
            let s = core.settings.lock().unwrap();
            assert_eq!(
                (s.max_agent_iterations, s.max_tokens, s.reasoning_effort),
                (3, 3_000, Some(ReasoningEffort::Medium))
            );
            assert_eq!(
                s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap),
                Some(3_000)
            );
        }
        let s = core.settings.lock().unwrap();
        assert_eq!(
            (s.max_agent_iterations, s.max_tokens, s.reasoning_effort),
            (300, def, Some(ReasoningEffort::High))
        );
        assert!(s.max_agent_output_tokens.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_guard_respects_custom_user_max_tokens_caps() {
        let dir = temp_dir("settings-small-cap");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_iterations = 2;
            s.max_tokens = 1_024;
        }
        {
            let _g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, 6_000, None);
            let s = core.settings.lock().unwrap();
            assert_eq!((s.max_agent_iterations, s.max_tokens), (2, 1_024));
        }
        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_iterations = 10;
            s.max_tokens = 8_192;
        }
        {
            let _g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, 6_000, None);
            let s = core.settings.lock().unwrap();
            assert_eq!((s.max_agent_iterations, s.max_tokens), (3, 6_000));
        }
        {
            let _g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, 16_384, None);
            let s = core.settings.lock().unwrap();
            assert_eq!((s.max_agent_iterations, s.max_tokens), (3, 8_192));
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn collect_checker_commands_numbers_bash_calls_in_start_order() {
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "r1", "name": "read_file", "args": {"path": "a.rs"}}),
            json!({"type": "tool_end", "call_id": "r1", "ok": true, "output": "fn main() {}"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "echo ok"}}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "grep -q two out.txt"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 1\nmissing two"}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
        ]);
        let cmds = collect_checker_commands(&log);
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            (cmds[0].id, cmds[0].ok, cmds[0].exit_code),
            (1, true, Some(0))
        );
        assert_eq!(
            (cmds[1].id, cmds[1].ok, cmds[1].exit_code),
            (2, false, Some(1))
        );
        assert!(cmds[1].output_tail.contains("missing two"));
    }

    #[test]
    fn parse_cmd_objections_handles_plain_markdown_and_case_variants() {
        let reply = "\
            Checked.\n\
            OBJECTION [CMD_2]: out.txt holds 'one' instead of 'two'\n\
            - **OBJECTION [CMD_3]:** missing trailing newline\n\
            objection [cmd_4]: exit code mismatch\n\
            OBJECTION [CMD_0]: invalid zero id\n\
            OBJECTION [CMD_5]:   \n\
            — non-ascii leading line shouldn't panic\n\
            LGTM otherwise";
        assert_eq!(
            parse_cmd_objections(reply),
            vec![
                (2, "out.txt holds 'one' instead of 'two'".into()),
                (3, "missing trailing newline".into()),
                (4, "exit code mismatch".into()),
            ]
        );
    }

    #[test]
    fn parse_cmd_objections_returns_empty_on_lgtm() {
        assert!(parse_cmd_objections("LGTM").is_empty());
        assert!(parse_cmd_objections("All checks passed cleanly.").is_empty());
    }

    #[test]
    fn verify_objections_keeps_only_unique_observed_nonzero_cmds() {
        let cmds = vec![
            RecordedCmd {
                id: 1,
                command: "true".into(),
                ok: true,
                exit_code: Some(0),
                output_tail: String::new(),
            },
            RecordedCmd {
                id: 2,
                command: "false".into(),
                ok: false,
                exit_code: Some(1),
                output_tail: "bad".into(),
            },
        ];
        let parsed = vec![
            (1, "claimed fail on passing cmd".into()),
            (99, "hallucinated id".into()),
            (2, "real failure".into()),
            (2, "duplicate".into()),
        ];
        let (kept, verdicts) = verify_objections(&parsed, &cmds);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0.id, 2);
        let labels: Vec<&str> = verdicts
            .iter()
            .map(|v| v["verdict"].as_str().unwrap())
            .collect();
        assert_eq!(
            labels,
            [
                "dropped: CMD exited 0",
                "dropped: unknown CMD_ID",
                "kept",
                "dropped: duplicate CMD_ID"
            ]
        );
    }

    #[test]
    fn verify_objections_caps_at_max_objections() {
        let cmds: Vec<RecordedCmd> = (1..=8)
            .map(|id| RecordedCmd {
                id,
                command: format!("fail-{id}"),
                ok: false,
                exit_code: Some(1),
                output_tail: String::new(),
            })
            .collect();
        let parsed: Vec<(usize, String)> = (1..=8).map(|id| (id, format!("err {id}"))).collect();
        let (kept, verdicts) = verify_objections(&parsed, &cmds);
        assert_eq!(kept.len(), MAX_OBJECTIONS);
        assert_eq!(
            verdicts[MAX_OBJECTIONS]["verdict"],
            "dropped: past max objections"
        );
    }

    #[test]
    fn trim_tail_handles_utf8_boundaries() {
        let t = trim_tail(&"héllo ".repeat(100), 25);
        assert!(t.starts_with("[…]\n") && t.len() <= 35);
        assert_eq!(trim_tail("short", 10), "short");
    }

    #[test]
    fn git_snapshot_isolates_checker_mutations_without_touching_ignored_vendor() {
        let dir = temp_dir("git-iso");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        git(&dir, &["init", "-q"]);
        fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(dir.join("tracked.txt"), "orig\n").unwrap();
        fs::write(dir.join("author.txt"), "v1\n").unwrap();
        git(&dir, &["add", ".gitignore", "tracked.txt", "author.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::write(dir.join("node_modules/pkg/big.bin"), vec![42u8; 4096]).unwrap();

        let start = capture_start_state(&dir, &[]);
        fs::write(dir.join("author.txt"), "v2-author\n").unwrap();
        fs::write(dir.join("new_author.txt"), "created-by-author\n").unwrap();

        let (touched, diff_stat) = summarize_author_changes(&dir, &start, &[]);
        assert!(
            touched.contains(&PathBuf::from("author.txt")),
            "{touched:?}"
        );
        assert!(
            touched.contains(&PathBuf::from("new_author.txt")),
            "{touched:?}"
        );
        assert!(diff_stat.contains("author.txt"), "{diff_stat}");

        let snap = WorkspaceSnapshot::capture(&dir, &[], &touched, snap_dir.clone()).unwrap();
        assert!(snap_dir.join("files/author.txt").exists() && snap_dir.join("files/new_author.txt").exists());
        assert!(!snap_dir.join("files/tracked.txt").exists() && !snap_dir.join("files/node_modules").exists());

        fs::write(dir.join("tracked.txt"), "checker-broke-tracked\n").unwrap();
        fs::write(dir.join("author.txt"), "checker-broke-author\n").unwrap();
        fs::remove_file(dir.join("new_author.txt")).unwrap();
        fs::write(dir.join("checker_junk.txt"), "junk\n").unwrap();
        git(&dir, &["add", "tracked.txt"]);

        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(
            failed.is_empty() && !fixed.is_empty(),
            "{fixed:?} {failed:?}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("tracked.txt")).unwrap(),
            "orig\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("author.txt")).unwrap(),
            "v2-author\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("new_author.txt")).unwrap(),
            "created-by-author\n"
        );
        assert!(!dir.join("checker_junk.txt").exists());
        assert_eq!(
            fs::read(dir.join("node_modules/pkg/big.bin"))
                .unwrap()
                .len(),
            4096
        );

        let (fixed2, failed2) = snap.restore(&dir, &[]);
        assert!(fixed2.is_empty() && failed2.is_empty());
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_summarize_detects_author_committed_changes() {
        let dir = temp_dir("git-author-commit");
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "v1\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        let start = capture_start_state(&dir, &[]);
        fs::write(dir.join("a.txt"), "v2\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "author commit"]);

        let (touched, stat) = summarize_author_changes(&dir, &start, &[]);
        assert!(touched.contains(&PathBuf::from("a.txt")), "{touched:?}");
        assert!(stat.contains("a.txt"), "{stat}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_snapshot_rolls_back_checker_commit_and_deleted_tracked_file() {
        let dir = temp_dir("git-commit-rb");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("keep.txt"), "keep\n").unwrap();
        fs::write(dir.join("drop.txt"), "drop\n").unwrap();
        git(&dir, &["add", "keep.txt", "drop.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        fs::remove_file(dir.join("drop.txt")).unwrap();

        let snap =
            WorkspaceSnapshot::capture(&dir, &[], &[PathBuf::from("drop.txt")], snap_dir.clone())
                .unwrap();
        fs::write(dir.join("drop.txt"), "recreated\n").unwrap();
        fs::write(dir.join("keep.txt"), "mutated\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "checker rogue commit"]);

        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(failed.is_empty() && fixed.contains(&"HEAD".to_string()));
        assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "keep\n");
        assert!(!dir.join("drop.txt").exists());
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_snapshot_handles_unborn_repo_without_head() {
        let dir = temp_dir("git-unborn");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "author\n").unwrap();
        let snap =
            WorkspaceSnapshot::capture(&dir, &[], &[PathBuf::from("a.txt")], snap_dir.clone())
                .unwrap();
        fs::write(dir.join("a.txt"), "corrupt\n").unwrap();
        fs::write(dir.join("extra.txt"), "junk\n").unwrap();
        let (_, failed) = snap.restore(&dir, &[]);
        assert!(failed.is_empty());
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "author\n");
        assert!(!dir.join("extra.txt").exists());
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn nongit_snapshot_restores_files_dirs_modes_and_replaces_checker_symlinks() {
        let dir = temp_dir("nongit-iso");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        fs::write(dir.join("out.txt"), "answer\n").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/keep.txt"), "keep\n").unwrap();
        File::open(dir.join("out.txt"))
            .unwrap()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .unwrap();

        let snap = WorkspaceSnapshot::capture(&dir, &[], &[], snap_dir.clone()).unwrap();
        fs::write(dir.join("out.txt"), "broken").unwrap();
        fs::remove_dir_all(dir.join("sub")).unwrap();
        std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("sub")).unwrap();
        fs::write(dir.join("extra.txt"), "x").unwrap();
        fs::create_dir(dir.join("extra_dir")).unwrap();
        fs::write(dir.join("extra_dir/y"), "y").unwrap();

        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(failed.is_empty() && !fixed.is_empty());
        assert_eq!(fs::read_to_string(dir.join("out.txt")).unwrap(), "answer\n");
        assert_eq!(
            mode(&fs::symlink_metadata(dir.join("out.txt")).unwrap()) & 0o777,
            0o755
        );
        assert!(fs::symlink_metadata(dir.join("sub")).unwrap().is_dir());
        assert_eq!(
            fs::read_to_string(dir.join("sub/keep.txt")).unwrap(),
            "keep\n"
        );
        assert!(!dir.join("extra.txt").exists() && !dir.join("extra_dir").exists());
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nongit_summarize_changes_reports_created_changed_and_removed() {
        let dir = temp_dir("nongit-summary");
        fs::write(dir.join("a.txt"), "old\n").unwrap();
        fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        let start = capture_start_state(&dir, &[]);
        fs::write(dir.join("a.txt"), "updated-longer\n").unwrap();
        fs::remove_file(dir.join("gone.txt")).unwrap();
        fs::write(dir.join("new.txt"), "hi\n").unwrap();

        let (touched, stat) = summarize_author_changes(&dir, &start, &[]);
        assert!(touched.contains(&PathBuf::from("a.txt")));
        assert!(touched.contains(&PathBuf::from("gone.txt")));
        assert!(touched.contains(&PathBuf::from("new.txt")));
        assert_eq!(touched.len(), 3);
        assert!(stat.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fork_checker_prefix_shares_root_and_manifest_and_strips_author_monologue() {
        let dir = temp_dir("prefix-fork");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let author = sessions::create(&core, dir.display().to_string()).unwrap();
        let manifest = open_max_core::registry::Registry::builtin_only().to_manifest();
        sessions::save_manifest(&core, &author.id, &manifest);
        let msgs = vec![
            ChatMessage::system("FROZEN_SYSTEM_PREFIX"),
            ChatMessage::user("LITERAL_USER_TASK"),
            ChatMessage::assistant(Some("PERSUASIVE_AUTHOR_MONOLOGUE".into()), None),
        ];
        let mut persisted = 0;
        assert!(sessions::save_messages(
            &core,
            &author.id,
            &msgs,
            &mut persisted,
            true
        ));

        let child_id = fork_checker_prefix(&core, &author.id).expect("fork must succeed");
        assert_ne!(child_id, author.id);
        let meta = sessions::meta(&core, &child_id).unwrap();
        assert_eq!(
            meta.forked_from.as_ref().and_then(|f| f.root_id.as_deref()),
            Some(author.id.as_str())
        );
        assert!(sessions::load_manifest(&core, &child_id).is_some());

        let child_msgs = sessions::load_messages(&core, &child_id).unwrap().unwrap();
        assert_eq!(child_msgs.len(), 2);
        assert_eq!(
            child_msgs[0].content.as_deref(),
            Some("FROZEN_SYSTEM_PREFIX")
        );
        assert_eq!(child_msgs[1].content.as_deref(), Some("LITERAL_USER_TASK"));
        assert!(!child_msgs.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("PERSUASIVE"))));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn is_dead_tree_detects_missing_root_and_wiped_deliverables() {
        let dir = temp_dir("dead-tree");
        assert!(is_dead_tree(&dir.join("missing"), &[], 1));
        fs::write(dir.join("out.txt"), "ok\n").unwrap();
        let pre = vec![PathBuf::from("out.txt")];
        assert!(!is_dead_tree(&dir, &pre, 0));
        fs::write(dir.join("out.txt"), "").unwrap();
        assert!(is_dead_tree(&dir, &pre, 0));
        assert!(!is_dead_tree(&dir, &pre, 1));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn checker_prompt_omits_task_when_forked_and_includes_cmd_id_protocol() {
        let forked = format_checker_prompt(None, &["a.rs".into()], " a.rs | 2 +-");
        assert!(
            !forked.contains("The request:")
                && forked.contains("OBJECTION [CMD_N]:")
                && forked.contains("a.rs | 2 +-")
        );
        let fallback = format_checker_prompt(Some("do X"), &[], "");
        assert!(fallback.contains("The request:\ndo X") && fallback.contains("(none)"));
    }

    #[test]
    fn handback_prompt_formats_cmd_id_exit_and_output_tail() {
        let objs = vec![(
            RecordedCmd {
                id: 2,
                command: "grep -q two out.txt".into(),
                ok: false,
                exit_code: Some(1),
                output_tail: "one".into(),
            },
            "expected two in out.txt".into(),
        )];
        let msg = format_handback_prompt(&objs);
        assert!(
            msg.contains("[CMD_2] (exit 1): expected two in out.txt")
                && msg.contains("`grep -q two out.txt`")
                && msg.contains("one")
        );
    }

    #[test]
    fn max_files_constant_matches_contract() {
        assert_eq!(MAX_FILES, 50_000);
        assert!(CheckOptions::default().recovery && CheckOptions::default().effort.is_none());
    }

    #[test]
    fn snap_guard_removes_directory_unless_disarmed() {
        let d = temp_dir("cleanup-drop");
        let (s1, s2) = (d.join("s1"), d.join("s2"));
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();
        drop(SnapGuard(Some(s1.clone())));
        assert!(!s1.exists());
        {
            let mut c = SnapGuard(Some(s2.clone()));
            c.0 = None;
        }
        assert!(s2.exists());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn git_status_parser_skips_rename_source_path() {
        let dir = temp_dir("git-rename");
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("old.txt"), "content\n").unwrap();
        git(&dir, &["add", "old.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        git(&dir, &["mv", "old.txt", "new.txt"]);
        let st = git_status_map(&dir).unwrap();
        assert!(st.contains_key(Path::new("new.txt")) && !st.contains_key(Path::new("old.txt")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn is_git_root_rejects_nested_subdirectory() {
        let dir = temp_dir("git-subdir");
        git(&dir, &["init", "-q"]);
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();
        assert!(is_git_root(&dir) && !is_git_root(&sub));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_exit_code_reads_exit_prefix_and_handles_signals() {
        assert_eq!(parse_exit_code(true, "x"), Some(0));
        assert_eq!(
            parse_exit_code(false, "exit code 127\nnot found"),
            Some(127)
        );
        assert_eq!(parse_exit_code(false, "killed by signal 9 (SIGKILL)"), None);
    }

    #[test]
    fn is_mutating_bash_distinguishes_dev_null_and_stderr_redirects() {
        assert!(is_mutating_bash("echo hi > out.txt"));
        assert!(is_mutating_bash("rm -f tmp.txt"));
        assert!(is_mutating_bash("sed -i 's/a/b/' file.txt"));
        assert!(!is_mutating_bash("pytest -q 2>&1"));
        assert!(!is_mutating_bash("grep -q x out.txt >/dev/null 2>&1"));
    }

    #[test]
    fn verify_objections_drops_empty_command() {
        let cmds = vec![RecordedCmd {
            id: 1,
            command: "   ".into(),
            ok: false,
            exit_code: Some(1),
            output_tail: String::new(),
        }];
        let (kept, verdicts) = verify_objections(&[(1, "bad".into())], &cmds);
        assert!(kept.is_empty() && verdicts[0]["verdict"] == "dropped: empty command");
    }

    #[test]
    fn bytes_to_rel_path_rejects_absolute_empty_and_traversal() {
        assert!(bytes_to_rel_path(b"").is_none());
        assert!(bytes_to_rel_path(b"/etc/passwd").is_none());
        assert!(bytes_to_rel_path(b"../escape").is_none());
        assert_eq!(
            bytes_to_rel_path(b"src/lib.rs"),
            Some(PathBuf::from("src/lib.rs"))
        );
    }

    #[test]
    fn resolve_checker_effort_downshifts_high_to_medium_and_honors_explicit() {
        let dir = temp_dir("effort");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = "http://127.0.0.1:1/v1".into();
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(128_000);
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
        assert_eq!(
            resolve_checker_effort(&core, None),
            Some(Some(ReasoningEffort::Medium))
        );
        assert_eq!(
            resolve_checker_effort(&core, Some(Some(ReasoningEffort::High))),
            None
        );
        assert_eq!(
            resolve_checker_effort(&core, Some(Some(ReasoningEffort::Low))),
            Some(Some(ReasoningEffort::Low))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rerun_cmd_captures_pass_and_fail_exit_codes() {
        let dir = temp_dir("rerun");
        let quit = Notify::new();
        let mark = ProcMark::new("test-rerun".into(), dir.join(".rerun.mark"));
        let (ok, code, out) = rerun_cmd(&dir, "echo hi_ok", &mark, &quit).await.unwrap();
        assert!(ok && code == Some(0) && out.contains("hi_ok"));
        let (ok2, code2, out2) = rerun_cmd(&dir, "echo fail_msg >&2; exit 7", &mark, &quit)
            .await
            .unwrap();
        assert!(!ok2 && code2 == Some(7) && out2.contains("fail_msg"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn nongit_snapshot_non_empty_files_tracks_only_positive_size_files() {
        let dir = temp_dir("non-empty");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        fs::write(dir.join("empty.txt"), "").unwrap();
        fs::write(dir.join("full.txt"), "data").unwrap();
        let snap = WorkspaceSnapshot::capture(&dir, &[], &[], snap_dir.clone()).unwrap();
        assert_eq!(snap.non_empty_files(), vec![PathBuf::from("full.txt")]);
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_snapshot_preserves_author_symlinks_and_dirs_on_restore() {
        let dir = temp_dir("symlink-preserve");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        fs::write(dir.join("target.txt"), "hello").unwrap();
        symlink("target.txt", dir.join("link.txt")).unwrap();
        let snap = WorkspaceSnapshot::capture(&dir, &[], &[], snap_dir.clone()).unwrap();
        let (fixed, failed) = snap.restore(&dir, &[]);
        assert!(fixed.is_empty() && failed.is_empty(), "unchanged symlink must not be deleted or flagged: {fixed:?} {failed:?}");
        assert_eq!(fs::read_link(dir.join("link.txt")).unwrap(), PathBuf::from("target.txt"));
        fs::remove_file(dir.join("link.txt")).unwrap();
        let (fixed2, failed2) = snap.restore(&dir, &[]);
        assert!(failed2.is_empty() && fixed2.iter().any(|p| p == "link.txt"), "{fixed2:?} {failed2:?}");
        assert_eq!(fs::read_link(dir.join("link.txt")).unwrap(), PathBuf::from("target.txt"));
        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_skip_rejects_compound_passive_and_compound_mutating_bash() {
        assert!(!is_unmasked_verification_bash("git status && git diff --stat"));
        assert!(!is_unmasked_verification_bash("ls && cat out.txt"));
        assert!(!is_unmasked_verification_bash("cargo test || echo failed"));
        assert!(!is_unmasked_verification_bash("cargo test; echo done"));
        assert!(!is_unmasked_verification_bash("cargo test | grep ok"));
        assert!(!is_unmasked_verification_bash("cargo test | sort"));
        assert!(!is_unmasked_verification_bash("cargo test | grep pipefail"));
        assert!(!is_unmasked_verification_bash("! cargo test"));
        assert!(!is_unmasked_verification_bash("set -o pipefail"));
        assert!(!is_unmasked_verification_bash("set -o pipefail && git status"));
        assert!(!is_unmasked_verification_bash("set +o pipefail && cargo test | grep ok"));
        assert!(!is_unmasked_verification_bash("echo $(cargo test)"));
        assert!(is_unmasked_verification_bash("set -o pipefail && cargo test | grep ok"));
        assert!(is_unmasked_verification_bash("set -euo pipefail && cargo test | grep ok"));
        assert!(is_mutating_bash("cd sub && rm -f foo.rs"));
        assert!(is_mutating_bash("cd sub && sed -i 's/a/b/' x.rs"));
        assert!(!is_unmasked_verification_bash("cd sub && rm -f foo.rs"));
        assert!(is_unmasked_verification_bash("cd sub && cargo test"));
    }

    #[test]
    fn clean_skip_accepts_quoted_multiline_heredoc_temp_and_feeder_pipes() {
        // 1. Semicolons, parens, and `>` inside quotes are literal arguments, not shell operators.
        let quoted_py = r#"python3 -c "import a; print(f(x)); assert x > 0""#;
        assert!(!is_mutating_bash(quoted_py));
        assert!(is_unmasked_verification_bash(quoted_py));

        // 2. Multi-line quoted inline scripts.
        let multiline_py = "python3 -c \"\nimport a\nassert f(1) == 2\n\"";
        assert!(!is_mutating_bash(multiline_py));
        assert!(is_unmasked_verification_bash(multiline_py));

        // 3. Read-only stdin heredocs (single-quoted, double-quoted, unquoted, tab-stripped, node).
        let py_heredoc = "python3 - <<'EOF'\nimport a\nassert a.ok()\nEOF";
        assert!(!is_mutating_bash(py_heredoc));
        assert!(is_unmasked_verification_bash(py_heredoc));

        let node_heredoc = "node <<'EOF'\nconst assert = require('assert');\nassert.strictEqual(2 + 2, 4);\nEOF";
        assert!(!is_mutating_bash(node_heredoc));
        assert!(is_unmasked_verification_bash(node_heredoc));

        let tab_heredoc = "python3 - <<-'EOF'\n\tassert 1 > 0\n\tEOF";
        assert!(!is_mutating_bash(tab_heredoc));
        assert!(is_unmasked_verification_bash(tab_heredoc));

        let unquoted_heredoc = "python3 - <<EOF\nimport a\nassert a.ok()\nEOF";
        assert!(!is_mutating_bash(unquoted_heredoc));
        assert!(is_unmasked_verification_bash(unquoted_heredoc));

        // 4. Temp/cache cleanup before verification in `&&` chain.
        let cache_clean = "cd /app && rm -rf __pycache__ && pytest";
        assert!(!is_mutating_bash(cache_clean));
        assert!(is_unmasked_verification_bash(cache_clean));
        assert!(!is_mutating_bash("rm -rf src/__pycache__ .pytest_cache .mypy_cache /tmp/check.py && pytest"));
        assert!(is_unmasked_verification_bash("rm -rf src/__pycache__ .pytest_cache .mypy_cache /tmp/check.py && pytest"));
        assert!(!is_unmasked_verification_bash("rm -rf __pycache__"));

        // 5. Temp-path redirects and temp scratch script + run.
        let tmp_log = "make test > /tmp/openmax-scratch/tests.log 2>&1";
        assert!(!is_mutating_bash(tmp_log));
        assert!(is_unmasked_verification_bash(tmp_log));

        let tmp_script = "cat > /tmp/check.py <<'EOF' && python3 /tmp/check.py\nimport a\nassert a.ok()\nEOF";
        assert!(!is_mutating_bash(tmp_script));
        assert!(is_unmasked_verification_bash(tmp_script));
        assert!(!is_unmasked_verification_bash("cat > /tmp/check.py <<'EOF'\nassert 1 == 1\nEOF"));

        // 6. Pure literal data-feeding pipes, pipefailed file feeders, & here-strings into active binaries.
        for valid_pipe in [
            "echo '(+ 7 8)' | python3 interp.py",
            "printf '1\\n2\\n' | ./solver",
            "set -o pipefail; cat input.in | python3 solve.py",
            "set -o pipefail && cat sample.in | python3 solve.py",
            "set -euo pipefail; head -n 10 data.csv | python3 validate.py",
            "set -o pipefail && tail -n 5 data.csv | python3 validate.py",
            "python3 interp.py <<< '(+ 7 8)'",
            "set -o pipefail && echo '(+ 7 8)' | python3 interp.py | grep 15",
            "set -o pipefail && pytest 2>&1 | tee /tmp/test.log",
        ] {
            assert!(!is_mutating_bash(valid_pipe), "must not mutate: {valid_pipe}");
            assert!(is_unmasked_verification_bash(valid_pipe), "must accept: {valid_pipe}");
        }

        // 7. Multi-line `set -e` scripts vs unguarded top-level newlines.
        assert!(is_unmasked_verification_bash("set -e\ncargo test\npytest"));
        assert!(is_unmasked_verification_bash("set -euo pipefail\ncargo test | tail -n 20\npytest"));
        assert!(is_unmasked_verification_bash(
            "set -e\ncat > /tmp/check.py <<'EOF'\nassert 1 == 1\nEOF\npython3 /tmp/check.py"
        ));
        assert!(!is_unmasked_verification_bash("cargo test\necho done"));
        assert!(!is_unmasked_verification_bash("cargo test\npytest"));
    }

    #[test]
    fn clean_skip_blocks_adversarial_masking_substitutions_and_path_escapes() {
        for masked in [
            "echo \"$(cargo test)\"",
            "echo \"`cargo test`\"",
            "cat <<EOF\n$(cargo test)\nEOF",
            "echo '(+ 7 8)' | python3 interp.py | grep 15",
            "echo hi | cat",
            "cat out.txt | head -n 5",
            "pytest 2>&1 | tee /tmp/test.log",
            "set -o pipefail && cargo test | tee out.log",
            "set -e\ncargo test && echo ok\necho done",
            "set -e\nset +e\ncargo test\necho done",
            "set -e\nif cargo test\nthen\necho ok\nfi",
            "set -o pipefail && set +o pipefail && cargo test | grep ok",
            "cargo test && sed -i 's/a/b/' x.rs",
            "cargo test && rm -f foo.rs",
            "cat > out.txt <<'EOF'\nhello\nEOF",
            "patch -p1 <<'EOF'\n--- a\n+++ b\nEOF",
            "export PYTHONPATH=.",
            ":",
            "python3 -c \"unterminated",
            "python3 - <<'EOF'\nunterminated",
        ] {
            assert!(
                !is_unmasked_verification_bash(masked),
                "must reject: {masked}"
            );
        }

        for mutating in [
            "make test > /tmp/../out.log",
            "rm -rf /tmp/../foo.rs",
            "rm -rf __pycache__/../src",
            "rm -rf __pycache__ foo.rs",
            "rm -rf /tmp/",
            "\\rm -f foo.rs",
            "'rm' -f foo.rs",
            "git \"reset\" --hard",
            "git -C sub reset --hard",
            "sed '-i' 's/a/b/' file.txt",
            "cat > out.txt <<'EOF'\nhi\nEOF",
            "patch -p1 <<'EOF'\ndiff\nEOF",
            "pytest &> out.log",
            "pytest >| out.txt",
            "set -o pipefail && cargo test | tee out.log",
        ] {
            assert!(is_mutating_bash(mutating), "must be mutating: {mutating}");
        }
    }

    #[test]
    fn clean_skip_evaluates_trailing_verify_and_ignores_read_misses_and_passive_exit1_probes() {
        // 8a. Read-only exploration misses (`read_file`/`glob`/`grep`/`list_dir`) do not latch `unres`.
        let with_read_miss = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "tool_start", "call_id": "r1", "name": "read_file", "args": {"path": "optional.toml"}}),
            json!({"type": "tool_end", "call_id": "r1", "ok": false, "output": "not found"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
            json!({"type": "tool_start", "call_id": "g1", "name": "glob", "args": {"pattern": "*.missing"}}),
            json!({"type": "tool_end", "call_id": "g1", "ok": false, "output": "no matches"}),
            json!({"type": "tool_start", "call_id": "s1", "name": "grep", "args": {"pattern": "TODO"}}),
            json!({"type": "tool_end", "call_id": "s1", "ok": false, "output": "no matches"}),
            json!({"type": "tool_start", "call_id": "d1", "name": "list_dir", "args": {"path": "missing_dir"}}),
            json!({"type": "tool_end", "call_id": "d1", "ok": false, "output": "no such dir"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&with_read_miss, true).can_skip());

        // 8b. Non-assertion exit-1 lookup probes (`grep`/`rg`/`pgrep` without `-q`/`-l`) after
        // passing verify do not wipe `ver` or poison `unres`.
        for probe in [
            "grep -rn \"TODO\" src/",
            "rg \"FIXME\" src/",
            "pgrep -f my_daemon",
        ] {
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
                json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": probe}}),
                json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 1"}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            assert!(
                evaluate_clean_skip(&log, true).can_skip(),
                "exit-1 passive probe after verify must keep clean_skip: {probe}"
            );
        }

        // Exit code 2 (actual grep error), failing test runner, or probe after unverified edit MUST NOT skip.
        let grep_exit2 = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "grep -q x missing"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 2"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&grep_exit2, true).can_skip());

        let probe_after_unverified_edit = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
            json!({"type": "tool_start", "call_id": "e2", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e2", "ok": true, "output": "edited again"}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "rg TODO src/"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 1"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&probe_after_unverified_edit, true).can_skip());

        // 8c. Mutate-then-verify `&&` chain sets both `mut_` and `ver`; verify-then-mutate wipes `ver`.
        let mutate_then_verify = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "sed -i 's/a/b/' x.rs && cargo test"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&mutate_then_verify, true).can_skip());

        let verify_then_mutate = ev_lines(&[
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "cargo test && sed -i 's/a/b/' x.rs"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(!evaluate_clean_skip(&verify_then_mutate, true).can_skip());
    }

    #[test]
    fn clean_skip_rejects_unpipefailed_file_feeders_and_failed_assertions() {
        // File/external feeder pipelines without `pipefail` can silently hide missing inputs.
        for unpipefailed in [
            "cat missing.in | python3 solve.py",
            "head -n 10 data.csv | python3 validate.py",
            "tail -n 5 data.csv | python3 validate.py",
            "sed 's/a/b/' data.csv | python3 validate.py",
            "awk '{print $1}' data.csv | python3 validate.py",
            "jq '.[]' data.json | python3 validate.py",
            "echo hi < missing.in | python3 solve.py",
            "set -o pipefail; cargo test; echo done",
            "set -o pipefail; set +o pipefail; cat input.in | python3 solve.py",
            "set -e; cat missing.in | python3 solve.py",
        ] {
            assert!(
                !is_unmasked_verification_bash(unpipefailed),
                "un-pipefailed feeder / masked command must not verify: {unpipefailed}"
            );
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "solve.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": unpipefailed}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": ""}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            assert!(
                !evaluate_clean_skip(&log, true).can_skip(),
                "un-pipefailed feeder must not allow clean-skip: {unpipefailed}"
            );
        }

        // Enabling `pipefail` before file feeders counts as clean verification when exit 0.
        for pipefailed in [
            "set -o pipefail; cat input.in | python3 solve.py",
            "set -euo pipefail; cat input.in | python3 solve.py",
            "set -o pipefail && cat input.in | python3 solve.py",
        ] {
            assert!(
                is_unmasked_verification_bash(pipefailed),
                "pipefailed feeder must verify: {pipefailed}"
            );
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "solve.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": pipefailed}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            assert!(
                evaluate_clean_skip(&log, true).can_skip(),
                "pipefailed feeder must allow clean-skip: {pipefailed}"
            );
        }

        // Failed assertions exiting 1 after a passing test MUST clear verification and stay unresolved.
        for failed_assert in [
            "diff -q a b",
            "diff -q expected.txt actual.txt",
            "diff expected.txt actual.txt",
            "cmp expected.bin actual.bin",
            "test -f report.csv",
            "[ -f report.csv ]",
            "[[ -f report.csv ]]",
            "grep -q expected report.csv",
            "grep -iq expected report.csv",
            "grep --quiet expected report.csv",
            "grep --silent expected report.csv",
            "grep -l expected report.csv",
            "grep -L expected report.csv",
            "rg -q expected report.csv",
            "rg -l expected report.csv",
            "pgrep -q my_daemon",
        ] {
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
                json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": failed_assert}}),
                json!({"type": "tool_end", "call_id": "b2", "ok": false, "output": "exit code 1"}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            let audit = evaluate_clean_skip(&log, true);
            assert!(
                !audit.can_skip() && !audit.verified_after_last_edit && audit.unresolved_failure,
                "failed exit-1 assertion must invalidate clean-skip: {failed_assert} -> {audit:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_snapshot_restores_staged_index_ignored_files_and_dir_modes() {
        let dir = temp_dir("git-index-ignored-modes");
        let snap_dir = dir.parent().unwrap().join(format!(
            "{}-snap",
            dir.file_name().unwrap().to_string_lossy()
        ));
        git(&dir, &["init", "-q"]);
        fs::write(dir.join(".gitignore"), ".env\nout/\n.openmax/\n").unwrap();
        fs::write(dir.join("tracked.txt"), "base\n").unwrap();
        fs::write(dir.join("clean.txt"), "clean\n").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/a.txt"), "a\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // Stage one version while working tree has a different version + local ignored .env + ignored dir deliverable
        // + skipped .openmax/ session dir + project file named `git-index` + explicit dir mode.
        fs::write(dir.join("tracked.txt"), "staged\n").unwrap();
        git(&dir, &["add", "tracked.txt"]);
        fs::write(dir.join("tracked.txt"), "working\n").unwrap();
        fs::write(dir.join("git-index"), "project-file-not-git-index\n").unwrap();
        fs::write(dir.join(".env"), "SECRET=orig\n").unwrap();
        fs::create_dir(dir.join("out")).unwrap();
        fs::write(dir.join("out/deliverable.txt"), "artifact\n").unwrap();
        fs::create_dir_all(dir.join(".openmax/sessions")).unwrap();
        fs::write(dir.join(".openmax/sessions/s1.jsonl"), "{\"ok\":true}\n").unwrap();
        let skip = vec![dir.join(".openmax")];
        assert!(set_dir_mode(&dir.join("sub"), 0o750));

        let snap = WorkspaceSnapshot::capture(&dir, &skip, &[], snap_dir.clone()).unwrap();

        // Checker corrupts index/HEAD, replaces clean tracked file with symlink to skipped session file,
        // mutates ignored .env, deletes out/deliverable.txt, adds out/rogue.txt, and chmods sub to 0o777.
        fs::remove_file(dir.join("clean.txt")).unwrap();
        symlink(dir.join(".openmax/sessions/s1.jsonl"), dir.join("clean.txt")).unwrap();
        fs::write(dir.join(".env"), "SECRET=corrupt\n").unwrap();
        let _ = fs::remove_file(dir.join("out/deliverable.txt"));
        fs::write(dir.join("out/rogue.txt"), "extra\n").unwrap();
        assert!(set_dir_mode(&dir.join("sub"), 0o777));
        git(&dir, &["add", "tracked.txt"]);
        git(&dir, &["commit", "-q", "-m", "rogue checker commit"]);

        let (_fixed, failed) = snap.restore(&dir, &skip);
        assert!(failed.is_empty(), "restore failed: {failed:?}");
        assert_eq!(fs::read_to_string(dir.join("tracked.txt")).unwrap(), "working\n");
        assert!(
            !fs::symlink_metadata(dir.join("clean.txt")).unwrap().file_type().is_symlink(),
            "checker symlink pointing to skipped path must be removed and restored"
        );
        assert_eq!(fs::read_to_string(dir.join("clean.txt")).unwrap(), "clean\n");
        let staged = String::from_utf8(run_git(&dir, &["show", ":tracked.txt"], None).unwrap()).unwrap();
        assert_eq!(staged, "staged\n", "staged index content must survive checker commit/reset");
        assert_eq!(
            fs::read_to_string(dir.join("git-index")).unwrap(),
            "project-file-not-git-index\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join(".openmax/sessions/s1.jsonl")).unwrap(),
            "{\"ok\":true}\n",
            "skipped ignored .openmax dir must never be deleted or modified"
        );
        assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), "SECRET=orig\n");
        assert_eq!(fs::read_to_string(dir.join("out/deliverable.txt")).unwrap(), "artifact\n");
        assert!(!dir.join("out/rogue.txt").exists(), "checker-added file in ignored dir must be removed");
        assert_eq!(mode(&fs::symlink_metadata(dir.join("sub")).unwrap()) & 0o777, 0o750);

        let _ = fs::remove_dir_all(&snap_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_temp_and_cache_paths_fail_closed_on_shell_expansions() {
        for unsafe_tmp in [
            "/tmp/$VAR",
            "/tmp/${VAR}",
            "/var/tmp/$OUT",
            "/tmp/{a,../src}",
            "/tmp/{a,b}",
            "/tmp/`id`",
            "/tmp/$(id)",
            "/tmp/*",
            "/tmp/.?/src",
            "/tmp/[.][.]/src",
            "/tmp/.",
            "/tmp/./",
            "/tmp///",
            "/tmp/a\\b",
            "/tmp/~root",
        ] {
            assert!(
                !is_safe_temp_path(unsafe_tmp),
                "is_safe_temp_path must fail closed: {unsafe_tmp}"
            );
        }
        assert!(is_safe_temp_path("/tmp/check.py"));
        assert!(is_safe_temp_path("/tmp/my dir/tests.log"));
        assert!(is_safe_temp_path("/var/tmp/openmax-scratch/run.log"));

        for unsafe_cache in [
            "__pycache__/$VAR",
            "__pycache__/${VAR}",
            "src/__pycache__/$VAR",
            "$DIR/__pycache__",
            "__pycache__/{a,../src}",
            "{a,b}/__pycache__",
            "__pycache__/`id`",
            "__pycache__/*",
            "__pycache__/.?/src",
            "__pycache__/[.][.]/src",
            "~/.pytest_cache",
        ] {
            assert!(
                !is_safe_cache_path(unsafe_cache),
                "is_safe_cache_path must fail closed: {unsafe_cache}"
            );
        }
        assert!(is_safe_cache_path("__pycache__"));
        assert!(is_safe_cache_path("src/__pycache__/mod.pyc"));
        assert!(is_safe_cache_path(".pytest_cache/"));
        assert!(is_safe_cache_path(".mypy_cache"));

        for mutating in [
            "rm -rf /tmp/$VAR",
            "rm -rf \"/tmp/$VAR\"",
            "rm -rf /tmp/\"$VAR\"",
            "rm -rf \"/tmp/\"\"$VAR\"",
            "rm -rf '/tmp/$VAR'",
            "rm -rf \"/tmp/\\$VAR\"",
            "rm -rf /tmp/{a,../src}",
            "rm -rf __pycache__/$VAR",
            "rm -rf \"__pycache__/$VAR\"",
            "rm -rf __pycache__/\"$VAR\"",
            "rm -rf __pycache__/{a,../src}",
            "make test > /tmp/$OUT",
            "make test > \"/tmp/$OUT\"",
            "make test > /tmp/\"$OUT\"",
            "make test > /tmp/{a,../src}",
            "set -o pipefail && pytest 2>&1 | tee /tmp/$LOG",
            "rm -rf /tmp/$'\\x2e\\x2e/src'",
            "rm -rf /tmp/'/../foo bar'",
            "rm -rf /tmp/..\"\"/src",
            "rm -rf \"/tmp/foo bar\"/../src",
            "rm -rf \"/tmp/foo bar\"\"$VAR\"",
            "rm -rf /tmp/.",
            "rm -rf /tmp/*",
            "rm -rf __pycache__/*",
        ] {
            assert!(
                is_mutating_bash(mutating),
                "must fail closed as mutating: {mutating}"
            );
            assert!(
                !is_unmasked_verification_bash(mutating),
                "must fail closed as non-verifying: {mutating}"
            );
        }

        // Literal quoted temp path without expansions remains safe.
        assert!(!is_mutating_bash("make test > \"/tmp/my dir/tests.log\" 2>&1"));
        assert!(is_unmasked_verification_bash("make test > \"/tmp/my dir/tests.log\" 2>&1"));
        // Quoted `$VAR` inside a non-mutating verification script still verifies cleanly.
        assert!(!is_mutating_bash("python3 -c \"print('$HOME')\""));
        assert!(is_unmasked_verification_bash("python3 -c \"print('$HOME')\""));
    }

    #[test]
    fn promote_last_done_event_normalizes_capped_stop_reason_to_stop() {
        let header = "{\"openmax_events\":1}\n";
        for reason in ["max_iterations", "budget_exhausted", "length", "unverified"] {
            let log = format!(
                "{header}{}\n{}\n",
                json!({"session_id": "s1", "type": "done", "stop_reason": "stop"}),
                json!({"session_id": "s1", "type": "done", "stop_reason": reason}),
            );
            let updated = promote_last_done_event(&log, "s1").expect("must promote capped done");
            assert_eq!(last_session_stop_reason(&updated).as_deref(), Some("stop"));
            assert!(!updated.contains(reason), "{updated}");
            assert!(updated.starts_with(header), "{updated}");
        }

        let already_stop = format!(
            "{header}{}\n",
            json!({"session_id": "s1", "type": "done", "stop_reason": "stop"}),
        );
        assert!(promote_last_done_event(&already_stop, "s1").is_none());

        let error_stop = format!(
            "{header}{}\n",
            json!({"session_id": "s1", "type": "done", "stop_reason": "error"}),
        );
        assert!(promote_last_done_event(&error_stop, "s1").is_none());

        let wrong_sid = format!(
            "{header}{}\n",
            json!({"session_id": "other", "type": "done", "stop_reason": "max_iterations"}),
        );
        assert!(promote_last_done_event(&wrong_sid, "s1").is_none());
    }

    #[test]
    fn clean_skip_fails_closed_on_command_substitution_after_verification() {
        let subst_cmds = [
            "echo \"$(rm -rf src/a.py)\"",
            "echo \"`rm src/a.py`\"",
            "echo `rm src/a.py`",
            "echo $(rm -rf src/a.py)",
            "cat <<EOF\n$(rm -rf src/a.py)\nEOF",
            "cat <<EOF\n`rm -rf src/a.py`\nEOF",
            "python3 -c \"print(1)\" && echo \"$(touch evil.txt)\"",
        ];
        for cmd in subst_cmds {
            let eff = analyze_bash_command(cmd);
            assert!(
                eff.mutated && !eff.verified_after_last_mutation,
                "command substitution must fail closed as mutating: {cmd} -> {eff:?}"
            );

            // Running any of these after a passing verification must invalidate clean-skip.
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "src/a.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
                json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": cmd}}),
                json!({"type": "tool_end", "call_id": "b2", "ok": true, "output": ""}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            let audit = evaluate_clean_skip(&log, true);
            assert!(
                !audit.can_skip() && !audit.verified_after_last_edit,
                "post-verify command substitution must invalidate clean-skip: {cmd} -> {audit:?}"
            );
        }

        // Single-quoted literals and quoted heredocs do not execute shell substitutions.
        for safe in [
            "python3 -c 'print(\"$(not_a_subst)\")'",
            "python3 - <<'EOF'\nprint(\"$(not_a_subst)\")\nEOF",
        ] {
            let eff = analyze_bash_command(safe);
            assert!(
                !eff.mutated && eff.verified_after_last_mutation,
                "quoted literal must remain non-mutating and verifying: {safe} -> {eff:?}"
            );
        }
    }

    #[test]
    fn has_workspace_redirect_catches_redirect_amp_filename_bypasses() {
        for bypass in [
            "python3 gen.py >&1_out.py",
            "python3 gen.py >&-out.py",
            "python3 gen.py >&--",
            "python3 gen.py >&1-out.py",
            "python3 gen.py >& 1_out.py",
            "python3 gen.py >& -out.py",
            "python3 gen.py >&",
            "python3 gen.py 2>&1>out.txt",
        ] {
            assert!(
                is_mutating_bash(bypass),
                "`>&` file redirect bypass must be detected as mutating: {bypass}"
            );
            assert!(
                !is_unmasked_verification_bash(bypass),
                "`>&` file redirect bypass must not count as clean verify: {bypass}"
            );

            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "gen.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "passed"}),
                json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": bypass}}),
                json!({"type": "tool_end", "call_id": "b2", "ok": true, "output": ""}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            let audit = evaluate_clean_skip(&log, true);
            assert!(
                !audit.can_skip() && !audit.verified_after_last_edit,
                "post-verify `>&` redirect must invalidate clean-skip: {bypass} -> {audit:?}"
            );
        }

        // Valid fd duplications, closes, and safe targets remain non-mutating.
        for safe in [
            "pytest -q 2>&1",
            "pytest -q 2>&-",
            "pytest -q 2>&1-",
            "pytest -q 2>& 1",
            "pytest -q 2>&10",
            "pytest -q >&/dev/null",
            "pytest -q >&/tmp/test.log",
            "pytest -q >&1>/dev/null",
        ] {
            assert!(
                !is_mutating_bash(safe),
                "valid fd dup / safe redirect must not be mutating: {safe}"
            );
            assert!(
                is_unmasked_verification_bash(safe),
                "valid fd dup / safe redirect must remain verifying: {safe}"
            );
        }
    }

    #[test]
    fn cd_temp_dir_tracks_relative_redirects_without_workspace_escape() {
        // Relative redirects after `cd /tmp/... &&` write into /tmp, NOT the workspace.
        for non_mut in [
            "cd /tmp/openmax-scratch && cat > verify_final.py <<'PY'\nassert True\nPY",
            "cd /tmp/openmax-scratch && cat > verify_final.py <<'PY' && python3 verify_final.py\nassert True\nPY",
            "cd /tmp && cat > scratch.log",
            "cd /tmp; cat > a.log; cat > b.log",
            "mkdir -p /tmp/openmax-scratch && cd /tmp/openmax-scratch && mkdir -p sub && cd sub && cat > run.py <<'PY'\nprint(1)\nPY",
            "set -e\ncd /tmp/openmax-scratch\ncat > verify.py <<'PY'\nassert 1 == 1\nPY\npython3 verify.py",
            "cd /var/tmp/openmax-check && touch note.txt && rm -f note.txt",
        ] {
            assert!(
                !is_mutating_bash(non_mut),
                "temp-cwd redirect/file op must NOT be classified as workspace mutation: {non_mut}"
            );
        }

        // Any escape (`..`), absolute workspace path, dynamic `$VAR`, unguarded `;`,
        // subshell exit, pipe-local `cd`, or `cd` back to workspace MUST still be mutating!
        for mutating in [
            "cd /tmp && cat > ../workspace/x",
            "cd /tmp/openmax-scratch && cat > ../../app/out.txt",
            "cd /tmp/openmax-scratch && cat > /app/out.txt",
            "cd /tmp/openmax-scratch && cd .. && cat > out.txt",
            "cd /tmp/openmax-scratch && cd /app && cat > out.txt",
            "cd /tmp/openmax-scratch && cd - && cat > out.txt",
            "cd /tmp/openmax-scratch && cd && cat > out.txt",
            "cd $DIR && cat > out.txt",
            "cd \"$TMPDIR\" && cat > out.txt",
            "cd /tmp/nonexistent; cat > out.txt",
            "cd /tmp/openmax-scratch && cat > a.py; cat > leak.txt",
            "(cd /tmp && cat > a.py); cat > workspace.txt",
            "cd /tmp | cat > workspace.txt",
            "cd /tmp || cat > workspace.txt",
            "cd /tmp && rm -rf .",
            "cd /tmp && rm -rf ../app",
            // All 8+ P0 #2 `cd /tmp` workspace-mutation bypass payloads MUST be detected!
            "! cd /tmp/nonexistent && cat > evil.txt",
            "env cd /tmp && cat > evil.txt",
            "sudo cd /tmp && cat > evil.txt",
            "cd /tmp && CDPATH=/workspace cd sub && cat > evil.txt",
            "CDPATH=/workspace; cd /tmp && cd sub && cat > evil.txt",
            "pushd /tmp && pushd +1 && cat > evil.txt",
            "pushd -n /tmp && cat > evil.txt",
            "cd /tmp && builtin cd /workspace && cat > evil.txt",
            "cd /tmp; { cd /workspace; }; cat > evil.txt",
            "cd /tmp; eval 'cd /workspace'; cat > evil.txt",
            "cd /tmp; source /tmp/switch.sh; cat > evil.txt",
            "cd /tmp; . /tmp/switch.sh; cat > evil.txt",
            "false && cd /tmp; cat > evil.txt",
            "if false; then\ncd /tmp\nfi\ncat > evil.txt",
            "case x in y) cd /tmp;; esac; cat > evil.txt",
            "false && set -e; cd /tmp/nonexistent; cat > evil.txt",
            "(set -e); cd /tmp/nonexistent; cat > evil.txt",
            "set -e\ncd /tmp/nonexistent && true\ncat > evil.txt",
        ] {
            assert!(
                is_mutating_bash(mutating),
                "unsafe / escaped / unguarded redirect MUST stay mutating: {mutating}"
            );
        }

        // Writing a scratch file via `cd /tmp/openmax-scratch && cat > verify_final.py` AFTER
        // repo tests already passed must NOT falsely wipe `verified_after_last_edit`.
        let log = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "app.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "5 passed"}),
            json!({"type": "tool_start", "call_id": "b2", "name": "bash", "args": {"command": "cd /tmp/openmax-scratch && cat > verify_final.py <<'PY'\nassert True\nPY"}}),
            json!({"type": "tool_end", "call_id": "b2", "ok": true, "output": ""}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        let audit = evaluate_clean_skip(&log, true);
        assert!(
            audit.can_skip(),
            "post-pytest temp scratch write must keep clean-skip green: {audit:?}"
        );
    }

    #[test]
    fn clean_skip_high_risk_bypasses_fire_on_compaction_cuts_and_tmp_only_verify() {
        // 1. Compaction event bypasses clean-skip even when tests passed.
        let with_compaction = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "compacted", "tokens_before": 120000, "tokens_after": 28000, "compacted_messages": 24}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        let comp_audit = evaluate_clean_skip(&with_compaction, true);
        assert!(!comp_audit.can_skip() && comp_audit.compaction_reset);
        assert_eq!(comp_audit.high_risk_bypass_reason(), Some("compaction_reset"));

        // Zero-message no-op `/compact` does NOT trigger compaction bypass.
        let noop_compact = ev_lines(&[
            json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
            json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            json!({"type": "compacted", "tokens_before": 4000, "tokens_after": 4000, "compacted_messages": 0}),
            json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}),
            json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
            json!({"type": "done", "stop_reason": "stop"}),
        ]);
        assert!(evaluate_clean_skip(&noop_compact, true).can_skip());

        // Epoch milestone note in transcript also counts as compaction, while a plain user prompt does not.
        let note = |s: &str| ChatMessage {
            harness_note: true,
            ..ChatMessage::user(s)
        };
        assert!(has_compaction_milestone(&note(
            "[epoch milestone 1 | folded 8 msgs (~40000 tok)]"
        )));
        assert!(has_compaction_milestone(&note("[Epoch 1] summary")));
        assert!(!has_compaction_milestone(&ChatMessage::user(
            "[Epoch 1] train the model"
        )));

        // 2. Heavy reply cuts (>= 4) bypass clean-skip; <= 3 still clean-skip.
        let make_cuts_log = |n_cuts: usize| {
            let mut evs = vec![
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "a.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
            ];
            for _ in 0..n_cuts {
                evs.push(json!({
                    "type": "harness_note",
                    "call_id": "",
                    "text": "[reply cut: it reached max_tokens (4096) before any tool call; continue]"
                }));
            }
            evs.push(json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": "pytest -q"}}));
            evs.push(json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}));
            evs.push(json!({"type": "done", "stop_reason": "stop"}));
            ev_lines(&evs)
        };
        assert!(evaluate_clean_skip(&make_cuts_log(3), true).can_skip());
        let cut4 = evaluate_clean_skip(&make_cuts_log(4), true);
        assert!(!cut4.can_skip() && cut4.reply_cuts == 4);
        assert_eq!(cut4.high_risk_bypass_reason(), Some("heavy_reply_cuts"));

        // 3. `/tmp/...` scratch-only verification after the last edit bypasses clean-skip.
        for tmp_only in [
            "python3 /tmp/openmax-scratch/verify.py",
            "cd /tmp/openmax-scratch && cat > verify_final.py <<'PY' && python3 verify_final.py\nassert True\nPY",
            "pytest /tmp/openmax-scratch/test_self.py",
            "python3 -m pytest /tmp/openmax-scratch/test_self.py::test_ok",
            "bash /tmp/openmax-scratch/check.sh",
            "/tmp/openmax-scratch/run_check",
            "uv run python /tmp/openmax-scratch/verify.py",
            "timeout 30 python3 /tmp/check.py",
            "gtimeout 30 python3 /tmp/check.py",
        ] {
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "app.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": tmp_only}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            let audit = evaluate_clean_skip(&log, true);
            assert!(
                !audit.can_skip()
                    && audit.verified_after_last_edit
                    && !audit.substantive_verify_after_last_edit
                    && audit.high_risk_bypass_reason() == Some("tmp_scratch_verify_only"),
                "tmp-only verify must bypass clean-skip: {tmp_only} -> {audit:?}"
            );
        }

        // 4. Direct workspace deliverable execution & repo test runners STILL clean-skip
        //    (even when passing `/tmp/...` as output paths or redirecting logs to `/tmp/...`).
        for substantive in [
            "pytest -q",
            "cargo test --lib",
            "make test > /tmp/openmax-scratch/tests.log 2>&1",
            "python3 /app/foo.py",
            "python3 /app/cli.py --output /tmp/result.json",
            "cd /tmp/openmax-scratch && python3 /app/foo.py",
            "./solver --check",
            "python3 -m unittest",
            "uv run pytest -q",
        ] {
            let log = ev_lines(&[
                json!({"type": "tool_start", "call_id": "e1", "name": "edit_file", "args": {"path": "app.py"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "edited"}),
                json!({"type": "tool_start", "call_id": "b1", "name": "bash", "args": {"command": substantive}}),
                json!({"type": "tool_end", "call_id": "b1", "ok": true, "output": "ok"}),
                json!({"type": "done", "stop_reason": "stop"}),
            ]);
            let audit = evaluate_clean_skip(&log, true);
            assert!(
                audit.can_skip() && audit.substantive_verify_after_last_edit,
                "substantive verify must still clean-skip: {substantive} -> {audit:?}"
            );
        }
    }

    #[test]
    fn needs_checker_verdict_turn_detects_missing_post_tool_verdict_only_with_failing_cmd() {
        let tool_call = open_max_core::types::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: open_max_core::types::ToolCallFunction {
                name: "bash".into(),
                arguments: r#"{"command":"false"}"#.into(),
            },
            extra_content: None,
        };
        let failing_cmd = RecordedCmd {
            id: 2,
            command: "grep -q two out.txt".into(),
            ok: false,
            exit_code: Some(1),
            output_tail: "one".into(),
        };
        let passing_cmd = RecordedCmd {
            id: 1,
            command: "true".into(),
            ok: true,
            exit_code: Some(0),
            output_tail: String::new(),
        };

        // Pre-tool narration on an assistant message WITH tool_calls is NOT a final verdict!
        let mid_tool_msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("check"),
            ChatMessage::assistant(Some("Let me check out.txt".into()), Some(vec![tool_call])),
            ChatMessage::tool("c1", "exit code 1"),
        ];
        assert!(final_checker_verdict(&mid_tool_msgs).is_none());
        assert!(needs_checker_verdict_turn(
            &mid_tool_msgs,
            &[passing_cmd.clone(), failing_cmd.clone()]
        ));
        // All-passing commands never need a verdict-only synthesis turn.
        assert!(!needs_checker_verdict_turn(
            &mid_tool_msgs,
            std::slice::from_ref(&passing_cmd)
        ));

        // Once a post-tool assistant text verdict is emitted, no follow-up is needed.
        let mut finished = mid_tool_msgs.clone();
        finished.push(ChatMessage::assistant(
            Some("OBJECTION [CMD_2]: out.txt missing two".into()),
            None,
        ));
        assert_eq!(
            final_checker_verdict(&finished).as_deref(),
            Some("OBJECTION [CMD_2]: out.txt missing two")
        );
        assert!(!needs_checker_verdict_turn(
            &finished,
            std::slice::from_ref(&failing_cmd)
        ));

        let prompt = format_verdict_followup_prompt(&[passing_cmd, failing_cmd]);
        assert!(prompt.contains("Do NOT call any tools"), "{prompt}");
        assert!(prompt.contains("CMD_2 (exit 1): `grep -q two out.txt`"), "{prompt}");
        assert!(!prompt.contains("CMD_1"), "only non-zero commands should be listed: {prompt}");
    }

    async fn spawn_mock_sse_server(
        responses: Vec<String>,
    ) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let rec_clone = recorded.clone();
        let queue = Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::from(responses),
        ));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let rec = rec_clone.clone();
                let q = queue.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let Ok(n) = sock.read(&mut tmp).await else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let Ok(n) = sock.read(&mut tmp).await else { return };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(&buf[header_end..]) {
                        rec.lock().unwrap().push(v);
                    }
                    let body = q
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| {
                            "data: {\"choices\":[{\"delta\":{\"content\":\"LGTM\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into()
                        });
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/v1"), recorded)
    }

    fn mock_sse_chunks(chunks: &[Value]) -> String {
        let mut s = String::new();
        for c in chunks {
            s.push_str("data: ");
            s.push_str(&c.to_string());
            s.push_str("\n\n");
        }
        s.push_str("data: [DONE]\n\n");
        s
    }

    fn mock_bash_sse(id: &str, command: &str, out_toks: u64) -> String {
        mock_sse_chunks(&[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"bash","arguments":json!({"command":command}).to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":out_toks}}),
        ])
    }

    fn mock_text_sse(text: &str, out_toks: u64) -> String {
        mock_sse_chunks(&[
            json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":out_toks}}),
        ])
    }

    #[tokio::test]
    async fn checker_exhausting_tool_rounds_gets_guaranteed_verdict_turn_and_keeps_4096_brake() {
        let root = temp_dir("verdict-followup-e2e");
        let data_dir = root.join("data");
        let project = root.join("proj");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&project).unwrap();

        // Author writes wrong file with large output (120,000 tokens -> budget = 16,384).
        // Checker exhausts ALL 3 tool rounds (CMD_1 passes, CMD_2 fails, CMD_3 passes) with NO text reply!
        // Guaranteed verdict follow-up fires on the same checker session -> checker cites CMD_2 ->
        // verified & handed back -> author fixes out.txt -> recheck passes!
        let responses = vec![
            mock_bash_sse("a1", "printf 'one\\n' > out.txt", 119_950),
            mock_text_sse("wrote out.txt", 50),
            mock_bash_sse("c1", "true", 100),
            mock_bash_sse("c2", "grep -q two out.txt", 100),
            mock_bash_sse("c3", "ls out.txt", 100),
            mock_text_sse("OBJECTION [CMD_2]: out.txt holds one instead of two", 60),
            mock_bash_sse("h1", "printf 'two\\n' > out.txt", 80),
            mock_text_sse("fixed out.txt", 40),
        ];
        let (base_url, sent) = spawn_mock_sse_server(responses).await;

        let (core, rx) = Core::new(data_dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = base_url;
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(131_072);
            s.max_tokens = Settings::default().max_tokens;
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
        open_max_core::trust::trust_project(&data_dir, &project).unwrap();
        core.set_project_approval_mode(&project, ApprovalMode::Auto)
            .unwrap();

        let args = HeadlessArgs {
            prompts: vec!["Write 'two' to out.txt".into()],
            project: project.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: true,
            check_options: CheckOptions::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };

        let code = run(core.clone(), rx, args).await;
        assert_eq!(code, 0);
        assert_eq!(
            fs::read_to_string(project.join("out.txt")).unwrap(),
            "two\n",
            "author hand-back after guaranteed verdict turn must fix out.txt"
        );

        let reqs = sent.lock().unwrap().clone();
        assert_eq!(reqs.len(), 8, "2 author + 3 checker tool rounds + 1 verdict followup + 2 handback");
        // Bug 2 verification on the wire: even with 16,384 output budget, Turn 1 of the checker
        // preserves the 8,192 soft-checkpoint brake instead of pinning 16,384!
        assert_eq!(reqs[2]["max_tokens"], 8_192, "checker Turn 1 must keep 8,192 brake: {}", reqs[2]);
        assert_eq!(reqs[2]["reasoning_effort"], "medium", "checker downshifts High -> Medium");
        // Bug 1 verification on the wire: request 5 is the verdict-only follow-up listing CMD_2.
        let followup_msgs = reqs[5]["messages"].to_string();
        assert!(
            followup_msgs.contains("Tool rounds finished") && followup_msgs.contains("CMD_2"),
            "verdict follow-up must prompt for final verdict citing CMD_2: {followup_msgs}"
        );

        // Verify record.json captured the verdict follow-up, verified objection, and hand-back pass.
        let checks_dir = data_dir.join("checks");
        let rec_path = fs::read_dir(&checks_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("record.json"))
            .find(|p| p.exists())
            .expect("record.json must be saved");
        let rec: Value = serde_json::from_str(&fs::read_to_string(&rec_path).unwrap()).unwrap();
        assert_eq!(rec["checker_verdict_followup"], true, "{rec}");
        assert_eq!(rec["checker_max_tokens"], 16_384, "{rec}");
        assert_eq!(rec["second_look_objections"], 1, "{rec}");
        assert_eq!(rec["second_look_handback"], true, "{rec}");
        assert_eq!(rec["handback_recheck"][0]["passes"], true, "{rec}");

        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn checker_exhausting_tool_rounds_with_all_passing_cmds_skips_verdict_followup() {
        let root = temp_dir("verdict-skip-allpass-e2e");
        let data_dir = root.join("data");
        let project = root.join("proj");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&project).unwrap();

        let responses = vec![
            mock_bash_sse("a1", "printf 'one\\n' > out.txt", 2_000),
            mock_text_sse("wrote out.txt", 50),
            mock_bash_sse("c1", "true", 100),
            mock_bash_sse("c2", "true", 100),
            mock_bash_sse("c3", "true", 100),
        ];
        let (base_url, sent) = spawn_mock_sse_server(responses).await;

        let (core, rx) = Core::new(data_dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = base_url;
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(131_072);
            s.max_tokens = Settings::default().max_tokens;
        }
        open_max_core::trust::trust_project(&data_dir, &project).unwrap();
        core.set_project_approval_mode(&project, ApprovalMode::Auto)
            .unwrap();

        let args = HeadlessArgs {
            prompts: vec!["Write 'one' to out.txt".into()],
            project: project.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: true,
            check_options: CheckOptions::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };

        let code = run(core, rx, args).await;
        assert_eq!(code, 0);
        assert_eq!(
            sent.lock().unwrap().len(),
            5,
            "all-passing checker rounds must not waste an extra verdict follow-up"
        );

        let rec_path = fs::read_dir(data_dir.join("checks"))
            .unwrap()
            .flatten()
            .map(|e| e.path().join("record.json"))
            .find(|p| p.exists())
            .expect("record.json must be saved");
        let rec: Value = serde_json::from_str(&fs::read_to_string(&rec_path).unwrap()).unwrap();
        assert!(rec.get("checker_verdict_followup").is_none(), "{rec}");
        assert_eq!(rec["second_look_objections"], 0, "{rec}");

        let _ = fs::remove_dir_all(root);
    }
}
