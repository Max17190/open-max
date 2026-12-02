//! `--second-look`: OS-grounded clean-skip gate + prefix-forked `CMD_ID` critic.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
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
use open_max_core::types::{AgentEventEnvelope, ChatMessage};
use open_max_core::{hooks, providers, sessions, templates, tools};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::headless::{run_session, run_session_captured, HeadlessArgs, OutputSpool};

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
const MAX_OBJECTIONS: usize = 5;
const MARKER: &str = "OPENMAX_CHECK";
const VENDOR: &str = ".git node_modules .venv venv __pycache__ target .pnpm-store .yarn .mypy_cache .pytest_cache .tox .gradle .next .nuxt";
const MUTATE: &str = "rm mv cp mkdir touch chmod chown ln tee";
const PASSIVE: &str =
    "ls pwd cat head tail echo printf wc stat file which whoami id date true cd tree find";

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

// ── OS-grounded fast clean-skip gate (~80 lines, zero language ASTs) ────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct CleanSkipAudit {
    workspace_mutated: bool,
    verified_after_last_edit: bool,
    clean_stop: bool,
    unresolved_failure: bool,
}
impl CleanSkipAudit {
    fn can_skip(&self) -> bool {
        self.workspace_mutated
            && self.verified_after_last_edit
            && self.clean_stop
            && !self.unresolved_failure
    }
}

fn bash_segments(cmd: &str) -> Vec<&str> {
    cmd.split([';', '\n', '|', '&'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .collect()
}

fn seg_command_words(seg: &str) -> (&str, &str) {
    let mut ws = seg.split_whitespace().skip_while(|w| {
        matches!(*w, "env" | "command" | "sudo")
            || w.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
    });
    let base = ws
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");
    let sub = ws.find(|w| !w.starts_with('-')).unwrap_or("");
    (base, sub)
}

fn is_mutating_bash(cmd: &str) -> bool {
    let s = cmd.trim();
    let redir = s.contains("<<")
        || s.match_indices('>').any(|(i, _)| {
            let a = s[i + 1..].trim_start_matches('>').trim_start();
            !a.starts_with('&') && !a.starts_with("/dev/null")
        });
    if redir {
        return true;
    }
    bash_segments(s).into_iter().any(|seg| {
        let (base, sub) = seg_command_words(seg);
        has_word(MUTATE, base)
            || (base == "sed" && (seg.contains(" -i") || seg.contains("--in-place")))
            || (base == "git" && has_word("apply checkout reset clean mv rm restore add commit", sub))
    })
}

fn is_passive_segment(seg: &str) -> bool {
    let (b, sub) = seg_command_words(seg);
    if b.is_empty() {
        return true;
    }
    if b == "git" {
        return has_word("status diff log show branch rev-parse", sub);
    }
    if b == "find" {
        return !seg
            .split_whitespace()
            .any(|w| matches!(w, "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete"));
    }
    if b == "sed" {
        return seg.split_whitespace().any(|w| matches!(w, "-n" | "--quiet" | "--silent"));
    }
    has_word(PASSIVE, b)
}

fn has_unprotected_pipe(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        b == b'|'
            && bytes.get(i.wrapping_sub(1)) != Some(&b'|')
            && bytes.get(i + 1) != Some(&b'|')
    })
}

fn enables_pipefail(seg: &str) -> bool {
    if has_unprotected_pipe(seg) {
        return false;
    }
    let mut toks = seg.split_whitespace();
    if toks.next() != Some("set") {
        return false;
    }
    let rest: Vec<&str> = toks.collect();
    if rest.iter().any(|t| t.starts_with('+')) {
        return false;
    }
    rest.windows(2)
        .any(|w| w[0].starts_with('-') && w[0].ends_with('o') && w[1] == "pipefail")
}

fn is_unmasked_verification_bash(cmd: &str) -> bool {
    let norm = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.is_empty() || is_mutating_bash(cmd) {
        return false;
    }
    // Reject fallbacks (`||`), unguarded separators (`;`, newline), subshells/substitutions,
    // and backgrounding (`&`) that can mask an earlier failing verification command's exit status.
    if norm.contains("||")
        || norm.contains(';')
        || cmd.contains('\n')
        || norm.contains("$(")
        || norm.contains('`')
        || norm.contains('(')
        || norm.contains(')')
    {
        return false;
    }
    let b = norm.as_bytes();
    if b.iter().enumerate().any(|(i, &c)| {
        c == b'&'
            && !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<'))
            && !matches!(b.get(i + 1), Some(b'&' | b'>'))
    }) {
        return false;
    }
    let mut pipefail = false;
    let mut has_active_check = false;
    for raw_seg in norm.split("&&") {
        let seg = raw_seg.trim();
        if seg.is_empty() || seg.starts_with('!') {
            return false;
        }
        if seg.starts_with("set ") && seg.contains("+o") {
            pipefail = false;
            continue;
        }
        if enables_pipefail(seg) {
            pipefail = true;
            continue;
        }
        if has_unprotected_pipe(seg) && !pipefail {
            return false;
        }
        if !is_passive_segment(seg) {
            has_active_check = true;
        }
    }
    has_active_check
}

fn evaluate_clean_skip(events_log: &str, workspace_changed: bool) -> CleanSkipAudit {
    let mut pending: HashMap<String, (String, Value)> = HashMap::new();
    let (mut mut_, mut ver, mut unres, mut err) = (false, false, false, false);
    let mut stop = None;
    for ev in events_log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let cid = ev["call_id"].as_str().unwrap_or("");
        match ev["type"].as_str() {
            Some("tool_start") => {
                let nm = ev["name"].as_str().unwrap_or("").into();
                pending.insert(cid.into(), (nm, ev["args"].clone()));
            }
            Some("tool_end") => {
                let ok = ev["ok"].as_bool().unwrap_or(false);
                let out = ev["output"].as_str().unwrap_or("");
                let Some((name, args)) = pending.remove(cid) else {
                    unres |= !ok;
                    continue;
                };
                match name.as_str() {
                    "edit_file" | "write_file" => {
                        (mut_, ver, unres) = (mut_ || ok, false, !ok);
                        let vc = tools::verify_command(&args);
                        if let (true, Some(c), Some((_, r))) =
                            (ok, vc, out.split_once("\n[verify "))
                        {
                            let h = r.lines().next().unwrap_or("");
                            if h == "exit 0]" && is_unmasked_verification_bash(c) {
                                ver = true;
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
                            (ver, unres) = (false, true);
                        } else if cmds.iter().any(|c| is_mutating_bash(c)) {
                            (mut_, ver, unres) = (true, false, false);
                        } else if !cmds.is_empty()
                            && cmds.iter().all(|c| is_unmasked_verification_bash(c))
                        {
                            (ver, unres) = (ver || mut_ || workspace_changed, false);
                        }
                    }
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
        clean_stop: !err && stop.as_deref() == Some("stop"),
        unresolved_failure: unres || !pending.is_empty(),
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

fn checker_token_budget(author_out: u64) -> usize {
    (author_out / 6).clamp(2_048, 8_192) as usize
}
fn pin_max_tokens(budget: usize) -> usize {
    budget - usize::from(budget == Settings::default().max_tokens)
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
        let mut s = core.settings.lock().unwrap();
        let was = (s.max_agent_iterations, s.reasoning_effort, s.max_tokens);
        let cap = s.max_agent_output_tokens.take();
        s.max_agent_iterations = was.0.clamp(1, rounds);
        if let Some(t) = eff {
            s.reasoning_effort = t;
        }
        let pin = pin_max_tokens(budget);
        s.max_tokens = if was.2 == Settings::default().max_tokens {
            pin
        } else {
            was.2.min(pin)
        };
        let spent = Arc::new(AtomicUsize::new(0));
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
         - At most 3 turns. Do not edit project files; run targeted read-only `bash` checks.\n\
         - Each `bash` call is numbered `CMD_1`, `CMD_2`, ... in call order.\n\
         - Cite observed non-zero failures one per line as: OBJECTION [CMD_N]: <concise defect, expected vs observed>\n\
         - Only cite a `CMD_N` that exited non-zero. If everything passes, reply `LGTM`.\n\n\
         Changed files:\n{list}\n{stat}"
    )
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
    let clean = evaluate_clean_skip(&read_events(&core, &author), !touched.is_empty());
    if args.check_options.effort.is_none() && clean.can_skip() {
        rec["skipped"] = json!("clean_verified");
        rec["second_look_skipped_clean"] = json!(true);
        eprintln!("openmax: check: skipping clean verified run ({reqs} reqs)");
        return finish(code, Some(&rec));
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
    let effort = {
        let eff = resolve_checker_effort(&core, args.check_options.effort);
        let g = SettingsGuard::enter(&core, CHECK_MAX_ROUNDS, budget, eff);
        let cfg = turn(&args, prompt, forked, true);
        run_session(&core, &mut rx, &cfg, Some(&mut cid)).await;
        g.eff
    };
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

    let (mut verified, mut verdicts) = cid.as_deref().map_or_else(Default::default, |sid| {
        let msgs = sessions::load_messages(&core, sid)
            .ok()
            .flatten()
            .unwrap_or_default();
        let reply = msgs
            .into_iter()
            .rev()
            .find_map(|m| {
                (m.role == "assistant")
                    .then_some(m.content)
                    .flatten()
                    .filter(|c| !c.trim().is_empty())
            })
            .unwrap_or_default();
        verify_objections(
            &parse_cmd_objections(&reply),
            &collect_checker_commands(&read_events(&core, sid)),
        )
    });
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

    let mut spool = OutputSpool::create(kept.join("handback-stdout.spool")).ok();
    let hb_held = amark.hold();
    let (hb_code, spent) = {
        let g = SettingsGuard::enter(&core, 8, 16_384, None);
        let hb = turn(&args, hb_prompt, Some(author.clone()), false);
        let c = match spool.as_mut() {
            Some(sp) => run_session_captured(&core, &mut rx, &hb, None, sp).await,
            None => run_session(&core, &mut rx, &hb, None).await,
        };
        (c, g.spent.load(Ordering::Relaxed))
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
    let rollback = dead || (hb_code != 0 && !(hb_code == 4 && passed == n));
    if !rollback || hb_code == 4 {
        if let Some(sp) = spool.as_mut() {
            let _ = sp.write_to_stdout();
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
    let out_code =
        if (rollback && dead && hb_code == 0) || (!rollback && hb_code == 4 && passed == n) {
            0
        } else {
            hb_code
        };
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
    fn checker_token_budget_clamps_author_output_sixth_between_2048_and_8192() {
        assert_eq!(checker_token_budget(0), 2_048);
        assert_eq!(checker_token_budget(6_000), 2_048);
        assert_eq!(checker_token_budget(18_000), 3_000);
        assert_eq!(checker_token_budget(24_576), 4_096);
        assert_eq!(checker_token_budget(36_000), 6_000);
        assert_eq!(checker_token_budget(49_152), 8_192);
        assert_eq!(checker_token_budget(500_000), 8_192);
    }

    #[test]
    fn pin_max_tokens_avoids_default_4096_unpinned_sentinel() {
        let def = Settings::default().max_tokens;
        assert_eq!(pin_max_tokens(def), def - 1);
        assert_eq!(pin_max_tokens(2_048), 2_048);
        assert_eq!(pin_max_tokens(8_192), 8_192);
    }

    #[test]
    fn settings_guard_clamps_rounds_and_tokens_and_restores_on_drop() {
        let dir = temp_dir("settings-guard");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_iterations = 300;
            s.max_tokens = 4_096;
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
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
                (3, 4_095, Some(ReasoningEffort::Medium))
            );
            assert_eq!(
                s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap),
                Some(4_096)
            );
        }
        let s = core.settings.lock().unwrap();
        assert_eq!(
            (s.max_agent_iterations, s.max_tokens, s.reasoning_effort),
            (300, 4_096, Some(ReasoningEffort::High))
        );
        assert!(s.max_agent_output_tokens.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_guard_respects_smaller_user_caps() {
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
}
