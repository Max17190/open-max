//! `--second-look`: an independent check of a print run's finished work.
//!
//! When the run's one turn ends with status 0, a second session in the same
//! project checks the work in one bounded turn and may not change it. It sees
//! the request, the paths the author changed, a capped diff and the author's
//! final message, runs focused checks and appends its objections to a file.
//! Then, with no model call, the harness stops every process the checker
//! started, puts every file of the project back as the author left it, drops
//! each objection that does not quote the request or does not fail again when
//! the harness runs its command itself, and hands what is left to the author's
//! own session with the output the harness just got. After that turn finishes,
//! the harness re-runs the handed-back commands; if the turn exited 0 and any
//! command still fails, it sends only the still-failing commands back one final
//! time (with no second checker session) and re-runs them once more. The
//! author's final end stands, and the run exits with the author's status. A signal or a closed
//! output stops the check as it stops any other work, and the restore still
//! runs.
//!
//! Permission rules cannot promise that the checker changes nothing, so the
//! restore does: every file and link of the project is copied when the author
//! ends, and after the check each one whose bytes, mode or target differ is
//! written back, and everything the check added is removed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use open_max_core::config::{ApprovalMode, ReasoningEffort};
use open_max_core::state::Core;
use open_max_core::types::AgentEventEnvelope;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::headless::{run_session, run_session_captured, HeadlessArgs, OutputSpool};

/// Options controlling `--second-look` behavior.
#[derive(Clone, Debug)]
pub struct CheckOptions {
    /// Explicit `--check-effort` override; `None` defaults to lowering
    /// `high`/`xhigh`/`max` author runs to `medium` when supported by the
    /// active endpoint.
    pub effort: Option<Option<ReasoningEffort>>,
    /// Whether clean-slate recovery may escalate if hand-back #2 still leaves
    /// deterministic failing checks.
    pub recovery: bool,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self { effort: None, recovery: true }
    }
}

const RUN: &str = include_str!("../check-run.txt");
const HANDBACK: &str = include_str!("../check-handback.txt");

/// The most files a project may hold for its run to be checked: past it the
/// copy that guarantees the restore costs too much.
pub(crate) const MAX_FILES: usize = 50_000;
/// The most bytes the project's files may hold, for the same reason.
const MAX_BYTES: u64 = 2u64 << 30;
/// Files up to this size are read when the run starts, up to `TEXT_TOTAL`
/// in all, so the checker can be shown what the author changed in them.
const TEXT_FILE: u64 = 256 << 10;
const TEXT_TOTAL: u64 = 16 << 20;
/// The author's final message cap, total diff cap, and per-file diff cap.
const MESSAGE_BYTES: usize = 4096;
const DIFF_BYTES: usize = 16_384;
const PER_FILE_DIFF_BYTES: usize = 4096;
/// The most paths the checker is shown.
const SHOWN_PATHS: usize = 200;
/// Requests the single checker turn may make on complex/risky runs, and on
/// clean short author turns (`<= 16` requests, zero cuts/compactions, `<= 4` images).
const CHECK_REQUESTS: usize = 8;
const CHECK_REQUESTS_FAST: usize = 5;
const FAST_PATH_MAX_AUTHOR_REQUESTS: usize = 16;
const FAST_PATH_MAX_IMAGES: usize = 4;
/// Author request and cut bounds eligible for skipping `--second-look` when the turn
/// is clean (`<= 1` cut, zero compactions, no outside-project deliverables, zero images
/// past 16 requests or `<= 4` on short runs, passing unmasked post-edit check,
/// and no caveats in the author's summary or last check output).
const CLEAN_VERIFIED_MIN_REQUESTS: usize = 3;
const CLEAN_VERIFIED_MAX_REQUESTS: usize = 80;
const CLEAN_VERIFIED_MAX_CUTS: usize = 1;
/// Request caps for author hand-back #1 and deterministic re-verify hand-back #2
/// so a surgical fix never turns into an unbounded rewrite spiral.
const HANDBACK_MAX_REQUESTS: usize = 8;
const REVERIFY_MAX_REQUESTS: usize = 8;
/// Cumulative output-token budget across author hand-back turns (`32_768`), plus
/// the pinned per-request `max_tokens` ceilings (distinct from
/// `Settings::default().max_tokens == 4_096` so `providers::reply_asks` stays
/// pinned while giving reasoning models headroom to finish verified fixes).
const HANDBACK_MAX_OUTPUT_TOKENS: u64 = 32_768;
const HANDBACK_MAX_TOKENS: usize = HANDBACK_MAX_OUTPUT_TOKENS as usize;
const HANDBACK_LOW_MAX_TOKENS: usize = 16_384;
/// Character caps for the last author verification summary shown to the checker.
const LAST_CHECK_CMD_CHARS: usize = 200;
const LAST_CHECK_OUTPUT_CHARS: usize = 600;
/// Explicit-pin `max_tokens` caps for the checker session. When `max_tokens`
/// stays at `Settings::default().max_tokens` (`4_096`), `CheckerSettingsGuard`
/// keeps it unpinned so `providers::reply_asks` starts at the non-sticky `4_096`
/// soft checkpoint while allowing `CutState` escalation on length-cut replies.
const CHECKER_MAX_TOKENS_LOW: usize = 12_288;
const CHECKER_MAX_TOKENS_MEDIUM: usize = 24_576;
/// How long the harness lets an objection's command run, and how long a
/// read-only git inspection command may run before its process group is killed.
const RERUN_LIMIT: Duration = Duration::from_secs(120);
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most commands re-run, and the most objections handed back.
const RERUNS: usize = 10;
const KEPT: usize = 5;
/// Each command's output shown to the author: its head and its tail.
const OUTPUT_BYTES: usize = 1500;
/// Maximum bytes read from the checker's `objections.jsonl`.
const OBJECTIONS_BYTES: u64 = 1 << 20;
/// Maximum byte length of a verification command (single-line or multi-line).
const MAX_COMMAND_BYTES: usize = 2_000;
/// Maximum outside-project files listed in the checker brief.
const MAX_OUTSIDE_FILES: usize = 15;
/// Per-file and total size caps for snapshotting outside-project deliverables
/// during `--second-look` clean-slate recovery.
const MAX_OUTSIDE_FILE_BYTES: u64 = 64 << 20;
const MAX_OUTSIDE_TOTAL_BYTES: u64 = 128 << 20;
/// Absolute prefixes tracked when referenced by the author outside the project root.
const OUTSIDE_PREFIXES: &[&str] = &["/tmp/", "/etc/", "/var/", "/usr/local/", "/opt/", "/root/"];
/// Set in the environment of everything the run starts: to the check's id
/// for the checker and the re-run commands, which is how the harness finds
/// what to stop, and to that id and `-author` for the author, which is how
/// it learns whether the check ended something the author left running.
const MARKER: &str = "OPENMAX_CHECK";

#[derive(Clone)]
enum Kind {
    File {
        size: u64,
        mode: u32,
        #[cfg(unix)]
        id: (u64, u64),
        #[cfg(unix)]
        mtime: (i64, i64),
        #[cfg(unix)]
        ctime: (i64, i64),
    },
    Link(PathBuf),
    Other,
}

impl Kind {
    /// Compare file identity and metadata (`size`, `mode`, and Unix `(dev, ino)`)
    /// while ignoring `mtime`/`ctime` so timestamp-only touches fall through to
    /// content-hash comparison in `changes()`.
    #[cold]
    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Kind::File {
                    size: a_size,
                    mode: a_mode,
                    #[cfg(unix)]
                    id: a_id,
                    ..
                },
                Kind::File {
                    size: b_size,
                    mode: b_mode,
                    #[cfg(unix)]
                    id: b_id,
                    ..
                },
            ) => {
                #[cfg(unix)]
                let same_id = a_id == b_id;
                #[cfg(not(unix))]
                let same_id = true;
                a_size == b_size && a_mode == b_mode && same_id
            }
            (Kind::Link(a), Kind::Link(b)) => a == b,
            (Kind::Other, Kind::Other) => true,
            _ => false,
        }
    }
}

/// Every file, link and directory under a root, by path relative to it,
/// together with saved Unix modes for directories (including the root) and any
/// heavy dependency or cache directories intentionally skipped from traversal.
#[derive(Clone, Default)]
struct Tree {
    entries: BTreeMap<PathBuf, Kind>,
    dirs: BTreeMap<PathBuf, u32>,
    skipped_dirs: BTreeSet<PathBuf>,
    root_mode: Option<u32>,
}

#[cfg(unix)]
#[cold]
fn mode(meta: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions())
}

#[cfg(not(unix))]
#[cold]
fn mode(_: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
#[cold]
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(unix)]
#[cold]
fn file_times(meta: &std::fs::Metadata) -> ((i64, i64), (i64, i64)) {
    use std::os::unix::fs::MetadataExt;
    ((meta.mtime(), meta.mtime_nsec()), (meta.ctime(), meta.ctime_nsec()))
}

#[cold]
fn under_git(rel: &Path) -> bool {
    rel.components().next().is_some_and(|c| c.as_os_str() == ".git")
}

/// Heavy dependency and tool-cache directories skipped from snapshot traversal
/// when present so large repositories do not blow past `MAX_FILES` or
/// `MAX_BYTES`. Build output directories (`target`, `dist`, `build`) stay
/// tracked for restore and are excluded only from `start.text`.
#[cold]
fn is_skip_vendor_dir(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            "node_modules"
                | ".venv"
                | "venv"
                | "__pycache__"
                | ".pnpm-store"
                | ".yarn"
                | ".mypy_cache"
                | ".pytest_cache"
                | ".tox"
                | ".gradle"
                | ".next"
                | ".nuxt"
        )
    )
}

#[cold]
fn is_build_or_vendor(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("target" | "node_modules" | ".venv" | "venv" | "__pycache__" | "dist" | "build")
        )
    })
}

#[cold]
fn is_lockfile(rel: &Path) -> bool {
    rel.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        matches!(
            n,
            "Cargo.lock"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "poetry.lock"
                | "uv.lock"
        )
    })
}

#[cold]
fn is_minified_or_map(rel: &Path) -> bool {
    rel.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.ends_with(".min.js")
            || n.ends_with(".min.css")
            || n.ends_with(".bundle.js")
            || n.ends_with(".js.map")
            || n.ends_with(".css.map")
    })
}

/// The tree under `root`, `.git` included and `skip` left out; None past
/// `limit` files or, when `strict` is true, when a directory, entry or
/// unsupported file type (named pipe, socket) cannot be read. When `strict` is
/// false (cleanup walk), unreadable directories are unlocked (`0700`) and
/// retried, and any entry that still cannot be read is skipped rather than
/// discarding the rest of the listing. Heavy dependency/cache directories not
/// under `.git` are recorded in `skipped_dirs` (strict) or marked as a single
/// extra dir for removal without descending (cleanup walk when absent from
/// `skip`).
#[cold]
#[inline(never)]
fn scan_walk(root: &Path, skip: &[PathBuf], limit: usize, strict: bool) -> Option<Tree> {
    let skip_set: HashSet<&Path> = skip.iter().map(PathBuf::as_path).collect();
    let mut tree = Tree {
        root_mode: std::fs::symlink_metadata(root).ok().map(|m| mode(&m)),
        ..Tree::default()
    };
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if strict => return None,
            Err(_) => {
                let _ = set_dir_mode(&dir, 0o700);
                match std::fs::read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                }
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(_) if strict => return None,
                Err(_) => continue,
            };
            if skip_set.contains(path.as_path()) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) if strict => return None,
                Err(_) => continue,
            };
            let Some(rel) = path.strip_prefix(root).ok().map(Path::to_path_buf) else {
                if strict { return None; }
                continue;
            };
            if meta.is_dir() {
                if !under_git(&rel) && path.file_name().is_some_and(is_skip_vendor_dir) {
                    if strict {
                        tree.skipped_dirs.insert(rel);
                    } else {
                        tree.dirs.insert(rel, mode(&meta));
                    }
                    continue;
                }
                tree.dirs.insert(rel, mode(&meta));
                todo.push(path);
            } else if meta.file_type().is_symlink() {
                match std::fs::read_link(&path) {
                    Ok(target) => drop(tree.entries.insert(rel, Kind::Link(target))),
                    Err(_) if strict => return None,
                    Err(_) => drop(tree.entries.insert(rel, Kind::Other)),
                }
            } else if meta.file_type().is_file() {
                #[cfg(unix)]
                let (mtime, ctime) = file_times(&meta);
                tree.entries.insert(rel, Kind::File {
                    size: meta.len(),
                    mode: mode(&meta),
                    #[cfg(unix)]
                    id: file_id(&meta),
                    #[cfg(unix)]
                    mtime,
                    #[cfg(unix)]
                    ctime,
                });
            } else if strict {
                return None;
            } else {
                tree.entries.insert(rel, Kind::Other);
            }
            if tree.entries.len() > limit {
                return None;
            }
        }
    }
    Some(tree)
}

#[cold]
fn scan(root: &Path, skip: &[PathBuf], limit: usize) -> Option<Tree> {
    scan_walk(root, skip, limit, true)
}

#[cold]
fn hash_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3))
}

#[cold]
#[inline(never)]
fn hash_file(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let (mut h, mut buf) = (0xcbf29ce484222325u64, [0u8; 8192]);
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            return Some(h);
        }
        for &b in &buf[..n] {
            h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
}

#[cold]
fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: kills the child's own process group (created via `process_group(0)`).
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
    let _ = child.kill();
}

/// Run `cmd` in its own process group, capturing at most `max_bytes` of stdout
/// within `timeout`. Kills the entire process group before reaping if the
/// deadline expires, a stop signal arrives, or stdout exceeds `max_bytes`.
#[cold]
#[inline(never)]
fn run_bounded_stdout(mut cmd: std::process::Command, max_bytes: usize, timeout: Duration) -> Option<(Vec<u8>, bool)> {
    if crate::signalled() {
        return None;
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        kill_process_group(&mut child);
        let _ = child.wait();
        return None;
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take((max_bytes + 1) as u64).read_to_end(&mut buf);
        let _ = done_tx.send(buf);
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut bytes = loop {
        if crate::signalled() || std::time::Instant::now() >= deadline {
            kill_process_group(&mut child);
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
        match done_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(bytes) => break bytes,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                kill_process_group(&mut child);
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
        kill_process_group(&mut child);
        let _ = child.wait();
        let _ = reader.join();
        return Some((bytes, true));
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if crate::signalled() || std::time::Instant::now() >= deadline => {
                kill_process_group(&mut child);
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                kill_process_group(&mut child);
                let _ = child.wait();
                break None;
            }
        }
    };
    let _ = reader.join();
    let status = status?;
    if !status.success() {
        return None;
    }
    Some((bytes, false))
}

/// Run a read-only `git` command in `root`, capturing at most `max_bytes`
/// of stdout within `GIT_TIMEOUT` in its own process group.
#[cold]
#[inline(never)]
fn git_bytes(root: &Path, args: &[&str], extra: &[PathBuf], max_bytes: usize) -> Option<(Vec<u8>, bool)> {
    let git = system_tool(
        &["/usr/bin/git", "/usr/local/bin/git", "/opt/homebrew/bin/git", "/run/current-system/sw/bin/git"],
        "git",
    );
    let mut cmd = std::process::Command::new(git);
    cmd.arg("-C")
        .arg(root)
        .args([
            "-c", "core.fsmonitor=false",
            "-c", "core.autocrlf=false",
            "-c", "core.hooksPath=/dev/null",
            "--no-pager",
        ])
        .args(args)
        .args(extra)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env_remove("GIT_EXTERNAL_DIFF");
    run_bounded_stdout(cmd, max_bytes, GIT_TIMEOUT)
}

#[cold]
fn git_stdout(root: &Path, args: &[&str], extra: &[PathBuf], max_bytes: usize) -> Option<(String, bool)> {
    let (bytes, truncated) = git_bytes(root, args, extra, max_bytes)?;
    Some((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

#[cold]
fn bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(|s| s.split('/').collect())
    }
}

#[cold]
fn git_head(root: &Path) -> Option<String> {
    let (out, truncated) = git_stdout(root, &["rev-parse", "--verify", "HEAD"], &[], 128)?;
    let sha = out.trim();
    (!truncated && sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sha.to_string())
}

/// Paths under `root` already modified or staged relative to `HEAD` before the
/// run starts, so `git diff <start_head>` fallbacks never leak pre-existing
/// uncommitted user edits into the checker's diff. Returns `None` if git fails
/// or output truncates (in which case git diff fallbacks stay disabled).
#[cold]
fn git_dirty_paths(root: &Path) -> Option<HashSet<PathBuf>> {
    let (bytes, truncated) = git_bytes(
        root,
        &["diff", "--name-only", "--relative", "-z", "HEAD", "--", "."],
        &[],
        1 << 20,
    )?;
    if truncated {
        return None;
    }
    let mut dirty = HashSet::new();
    for entry in bytes.split(|&b| b == 0) {
        if let Some(path) = bytes_to_path(entry) {
            dirty.insert(path);
        }
    }
    Some(dirty)
}

#[cold]
fn git_commits_since(root: &Path, start_head: &str) -> Option<String> {
    let end_head = git_head(root)?;
    if end_head == start_head {
        return None;
    }
    let range = format!("{start_head}..HEAD");
    if let Some((log, _)) = git_stdout(root, &["log", "--oneline", "-n", "20", &range, "--"], &[], MESSAGE_BYTES + 64) {
        let trimmed = log.trim();
        if !trimmed.is_empty() {
            return Some(cut(trimmed, MESSAGE_BYTES).trim_end().to_string());
        }
    }
    fn short(s: &str) -> &str {
        &s[..s.len().min(12)]
    }
    Some(format!("HEAD moved from {} to {}", short(start_head), short(&end_head)))
}

#[cold]
fn git_diff_file(root: &Path, start_head: &str, rel: &Path) -> Option<String> {
    let scoped = [Path::new(".").join(rel)];
    let (raw, _) = git_stdout(
        root,
        &["diff", "--no-ext-diff", "--no-textconv", start_head, "--"],
        &scoped,
        PER_FILE_DIFF_BYTES + 64,
    )?;
    (!raw.trim().is_empty()).then(|| cut(&raw, PER_FILE_DIFF_BYTES))
}

#[cold]
fn git_diff_since(root: &Path, start_head: &str, paths: &[PathBuf]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let scoped: Vec<PathBuf> = paths.iter().map(|rel| Path::new(".").join(rel)).collect();
    let (raw, _) = git_stdout(
        root,
        &["diff", "--no-ext-diff", "--no-textconv", start_head, "--"],
        &scoped,
        DIFF_BYTES + 64,
    )?;
    (!raw.trim().is_empty()).then(|| cut(&raw, DIFF_BYTES))
}

/// File identity + metadata stamp used to detect newly created or overwritten
/// deliverables under task-named outside-project directories even when a copy
/// command (`cp -p`, `rsync -a`, `shutil.copy2`) preserves an older `mtime`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OutsideFileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ctime: (i64, i64),
    #[cfg(unix)]
    id: (u64, u64),
}

/// Pre-run file listing of a specific outside-project directory named in `task`.
#[derive(Clone, Debug)]
struct TaskOutsideDirBaseline {
    dir: PathBuf,
    before: BTreeMap<PathBuf, OutsideFileStamp>,
}

/// The project as it was when the run started: its tree, content hashes for
/// same-length edit detection, the text of its small files, git `HEAD`,
/// pre-existing dirty paths relative to `HEAD` when inside a git repository,
/// pre-run snapshots of task-named outside output directories, and the
/// timestamp captured before the author runs.
struct Start {
    tree: Tree,
    hashes: HashMap<PathBuf, u64>,
    text: HashMap<PathBuf, String>,
    head: Option<String>,
    dirty: Option<HashSet<PathBuf>>,
    outside_dirs: Vec<TaskOutsideDirBaseline>,
    outside_dirs_truncated: bool,
    started_at: SystemTime,
}

#[allow(clippy::too_many_arguments)]
#[cold]
fn load_start_file(
    root: &Path,
    rel: &Path,
    size: u64,
    allow_text: bool,
    hashes: &mut HashMap<PathBuf, u64>,
    text: &mut HashMap<PathBuf, String>,
    read: &mut u64,
    hashed: &mut u64,
) {
    if allow_text && size <= TEXT_FILE && *read + size <= TEXT_TOTAL {
        if let Ok(bytes) = std::fs::read(root.join(rel)) {
            hashes.insert(rel.to_path_buf(), hash_bytes(&bytes));
            *hashed += size;
            if let Ok(content) = String::from_utf8(bytes) {
                *read += size;
                text.insert(rel.to_path_buf(), content);
            }
        }
    } else if *hashed + size <= MAX_BYTES {
        if let Some(h) = hash_file(&root.join(rel)) {
            hashes.insert(rel.to_path_buf(), h);
            *hashed += size;
        }
    }
}

#[cold]
#[inline(never)]
fn start(root: &Path, skip: &[PathBuf]) -> Option<Start> {
    let tree = scan(root, skip, MAX_FILES)?;
    let (mut hashes, mut text, mut read, mut hashed) = (HashMap::new(), HashMap::new(), 0, 0);
    let mut deferred_lockfiles: Vec<(&PathBuf, u64)> = Vec::new();
    for (rel, kind) in &tree.entries {
        if under_git(rel) {
            continue;
        }
        if let Kind::File { size, .. } = kind {
            if is_lockfile(rel) {
                deferred_lockfiles.push((rel, *size));
                continue;
            }
            let allow_text = !is_build_or_vendor(rel) && !is_minified_or_map(rel);
            load_start_file(root, rel, *size, allow_text, &mut hashes, &mut text, &mut read, &mut hashed);
        }
    }
    // Load lockfiles only with remaining `TEXT_TOTAL` budget so they never
    // starve source files out of baseline diff capture.
    for (rel, size) in deferred_lockfiles {
        load_start_file(root, rel, size, true, &mut hashes, &mut text, &mut read, &mut hashed);
    }
    let head = git_head(root);
    let dirty = head.as_deref().and_then(|_| git_dirty_paths(root));
    let started_at = SystemTime::now();
    Some(Start {
        tree,
        hashes,
        text,
        head,
        dirty,
        outside_dirs: Vec::new(),
        outside_dirs_truncated: false,
        started_at,
    })
}

/// The project's files copied when the author ended, the restore's source.
struct Snapshot {
    tree: Tree,
    copy: PathBuf,
    #[cfg(unix)]
    taken_secs: i64,
}

/// Removes a temporary snapshot copy directory when dropped so check runs
/// never leave multi-gigabyte copies behind while preserving `record.json`
/// and rerun output logs. Calling `keep()` disarms deletion so a failed
/// restore never destroys the recovery copy.
struct SnapshotCleanup {
    path: Option<PathBuf>,
    keep: bool,
}

impl SnapshotCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path), keep: false }
    }

    #[cold]
    fn keep(&mut self) {
        if !self.keep {
            self.keep = true;
            if let Some(path) = &self.path {
                eprintln!("openmax: check: keeping snapshot at {} because restore failed", path.display());
            }
        }
    }

    #[cold]
    async fn clean(mut self) {
        if self.keep {
            self.path = None;
            return;
        }
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || {
                remove(&path);
            })
            .await;
        }
    }
}

impl Drop for SnapshotCleanup {
    #[cold]
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some(path) = self.path.take() {
            remove(&path);
        }
    }
}

/// Create `dir` with owner-only (`0700`) permissions on Unix before anything is
/// written inside it. Uses `File::set_permissions` (`fchmod`) rather than
/// `fs::set_permissions` (`chmod`) to stay within the macOS libSystem import cap.
#[cold]
#[inline(never)]
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    #[cfg(unix)]
    if let Ok(file) = std::fs::File::open(dir) {
        let _ = file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    }
    Ok(())
}

/// Copy bytes without `std::fs::copy` (whose macOS copyfile/clonefile calls add
/// five libSystem imports past the launch-shape cap), creating the destination
/// owner-only (`0600`) first before applying `file_mode` via `fchmod`.
#[cold]
#[inline(never)]
fn copy_file_mode(from: &Path, to: &Path, file_mode: u32) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut dst = opts.open(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut dst)?;
    #[cfg(unix)]
    let _ = dst.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(file_mode));
    Ok(())
}

/// Resolve a system binary from fixed standard locations so a project-controlled
/// PATH cannot shadow the shell or core utilities.
#[cold]
fn system_tool(candidates: &[&'static str], fallback: &'static str) -> &'static str {
    candidates.iter().copied().find(|p| Path::new(p).is_file()).unwrap_or(fallback)
}

/// Restore a file whose path still resolves to the author's original inode in
/// place, preserving hard links, owner, group, and ACLs.
#[cold]
#[inline(never)]
fn restore_in_place(from: &Path, to: &Path, file_mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Ok(file) = std::fs::File::open(to) {
        let _ = file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(file_mode | 0o200));
    } else {
        let chmod = system_tool(&["/bin/chmod", "/usr/bin/chmod"], "/bin/chmod");
        let _ = std::process::Command::new(chmod).args(["u+rw", "--"]).arg(to)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
    let mut dst = std::fs::OpenOptions::new().write(true).truncate(true).open(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut dst)?;
    #[cfg(unix)]
    let _ = dst.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(file_mode));
    Ok(())
}

/// Re-create a hard link without introducing a `link(2)` dynamic import past
/// the macOS launch-shape cap.
#[cfg(unix)]
#[cold]
#[inline(never)]
fn relink_file(existing: &Path, link_path: &Path) -> bool {
    let ln = system_tool(&["/bin/ln", "/usr/bin/ln"], "/bin/ln");
    std::process::Command::new(ln)
        .arg("--")
        .arg(existing)
        .arg(link_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cold]
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    copy_file_mode(from, to, 0o600)
}

/// Copy every file of `tree` under `copy`, or say why the check cannot
/// promise to put them back.
#[cold]
#[inline(never)]
fn snapshot(root: &Path, tree: Tree, copy: PathBuf) -> Result<Snapshot, String> {
    #[cfg(unix)]
    let taken_secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let bytes: u64 = tree.entries.values().map(|k| if let Kind::File { size, .. } = k { *size } else { 0 }).sum();
    if bytes > MAX_BYTES {
        return Err(format!("the project's files hold {bytes} bytes, over {MAX_BYTES}"));
    }
    ensure_private_dir(&copy).map_err(|e| format!("snapshot directory could not be created: {e}"))?;
    for (rel, kind) in &tree.entries {
        if let Kind::File { .. } = kind {
            let to = copy.join(rel);
            let made = to.parent().map_or(Ok(()), std::fs::create_dir_all);
            if let Err(e) = made.and_then(|()| copy_file(&root.join(rel), &to)) {
                return Err(format!("{} could not be copied: {e}", rel.display()));
            }
        }
    }
    Ok(Snapshot {
        tree,
        copy,
        #[cfg(unix)]
        taken_secs,
    })
}

/// Whether two files hold the same bytes, reusing caller-owned buffers.
#[cold]
fn same_bytes_with_buf(a: &Path, b: &Path, x: &mut [u8], y: &mut [u8]) -> bool {
    let (Ok(mut a), Ok(mut b)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
    loop {
        let (Ok(n), Ok(m)) = (read_full(&mut a, x), read_full(&mut b, y)) else { return false };
        if n != m || x[..n] != y[..m] {
            return false;
        }
        if n == 0 {
            return true;
        }
    }
}

#[cold]
fn read_full(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Make a directory tree owner-readable/writable/searchable without following
/// symlinks so locked checker-created directories can be removed cleanly.
#[cold]
fn unlock_dir_tree(root: &Path) {
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let _ = set_dir_mode(&dir, 0o700);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                    todo.push(path);
                }
            }
        }
    }
}

/// Remove whatever is at `path`, a directory with all it holds included,
/// without following a link. Returns whether `path` is gone afterward.
#[cold]
fn remove(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            if std::fs::remove_dir_all(path).is_err() {
                unlock_dir_tree(path);
                let _ = std::fs::remove_dir_all(path);
            }
            std::fs::symlink_metadata(path).is_err()
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
            std::fs::symlink_metadata(path).is_err()
        }
        Err(_) => true,
    }
}

/// Set a directory's Unix mode via `fchmod` (no new libSystem imports) with a
/// fixed `/bin/chmod` fallback if the directory was locked against opening.
#[cold]
#[inline(never)]
fn set_dir_mode(path: &Path, dir_mode: u32) -> bool {
    #[cfg(unix)]
    {
        if let Ok(file) = std::fs::File::open(path) {
            if file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(dir_mode)).is_ok() {
                return true;
            }
        }
        let chmod = system_tool(&["/bin/chmod", "/usr/bin/chmod"], "/bin/chmod");
        std::process::Command::new(chmod)
            .arg(format!("{:o}", dir_mode & 0o7777))
            .arg("--")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, dir_mode);
        true
    }
}

/// Put the project back as `snap` holds it: directories first, parents
/// before children, so nothing is written through a link or a file put in a
/// directory's place; then everything the snapshot lacks goes, every file or
/// link whose bytes, mode or target differ is written back, and finally every
/// directory's saved permissions (including the project root) are restored.
/// Returns the paths restored, the extra paths created after `snap` that were
/// removed, and the paths that could not be put back.
#[cold]
#[inline(never)]
fn restore_with_removed(root: &Path, snap: &Snapshot, skip: &[PathBuf]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut fixed, mut removed_extra, mut failed) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    let shown = |rel: &Path| rel.display().to_string();
    // Recreate the root itself first if the check replaced it with a symlink or
    // non-directory, so nothing walks or writes into an outside target.
    if !std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        remove(root);
        if ensure_private_dir(root).is_err() {
            failed.push(".".into());
            return (fixed.into_iter().collect(), removed_extra.into_iter().collect(), failed);
        }
        fixed.insert(".".into());
    }
    // Temporarily ensure the root is traversable/writable while restoring.
    if std::fs::symlink_metadata(root).is_ok_and(|m| mode(&m) & 0o700 != 0o700) {
        let _ = set_dir_mode(root, snap.tree.root_mode.unwrap_or(0o700) | 0o700);
    }
    for (dir, &was) in &snap.tree.dirs {
        let path = root.join(dir);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.is_dir() {
                if mode(&meta) & 0o700 != 0o700 {
                    let _ = set_dir_mode(&path, was | 0o700);
                }
                continue;
            }
        }
        remove(&path);
        match ensure_private_dir(&path) {
            Ok(()) => drop(fixed.insert(shown(dir))),
            Err(_) => failed.push(shown(dir)),
        }
    }
    // Cleanup walk unlocks locked directories, skips unreadable entries instead
    // of aborting, and records unsupported file types (sockets, pipes) so every
    // checker-added file or directory is still discovered and removed. Heavy
    // dependency/cache directories already present in `snap` stay untouched,
    // while any newly checker-created cache/vendor directories are discovered
    // and removed cleanly.
    let mut restore_skip = skip.to_vec();
    restore_skip.extend(snap.tree.skipped_dirs.iter().map(|rel| root.join(rel)));
    let now = scan_walk(root, &restore_skip, usize::MAX, false).unwrap_or_default();
    for rel in now.entries.keys().filter(|rel| !snap.tree.entries.contains_key(*rel)) {
        let name = shown(rel);
        if remove(&root.join(rel)) {
            fixed.insert(name.clone());
            removed_extra.insert(name);
        } else {
            failed.push(name);
        }
    }
    for rel in now.dirs.keys().rev().filter(|rel| !snap.tree.dirs.contains_key(*rel)) {
        let path = root.join(rel);
        if std::fs::symlink_metadata(&path).is_ok() {
            let name = shown(rel);
            if remove(&path) {
                fixed.insert(name.clone());
                removed_extra.insert(name);
            } else {
                failed.push(name);
            }
        }
    }
    let (mut buf_a, mut buf_b) = (vec![0u8; 64 << 10], vec![0u8; 64 << 10]);
    #[cfg(unix)]
    let mut live_inodes: HashMap<(u64, u64), PathBuf> = HashMap::new();
    #[cfg(unix)]
    let mut replaced: Vec<(&PathBuf, u32, (u64, u64))> = Vec::new();
    #[cfg(not(unix))]
    let mut replaced: Vec<(&PathBuf, u32)> = Vec::new();
    for (rel, kind) in &snap.tree.entries {
        let path = root.join(rel);
        let meta = std::fs::symlink_metadata(&path).ok();
        match kind {
            Kind::Link(target) => {
                if std::fs::read_link(&path).ok().as_ref() == Some(target) {
                    continue;
                }
                remove(&path);
                #[cfg(unix)]
                let put = std::os::unix::fs::symlink(target, &path);
                #[cfg(not(unix))]
                let put: std::io::Result<()> = Err(std::io::ErrorKind::Unsupported.into());
                match put {
                    Ok(()) => drop(fixed.insert(shown(rel))),
                    Err(_) => failed.push(shown(rel)),
                }
            }
            Kind::File {
                size,
                mode: was,
                #[cfg(unix)]
                id,
                #[cfg(unix)]
                mtime,
                #[cfg(unix)]
                ctime,
            } => {
                let from = snap.copy.join(rel);
                #[cfg(unix)]
                {
                    if let Some(m) = meta.as_ref().filter(|m| m.is_file() && file_id(m) == *id) {
                        live_inodes.entry(*id).or_insert_with(|| path.clone());
                        let (cur_mode, cur_size) = (mode(m), m.len());
                        let (cur_mtime, cur_ctime) = file_times(m);
                        if cur_size == *size
                            && cur_mode == *was
                            && cur_mtime == *mtime
                            && cur_ctime == *ctime
                            && cur_ctime.0 <= snap.taken_secs.saturating_sub(2)
                        {
                            continue;
                        }
                        let bytes_match = cur_size == *size && same_bytes_with_buf(&path, &from, &mut buf_a, &mut buf_b);
                        if cur_mode == *was && bytes_match {
                            continue;
                        }
                        let ok = if bytes_match {
                            std::fs::File::open(&path)
                                .and_then(|f| f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(*was)))
                                .is_ok()
                        } else {
                            restore_in_place(&from, &path, *was).is_ok()
                        };
                        if ok {
                            fixed.insert(shown(rel));
                        } else {
                            failed.push(shown(rel));
                        }
                        continue;
                    }
                    replaced.push((rel, *was, *id));
                }
                #[cfg(not(unix))]
                {
                    if meta.as_ref().is_some_and(|m| m.is_file() && mode(m) == *was && m.len() == *size)
                        && same_bytes_with_buf(&path, &from, &mut buf_a, &mut buf_b)
                    {
                        continue;
                    }
                    replaced.push((rel, *was));
                }
            }
            Kind::Other => {}
        }
    }
    // Pass 2: entries the checker deleted or replaced with a different inode.
    // Unlink first so we never write through a checker-created hard link to an
    // external file, then re-link to any surviving/restored sibling inode.
    #[cfg(unix)]
    for (rel, was, id) in replaced {
        let path = root.join(rel);
        let from = snap.copy.join(rel);
        remove(&path);
        if let Some(sibling) = live_inodes.get(&id) {
            if relink_file(sibling, &path) {
                fixed.insert(shown(rel));
                continue;
            }
        }
        if copy_file_mode(&from, &path, was).is_ok() {
            live_inodes.entry(id).or_insert_with(|| path.clone());
            fixed.insert(shown(rel));
        } else {
            failed.push(shown(rel));
        }
    }
    #[cfg(not(unix))]
    for (rel, was) in replaced {
        let path = root.join(rel);
        let from = snap.copy.join(rel);
        remove(&path);
        if copy_file_mode(&from, &path, was).is_ok() {
            fixed.insert(shown(rel));
        } else {
            failed.push(shown(rel));
        }
    }
    // Restore saved directory permissions deepest-first, then the project root,
    // so read-only directories cannot block file restoration and widened modes
    // (e.g. `chmod 777`) never persist after the check.
    for (dir, &was) in snap.tree.dirs.iter().rev() {
        let path = root.join(dir);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && mode(&m) != was) {
            if set_dir_mode(&path, was) {
                fixed.insert(shown(dir));
            } else {
                failed.push(shown(dir));
            }
        }
    }
    if let Some(was) = snap.tree.root_mode {
        if std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir() && mode(&m) != was) {
            if set_dir_mode(root, was) {
                fixed.insert(".".into());
            } else {
                failed.push(".".into());
            }
        }
    }
    (fixed.into_iter().collect(), removed_extra.into_iter().collect(), failed)
}

#[cfg(test)]
#[cold]
fn restore(root: &Path, snap: &Snapshot, skip: &[PathBuf]) -> (Vec<String>, Vec<String>) {
    let (fixed, _, failed) = restore_with_removed(root, snap, skip);
    (fixed, failed)
}

/// Whether `pid` is this process's own `--lifeline` watcher (`start_lifeline`
/// uses a `OnceLock` and inherits non-cloexec descriptors, so checker cleanup
/// must never kill it).
#[cfg(unix)]
fn is_own_lifeline(pid: i32, me: i32) -> bool {
    if cfg!(target_os = "linux") {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
        let Some((_, rest)) = stat.rsplit_once(')') else { return false };
        let ppid = rest.split_whitespace().nth(1).and_then(|s| s.parse::<i32>().ok());
        if ppid != Some(me) {
            return false;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
        let mut parts: Vec<&str> = raw.split(|&b| b == 0).filter_map(|p| std::str::from_utf8(p).ok()).collect();
        if parts.last() == Some(&"") {
            parts.pop();
        }
        matches_lifeline_argv(&parts, me)
    } else {
        let out = std::process::Command::new("ps")
            .args(["-o", "ppid=,command=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok();
        let Some(text) = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()) else { return false };
        matches_lifeline_ps_line(text.trim(), me)
    }
}

#[cfg(unix)]
fn matches_lifeline_argv(parts: &[&str], me: i32) -> bool {
    let [prog, flag, record, start] = parts else { return false };
    *prog == "openmax"
        && *flag == open_max_core::execution::LIFELINE_FLAG
        && record.ends_with(&format!("/{me}.groups"))
        && start.parse::<u64>().is_ok()
}

#[cfg(unix)]
fn matches_lifeline_ps_line(line: &str, me: i32) -> bool {
    let Some((ppid, cmd)) = line.split_once(char::is_whitespace) else { return false };
    if ppid.parse::<i32>().ok() != Some(me) {
        return false;
    }
    let Some(rest) = cmd.trim_start().strip_prefix(&format!("openmax {} ", open_max_core::execution::LIFELINE_FLAG)) else {
        return false;
    };
    let Some((record, start)) = rest.trim_end().rsplit_once(char::is_whitespace) else { return false };
    record.ends_with(&format!("/{me}.groups")) && start.parse::<u64>().is_ok()
}

/// What marks the processes one part of the run starts, so the harness can
/// find them however they detach: `MARKER` set to `tag` in their
/// environment, and, where the OS shows no other process's environment once
/// it leaves its parent (macOS), `file`, which they inherit open.
#[derive(Clone)]
struct Mark {
    tag: String,
    file: PathBuf,
}

impl Mark {
    fn new(kept: &Path, tag: String) -> Self {
        Mark { file: kept.join(format!("{tag}.held")), tag }
    }

    /// Mark what this process starts from now until `release`.
    fn hold(&self) -> Option<std::fs::File> {
        std::env::set_var(MARKER, &self.tag);
        self.open()
    }

    fn release(held: Option<std::fs::File>) {
        drop(held);
        std::env::remove_var(MARKER);
    }

    /// The mark's file, open for the children this process starts.
    fn open(&self) -> Option<std::fs::File> {
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&self.file).ok()?;
        #[cfg(unix)]
        // SAFETY: clears close-on-exec on a descriptor this process owns, so children inherit it.
        unsafe { libc::fcntl(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::F_SETFD, 0) };
        Some(file)
    }

    /// The processes that carry the mark, this one aside.
    #[cfg(unix)]
    fn pids(&self) -> Vec<i32> {
        let (marker, me) = (format!("{MARKER}={}", self.tag), std::process::id() as i32);
        let pids: Vec<i32> = if cfg!(target_os = "linux") {
            let canonical = std::fs::canonicalize(&self.file).unwrap_or_else(|_| self.file.clone());
            let deleted = std::ffi::OsString::from(format!("{} (deleted)", canonical.display()));
            std::fs::read_dir("/proc").into_iter().flatten().flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .filter(|pid| {
                    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| env.split(|b| *b == 0).any(|v| v == marker.as_bytes()))
                        || std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten().any(|fd| {
                            std::fs::read_link(fd.path()).is_ok_and(|t| t == self.file || t == canonical || t.as_os_str() == deleted)
                        })
                })
                .collect()
        } else {
            let lines = |program: &str, args: &[&std::ffi::OsStr]| std::process::Command::new(program).args(args)
                .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output()
                .map(|out| String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect::<Vec<_>>()).unwrap_or_default();
            let shown = lines("ps", &["axeww".as_ref(), "-o".as_ref(), "pid=".as_ref(), "-o".as_ref(), "command=".as_ref()]).into_iter()
                .filter(|line| line.split_whitespace().any(|word| word == marker))
                .filter_map(|line| line.split_whitespace().next()?.parse().ok());
            let holding = lines("lsof", &["-t".as_ref(), "--".as_ref(), self.file.as_os_str()]).into_iter().filter_map(|line| line.trim().parse().ok());
            shown.chain(holding).collect()
        };
        let mut pids: Vec<i32> = pids.into_iter().filter(|pid| *pid != me && !is_own_lifeline(*pid, me)).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Stop every process that carries the mark, asking first and then
    /// killing, until none is left. The pids it stopped.
    #[cfg(unix)]
    fn stop(&self) -> Vec<i32> {
        let mut stopped = Vec::new();
        for round in 0..30 {
            let pids = self.pids();
            if pids.is_empty() {
                break;
            }
            for pid in pids {
                // SAFETY: a plain signal to a process that carries the check's mark.
                unsafe { libc::kill(pid, if round < 5 { libc::SIGTERM } else { libc::SIGKILL }) };
                if !stopped.contains(&pid) {
                    stopped.push(pid);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        stopped
    }

    /// The processes with the mark that still run, each with its command line.
    #[cfg(unix)]
    fn running(&self) -> Vec<(i32, String)> {
        self.pids().into_iter().map(|pid| {
            let line = match cfg!(target_os = "linux") {
                true => std::fs::read(format!("/proc/{pid}/cmdline")).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default(),
                false => std::process::Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).stderr(std::process::Stdio::null())
                    .output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default(),
            };
            (pid, line.trim().to_string())
        }).collect()
    }

    #[cfg(not(unix))]
    fn stop(&self) -> Vec<i32> {
        Vec::new()
    }

    #[cfg(not(unix))]
    fn running(&self) -> Vec<(i32, String)> {
        Vec::new()
    }
}

/// Whether process `pid` still runs.
#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn alive(_: i32) -> bool {
    true
}

/// What the checker is shown of the author's work: the paths changed, the
/// author-touched relative paths (up to `SHOWN_PATHS`), and the diff of the
/// text among them, each cut short where long.
#[cold]
#[inline(never)]
fn changes_with_touched(root: &Path, start: &Start, end: &Tree) -> (Vec<String>, Vec<PathBuf>, String) {
    let mut paths = Vec::new();
    let mut touched_paths = Vec::new();
    let mut diff = String::new();
    let (mut git, mut more) = (0, 0);
    let removed = start.tree.entries.keys().filter(|rel| !end.entries.contains_key(*rel)).map(|rel| (rel, "removed"));
    let touched = end.entries.iter().filter_map(|(rel, kind)| {
        if under_git(rel) {
            return match start.tree.entries.get(rel) {
                None => Some((rel, "created")),
                Some(was) if !was.same_identity(kind) => Some((rel, "changed")),
                Some(_) => None,
            };
        }
        match start.tree.entries.get(rel) {
            None => Some((rel, "created")),
            Some(was) if !was.same_identity(kind) => Some((rel, "changed")),
            Some(Kind::File { .. }) => match start.hashes.get(rel) {
                Some(&was_hash) if hash_file(&root.join(rel)) == Some(was_hash) => None,
                _ => Some((rel, "changed")),
            },
            Some(_) => None,
        }
    });
    let mut listed: Vec<(&PathBuf, &str)> = touched.chain(removed).collect();
    listed.sort();
    let mut diff_candidates: Vec<(&PathBuf, &str)> = Vec::new();
    for (rel, how) in listed {
        if under_git(rel) {
            git += 1;
            continue;
        }
        if paths.len() == SHOWN_PATHS {
            more += 1;
            continue;
        }
        paths.push(format!("{how}: {}", rel.display()));
        touched_paths.push(rel.clone());
        if how != "removed" {
            diff_candidates.push((rel, how));
        }
    }
    diff_candidates.sort_by(|a, b| {
        (is_lockfile(a.0) || is_minified_or_map(a.0), a.0)
            .cmp(&(is_lockfile(b.0) || is_minified_or_map(b.0), b.0))
    });
    for (rel, how) in diff_candidates {
        if diff.len() >= DIFF_BYTES {
            break;
        }
        let name = rel.display().to_string();
        match end.entries.get(rel) {
            Some(Kind::File { .. }) => {}
            Some(Kind::Link(target)) => {
                diff.push_str(&format!("{name}: symlink -> {}\n", target.display()));
                continue;
            }
            _ => continue,
        }
        let old = match how {
            "created" => Some(""),
            _ => start.text.get(rel).map(String::as_str),
        };
        let mut buf = Vec::new();
        let read_ok = std::fs::File::open(root.join(rel)).and_then(|f| f.take(TEXT_FILE + 1).read_to_end(&mut buf)).is_ok();
        let too_large = read_ok && buf.len() as u64 > TEXT_FILE;
        let new = (read_ok && !too_large).then(|| String::from_utf8(buf).ok().filter(|t| !t.contains('\0'))).flatten();
        let git_fallback = || {
            let allow_git = !is_lockfile(rel)
                && !is_minified_or_map(rel)
                && !is_build_or_vendor(rel)
                && start.dirty.as_ref().is_some_and(|dirty| !dirty.contains(rel));
            allow_git
                .then(|| start.head.as_deref().and_then(|head| git_diff_file(root, head, rel)))
                .flatten()
        };
        let piece = match (old, new, too_large) {
            (_, _, true) => git_fallback().unwrap_or_else(|| format!("{name}: changed; over {} KiB\n", TEXT_FILE >> 10)),
            (Some(old), Some(new), false) => cut(&line_diff(&name, old, &new), PER_FILE_DIFF_BYTES),
            (None, Some(_), false) => git_fallback().unwrap_or_else(|| format!("{name}: changed; its earlier text was not kept\n")),
            _ => format!("{name}: not text\n"),
        };
        diff.push_str(&piece);
    }
    if more > 0 {
        paths.push(format!("and {more} more"));
    }
    if git > 0 {
        paths.push(format!("and {git} under .git"));
    }
    (paths, touched_paths, cut(&diff, DIFF_BYTES))
}

#[cfg(test)]
#[cold]
fn changes(root: &Path, start: &Start, end: &Tree) -> (Vec<String>, String) {
    let (paths, _, diff) = changes_with_touched(root, start, end);
    (paths, diff)
}

/// Build the paths, optional git commit summary, and diff shown to the checker.
/// When git `HEAD` moved since `start`, drops the noisy `and N under .git` path
/// count and falls back to `git diff --no-ext-diff <start_head>` scoped solely
/// to non-dirty author-touched paths if the working-tree diff is empty.
#[cold]
#[inline(never)]
fn summarize_changes(root: &Path, start: &Start, end: &Tree) -> (Vec<String>, Option<String>, String) {
    let (mut paths, touched, mut diff) = changes_with_touched(root, start, end);
    let commits = start.head.as_deref().and_then(|head| git_commits_since(root, head));
    if commits.is_some() {
        paths.retain(|p| !(p.starts_with("and ") && p.ends_with(" under .git")));
    }
    if let Some((head, dirty)) = start
        .head
        .as_deref()
        .zip(start.dirty.as_ref())
        .filter(|_| diff.trim().is_empty())
    {
        let fallback_paths: Vec<PathBuf> = touched
            .into_iter()
            .filter(|rel| {
                !dirty.contains(rel)
                    && !is_lockfile(rel)
                    && !is_minified_or_map(rel)
                    && !is_build_or_vendor(rel)
            })
            .collect();
        if let Some(fallback) = (!fallback_paths.is_empty())
            .then(|| git_diff_since(root, head, &fallback_paths))
            .flatten()
        {
            diff = fallback;
        }
    }
    (paths, commits, diff)
}

#[cold]
fn patience_anchors(a: &[&str], b: &[&str]) -> Vec<(usize, usize)> {
    let mut counts_a: HashMap<&str, (usize, usize)> = HashMap::new();
    for (i, &line) in a.iter().enumerate() {
        counts_a.entry(line).and_modify(|e| e.0 += 1).or_insert((1, i));
    }
    let mut counts_b: HashMap<&str, (usize, usize)> = HashMap::new();
    for (j, &line) in b.iter().enumerate() {
        counts_b.entry(line).and_modify(|e| e.0 += 1).or_insert((1, j));
    }
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (i, &line) in a.iter().enumerate() {
        if let (Some(&(1, _)), Some(&(1, j))) = (counts_a.get(line), counts_b.get(line)) {
            pairs.push((i, j));
        }
    }
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut tails: Vec<usize> = Vec::new();
    let mut prev = vec![usize::MAX; pairs.len()];
    for (idx, &(_, j)) in pairs.iter().enumerate() {
        let pos = tails.partition_point(|&ti| pairs[ti].1 < j);
        if pos > 0 {
            prev[idx] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(idx);
        } else {
            tails[pos] = idx;
        }
    }
    let mut lis = Vec::with_capacity(tails.len());
    if let Some(&start) = tails.last() {
        let mut cur = start;
        while cur != usize::MAX {
            lis.push(pairs[cur]);
            cur = prev[cur];
        }
        lis.reverse();
    }
    lis
}

#[cold]
fn match_lines_rec(a: &[&str], a_off: usize, b: &[&str], b_off: usize, out: &mut Vec<(usize, usize)>) {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    for k in 0..pre {
        out.push((a_off + k, b_off + k));
    }
    let a_rem = &a[pre..];
    let b_rem = &b[pre..];
    let suf = a_rem.iter().rev().zip(b_rem.iter().rev()).take_while(|(x, y)| x == y).count();
    let ai = &a_rem[..a_rem.len() - suf];
    let bi = &b_rem[..b_rem.len() - suf];
    if !ai.is_empty() && !bi.is_empty() {
        if ai.len().saturating_mul(bi.len()) <= 250_000 {
            let (m, n) = (ai.len(), bi.len());
            let stride = n + 1;
            let mut dp = vec![0u32; (m + 1) * stride];
            for (i, &la) in ai.iter().enumerate().rev() {
                for (j, &lb) in bi.iter().enumerate().rev() {
                    dp[i * stride + j] = if la == lb {
                        dp[(i + 1) * stride + (j + 1)] + 1
                    } else {
                        dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                    };
                }
            }
            let (mut i, mut j) = (0, 0);
            while i < m && j < n {
                if ai[i] == bi[j] {
                    out.push((a_off + pre + i, b_off + pre + j));
                    i += 1;
                    j += 1;
                } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        } else {
            let anchors = patience_anchors(ai, bi);
            if !anchors.is_empty() {
                let (mut pa, mut pb) = (0, 0);
                for (ax, bx) in anchors {
                    match_lines_rec(&ai[pa..ax], a_off + pre + pa, &bi[pb..bx], b_off + pre + pb, out);
                    out.push((a_off + pre + ax, b_off + pre + bx));
                    pa = ax + 1;
                    pb = bx + 1;
                }
                match_lines_rec(&ai[pa..], a_off + pre + pa, &bi[pb..], b_off + pre + pb, out);
            }
        }
    }
    let a_suf_start = a.len() - suf;
    let b_suf_start = b.len() - suf;
    for k in 0..suf {
        out.push((a_off + a_suf_start + k, b_off + b_suf_start + k));
    }
}

/// Multi-hunk unified line diff between `old` and `new` with up to 3 lines of
/// surrounding context, built in pure Rust without linking `similar` into the
/// TUI binary.
#[cold]
#[inline(never)]
fn line_diff(name: &str, old: &str, new: &str) -> String {
    const CTX: usize = 3;
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let mut matches = Vec::with_capacity(a.len().min(b.len()));
    match_lines_rec(&a, 0, &b, 0, &mut matches);
    let mut edits: Vec<(usize, usize, usize, usize)> = Vec::new();
    let (mut pa, mut pb) = (0usize, 0usize);
    for (ma, mb) in matches.into_iter().chain(std::iter::once((a.len(), b.len()))) {
        if pa < ma || pb < mb {
            edits.push((pa, ma, pb, mb));
        }
        pa = ma.saturating_add(1);
        pb = mb.saturating_add(1);
    }
    if edits.is_empty() {
        return String::new();
    }
    let mut out = format!("--- a/{name}\n+++ b/{name}\n");
    let mut g0 = 0;
    while g0 < edits.len() {
        let mut g1 = g0 + 1;
        while g1 < edits.len() && edits[g1].0.saturating_sub(edits[g1 - 1].1) <= 2 * CTX {
            g1 += 1;
        }
        let group = &edits[g0..g1];
        let a_start = group[0].0.saturating_sub(CTX);
        let b_start = group[0].2.saturating_sub(CTX);
        let last = group[group.len() - 1];
        let a_end = (last.1 + CTX).min(a.len());
        let b_end = (last.3 + CTX).min(b.len());
        let a_count = a_end - a_start;
        let b_count = b_end - b_start;
        let a_line = if a_count == 0 { a_start } else { a_start + 1 };
        let b_line = if b_count == 0 { b_start } else { b_start + 1 };
        out.push_str(&format!("@@ -{a_line},{a_count} +{b_line},{b_count} @@\n"));
        let mut cur_a = a_start;
        for &(ea0, ea1, eb0, eb1) in group {
            for line in &a[cur_a..ea0] {
                out.push(' ');
                out.push_str(line);
                out.push('\n');
            }
            for line in &a[ea0..ea1] {
                out.push('-');
                out.push_str(line);
                out.push('\n');
            }
            for line in &b[eb0..eb1] {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
            cur_a = ea1;
        }
        for line in &a[cur_a..a_end] {
            out.push(' ');
            out.push_str(line);
            out.push('\n');
        }
        g0 = g1;
    }
    out
}

/// `text` cut at `max` bytes, on a character boundary, saying it was cut.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let end = (0..=max).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
    format!("{}\n[cut]\n", &text[..end])
}

fn one_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cold]
fn normalize_quote_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201c}' | '\u{201d}' => out.push('"'),
            '\u{2013}' | '\u{2014}' => out.push('-'),
            '`' => {}
            _ => out.push(ch.to_ascii_lowercase()),
        }
    }
    let stripped = out.replace("**", "").replace("__", "");
    one_space(&stripped)
}

#[cold]
fn normalized_quote_parts(norm_quote: &str) -> Vec<&str> {
    let trimmed = norm_quote
        .trim()
        .trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\''))
        .trim()
        .trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .trim();
    trimmed
        .split("[...]")
        .flat_map(|p| p.split("[\u{2026}]"))
        .flat_map(|p| p.split("..."))
        .flat_map(|p| p.split('\u{2026}'))
        .map(|p| p.trim().trim_matches(|c| matches!(c, '"' | '\'')).trim())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Strict quote check: whether `quote` appears as a normalized substring of
/// `task` (each ellipsis-separated part in order). Used directly for
/// `"reading"` objections, which carry no failing command.
fn quoted_strict(task: &str, quote: &str) -> bool {
    let norm_task = normalize_quote_text(task);
    let norm_quote = normalize_quote_text(quote);
    let parts = normalized_quote_parts(&norm_quote);
    let mut from = 0;
    !parts.is_empty()
        && parts.iter().all(|part| match norm_task[from..].find(part) {
            Some(at) => {
                from += at + part.len();
                true
            }
            None => false,
        })
}

#[cold]
fn is_quote_stopword(tok: &str) -> bool {
    matches!(tok, "the" | "and" | "for" | "that" | "this" | "with" | "from")
}

/// Distinct significant (`>= 3`-char alphanumeric, non-filler) tokens in `text`.
#[cold]
fn significant_tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tok in text.split(|c: char| !c.is_alphanumeric()) {
        if tok.chars().count() >= 3 && !is_quote_stopword(tok) && seen.insert(tok) {
            out.push(tok);
        }
    }
    out
}

/// Token-overlap fallback for one quote part against `haystack`: accepts when
/// at least 2 significant (`>= 3`-char) tokens exist and `>= 60%` appear in
/// `haystack`, returning the max end-offset of their earliest occurrences so
/// multi-part ellipsis ordering still holds.
#[cold]
fn token_overlap_match(haystack: &str, part: &str) -> Option<usize> {
    let sig = significant_tokens(part);
    if sig.len() < 2 {
        return None;
    }
    let mut positions: HashMap<&str, usize> = HashMap::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in haystack.char_indices() {
        if ch.is_alphanumeric() {
            start.get_or_insert(idx);
        } else if let Some(s) = start.take() {
            positions.entry(&haystack[s..idx]).or_insert(idx);
        }
    }
    if let Some(s) = start {
        positions.entry(&haystack[s..]).or_insert(haystack.len());
    }
    let (mut matched, mut max_end) = (0usize, 0usize);
    for tok in &sig {
        if let Some(&end) = positions.get(tok) {
            matched += 1;
            max_end = max_end.max(end);
        }
    }
    (matched * 5 >= sig.len() * 3).then_some(max_end)
}

/// Whether `quote` is grounded in `task`: tries strict normalized substring
/// matching first, then falls back to sequential normalized word/token-overlap
/// matching (`>= 60%` of significant `>= 3`-char tokens, min 2 tokens) while
/// preserving ellipsis order.
fn quoted(task: &str, quote: &str) -> bool {
    if quoted_strict(task, quote) {
        return true;
    }
    let norm_task = normalize_quote_text(task);
    let norm_quote = normalize_quote_text(quote);
    let parts = normalized_quote_parts(&norm_quote);
    let mut from = 0;
    !parts.is_empty()
        && parts.iter().all(|part| {
            if let Some(at) = norm_task[from..].find(part) {
                from += at + part.len();
                true
            } else if let Some(end) = token_overlap_match(&norm_task[from..], part) {
                from += end;
                true
            } else {
                false
            }
        })
}

/// A field of an objection as text: a string as it is, any other value as JSON.
fn field(objection: &Value, key: &str) -> String {
    match &objection[key] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// How an objection's command ran when the harness ran it.
enum Ran {
    Exited(Option<i32>, String),
    TimedOut,
    Stopped,
    Unrun(String),
}

/// Read at most `cap` head bytes and `cap` tail bytes from `path` without
/// loading an arbitrarily large output file into memory.
#[cold]
#[inline(never)]
fn read_head_tail(path: &Path, cap: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
    let len = file.metadata().map_or(0, |m| m.len());
    if len <= (2 * cap) as u64 {
        let mut buf = vec![0u8; len as usize];
        let n = read_full(&mut file, &mut buf).unwrap_or(0);
        return String::from_utf8_lossy(&buf[..n]).into_owned();
    }
    let mut head_buf = vec![0u8; cap];
    let head_n = read_full(&mut file, &mut head_buf).unwrap_or(0);
    let mut tail_buf = vec![0u8; cap];
    let tail_n = file.seek(SeekFrom::End(-(cap as i64))).ok().and_then(|_| read_full(&mut file, &mut tail_buf).ok()).unwrap_or(0);
    let omitted = len.saturating_sub((head_n + tail_n) as u64);
    format!("{}\n[{omitted} bytes not shown]\n{}", String::from_utf8_lossy(&head_buf[..head_n]), String::from_utf8_lossy(&tail_buf[..tail_n]))
}

/// Apply the same environment defaults as the `bash` tool so rerun commands see
/// `EMAIL`, Cargo cleanup defaults, `OPENMAX_BIN`, and `openmax` on `PATH`.
#[cold]
#[inline(never)]
fn apply_rerun_env(run: &mut tokio::process::Command, out: &Path) {
    for (name, fallback) in [("EMAIL", "openmax@localhost"), ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")] {
        if std::env::var_os(name).is_none() {
            run.env(name, fallback);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        run.env("OPENMAX_BIN", &exe);
        if let Some(parent) = out.parent() {
            let bin = parent.join("bin");
            if ensure_private_dir(&bin).is_ok() {
                #[cfg(unix)]
                {
                    let link = bin.join("openmax");
                    if std::fs::symlink_metadata(&link).is_err() {
                        let _ = std::os::unix::fs::symlink(&exe, &link);
                    }
                }
                let inherited = std::env::var_os("PATH").unwrap_or_default();
                let rest = std::env::split_paths(&inherited).filter(|entry| entry != &bin);
                if let Ok(joined) = std::env::join_paths(std::iter::once(bin.clone()).chain(rest)) {
                    run.env("PATH", joined);
                }
            }
        }
    }
}

/// Run `command` with bash in the project, as the checker's own bash calls
/// run, with its output to `out`, for at most `RERUN_LIMIT`; a stop ends it.
#[cold]
#[inline(never)]
async fn rerun(project: &Path, command: &str, mark: &Mark, out: &Path, quit: &Notify) -> Ran {
    let Ok(file) = std::fs::OpenOptions::new().create_new(true).write(true).open(out) else { return Ran::Unrun("the harness could not record the output".into()) };
    let Ok(err) = file.try_clone() else { return Ran::Unrun("the harness could not record the output".into()) };
    let bash = if cfg!(unix) {
        system_tool(
            &["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash", "/opt/homebrew/bin/bash", "/run/current-system/sw/bin/bash"],
            "/bin/sh",
        )
    } else {
        "bash"
    };
    let mut run = tokio::process::Command::new(bash);
    run.args(["-c", r#"eval "unset OPENMAX_COMMAND; $OPENMAX_COMMAND""#]).current_dir(project).stdin(std::process::Stdio::null()).stdout(file).stderr(err)
        .env("OPENMAX_COMMAND", command).env(MARKER, &mark.tag).env("OPENMAX_SESSION", "1").env("GIT_TERMINAL_PROMPT", "0").env_remove("OPENMAX_HUMAN_ATTEST").kill_on_drop(true);
    apply_rerun_env(&mut run, out);
    #[cfg(unix)]
    run.process_group(0);
    let held = mark.open();
    let spawned = run.spawn();
    drop(held);
    let Ok(mut child) = spawned else { return Ran::Unrun("the shell could not be started".into()) };
    let pid = child.id();
    let ran = tokio::select! {
        status = child.wait() => status.ok().map(|s| s.code()),
        _ = tokio::time::sleep(RERUN_LIMIT) => None,
        () = quit.notified() => None,
    };
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: the command's own process group, which it leads.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
    let _ = child.wait().await;
    match ran {
        _ if crate::signalled() => Ran::Stopped,
        None => Ran::TimedOut,
        Some(code) => Ran::Exited(code, read_head_tail(out, OUTPUT_BYTES)),
    }
}

/// Stream `path` in bounded overlapping chunks to check whether it contains
/// `needle` without loading an arbitrarily large output file into memory.
#[cold]
#[inline(never)]
fn file_contains(path: &Path, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let chunk_size = (64usize << 10).max(needle.len());
    let overlap = needle.len().saturating_sub(1);
    let mut buf = Vec::with_capacity(chunk_size + overlap);
    let mut read_buf = vec![0u8; chunk_size];
    loop {
        let Ok(n) = file.read(&mut read_buf) else { return false };
        if n == 0 {
            return false;
        }
        buf.extend_from_slice(&read_buf[..n]);
        if buf.windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        if buf.len() > overlap {
            let keep_from = buf.len() - overlap;
            buf.drain(..keep_from);
        }
    }
}

#[cold]
fn output_has(output: &str, out: Option<&Path>, needle: &str) -> bool {
    output.contains(needle) || out.is_some_and(|p| file_contains(p, needle))
}

/// If `line` starts with a top-level `bash:` / `.../bash:` or `sh:` / `.../sh:`
/// diagnostic prefix, return `(is_bash, rest_after_colon_trimmed_start)`.
#[cold]
fn strip_shell_prefix(line: &str) -> Option<(bool, &str)> {
    let (prog, rest) = line.split_once(':')?;
    if prog.chars().any(char::is_whitespace) {
        return None;
    }
    let is_bash = prog == "bash" || prog.ends_with("/bash");
    let is_sh = prog == "sh" || prog.ends_with("/sh");
    if !is_bash && !is_sh {
        return None;
    }
    Some((is_bash, rest.trim_start()))
}

#[cold]
fn strip_line_number_prefix(rest: &str) -> Option<&str> {
    let rest = rest.strip_prefix("line ")?;
    let (num, after) = rest.split_once(':')?;
    (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())).then(|| after.trim_start())
}

#[cold]
fn is_shell_not_found_line(line: &str) -> bool {
    let Some((is_bash, rest)) = strip_shell_prefix(line) else { return false };
    let mut rest = rest.trim_end();
    if is_bash {
        if let Some(after) = rest.strip_prefix("eval:").or_else(|| rest.strip_prefix("-c:")) {
            rest = after.trim_start();
        }
        if let Some(after) = strip_line_number_prefix(rest) {
            rest = after;
        }
        let Some(cmd) = rest.strip_suffix(": command not found") else { return false };
        !cmd.is_empty() && !cmd.contains(':') && !cmd.chars().any(char::is_whitespace)
    } else {
        if let Some(after) = rest
            .split_once(':')
            .filter(|(num, _)| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
            .map(|(_, after)| after.trim_start())
        {
            rest = after;
        }
        let Some(cmd) = rest.strip_suffix(": not found") else { return false };
        !cmd.is_empty() && !cmd.contains(':') && !cmd.chars().any(char::is_whitespace)
    }
}

/// True when a non-zero rerun did not reproduce `observed` and instead failed
/// with an unambiguous checker-side invocation error (a missing path among
/// checker-created files removed during restore, or untruncated output
/// consisting solely of top-level `rerun()` shell `command not found` /
/// `syntax error` diagnostics).
#[cold]
#[inline(never)]
fn is_checker_side_error(ran: &Ran, observed: &str, out: Option<&Path>, checker_removed: &[String]) -> bool {
    let Ran::Exited(code, output) = ran else { return false };
    if *code == Some(0) {
        return false;
    }
    let needle = observed.trim();
    if !needle.is_empty() && output_has(output, out, needle) {
        return false;
    }
    let obs = observed.to_ascii_lowercase();
    if output_has(output, out, "No such file or directory")
        && !obs.contains("no such file or directory")
        && checker_removed.iter().any(|path| !path.is_empty() && output_has(output, out, path))
    {
        return true;
    }
    let full_output = out.is_none_or(|p| std::fs::metadata(p).is_ok_and(|m| m.len() <= OUTPUT_BYTES as u64));
    if !full_output {
        return false;
    }
    let lines: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return false;
    }
    if *code == Some(127)
        && !obs.contains("command not found")
        && !obs.contains("127")
        && lines.iter().copied().all(is_shell_not_found_line)
    {
        return true;
    }
    if matches!(*code, Some(1 | 2))
        && !obs.contains("syntax error")
        && lines.iter().all(|l| {
            strip_shell_prefix(l)
                .is_some_and(|(_, rest)| rest.starts_with("-c:") || rest.starts_with("eval:"))
        })
        && lines.iter().any(|l| l.contains("syntax error"))
    {
        return true;
    }
    false
}

/// Whether a command that ran shows its objection again: it printed what the
/// checker observed (checked against the full output file when present so
/// shortened excerpts never hide a match in the middle), or it exited non-zero
/// without an unambiguous checker-side invocation mistake.
#[cold]
fn reproduced(ran: &Ran, observed: &str, out: Option<&Path>, checker_removed: &[String]) -> bool {
    let Ran::Exited(code, output) = ran else { return false };
    let needle = observed.trim();
    if !needle.is_empty() && output_has(output, out, needle) {
        return true;
    }
    *code != Some(0) && !is_checker_side_error(ran, observed, out, checker_removed)
}

/// Whether the project's permission rules and `pre_tool_use` hooks let the
/// command run as a bash call, as the checker's own would have had to. Runs
/// hooks under `mark` and forwards stop signals via `cancel`.
#[cold]
#[inline(never)]
async fn allowed(core: &Core, project: &Path, session: &str, command: &str, mark: &Mark, quit: &Arc<Notify>) -> bool {
    use open_max_core::{hooks, permissions};
    core.refresh_saved_approval_modes();
    let mode = core.approval_mode(project);
    if mode != ApprovalMode::Auto {
        return false;
    }
    let args = json!({ "command": command });
    let rules = permissions::Permissions::discover_for_mode(project, &core.data_dir, mode);
    if matches!(rules.evaluate("bash", &args), permissions::PermissionDecision::Deny { .. } | permissions::PermissionDecision::Ask) {
        return false;
    }
    let gates = hooks::Hooks::discover_for_mode(project, &core.data_dir, mode);
    let cancel = Arc::new(open_max_core::state::CancelToken::default());
    if crate::signalled() {
        cancel.cancel();
        return false;
    }
    let held = mark.hold();
    let watch = {
        let (quit, cancel) = (quit.clone(), cancel.clone());
        tokio::spawn(async move {
            quit.notified().await;
            cancel.cancel();
        })
    };
    let res = gates.pre_tool_use(session, "bash", &args, project, &cancel).await;
    watch.abort();
    Mark::release(held);
    core.refresh_saved_approval_modes();
    !crate::signalled() && core.approval_mode(project) == ApprovalMode::Auto && matches!(res, hooks::PreToolResult::Allow)
}

/// Recorded author-turn stats used to pick the checker's request budget, effort,
/// and clean-verified skip eligibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AuthorStats {
    requests: usize,
    cuts: usize,
    compactions: usize,
    images: usize,
    verified_after_last_edit: bool,
    reported_no_caveats: bool,
}

impl AuthorStats {
    #[cold]
    fn is_clean_short(&self) -> bool {
        self.requests > 0
            && self.requests <= FAST_PATH_MAX_AUTHOR_REQUESTS
            && self.cuts == 0
            && self.compactions == 0
            && self.images <= FAST_PATH_MAX_IMAGES
    }

    #[cold]
    fn can_skip_clean_verified(
        &self,
        effort: Option<Option<ReasoningEffort>>,
        outside_files: &[String],
    ) -> bool {
        let images_ok = if self.requests <= FAST_PATH_MAX_AUTHOR_REQUESTS {
            self.images <= FAST_PATH_MAX_IMAGES
        } else {
            self.images == 0
        };
        effort.is_none()
            && outside_files.is_empty()
            && self.requests >= CLEAN_VERIFIED_MIN_REQUESTS
            && self.requests <= CLEAN_VERIFIED_MAX_REQUESTS
            && self.cuts <= CLEAN_VERIFIED_MAX_CUTS
            && self.compactions == 0
            && images_ok
            && self.verified_after_last_edit
            && self.reported_no_caveats
    }
}

#[cold]
fn is_caveat_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cold]
fn is_zero_token(tok: &str) -> bool {
    !tok.is_empty() && tok.bytes().all(|b| b == b'0')
}

#[cold]
fn is_nonzero_int_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.bytes().all(|b| b.is_ascii_digit())
        && tok.bytes().any(|b| b != b'0')
}

/// Read up to three whitespace-separated word tokens immediately preceding
/// `pos` within the same clause (stopping at punctuation/newline delimiters),
/// returned nearest-first `(prev1, prev2, prev3)`.
#[cold]
fn prev_clause_tokens(s: &str, pos: usize) -> (Option<&str>, Option<&str>, Option<&str>) {
    let bytes = s.as_bytes();
    let mut i = pos;
    let read_prev = |idx: &mut usize| -> Option<&str> {
        while *idx > 0 && matches!(bytes[*idx - 1], b' ' | b'\t') {
            *idx -= 1;
        }
        let end = *idx;
        while *idx > 0 && is_caveat_word_byte(bytes[*idx - 1]) {
            *idx -= 1;
        }
        (*idx < end).then(|| &s[*idx..end])
    };
    let prev1 = read_prev(&mut i);
    let prev2 = if prev1.is_some() { read_prev(&mut i) } else { None };
    let prev3 = if prev2.is_some() { read_prev(&mut i) } else { None };
    (prev1, prev2, prev3)
}

/// True when `pos` (start of a failure/caveat token) is immediately negated or
/// zero-counted in the same clause, e.g. `0 failed`, `0 tests failed`,
/// `no errors`, `no failing`, `without error`, or `not broken`.
#[cold]
fn has_zero_or_negation_prefix(s: &str, pos: usize) -> bool {
    let is_neg = |w: &str| {
        is_zero_token(w) || matches!(w, "no" | "zero" | "none" | "not" | "without" | "never")
    };
    let is_unit = |w: &str| {
        matches!(
            w,
            "test"
                | "tests"
                | "check"
                | "checks"
                | "case"
                | "cases"
                | "spec"
                | "specs"
                | "suite"
                | "suites"
                | "assertion"
                | "assertions"
                | "item"
                | "items"
                | "task"
                | "tasks"
                | "step"
                | "steps"
                | "build"
                | "builds"
                | "lint"
                | "type"
                | "compile"
                | "runtime"
                | "syntax"
                | "validation"
        )
    };
    let (prev1, prev2, _) = prev_clause_tokens(s, pos);
    prev1.is_some_and(is_neg) || (prev1.is_some_and(is_unit) && prev2.is_some_and(is_neg))
}

/// True when `end` (right after a keyword such as `failed`, `skipped`, `error:`,
/// or `errors:`) is followed by a zero/none count value like `: 0`, `=0`, `(0)`,
/// `="0"`, or `: none`.
#[cold]
fn has_zero_or_none_suffix(s: &str, end: usize, after_colon: bool) -> bool {
    let bytes = s.as_bytes();
    let mut i = end;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if !after_colon {
        if i >= bytes.len() || !matches!(bytes[i], b':' | b'=' | b'(') {
            return false;
        }
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && is_caveat_word_byte(bytes[i]) {
        i += 1;
    }
    if start == i {
        return false;
    }
    let val = &s[start..i];
    is_zero_token(val) || matches!(val, "none" | "false")
}

/// True when `end` is followed by a nonzero count assignment such as `: 2`,
/// `=3`, `="2"`, or `(1)`.
#[cold]
fn has_nonzero_assignment_suffix(s: &str, end: usize) -> bool {
    let bytes = s.as_bytes();
    let mut i = end;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= bytes.len() || !matches!(bytes[i], b':' | b'=' | b'(') {
        return false;
    }
    i += 1;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && is_caveat_word_byte(bytes[i]) {
        i += 1;
    }
    is_nonzero_int_token(&s[start..i])
}

/// True when `"skipped"` at `at` in lowercased `lower` is part of a routine
/// passing test-runner summary line (e.g. `269 passed, 4 skipped, 1 xfailed`
/// or `test result: ok. 42 passed; 0 failed; 3 skipped`): the token immediately
/// before `"skipped"` is a positive integer, the same line contains a positive
/// count followed by `"passed"` or `"ok"`, and that line contains no nonzero
/// `"failed"`/`"error"`/`"errors"` count.
#[cold]
fn is_passing_test_summary_skip(lower: &str, at: usize) -> bool {
    let (prev1, _, _) = prev_clause_tokens(lower, at);
    if !prev1.is_some_and(is_nonzero_int_token) {
        return false;
    }
    let prev_nl = lower[..at].rfind('\n').map_or(0, |i| i + 1);
    let next_nl = lower[at..].find('\n').map_or(lower.len(), |i| at + i);
    let line = &lower[prev_nl..next_nl];
    let bytes = line.as_bytes();
    let left_boundary = |pos: usize| pos == 0 || !is_caveat_word_byte(bytes[pos - 1]);
    let right_boundary = |end: usize| end == bytes.len() || !is_caveat_word_byte(bytes[end]);

    let has_nonzero_pass = ["passed", "ok"].into_iter().any(|kw| {
        line.match_indices(kw).any(|(pos, _)| {
            let end = pos + kw.len();
            left_boundary(pos)
                && right_boundary(end)
                && prev_clause_tokens(line, pos).0.is_some_and(is_nonzero_int_token)
        })
    });
    if !has_nonzero_pass {
        return false;
    }

    let has_nonzero_failure = ["failed", "error", "errors"].into_iter().any(|kw| {
        line.match_indices(kw).any(|(pos, _)| {
            let end = pos + kw.len();
            if !left_boundary(pos) || !right_boundary(end) {
                return false;
            }
            if has_zero_or_negation_prefix(line, pos) || has_zero_or_none_suffix(line, end, false) {
                return false;
            }
            let (p1, p2, _) = prev_clause_tokens(line, pos);
            let nonzero_before = p1.is_some_and(is_nonzero_int_token)
                || (p1.is_some() && p2.is_some_and(is_nonzero_int_token));
            nonzero_before || has_nonzero_assignment_suffix(line, end)
        })
    });
    !has_nonzero_failure
}

/// True when `pos` in an author's final message is immediately preceded by a
/// historical qualifier (e.g. `previously failed in coldstart`) AND the same
/// sentence carries explicit resolution evidence (`fixed`, `resolved`, `passes`,
/// etc.) with no unresolved-work caveat (`still`, `needs`, `remains`, `unfixed`,
/// `but`, etc.).
#[cold]
fn has_resolved_past_prefix(s: &str, pos: usize) -> bool {
    let (prev1, _, _) = prev_clause_tokens(s, pos);
    if !prev1.is_some_and(|w| {
        matches!(w, "previously" | "formerly" | "originally" | "initially" | "earlier")
    }) {
        return false;
    }
    let bytes = s.as_bytes();
    let is_sent_end = |idx: usize| -> bool {
        match bytes[idx] {
            b'\n' | b';' | b'!' | b'?' => true,
            b'.' => idx + 1 >= bytes.len() || bytes[idx + 1].is_ascii_whitespace(),
            _ => false,
        }
    };
    let mut start = pos;
    while start > 0 && !is_sent_end(start - 1) {
        start -= 1;
    }
    let mut end = pos;
    while end < bytes.len() && !is_sent_end(end) {
        end += 1;
    }
    let sentence = &s[start..end];
    let mut saw_resolved = false;
    for tok in sentence.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if matches!(
            tok,
            "still"
                | "remains"
                | "remaining"
                | "needs"
                | "need"
                | "requires"
                | "require"
                | "todo"
                | "pending"
                | "unfixed"
                | "unresolved"
                | "not"
                | "never"
                | "cannot"
                | "unable"
                | "couldn"
                | "didn"
                | "doesn"
                | "isn"
                | "aren"
                | "wasn"
                | "weren"
                | "won"
                | "fail"
                | "fails"
                | "but"
                | "however"
                | "although"
                | "though"
                | "yet"
        ) {
            return false;
        }
        if matches!(
            tok,
            "fixed"
                | "resolved"
                | "repaired"
                | "corrected"
                | "enabled"
                | "restored"
                | "cleared"
                | "eliminated"
                | "addressed"
                | "passed"
                | "passes"
                | "passing"
                | "succeeded"
                | "succeeds"
                | "working"
                | "works"
                | "green"
        ) {
            saw_resolved = true;
        }
    }
    saw_resolved
}

/// True when a section-1 failure/skip word at `at..end` sits inside `(...)` on
/// a line that begins (after leading whitespace) with a zero-count bucket such
/// as `0 tests not started (parent test skipped or failed)` and carries no
/// explicit nonzero count inside the parentheses.
#[cold]
fn is_zero_count_parenthetical(lower: &str, at: usize, end: usize) -> bool {
    let prev_nl = lower[..at].rfind('\n').map_or(0, |i| i + 1);
    let next_nl = lower[at..].find('\n').map_or(lower.len(), |i| at + i);
    let line = &lower[prev_nl..next_nl];
    let rel = at - prev_nl;
    let rel_end = end - prev_nl;

    let (mut depth, mut open_pos) = (0usize, None);
    for (idx, b) in line.bytes().enumerate().take(rel) {
        match b {
            b'(' => {
                if depth == 0 {
                    open_pos = Some(idx);
                }
                depth += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open_pos = None;
                }
            }
            _ => {}
        }
    }
    let Some(open_idx) = open_pos.filter(|_| depth > 0) else {
        return false;
    };
    if !line[rel_end..].contains(')') {
        return false;
    }

    let (p1, p2, _) = prev_clause_tokens(line, rel);
    if p1.is_some_and(is_nonzero_int_token)
        || (p1.is_some() && p2.is_some_and(is_nonzero_int_token))
        || has_nonzero_assignment_suffix(line, rel_end)
    {
        return false;
    }

    let prefix = line[..open_idx].trim();
    let mut words = prefix.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    if !is_zero_token(first) {
        return false;
    }
    let mut saw_word = false;
    for w in words {
        if !w.bytes().all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'-' | b'/')) {
            return false;
        }
        saw_word = true;
    }
    saw_word
}

#[cold]
#[inline(never)]
fn text_has_caveat(text: &str, is_final_message: bool) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    let left_boundary = |at: usize| at == 0 || !is_caveat_word_byte(bytes[at - 1]);
    let right_boundary = |end: usize| end == bytes.len() || !is_caveat_word_byte(bytes[end]);

    // 1. Word-boundary failure/skip/broken words with zero/negation exclusions.
    for word in ["failed", "failing", "skipped", "broken"] {
        for (at, _) in lower.match_indices(word) {
            let end = at + word.len();
            if left_boundary(at)
                && right_boundary(end)
                && !has_zero_or_negation_prefix(&lower, at)
                && !has_zero_or_none_suffix(&lower, end, false)
                && !(is_final_message && has_resolved_past_prefix(&lower, at))
                && !is_zero_count_parenthetical(&lower, at, end)
                && !(word == "skipped" && is_passing_test_summary_skip(&lower, at))
            {
                return true;
            }
        }
    }

    // 2. Explicit `error:` / `errors:` markers (excluding Rust `::` paths and zero/none values).
    for kw in ["error:", "errors:"] {
        for (at, _) in lower.match_indices(kw) {
            let end = at + kw.len();
            let left_ok = left_boundary(at) && (at == 0 || bytes[at - 1] != b':');
            let right_ok = end == bytes.len() || bytes[end] != b':';
            if left_ok
                && right_ok
                && !has_zero_or_negation_prefix(&lower, at)
                && !has_zero_or_none_suffix(&lower, end, true)
            {
                return true;
            }
        }
    }

    // 3. Nonzero error counts (`2 errors`, `1 test error`, `errors=2`), while
    // allowing `0 errors`, `no errors`, `without error`, and prose like `error handling`.
    let is_fix_verb = |w: &str| {
        matches!(w, "fixed" | "resolved" | "corrected" | "repaired" | "eliminated" | "cleared")
    };
    let is_err_qual = |w: &str| {
        matches!(
            w,
            "test" | "tests" | "type" | "lint" | "build" | "compile" | "runtime" | "syntax" | "validation"
        )
    };
    for kw in ["error", "errors"] {
        for (at, _) in lower.match_indices(kw) {
            let end = at + kw.len();
            if !left_boundary(at) || !right_boundary(end) || has_zero_or_negation_prefix(&lower, at) {
                continue;
            }
            let (p1, p2, p3) = prev_clause_tokens(&lower, at);
            let nonzero_direct = p1.is_some_and(is_nonzero_int_token)
                && !(is_final_message && p2.is_some_and(is_fix_verb));
            let nonzero_qualified = p1.is_some_and(is_err_qual)
                && p2.is_some_and(is_nonzero_int_token)
                && !(is_final_message && p3.is_some_and(is_fix_verb));
            if nonzero_direct || nonzero_qualified {
                return true;
            }
            if kw == "errors" && has_nonzero_assignment_suffix(&lower, end) {
                return true;
            }
        }
    }

    // 4. Nonzero ignored test counts (e.g., cargo test `3 ignored`, `ignored: 2`),
    // allowing `0 ignored` and prose like `ignored whitespace`.
    for (at, _) in lower.match_indices("ignored") {
        let end = at + "ignored".len();
        if !left_boundary(at) || !right_boundary(end) {
            continue;
        }
        let (p1, p2, _) = prev_clause_tokens(&lower, at);
        let nonzero_before = p1.is_some_and(is_nonzero_int_token)
            || (p1.is_some_and(|w| matches!(w, "test" | "tests" | "case" | "cases"))
                && p2.is_some_and(is_nonzero_int_token));
        if nonzero_before || has_nonzero_assignment_suffix(&lower, end) {
            return true;
        }
    }

    // 5. Standalone caveat words and phrases (case-insensitive, word-bounded).
    for phrase in [
        "could not verify",
        "couldn't verify",
        "could not run",
        "couldn't run",
        "could not test",
        "couldn't test",
        "unable to verify",
        "unable to run",
        "unable to test",
        "unable to complete",
        "not verified",
        "unverified",
        "did not run",
        "didn't run",
        "partial fix",
        "partial solution",
        "partial implementation",
        "partial pass",
        "partial result",
        "partial results",
        "only partial",
        "partially implemented",
        "partially fixed",
        "partially verified",
        "partially working",
        "partially complete",
        "incomplete",
        "with errors",
        "with an error",
        "remaining errors",
        "unresolved errors",
        "traceback (most recent call last):",
    ] {
        for (at, _) in lower.match_indices(phrase) {
            let end = at + phrase.len();
            let right_ok = phrase.ends_with(':') || right_boundary(end);
            if left_boundary(at) && right_ok && !has_zero_or_negation_prefix(&lower, at) {
                return true;
            }
        }
    }

    false
}

/// True only when neither the author's final message nor the last verification
/// command's output mentions failing, skipped, broken, partial, or unverified
/// work (while allowing explicit zero-failure summaries such as `0 failed`,
/// `0 errors`, `no errors`, and `without error`).
#[cold]
fn author_reported_no_caveats(final_message: &str, last_check_output: Option<&str>) -> bool {
    !text_has_caveat(final_message, true)
        && last_check_output.is_none_or(|out| !text_has_caveat(out, false))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BashOp {
    Start,
    Seq,
    And,
    Or,
    Pipe,
}

/// Split a shell command into `(command_line, attached_heredoc_bodies)` pairs so
/// heredoc payloads are inspected alongside their launching command rather than
/// parsed as standalone shell commands.
#[cold]
fn split_heredoc_lines(cmd: &str) -> Vec<(String, String)> {
    let mut pending: std::collections::VecDeque<(String, bool)> = std::collections::VecDeque::new();
    let mut out: Vec<(String, String)> = Vec::new();
    for line in cmd.lines() {
        if let Some((delim, strip_tabs)) = pending.front() {
            let trimmed = if *strip_tabs { line.trim_start_matches('\t') } else { line };
            if trimmed == delim {
                pending.pop_front();
            } else if let Some((_, body)) = out.last_mut() {
                body.push_str(line);
                body.push('\n');
            }
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        let (mut i, mut quote) = (0usize, None::<char>);
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if q == '"' && c == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if c == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
                i += 1;
                continue;
            }
            if c == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
                break;
            }
            if c == '<' && chars.get(i + 1) == Some(&'<') {
                if chars.get(i + 2) == Some(&'<') {
                    i += 3;
                    continue;
                }
                i += 2;
                let strip_tabs = chars.get(i) == Some(&'-');
                if strip_tabs {
                    i += 1;
                }
                while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                    i += 1;
                }
                let (mut delim, mut dq) = (String::new(), None::<char>);
                while i < chars.len() {
                    let ch = chars[i];
                    if let Some(q) = dq {
                        if ch == q {
                            dq = None;
                        } else {
                            delim.push(ch);
                        }
                        i += 1;
                    } else if ch.is_whitespace() || matches!(ch, '<' | '>' | ';' | '|' | '&' | ')') {
                        break;
                    } else if ch == '\\' && i + 1 < chars.len() {
                        delim.push(chars[i + 1]);
                        i += 2;
                    } else if ch == '\'' || ch == '"' {
                        dq = Some(ch);
                        i += 1;
                    } else {
                        delim.push(ch);
                        i += 1;
                    }
                }
                if !delim.is_empty() {
                    pending.push_back((delim, strip_tabs));
                }
                continue;
            }
            i += 1;
        }
        out.push((line.to_string(), String::new()));
    }
    out
}

#[cold]
fn split_shell_ops(line: &str, mut op: BashOp) -> (Vec<(BashOp, String, String)>, BashOp) {
    let chars: Vec<char> = line.chars().collect();
    let (mut segs, mut raw, mut unq, mut quote, mut i) = (Vec::new(), String::new(), String::new(), None::<char>, 0usize);
    let push = |segs: &mut Vec<(BashOp, String, String)>, op: BashOp, raw: &mut String, unq: &mut String| {
        if !raw.trim().is_empty() {
            segs.push((op, std::mem::take(raw), std::mem::take(unq)));
        } else {
            raw.clear();
            unq.clear();
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            raw.push(c);
            if q == '"' && c == '\\' && i + 1 < chars.len() {
                raw.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            raw.push(c);
            raw.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            raw.push(c);
            i += 1;
            continue;
        }
        if c == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
            break;
        }
        if c == ';' {
            push(&mut segs, op, &mut raw, &mut unq);
            op = BashOp::Seq;
            i += 1;
            continue;
        }
        if c == '|' {
            if chars.get(i + 1) == Some(&'|') {
                push(&mut segs, op, &mut raw, &mut unq);
                op = BashOp::Or;
                i += 2;
                continue;
            }
            if i > 0 && chars[i - 1] == '>' {
                raw.push(c);
                unq.push(c);
                i += 1;
                continue;
            }
            push(&mut segs, op, &mut raw, &mut unq);
            op = BashOp::Pipe;
            i += 1;
            continue;
        }
        if c == '&' {
            let is_redir = chars.get(i + 1) == Some(&'>')
                || (i > 0 && matches!(chars[i - 1], '>' | '<'));
            if !is_redir {
                if chars.get(i + 1) == Some(&'&') {
                    push(&mut segs, op, &mut raw, &mut unq);
                    op = BashOp::And;
                    i += 2;
                    continue;
                }
                push(&mut segs, op, &mut raw, &mut unq);
                op = BashOp::Seq;
                i += 1;
                continue;
            }
        }
        raw.push(c);
        unq.push(c);
        i += 1;
    }
    let has_tail = !raw.trim().is_empty();
    push(&mut segs, op, &mut raw, &mut unq);
    let next_op = if has_tail { BashOp::Seq } else { op };
    (segs, next_op)
}

#[cold]
fn is_non_ws_target(target: &str) -> bool {
    target.is_empty()
        || target == "-"
        || matches!(target, "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/tmp" | "/var/tmp")
        || target.starts_with("/dev/fd/")
        || target.starts_with("/tmp/")
        || target.starts_with("/var/tmp/")
}

#[cold]
fn read_shell_word(chars: &[char], i: &mut usize) -> Option<String> {
    while *i < chars.len() && chars[*i].is_whitespace() {
        *i += 1;
    }
    if *i >= chars.len() || matches!(chars[*i], '<' | '>') {
        return None;
    }
    let (mut word, mut quote) = (String::new(), None::<char>);
    while *i < chars.len() {
        let c = chars[*i];
        if let Some(q) = quote {
            if q == '"' && c == '\\' && *i + 1 < chars.len() {
                *i += 1;
                word.push(chars[*i]);
            } else if c == q {
                quote = None;
            } else {
                word.push(c);
            }
            *i += 1;
            continue;
        }
        if c.is_whitespace() || matches!(c, '<' | '>') {
            break;
        }
        if c == '\\' && *i + 1 < chars.len() {
            *i += 1;
            word.push(chars[*i]);
            *i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            *i += 1;
            continue;
        }
        word.push(c);
        *i += 1;
    }
    Some(word)
}

#[cold]
fn is_null_or_std_target(target: &str) -> bool {
    target.is_empty()
        || target == "-"
        || matches!(target, "/dev/null" | "/dev/stdout" | "/dev/stderr")
        || target.starts_with("/dev/fd/")
}

#[cold]
fn parse_shell_segment_flags(raw: &str) -> (Vec<String>, bool, bool) {
    let chars: Vec<char> = raw.chars().collect();
    let (mut i, mut words, mut ws_redirect, mut any_out_redirect) = (0usize, Vec::new(), false, false);
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut p = i;
        if chars[p] == '&' && chars.get(p + 1) == Some(&'>') {
            p += 1;
        } else {
            while p < chars.len() && chars[p].is_ascii_digit() {
                p += 1;
            }
        }
        if matches!(chars.get(p), Some('>' | '<')) {
            let op = chars[p];
            i = p + 1;
            let mut is_out = op == '>';
            if op == '>' {
                if chars.get(i) == Some(&'>') || chars.get(i) == Some(&'|') {
                    i += 1;
                } else if chars.get(i) == Some(&'&') {
                    i += 1;
                    is_out = false;
                }
            } else if chars.get(i) == Some(&'>') {
                i += 1;
                is_out = true;
            } else {
                while matches!(chars.get(i), Some('<' | '&')) {
                    i += 1;
                }
            }
            if let Some(target) = read_shell_word(&chars, &mut i) {
                if is_out {
                    if !is_null_or_std_target(&target) {
                        any_out_redirect = true;
                    }
                    if !is_non_ws_target(&target) {
                        ws_redirect = true;
                    }
                }
            }
            continue;
        }
        if let Some(word) = read_shell_word(&chars, &mut i) {
            words.push(word);
        }
    }
    (words, ws_redirect, any_out_redirect)
}

#[cold]
fn parse_shell_segment(raw: &str) -> (Vec<String>, bool) {
    let (words, ws_redirect, _) = parse_shell_segment_flags(raw);
    (words, ws_redirect)
}

#[cold]
fn shell_prog_and_args(words: &[String]) -> Option<(&str, &str, &[String])> {
    let mut i = 0usize;
    loop {
        while let Some(tok) = words.get(i).map(String::as_str) {
            let is_env = tok.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
            if is_env || matches!(tok, "sudo" | "command" | "env" | "time" | "{" | "(") {
                i += 1;
                continue;
            }
            break;
        }
        let raw_prog = words.get(i)?.as_str();
        let prog = raw_prog.rsplit('/').next().unwrap_or(raw_prog);
        if prog == "timeout" {
            let mut j = i + 1;
            while let Some(arg) = words.get(j).map(String::as_str) {
                if arg == "--" {
                    j += 1;
                    break;
                }
                if matches!(arg, "-s" | "--signal" | "-k" | "--kill-after") {
                    j += 2;
                    continue;
                }
                if arg.starts_with('-') {
                    j += 1;
                    continue;
                }
                break;
            }
            // Skip duration token and unwrap the timed command when present.
            if j + 1 < words.len() {
                i = j + 1;
                continue;
            }
        }
        return Some((raw_prog, prog, &words[i + 1..]));
    }
}

#[cold]
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

#[cold]
fn shell_targets_workspace(prog: &str, args: &[String]) -> bool {
    if prog == "dd" {
        return args.iter().filter_map(|a| a.strip_prefix("of=")).any(|t| !is_non_ws_target(t));
    }
    if matches!(prog, "cp" | "mv" | "install" | "ln") {
        let (mut target_dir, mut i) = (None, 0usize);
        while i < args.len() {
            if let Some(d) = args[i].strip_prefix("--target-directory=") {
                target_dir = Some(d);
            } else if matches!(args[i].as_str(), "-t" | "--target-directory") {
                i += 1;
                target_dir = args.get(i).map(String::as_str);
            }
            i += 1;
        }
        if let Some(d) = target_dir {
            return !is_non_ws_target(d);
        }
        return args.iter().map(String::as_str).rfind(|a| !a.starts_with('-')).is_some_and(|dst| !is_non_ws_target(dst));
    }
    args.iter().map(String::as_str).filter(|a| !a.starts_with('-')).any(|p| !is_non_ws_target(p))
}

const MAX_INSPECT_SCRIPT_BYTES: usize = 65_536;

#[cold]
fn is_python_prog(prog: &str) -> bool {
    matches!(prog, "python" | "python3")
        || prog
            .strip_prefix("python3.")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

#[cold]
fn is_python_read_mode(mode: &[u8]) -> bool {
    if mode.starts_with(b"r:") {
        return true;
    }
    (1..=3).contains(&mode.len())
        && mode.iter().all(|&b| matches!(b, b'r' | b'b' | b't' | b'U'))
        && mode.contains(&b'r')
}

#[cold]
fn skip_py_ws_and_comments(bytes: &[u8], i: &mut usize, end: usize) {
    while *i < end {
        if bytes[*i].is_ascii_whitespace() {
            *i += 1;
        } else if bytes[*i] == b'#' {
            while *i < end && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else {
            break;
        }
    }
}

/// Parse a plain (non-f-string, non-triple-quoted) Python string literal starting
/// at `pos` using pure byte scanning (never slicing `&str` on byte indices).
#[cold]
fn read_py_plain_quoted(bytes: &[u8], mut pos: usize, end: usize) -> Option<(&[u8], usize)> {
    if pos >= end {
        return None;
    }
    if matches!(bytes[pos], b'r' | b'R' | b'u' | b'U' | b'b' | b'B')
        && pos + 1 < end
        && matches!(bytes[pos + 1], b'\'' | b'"')
    {
        pos += 1;
    }
    let q = *bytes.get(pos)?;
    if !matches!(q, b'\'' | b'"') {
        return None;
    }
    if pos + 2 < end && bytes[pos + 1] == q && bytes[pos + 2] == q {
        return None;
    }
    let start = pos + 1;
    let mut i = start;
    while i < end {
        if bytes[i] == b'\\' && i + 1 < end {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return Some((&bytes[start..i], i + 1));
        }
        i += 1;
    }
    None
}

/// True when the expression at `pos` is a plain read-only mode string literal
/// immediately followed by `,` or `)` (so `'r' + '+'` or a variable `mode` returns false).
#[cold]
fn py_mode_expr_is_readonly(bytes: &[u8], pos: usize, end: usize) -> Option<usize> {
    let (lit, mut next) = read_py_plain_quoted(bytes, pos, end)?;
    if !is_python_read_mode(lit) {
        return None;
    }
    skip_py_ws_and_comments(bytes, &mut next, end);
    if next < end && matches!(bytes[next], b',' | b')') {
        Some(next)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptLang {
    Python,
    Node,
    Ruby,
    Perl,
}

#[derive(Clone, Copy)]
enum MutTarget {
    First,
    Second,
    Both,
    All,
    Receiver,
    ReceiverAndFirst,
    Always,
}

#[cold]
fn skip_script_ws_and_comments(bytes: &[u8], i: &mut usize, end: usize, lang: ScriptLang) {
    while *i < end {
        if bytes[*i].is_ascii_whitespace() {
            *i += 1;
        } else if (lang != ScriptLang::Node && bytes[*i] == b'#')
            || (lang == ScriptLang::Node && bytes[*i] == b'/' && bytes.get(*i + 1) == Some(&b'/'))
        {
            while *i < end && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else if lang == ScriptLang::Node && bytes[*i] == b'/' && bytes.get(*i + 1) == Some(&b'*') {
            *i += 2;
            while *i + 1 < end && !(bytes[*i] == b'*' && bytes[*i + 1] == b'/') {
                *i += 1;
            }
            *i = (*i + 2).min(end);
        } else {
            break;
        }
    }
}

#[cold]
fn read_script_plain_quoted(
    bytes: &[u8],
    pos: usize,
    end: usize,
    lang: ScriptLang,
) -> Option<(&[u8], usize, u8)> {
    if lang == ScriptLang::Python {
        let q_pos = if pos + 1 < end
            && matches!(bytes[pos], b'r' | b'R' | b'u' | b'U' | b'b' | b'B')
            && matches!(bytes[pos + 1], b'\'' | b'"')
        {
            pos + 1
        } else {
            pos
        };
        let (lit, next) = read_py_plain_quoted(bytes, pos, end)?;
        return Some((lit, next, bytes[q_pos]));
    }
    if pos >= end {
        return None;
    }
    let q = bytes[pos];
    if !matches!(q, b'\'' | b'"') {
        return None;
    }
    let start = pos + 1;
    let mut i = start;
    while i < end {
        if bytes[i] == b'\\' && i + 1 < end {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return Some((&bytes[start..i], i + 1, q));
        }
        i += 1;
    }
    None
}

#[cold]
fn tmp_literal_inside_project(s: &str, project_root: &Path) -> bool {
    let p = Path::new(s);
    if p.starts_with(project_root) {
        return true;
    }
    let Ok(canon_root) = std::fs::canonicalize(project_root) else {
        return false;
    };
    if p.starts_with(&canon_root) {
        return true;
    }
    for prefix in ["/tmp/", "/var/tmp/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let rest = rest.trim_start_matches('/');
            let root_prefix = Path::new(prefix.trim_end_matches('/'));
            if let Ok(canon_prefix) = std::fs::canonicalize(root_prefix) {
                if canon_prefix.join(rest).starts_with(&canon_root) {
                    return true;
                }
            }
        }
    }
    let mut cur = Some(p);
    while let Some(cand) = cur {
        if let Ok(canon) = std::fs::canonicalize(cand) {
            return canon.starts_with(&canon_root);
        }
        cur = cand.parent();
    }
    false
}

#[cold]
fn is_safe_tmp_literal(
    lit: &[u8],
    quote: u8,
    lang: ScriptLang,
    project_root: Option<&Path>,
) -> bool {
    let Ok(s) = std::str::from_utf8(lit) else {
        return false;
    };
    if s.contains('\0') || s.contains('\\') {
        return false;
    }
    if lang == ScriptLang::Ruby && quote == b'"' && s.contains("#{") {
        return false;
    }
    if lang == ScriptLang::Perl && quote == b'"' && (s.contains('$') || s.contains('@')) {
        return false;
    }
    let rest = if let Some(r) = s.strip_prefix("/tmp/") {
        r
    } else if let Some(r) = s.strip_prefix("/var/tmp/") {
        r
    } else {
        return false;
    };
    if rest.trim_start_matches('/').is_empty() || s.split('/').any(|seg| seg == "..") {
        return false;
    }
    !project_root.is_some_and(|root| tmp_literal_inside_project(s, root))
}

/// True when the expression at `pos` is an explicit, uninterpolated `/tmp/` or
/// `/var/tmp/` string literal (outside `project_root`, with no `..` traversal
/// and no trailing `+`/`%`/etc. expression) immediately followed by `,` or `)`.
#[cold]
fn expr_is_safe_tmp_path(
    bytes: &[u8],
    pos: usize,
    end: usize,
    lang: ScriptLang,
    allow_py_path_ctor: bool,
    project_root: Option<&Path>,
) -> Option<usize> {
    if let Some((lit, mut next, quote)) = read_script_plain_quoted(bytes, pos, end, lang) {
        if !is_safe_tmp_literal(lit, quote, lang, project_root) {
            return None;
        }
        skip_script_ws_and_comments(bytes, &mut next, end, lang);
        return (next < end && matches!(bytes[next], b',' | b')')).then_some(next);
    }
    if allow_py_path_ctor && lang == ScriptLang::Python {
        let mut p = pos;
        if bytes[p..end].starts_with(b"pathlib.") {
            p += b"pathlib.".len();
        }
        if !bytes[p..end].starts_with(b"Path(") {
            return None;
        }
        p += b"Path(".len();
        skip_script_ws_and_comments(bytes, &mut p, end, lang);
        let (lit, mut next, quote) = read_script_plain_quoted(bytes, p, end, lang)?;
        if !is_safe_tmp_literal(lit, quote, lang, project_root) {
            return None;
        }
        skip_script_ws_and_comments(bytes, &mut next, end, lang);
        if next >= end || bytes[next] != b')' {
            return None;
        }
        next += 1;
        skip_script_ws_and_comments(bytes, &mut next, end, lang);
        return (next < end && matches!(bytes[next], b',' | b')')).then_some(next);
    }
    None
}

/// True when the receiver immediately preceding `dot_pos` is `Path('/tmp/...')`
/// or `pathlib.Path('/tmp/...')` with a safe literal path outside `project_root`
/// and no chained ops.
#[cold]
fn receiver_is_safe_tmp_path(bytes: &[u8], dot_pos: usize, project_root: Option<&Path>) -> bool {
    let line_start = bytes[..dot_pos].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let prefix = &bytes[line_start..dot_pos];
    let mut scan = prefix.len();
    while scan >= b"Path(".len() {
        let Some(rel) = prefix[..scan].windows(b"Path(".len()).rposition(|w| w == b"Path(") else {
            return false;
        };
        let abs = line_start + rel;
        let left_ok = if abs == 0 {
            true
        } else if bytes[abs - 1] == b'.' {
            bytes[..abs].ends_with(b"pathlib.")
                && (abs == b"pathlib.".len()
                    || !(bytes[abs - b"pathlib.".len() - 1].is_ascii_alphanumeric()
                        || bytes[abs - b"pathlib.".len() - 1] == b'_'))
        } else {
            !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_')
        };
        if left_ok {
            let mut p = abs + b"Path(".len();
            skip_script_ws_and_comments(bytes, &mut p, dot_pos, ScriptLang::Python);
            if let Some((lit, mut next, quote)) =
                read_script_plain_quoted(bytes, p, dot_pos, ScriptLang::Python)
            {
                if is_safe_tmp_literal(lit, quote, ScriptLang::Python, project_root) {
                    skip_script_ws_and_comments(bytes, &mut next, dot_pos, ScriptLang::Python);
                    if next < dot_pos && bytes[next] == b')' {
                        next += 1;
                        while next < dot_pos && matches!(bytes[next], b' ' | b'\t') {
                            next += 1;
                        }
                        if next == dot_pos {
                            return true;
                        }
                    }
                }
            }
        }
        scan = rel;
    }
    false
}

/// Skip one quoted string literal (or JS template literal) starting at `bytes[*i]`.
#[cold]
fn skip_script_string(bytes: &[u8], i: &mut usize, end: usize, lang: ScriptLang) {
    let q = bytes[*i];
    if lang == ScriptLang::Python
        && (q == b'\'' || q == b'"')
        && *i + 2 < end
        && bytes[*i + 1] == q
        && bytes[*i + 2] == q
    {
        *i += 3;
        while *i < end {
            if bytes[*i] == b'\\' && *i + 1 < end {
                *i += 2;
                continue;
            }
            if bytes[*i] == q && *i + 2 < end && bytes[*i + 1] == q && bytes[*i + 2] == q {
                *i += 3;
                return;
            }
            *i += 1;
        }
        return;
    }
    *i += 1;
    while *i < end {
        if bytes[*i] == b'\\' && *i + 1 < end {
            *i += 2;
            continue;
        }
        if bytes[*i] == q {
            *i += 1;
            return;
        }
        *i += 1;
    }
}

/// True when the call whose `(` is at `open_paren` has a balanced closing `)`
/// and its target path argument(s) (per `target`) are explicit safe `/tmp/` or
/// `/var/tmp/` string literals.
#[cold]
fn call_targets_only_safe_tmp(
    bytes: &[u8],
    open_paren: usize,
    target: MutTarget,
    lang: ScriptLang,
    project_root: Option<&Path>,
) -> bool {
    if matches!(target, MutTarget::Always) || bytes.get(open_paren) != Some(&b'(') {
        return false;
    }
    let end = bytes.len();
    let mut i = open_paren + 1;
    let (mut depth, mut arg_idx, mut at_arg_start) = (1usize, 0usize, true);
    let (mut arg0_ok, mut arg1_ok, mut all_ok, mut saw_arg, mut closed) =
        (false, false, true, false, false);
    while i < end {
        if depth == 1 && at_arg_start {
            skip_script_ws_and_comments(bytes, &mut i, end, lang);
            if i >= end {
                break;
            }
            if bytes[i] == b')' {
                closed = true;
                break;
            }
            saw_arg = true;
            if lang == ScriptLang::Python && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                let kw_start = i;
                let mut kw_end = i + 1;
                while kw_end < end
                    && (bytes[kw_end].is_ascii_alphanumeric() || bytes[kw_end] == b'_')
                {
                    kw_end += 1;
                }
                let mut eq = kw_end;
                while eq < end && bytes[eq].is_ascii_whitespace() {
                    eq += 1;
                }
                if eq < end && bytes[eq] == b'=' && bytes.get(eq + 1) != Some(&b'=') {
                    let kw = &bytes[kw_start..kw_end];
                    i = eq + 1;
                    skip_script_ws_and_comments(bytes, &mut i, end, lang);
                    if matches!(target, MutTarget::First)
                        && matches!(kw, b"path" | b"file" | b"filename" | b"fname" | b"path_or_buf")
                    {
                        if let Some(next) = expr_is_safe_tmp_path(bytes, i, end, lang, false, project_root) {
                            arg0_ok = true;
                            i = next;
                        }
                    } else {
                        all_ok = false;
                    }
                    at_arg_start = false;
                    continue;
                }
            }
            let allow_path = matches!(target, MutTarget::ReceiverAndFirst) && arg_idx == 0;
            if let Some(next) = expr_is_safe_tmp_path(bytes, i, end, lang, allow_path, project_root) {
                match arg_idx {
                    0 => arg0_ok = true,
                    1 => arg1_ok = true,
                    _ => {}
                }
                i = next;
            } else {
                all_ok = false;
            }
            at_arg_start = false;
            continue;
        }
        match bytes[i] {
            b'#' if lang != ScriptLang::Node => {
                while i < end && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if lang == ScriptLang::Node && bytes.get(i + 1) == Some(&b'/') => {
                while i < end && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if lang == ScriptLang::Node && bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < end && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(end);
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    closed = true;
                    break;
                }
                i += 1;
            }
            b',' if depth == 1 => {
                arg_idx += 1;
                at_arg_start = true;
                i += 1;
            }
            b'\'' | b'"' => skip_script_string(bytes, &mut i, end, lang),
            b'`' if lang == ScriptLang::Node => skip_script_string(bytes, &mut i, end, lang),
            _ => i += 1,
        }
    }
    if !closed {
        return false;
    }
    match target {
        MutTarget::First | MutTarget::ReceiverAndFirst => arg0_ok,
        MutTarget::Second => arg1_ok,
        MutTarget::Both => arg0_ok && arg1_ok,
        MutTarget::All => saw_arg && all_ok,
        MutTarget::Receiver => true,
        MutTarget::Always => false,
    }
}

/// Detect Python (or Ruby `File.open`) `open(...)` / `Path.open(...)` calls that
/// pass a writing or dynamically computed mode (positional or `mode=...`), using
/// byte-safe scanning so valid multibyte UTF-8 text never panics. When `allow_tmp`
/// is true, explicit uninterpolated `/tmp/` or `/var/tmp/` string-literal targets
/// outside `project_root` (without `..`) do not count as workspace edits.
#[cold]
fn has_python_write_open_in(
    code: &str,
    lang: ScriptLang,
    project_root: Option<&Path>,
    allow_tmp: bool,
) -> bool {
    let bytes = code.as_bytes();
    for (idx, _) in code.match_indices("open(") {
        if idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_') {
            continue;
        }
        let line_start = bytes[..idx].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        if bytes[line_start..idx].iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'#') {
            continue;
        }
        let (is_path_method, is_os_open) = if idx > 0 && bytes[idx - 1] == b'.' {
            let mod_end = idx - 1;
            let mod_start = bytes[..mod_end]
                .iter()
                .rposition(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
                .map_or(0, |p| p + 1);
            let owner = &bytes[mod_start..mod_end];
            let os = owner == b"os";
            let is_mod = matches!(
                owner,
                b"io" | b"codecs" | b"gzip" | b"bz2" | b"lzma" | b"tarfile" | b"os" | b"File"
            );
            (!is_mod, os)
        } else {
            (false, false)
        };
        if is_os_open {
            continue;
        }
        let mode_pos = usize::from(!is_path_method);
        let mut i = idx + "open(".len();
        let end = bytes.len();
        let (mut depth, mut arg_idx, mut at_arg_start) = (1usize, 0usize, true);
        let mut writes = false;
        let mut closed = false;
        let mut target_is_safe_tmp = is_path_method
            && lang == ScriptLang::Python
            && idx > 0
            && receiver_is_safe_tmp_path(bytes, idx - 1, project_root);
        while i < end {
            if depth == 1 && at_arg_start {
                skip_py_ws_and_comments(bytes, &mut i, end);
                if i >= end {
                    break;
                }
                if bytes[i] == b')' {
                    closed = true;
                    break;
                }
                if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                    let kw_start = i;
                    let mut kw_end = i + 1;
                    while kw_end < end
                        && (bytes[kw_end].is_ascii_alphanumeric() || bytes[kw_end] == b'_')
                    {
                        kw_end += 1;
                    }
                    let mut eq = kw_end;
                    while eq < end && bytes[eq].is_ascii_whitespace() {
                        eq += 1;
                    }
                    if eq < end && bytes[eq] == b'=' && bytes.get(eq + 1) != Some(&b'=') {
                        let kw = &bytes[kw_start..kw_end];
                        i = eq + 1;
                        if kw == b"mode" {
                            skip_py_ws_and_comments(bytes, &mut i, end);
                            if let Some(next) = py_mode_expr_is_readonly(bytes, i, end) {
                                i = next;
                            } else {
                                writes = true;
                            }
                        } else if !is_path_method && matches!(kw, b"file" | b"filename") {
                            skip_py_ws_and_comments(bytes, &mut i, end);
                            if let Some(next) = expr_is_safe_tmp_path(bytes, i, end, lang, true, project_root) {
                                target_is_safe_tmp = true;
                                i = next;
                            }
                        }
                        at_arg_start = false;
                        continue;
                    }
                }
                if !is_path_method && arg_idx == 0 {
                    if let Some(next) = expr_is_safe_tmp_path(bytes, i, end, lang, true, project_root) {
                        target_is_safe_tmp = true;
                        i = next;
                        at_arg_start = false;
                        continue;
                    }
                }
                if arg_idx == mode_pos {
                    if let Some(next) = py_mode_expr_is_readonly(bytes, i, end) {
                        i = next;
                    } else {
                        writes = true;
                    }
                }
                at_arg_start = false;
                continue;
            }
            match bytes[i] {
                b'#' => {
                    while i < end && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                b',' if depth == 1 => {
                    arg_idx += 1;
                    at_arg_start = true;
                    i += 1;
                }
                q @ (b'\'' | b'"') => {
                    i += 1;
                    while i < end {
                        if bytes[i] == b'\\' && i + 1 < end {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == q {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        if writes && !(allow_tmp && closed && target_is_safe_tmp) {
            return true;
        }
    }
    false
}

#[cold]
fn has_mut_call_outside_tmp(
    code: &str,
    comment: &str,
    needles: &[(&str, MutTarget)],
    lang: ScriptLang,
    project_root: Option<&Path>,
    allow_tmp: bool,
) -> bool {
    let bytes = code.as_bytes();
    for &(needle, target) in needles {
        for (idx, _) in code.match_indices(needle) {
            let line_start = bytes[..idx].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
            if code[line_start..].trim_start().starts_with(comment) {
                continue;
            }
            // `os.unlink(` and `os.rename(` are checked by their dedicated `os.*` entries.
            if lang == ScriptLang::Python && matches!(needle, ".unlink(" | ".rename(") && idx >= 2 {
                let is_os = &bytes[idx - 2..idx] == b"os"
                    && (idx == 2 || !(bytes[idx - 3].is_ascii_alphanumeric() || bytes[idx - 3] == b'_'));
                if is_os {
                    continue;
                }
            }
            if !allow_tmp || matches!(target, MutTarget::Always) {
                return true;
            }
            if matches!(target, MutTarget::Receiver | MutTarget::ReceiverAndFirst)
                && !receiver_is_safe_tmp_path(bytes, idx, project_root)
            {
                return true;
            }
            let open_paren = if needle.ends_with('(') {
                idx + needle.len() - 1
            } else {
                let mut p = idx + needle.len();
                while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
                    p += 1;
                }
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                if bytes.get(p) == Some(&b'(') {
                    p
                } else {
                    return true;
                }
            };
            if !call_targets_only_safe_tmp(bytes, open_paren, target, lang, project_root) {
                return true;
            }
        }
    }
    false
}

#[cold]
fn has_perl_write_open(code: &str, project_root: Option<&Path>, allow_tmp: bool) -> bool {
    let bytes = code.as_bytes();
    for (idx, _) in code.match_indices("open(") {
        if idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_') {
            continue;
        }
        let line_start = bytes[..idx].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        if code[line_start..].trim_start().starts_with('#') {
            continue;
        }
        let line_end = bytes[idx..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |p| idx + p);
        let line = &code[line_start..line_end];
        if !["'>'", "\">\"", "'>>'", "\">>\"", "'>", "\">"].iter().any(|m| line.contains(m)) {
            continue;
        }
        if !allow_tmp {
            return true;
        }
        let end = bytes.len();
        let mut i = idx + "open(".len();
        let (mut depth, mut arg_idx, mut at_arg_start) = (1usize, 0usize, true);
        let (mut closed, mut mode_only_write, mut two_arg_safe_tmp, mut three_arg_safe_tmp) =
            (false, false, false, false);
        while i < end {
            if depth == 1 && at_arg_start {
                skip_script_ws_and_comments(bytes, &mut i, end, ScriptLang::Perl);
                if i >= end {
                    break;
                }
                if bytes[i] == b')' {
                    closed = true;
                    break;
                }
                if arg_idx == 1 {
                    if let Some((lit, mut next, quote)) =
                        read_script_plain_quoted(bytes, i, end, ScriptLang::Perl)
                    {
                        skip_script_ws_and_comments(bytes, &mut next, end, ScriptLang::Perl);
                        if next < end && matches!(bytes[next], b',' | b')') {
                            let mode_str = std::str::from_utf8(lit).unwrap_or("");
                            if matches!(mode_str, ">" | ">>" | "+>" | "+>>") {
                                mode_only_write = true;
                            } else if let Some(rest) = mode_str
                                .strip_prefix("+>>")
                                .or_else(|| mode_str.strip_prefix(">>"))
                                .or_else(|| mode_str.strip_prefix("+>"))
                                .or_else(|| mode_str.strip_prefix('>'))
                            {
                                let trimmed = rest.trim_start();
                                if is_safe_tmp_literal(
                                    trimmed.as_bytes(),
                                    quote,
                                    ScriptLang::Perl,
                                    project_root,
                                ) {
                                    two_arg_safe_tmp = true;
                                }
                            }
                            i = next;
                            at_arg_start = false;
                            continue;
                        }
                    }
                } else if arg_idx == 2 {
                    if let Some(next) =
                        expr_is_safe_tmp_path(bytes, i, end, ScriptLang::Perl, false, project_root)
                    {
                        three_arg_safe_tmp = true;
                        i = next;
                        at_arg_start = false;
                        continue;
                    }
                }
                at_arg_start = false;
                continue;
            }
            match bytes[i] {
                b'#' => {
                    while i < end && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                b',' if depth == 1 => {
                    arg_idx += 1;
                    at_arg_start = true;
                    i += 1;
                }
                b'\'' | b'"' => skip_script_string(bytes, &mut i, end, ScriptLang::Perl),
                _ => i += 1,
            }
        }
        let safe_tmp = closed
            && ((two_arg_safe_tmp && arg_idx == 1)
                || (mode_only_write && three_arg_safe_tmp && arg_idx == 2));
        if !safe_tmp {
            return true;
        }
    }
    false
}

#[cold]
fn script_writes_files_mode(
    prog: &str,
    code: &str,
    project_root: Option<&Path>,
    allow_tmp: bool,
) -> bool {
    if is_python_prog(prog) {
        const PY_MUT: &[(&str, MutTarget)] = &[
            (".write_text(", MutTarget::Receiver),
            (".write_bytes(", MutTarget::Receiver),
            ("shutil.copy", MutTarget::Second),
            ("shutil.move", MutTarget::Both),
            ("shutil.rmtree", MutTarget::First),
            ("os.remove", MutTarget::First),
            ("os.unlink", MutTarget::First),
            ("os.rename", MutTarget::Both),
            ("os.replace", MutTarget::Both),
            ("os.makedirs", MutTarget::First),
            (".unlink(", MutTarget::Receiver),
            (".rename(", MutTarget::ReceiverAndFirst),
            ("json.dump(", MutTarget::Always),
            (".to_csv(", MutTarget::First),
            (".to_json(", MutTarget::First),
            (".to_parquet(", MutTarget::First),
            (".to_excel(", MutTarget::First),
            (".to_pickle(", MutTarget::First),
            (".savefig(", MutTarget::First),
            ("np.save(", MutTarget::First),
            ("np.savez(", MutTarget::First),
            ("np.savetxt(", MutTarget::First),
            ("imwrite(", MutTarget::First),
            ("torch.save(", MutTarget::Second),
            ("pickle.dump(", MutTarget::Always),
            ("yaml.dump(", MutTarget::Always),
            ("yaml.safe_dump(", MutTarget::Always),
            ("O_WRONLY", MutTarget::Always),
            ("O_RDWR", MutTarget::Always),
            ("O_CREAT", MutTarget::Always),
            ("O_TRUNC", MutTarget::Always),
            ("O_APPEND", MutTarget::Always),
        ];
        return has_python_write_open_in(code, ScriptLang::Python, project_root, allow_tmp)
            || has_mut_call_outside_tmp(code, "#", PY_MUT, ScriptLang::Python, project_root, allow_tmp);
    }
    if matches!(prog, "node" | "tsx" | "ts-node" | "deno" | "bun") {
        const NODE_MUT: &[(&str, MutTarget)] = &[
            ("writeFile", MutTarget::First),
            ("appendFile", MutTarget::First),
            ("createWriteStream", MutTarget::First),
            ("cpSync", MutTarget::Second),
            ("copyFile", MutTarget::Second),
            ("unlink", MutTarget::First),
            ("renameSync", MutTarget::Both),
            ("mkdirSync", MutTarget::First),
            ("rmSync", MutTarget::First),
            ("writeTextFile", MutTarget::First),
            ("Bun.write(", MutTarget::First),
            ("fs.rm(", MutTarget::First),
            ("promises.rm(", MutTarget::First),
            ("fs.rename(", MutTarget::Both),
            ("fs.mkdir(", MutTarget::First),
        ];
        return has_mut_call_outside_tmp(code, "//", NODE_MUT, ScriptLang::Node, project_root, allow_tmp);
    }
    if prog == "ruby" {
        const RUBY_MUT: &[(&str, MutTarget)] = &[
            ("File.write(", MutTarget::First),
            ("IO.write(", MutTarget::First),
            ("FileUtils.", MutTarget::Always),
            ("File.delete(", MutTarget::All),
            ("File.unlink(", MutTarget::All),
            ("File.rename(", MutTarget::Both),
            ("Dir.mkdir(", MutTarget::First),
        ];
        return has_mut_call_outside_tmp(code, "#", RUBY_MUT, ScriptLang::Ruby, project_root, allow_tmp)
            || (code.contains("File.open(")
                && has_python_write_open_in(code, ScriptLang::Ruby, project_root, allow_tmp));
    }
    if prog == "perl" {
        const PERL_MUT: &[(&str, MutTarget)] = &[
            ("spew(", MutTarget::Always),
            ("unlink(", MutTarget::All),
            ("rename(", MutTarget::Both),
        ];
        return has_perl_write_open(code, project_root, allow_tmp)
            || has_mut_call_outside_tmp(code, "#", PERL_MUT, ScriptLang::Perl, project_root, allow_tmp);
    }
    false
}

#[cold]
fn script_writes_files_in(prog: &str, code: &str, project_root: Option<&Path>) -> bool {
    script_writes_files_mode(prog, code, project_root, true)
}

#[cfg(test)]
#[cold]
fn script_writes_files(prog: &str, code: &str) -> bool {
    script_writes_files_in(prog, code, None)
}

#[cold]
fn first_subcommand<'a>(args: &'a [String], valued_flags: &[&str]) -> Option<(&'a str, &'a [String])> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return args.get(i + 1).map(|s| (s.as_str(), &args[i + 2..]));
        }
        if valued_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some((a, &args[i + 1..]));
    }
    None
}

#[cold]
fn cargo_args_without_toolchain(args: &[String]) -> &[String] {
    if args.first().is_some_and(|a| a.starts_with('+')) {
        &args[1..]
    } else {
        args
    }
}

#[cold]
fn is_pkg_mutating_cmd(prog: &str, args: &[String]) -> bool {
    match prog {
        "npm" | "yarn" | "pnpm" | "bun" => first_subcommand(args, &["-C", "--prefix", "--cwd", "--dir"])
            .is_some_and(|(s, _)| matches!(s, "install" | "i" | "ci" | "add" | "remove" | "rm" | "uninstall" | "update" | "upgrade" | "init" | "create")),
        "cargo" => first_subcommand(cargo_args_without_toolchain(args), &["-C", "--manifest-path", "--target-dir", "--color"])
            .is_some_and(|(s, _)| matches!(s, "add" | "remove" | "rm" | "install" | "uninstall" | "update" | "init" | "new")),
        "uv" => first_subcommand(args, &["--directory", "--project", "--python"]).is_some_and(|(s, rest)| {
            matches!(s, "sync" | "add" | "remove" | "lock" | "init" | "venv")
                || (s == "pip" && first_subcommand(rest, &[]).is_some_and(|(ps, _)| matches!(ps, "install" | "uninstall" | "sync")))
        }),
        "poetry" | "pipenv" | "pdm" | "hatch" => first_subcommand(args, &["-C", "--directory"])
            .is_some_and(|(s, _)| matches!(s, "install" | "add" | "remove" | "lock" | "update" | "init")),
        "pip" | "pip3" => first_subcommand(args, &[]).is_some_and(|(s, _)| matches!(s, "install" | "uninstall")),
        "python" | "python3" => args.iter().position(|a| a == "-m").is_some_and(|pos| {
            args.get(pos + 1).is_some_and(|m| m == "pip")
                && first_subcommand(&args[pos + 2..], &[]).is_some_and(|(s, _)| matches!(s, "install" | "uninstall"))
        }),
        "bundle" => first_subcommand(args, &[]).is_some_and(|(s, _)| matches!(s, "install" | "add" | "remove" | "update")),
        _ => false,
    }
}

/// True only when a non-mutating command is a recognized verification, test,
/// build, lint, assertion, or script-execution command (never package installs,
/// downloads, or shallow inspection commands).
#[cold]
fn is_verification_cmd(
    raw_prog: &str,
    prog: &str,
    args: &[String],
    has_heredoc: bool,
    heredoc_body: &str,
    project_root: Option<&Path>,
) -> bool {
    is_verification_cmd_depth(raw_prog, prog, args, has_heredoc, heredoc_body, project_root, 0)
}

#[cold]
fn is_verification_cmd_depth(
    raw_prog: &str,
    prog: &str,
    args: &[String],
    has_heredoc: bool,
    heredoc_body: &str,
    project_root: Option<&Path>,
    depth: u8,
) -> bool {
    let check_inner = |rest: &[String], valued: &[&str]| {
        depth < 2
            && first_subcommand(rest, valued).is_some_and(|(sub, sub_rest)| {
                let base = sub.rsplit('/').next().unwrap_or(sub);
                is_verification_cmd_depth(sub, base, sub_rest, has_heredoc, heredoc_body, project_root, depth + 1)
            })
    };
    let is_info_only = |a: &[String]| {
        !a.is_empty() && a.iter().all(|x| matches!(x.as_str(), "-v" | "-V" | "--version" | "-h" | "--help"))
    };
    match prog {
        "pytest" | "py.test" | "tox" | "nox" | "ctest" | "jest" | "vitest" | "mocha" | "ava" | "tap"
        | "playwright" | "cypress" | "rspec" | "minitest" | "phpunit" | "mypy" | "pyright"
        | "flake8" | "pylint" | "tsc" | "shellcheck" | "hadolint"
        | "test" | "[" | "diff" | "cmp" | "grep" | "egrep" | "fgrep" | "rg" | "jq" | "yq"
        | "xmllint" | "sqlite3"
        | "rustc" | "gcc" | "g++" | "clang" | "clang++" | "cc" | "c++" | "javac" | "java" => true,
        "eslint" | "biome" => !args.iter().any(|a| matches!(a.as_str(), "--fix" | "--write" | "--unsafe")),
        "ruff" => first_subcommand(args, &[]).is_some_and(|(s, rest)| {
            (s == "check" && !rest.iter().any(|a| a == "--fix"))
                || (s == "format" && rest.iter().any(|a| matches!(a.as_str(), "--check" | "--diff")))
        }),
        "rustfmt" | "prettier" | "black" | "isort" => {
            args.iter().any(|a| matches!(a.as_str(), "--check" | "-c" | "--check-only" | "--diff"))
        }
        "cargo" => first_subcommand(cargo_args_without_toolchain(args), &["-C", "--manifest-path", "--target-dir", "--color"]).is_some_and(|(s, rest)| {
            matches!(s, "test" | "t" | "check" | "c" | "clippy" | "build" | "b" | "run" | "r" | "bench" | "doc" | "nextest" | "miri" | "audit")
                || (s == "fmt" && rest.iter().any(|a| a == "--check"))
        }),
        "npm" | "yarn" | "pnpm" | "bun" => first_subcommand(args, &["-C", "--prefix", "--cwd", "--dir"]).is_some_and(|(s, rest)| {
            matches!(s, "test" | "t" | "check" | "lint" | "typecheck" | "build")
                || (s == "run" && rest.first().is_some_and(|script| !matches!(script.as_str(), "install" | "setup" | "prepare" | "format" | "fmt")))
                || (matches!(s, "exec" | "x") && check_inner(rest, &[]))
        }),
        "npx" | "bunx" => check_inner(args, &["-p", "--package", "-c"]),
        "go" => first_subcommand(args, &["-C"]).is_some_and(|(s, _)| matches!(s, "test" | "vet" | "build" | "run")),
        "uv" | "poetry" | "pipenv" | "pdm" | "hatch" => {
            first_subcommand(args, &["-C", "--directory", "--project", "--python"])
                .is_some_and(|(s, rest)| s == "run" && check_inner(rest, &["--extra", "--with", "--python", "-p"]))
        }
        "pip" | "pip3" => first_subcommand(args, &[]).is_some_and(|(s, _)| s == "check"),
        "bundle" => first_subcommand(args, &[]).is_some_and(|(s, rest)| s == "exec" && check_inner(rest, &[])),
        "dotnet" => first_subcommand(args, &[]).is_some_and(|(s, _)| matches!(s, "test" | "build" | "run")),
        "zig" | "swift" | "mix" => first_subcommand(args, &[]).is_some_and(|(s, _)| matches!(s, "test" | "build" | "run" | "compile")),
        "cmake" => args.iter().any(|a| a == "--build") && !args.iter().any(|a| a == "--install"),
        "make" | "gmake" | "ninja" | "meson" | "scons" | "rake" | "ant" | "sbt" | "bazel" | "buck2" => {
            let mut targets = Vec::new();
            let mut i = 0usize;
            while i < args.len() {
                let a = args[i].as_str();
                if matches!(a, "-C" | "-f" | "-j" | "-l" | "-I" | "-o" | "-W") {
                    i += 2;
                    continue;
                }
                if !a.starts_with('-') && !a.contains('=') {
                    targets.push(a);
                }
                i += 1;
            }
            targets.is_empty()
                || targets.iter().any(|t| {
                    !matches!(*t, "install" | "uninstall" | "clean" | "distclean" | "mrproper" | "deps" | "setup" | "init" | "fetch" | "download" | "format" | "fmt" | "help")
                })
        }
        "mvn" | "mvnw" | "gradle" | "gradlew" => args.iter().filter(|a| !a.starts_with('-')).any(|t| {
            let last = t.rsplit(':').next().unwrap_or(t.as_str());
            matches!(last, "test" | "check" | "verify" | "compile" | "build" | "package" | "test-compile" | "integration-test" | "checkstyle" | "spotbugs")
        }),
        p if is_python_prog(p) => {
            if is_info_only(args)
                || script_writes_files_in(prog, &args.join(" "), project_root)
                || (has_heredoc
                    && !heredoc_body.is_empty()
                    && script_writes_files_in(prog, heredoc_body, project_root))
            {
                return false;
            }
            if let Some(pos) = args.iter().position(|a| a == "-m") {
                return args.get(pos + 1).is_some_and(|m| {
                    !matches!(
                        m.as_str(),
                        "pip" | "venv" | "virtualenv" | "ensurepip" | "setuptools"
                            | "build" | "twine" | "wheel" | "installer" | "site" | "sysconfig" | "http.server"
                    )
                });
            }
            args.iter().any(|a| a == "-c" || !a.starts_with('-') || (has_heredoc && a == "-"))
                || (has_heredoc && args.is_empty())
        }
        "node" | "tsx" | "ts-node" | "ruby" | "perl" | "php" | "Rscript" | "julia" | "lua" => {
            !is_info_only(args)
                && !script_writes_files_in(prog, &args.join(" "), project_root)
                && !(has_heredoc
                    && !heredoc_body.is_empty()
                    && script_writes_files_in(prog, heredoc_body, project_root))
                && (args.iter().any(|a| {
                    matches!(a.as_str(), "-e" | "-c" | "--eval" | "-p")
                        || !a.starts_with('-')
                        || (has_heredoc && a == "-")
                }) || (has_heredoc && args.is_empty()))
        }
        "deno" => first_subcommand(args, &[]).is_some_and(|(s, _)| matches!(s, "test" | "check" | "lint" | "run" | "compile" | "bench")),
        "sh" | "bash" | "dash" | "zsh" => {
            args.iter().any(|a| a == "-n" || !a.starts_with('-'))
        }
        _ => {
            (raw_prog.starts_with("./") || raw_prog.starts_with("../"))
                && !matches!(prog, "install" | "install.sh" | "setup" | "setup.sh" | "configure" | "bootstrap" | "bootstrap.sh")
        }
    }
}

/// Unwrap runner wrappers (`uv run`, `poetry run`, `npx`, `npm exec`, `bundle exec`, etc.)
/// to inspect the underlying interpreter and script arguments for workspace writes.
#[cold]
fn unwrap_runner_prog<'a>(
    mut raw: &'a str,
    mut prog: &'a str,
    mut args: &'a [String],
) -> (&'a str, &'a str, &'a [String]) {
    for _ in 0..2 {
        let next = match prog {
            "uv" | "poetry" | "pipenv" | "pdm" | "hatch" => first_subcommand(
                args,
                &["-C", "--directory", "--project", "--python"],
            )
            .filter(|(s, _)| *s == "run")
            .and_then(|(_, rest)| first_subcommand(rest, &["--extra", "--with", "--python", "-p"])),
            "npm" | "yarn" | "pnpm" | "bun" => first_subcommand(args, &["-C", "--prefix", "--cwd", "--dir"])
                .filter(|(s, _)| matches!(*s, "exec" | "x"))
                .and_then(|(_, rest)| first_subcommand(rest, &[])),
            "npx" | "bunx" => first_subcommand(args, &["-p", "--package", "-c"]),
            "bundle" => first_subcommand(args, &[])
                .filter(|(s, _)| *s == "exec")
                .and_then(|(_, rest)| first_subcommand(rest, &[])),
            _ => None,
        };
        let Some((sub, sub_rest)) = next else { break };
        raw = sub;
        prog = sub.rsplit('/').next().unwrap_or(sub);
        args = sub_rest;
    }
    (raw, prog, args)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptOutcome {
    None,
    Writes,
    ShellResult { edited: bool, checked: bool, masked: bool },
    ReadOnly,
    InspectOnly,
    Unverifiable,
}

#[cold]
fn extract_invoked_script<'a>(
    raw_prog: &'a str,
    prog: &'a str,
    args: &'a [String],
) -> Option<(&'a str, &'a str)> {
    let first_pos = |a: &'a [String], stop_flags: &[&str], valued: &[&str]| -> Option<&'a str> {
        let mut i = 0usize;
        while i < a.len() {
            let tok = a[i].as_str();
            if tok == "--" {
                return a.get(i + 1).map(String::as_str).filter(|s| *s != "-");
            }
            if stop_flags.contains(&tok) || tok == "-" {
                return None;
            }
            if valued.contains(&tok) {
                i += 2;
                continue;
            }
            if tok.starts_with('-') {
                i += 1;
                continue;
            }
            return Some(tok);
        }
        None
    };
    if is_python_prog(prog) {
        return first_pos(args, &["-c", "-m"], &["-W", "-X", "--check-hash-based-pycs"])
            .map(|p| ("python", p));
    }
    match prog {
        "node" | "tsx" | "ts-node" => {
            if prog == "node" && args.iter().any(|a| a == "--test") {
                return None;
            }
            first_pos(
                args,
                &["-e", "--eval", "-p", "--print"],
                &["-r", "--require", "--import", "--loader", "--experimental-loader", "-C", "--conditions", "--env-file", "--input-type"],
            )
            .map(|p| ("node", p))
        }
        "deno" => first_subcommand(args, &[])
            .filter(|(s, _)| *s == "run")
            .and_then(|(_, rest)| first_pos(rest, &[], &["--config", "-c", "--import-map", "--env-file"]))
            .map(|p| ("node", p)),
        "ruby" => first_pos(args, &["-e"], &["-I", "-r", "-C"]).map(|p| ("ruby", p)),
        "perl" => first_pos(args, &["-e", "-E"], &["-I", "-M", "-m", "-C"]).map(|p| ("perl", p)),
        "sh" | "bash" | "dash" | "zsh" => {
            let mut i = 0usize;
            while i < args.len() {
                let tok = args[i].as_str();
                if tok == "--" {
                    return args.get(i + 1).map(String::as_str).filter(|s| *s != "-").map(|p| ("sh", p));
                }
                if matches!(tok, "-o" | "+o") {
                    i += 2;
                    continue;
                }
                if matches!(tok, "-" | "-s") {
                    return None;
                }
                if tok.starts_with('-') && !tok.starts_with("--") {
                    if tok[1..].contains('c') || tok[1..].contains('n') || tok[1..].contains('s') {
                        return None;
                    }
                    i += 1;
                    continue;
                }
                if tok.starts_with('-') || tok.starts_with('+') {
                    i += 1;
                    continue;
                }
                return Some(("sh", tok));
            }
            None
        }
        _ if raw_prog.starts_with("./") || raw_prog.starts_with("../") => {
            let interp = match Path::new(raw_prog).extension().and_then(|e| e.to_str()) {
                Some("py") => "python",
                Some("js" | "mjs" | "cjs" | "ts" | "mts") => "node",
                Some("sh" | "bash" | "zsh" | "dash") => "sh",
                Some("rb") => "ruby",
                Some("pl") => "perl",
                _ => return None,
            };
            Some((interp, raw_prog))
        }
        _ => None,
    }
}

#[cold]
fn expand_tmpdir_prefix(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("$TMPDIR/").or_else(|| raw.strip_prefix("${TMPDIR}/")) {
        std::env::temp_dir().join(rest)
    } else {
        PathBuf::from(raw)
    }
}

#[cold]
fn has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| matches!(c, std::path::Component::ParentDir))
}

#[cold]
fn temp_script_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp"), std::env::temp_dir()];
    let mut extra = Vec::new();
    for r in &roots {
        if let Ok(canon) = std::fs::canonicalize(r) {
            if !roots.contains(&canon) && !extra.contains(&canon) {
                extra.push(canon);
            }
        }
    }
    roots.extend(extra);
    roots
}

#[cold]
fn read_script_bounded(path: &Path) -> Option<(String, bool)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_INSPECT_SCRIPT_BYTES + 1));
    file.take((MAX_INSPECT_SCRIPT_BYTES + 1) as u64).read_to_end(&mut buf).ok()?;
    let truncated = buf.len() > MAX_INSPECT_SCRIPT_BYTES;
    if truncated {
        buf.truncate(MAX_INSPECT_SCRIPT_BYTES);
    }
    if buf.contains(&0) {
        return None;
    }
    let text = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) if truncated => String::from_utf8_lossy(&e.into_bytes()).into_owned(),
        Err(_) => return None,
    };
    Some((text, truncated))
}

#[cold]
fn strip_script_comments_and_strings(interp: &str, code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    let is_js = interp == "node";
    let is_py = interp == "python";
    let is_sh = interp == "sh";
    while i < bytes.len() {
        let b = bytes[i];
        if is_js && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if is_js && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        if !is_js && b == b'#' {
            let is_comment = if is_sh || interp == "perl" {
                i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'(')
            } else {
                true
            };
            if is_comment {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
        }
        if is_py
            && (b == b'\'' || b == b'"')
            && bytes.get(i + 1) == Some(&b)
            && bytes.get(i + 2) == Some(&b)
        {
            let q = b;
            i += 3;
            let mut had_chars = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    had_chars = true;
                    i += 2;
                    continue;
                }
                if bytes[i] == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                    i += 3;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                had_chars = true;
                i += 1;
            }
            out.push_str(if had_chars { "\"_\"" } else { "\"\"" });
            continue;
        }
        if b == b'\'' || b == b'"' || (is_js && b == b'`') {
            let q = b;
            let esc_allowed = !(is_sh && q == b'\'');
            let multiline = q == b'`' || is_sh;
            i += 1;
            let mut had_chars = false;
            while i < bytes.len() {
                if esc_allowed && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    had_chars = true;
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                    if !multiline {
                        i += 1;
                        break;
                    }
                }
                had_chars = true;
                i += 1;
            }
            out.push_str(if had_chars { "\"_\"" } else { "\"\"" });
            continue;
        }
        if b.is_ascii() {
            out.push(b as char);
            i += 1;
        } else if let Some(ch) = code[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cold]
fn has_nonzero_exit_call(stripped: &str, call: &str) -> bool {
    let bytes = stripped.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    stripped.match_indices(call).any(|(pos, _)| {
        if pos > 0 && is_ident(bytes[pos - 1]) {
            return false;
        }
        let mut i = pos + call.len();
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) != Some(&b'(') {
            return false;
        }
        let arg_start = i + 1;
        let mut depth = 1usize;
        i = arg_start;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                i += 1;
            }
        }
        let arg = stripped[arg_start..i].trim();
        !arg.is_empty() && !matches!(arg, "0" | "None" | "False" | "false" | "undefined" | "null")
    })
}

#[cold]
fn has_nonzero_bare_exit(stripped: &str) -> bool {
    let bytes = stripped.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    stripped.match_indices("exit").any(|(pos, _)| {
        if pos > 0 && is_ident(bytes[pos - 1]) {
            return false;
        }
        let rest = &stripped[pos + 4..];
        if !rest.starts_with([' ', '\t']) {
            return false;
        }
        let stmt = rest
            .split([';', '\n', '\r', '|', '&', ')'])
            .next()
            .unwrap_or("")
            .trim();
        !stmt.is_empty() && stmt != "0"
    })
}

#[cold]
fn has_call_with_prefix(stripped: &str, prefix: &str, require_upper_after: bool) -> bool {
    let bytes = stripped.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    stripped.match_indices(prefix).any(|(pos, _)| {
        if !prefix.starts_with('.') && pos > 0 && is_ident(bytes[pos - 1]) {
            return false;
        }
        let mut i = pos + prefix.len();
        if require_upper_after && !bytes.get(i).is_some_and(u8::is_ascii_uppercase) {
            return false;
        }
        while i < bytes.len() && is_ident(bytes[i]) {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        bytes.get(i) == Some(&b'(')
    })
}

#[cold]
fn script_has_assertion(interp: &str, code: &str) -> bool {
    let stripped = strip_script_comments_and_strings(interp, code);
    let bytes = stripped.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let has_call = |callee: &str| {
        stripped.match_indices(callee).any(|(pos, _)| {
            if pos > 0 && is_ident(bytes[pos - 1]) {
                return false;
            }
            let mut i = pos + callee.len();
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            bytes.get(i) == Some(&b'(')
        })
    };
    let has_kw_delim = |kw: &str, allow_paren: bool| {
        stripped.match_indices(kw).any(|(pos, _)| {
            let left_ok = pos == 0 || !is_ident(bytes[pos - 1]);
            let right_ok = bytes.get(pos + kw.len()).is_some_and(|&c| {
                matches!(c, b' ' | b'\t') || (allow_paren && c == b'(')
            });
            left_ok && right_ok
        })
    };
    match interp {
        "python" => {
            has_kw_delim("assert", true)
                || has_kw_delim("raise", true)
                || has_nonzero_exit_call(&stripped, "sys.exit")
                || has_call("pytest.main")
                || has_call("pytest.fail")
                || has_call("pytest.raises")
                || has_call("unittest.main")
                || has_call_with_prefix(&stripped, ".assert", true)
                || has_call_with_prefix(&stripped, "assert_", false)
                || has_call_with_prefix(&stripped, "np.testing.assert", false)
                || has_call_with_prefix(&stripped, "numpy.testing.assert", false)
                || has_call_with_prefix(&stripped, "torch.testing.assert", false)
        }
        "node" => {
            has_call("assert")
                || has_call_with_prefix(&stripped, "assert.", false)
                || has_nonzero_exit_call(&stripped, "process.exit")
                || has_kw_delim("throw", true)
                || has_call("expect")
        }
        "sh" => {
            let has_set_e = stripped.lines().any(|line| {
                line.split([';', '&', '|']).any(|seg| {
                    let toks: Vec<&str> = seg.split_whitespace().collect();
                    toks.first() == Some(&"set")
                        && (toks[1..].iter().any(|t| t.starts_with('-') && !t.starts_with("--") && t[1..].contains('e'))
                            || toks[1..].windows(2).any(|w| w[0] == "-o" && w[1] == "errexit"))
                })
            });
            let has_bracket = |tok: &str| {
                stripped.match_indices(tok).any(|(pos, _)| {
                    pos == 0 || matches!(bytes[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'(' | b'!')
                })
            };
            has_set_e
                || has_nonzero_bare_exit(&stripped)
                || has_kw_delim("test", false)
                || has_bracket("[ ")
                || has_bracket("[[ ")
                || has_kw_delim("cmp", false)
                || has_kw_delim("diff", false)
                || stripped.contains("|| ")
        }
        "ruby" | "perl" => {
            has_kw_delim("raise", true)
                || has_kw_delim("die", true)
                || has_nonzero_exit_call(&stripped, "exit")
                || has_nonzero_bare_exit(&stripped)
                || has_kw_delim("assert", true)
                || has_call_with_prefix(&stripped, "assert_", false)
                || has_kw_delim("fail", true)
                || stripped.match_indices("assert_").any(|(pos, _)| {
                    if pos > 0 && is_ident(bytes[pos - 1]) {
                        return false;
                    }
                    let mut i = pos + 7;
                    while i < bytes.len() && is_ident(bytes[i]) {
                        i += 1;
                    }
                    bytes.get(i).is_some_and(|&c| matches!(c, b' ' | b'\t' | b'('))
                })
        }
        _ => true,
    }
}

#[cold]
fn shell_script_has_real_check(text: &str, project_root: Option<&Path>) -> bool {
    let mut pending_op = BashOp::Start;
    for (line, body) in split_heredoc_lines(text) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (segs, next_op) = split_shell_ops(&line, pending_op);
        pending_op = next_op;
        for (_, raw, unq) in segs {
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let (words, _) = parse_shell_segment(&raw);
            let Some((raw_prog, prog, args)) = shell_prog_and_args(&words) else {
                continue;
            };
            let has_heredoc = unq.contains("<<") && (!body.is_empty() || unq.contains("<<<"));
            let (inner_raw, inner_prog, inner_args) = unwrap_runner_prog(raw_prog, prog, args);
            let inline_interp = if is_python_prog(inner_prog) {
                Some(("python", &["-c"][..]))
            } else if matches!(inner_prog, "node" | "tsx" | "ts-node") {
                Some(("node", &["-e", "--eval", "-p", "--print"][..]))
            } else if inner_prog == "ruby" {
                Some(("ruby", &["-e"][..]))
            } else if inner_prog == "perl" {
                Some(("perl", &["-e", "-E"][..]))
            } else {
                None
            };
            if let Some((interp, flags)) = inline_interp {
                if let Some(pos) = inner_args.iter().position(|a| flags.contains(&a.as_str())) {
                    if inner_args.get(pos + 1).is_some_and(|code| script_has_assertion(interp, code)) {
                        return true;
                    }
                    continue;
                }
                if has_heredoc && !body.is_empty() {
                    if script_has_assertion(interp, &body) {
                        return true;
                    }
                    continue;
                }
            }
            if is_verification_cmd(inner_raw, inner_prog, inner_args, has_heredoc, &body, project_root) {
                return true;
            }
        }
    }
    false
}

#[cold]
fn inspect_invoked_script(
    raw_prog: &str,
    prog: &str,
    args: &[String],
    depth: u8,
    current_dir: Option<&Path>,
    project_root: Option<&Path>,
) -> ScriptOutcome {
    let Some((interp, script_arg)) = extract_invoked_script(raw_prog, prog, args) else {
        return ScriptOutcome::None;
    };
    let canon_project_root = project_root.and_then(|r| std::fs::canonicalize(r).ok());
    let raw_path = expand_tmpdir_prefix(script_arg);
    let tmp_roots = temp_script_roots();
    let dir_is_outside_temp = current_dir.is_some_and(|d| {
        tmp_roots.iter().any(|r| d.starts_with(r))
            && !canon_project_root
                .as_ref()
                .is_some_and(|cr| std::fs::canonicalize(d).is_ok_and(|cd| cd.starts_with(cr)))
    });
    let candidate_path = if raw_path.is_relative() && dir_is_outside_temp {
        current_dir.unwrap().join(&raw_path)
    } else {
        raw_path
    };
    let is_temp_like = tmp_roots.iter().any(|r| candidate_path.starts_with(r));
    let resolved = if is_temp_like {
        if has_parent_dir(&candidate_path) {
            return ScriptOutcome::Unverifiable;
        }
        let Ok(canon) = std::fs::canonicalize(&candidate_path) else {
            return ScriptOutcome::Unverifiable;
        };
        if !tmp_roots.iter().any(|r| canon.starts_with(r)) {
            return ScriptOutcome::Unverifiable;
        }
        canon
    } else if let Some(root) = project_root {
        let Some(canon_root) = canon_project_root.as_ref() else {
            return ScriptOutcome::None;
        };
        let cand = if candidate_path.is_absolute() {
            candidate_path
        } else {
            current_dir.unwrap_or(root).join(&candidate_path)
        };
        match std::fs::canonicalize(&cand) {
            Ok(canon) if canon.starts_with(canon_root) => canon,
            Ok(_) => return ScriptOutcome::Unverifiable,
            Err(_) => return ScriptOutcome::None,
        }
    } else {
        return ScriptOutcome::None;
    };
    let is_scratch_script = is_temp_like
        && !canon_project_root
            .as_ref()
            .is_some_and(|cr| resolved.starts_with(cr));
    let Some((text, truncated)) = read_script_bounded(&resolved) else {
        return ScriptOutcome::Unverifiable;
    };
    if interp == "sh" {
        if depth >= 2 {
            return ScriptOutcome::Unverifiable;
        }
        let (sub_e, sub_c, sub_m) = classify_author_bash_depth(&text, depth + 1, current_dir, project_root);
        let checked = if is_scratch_script && sub_c && !shell_script_has_real_check(&text, project_root) {
            false
        } else {
            sub_c
        };
        if sub_e && !checked {
            ScriptOutcome::Writes
        } else if truncated {
            ScriptOutcome::Unverifiable
        } else {
            ScriptOutcome::ShellResult { edited: sub_e, checked, masked: sub_m }
        }
    } else if script_writes_files_in(interp, &text, project_root) {
        ScriptOutcome::Writes
    } else if truncated {
        ScriptOutcome::Unverifiable
    } else if is_scratch_script && !script_has_assertion(interp, &text) {
        ScriptOutcome::InspectOnly
    } else {
        ScriptOutcome::ReadOnly
    }
}

/// Classify a bash command run by the author into `(edited_workspace, has_check, masks_failure)`.
///
/// - `edited_workspace`: mutates workspace files or dependencies (redirects including
///   test/build redirects into workspace files, `mv`/`cp`/`rm`/`sed -i`/`tee` into
///   workspace, `git checkout`/`reset`/`apply`, package installs, file-writing
///   `python`/`node` inline or script-file invocations, etc.).
/// - `has_check`: runs a recognized verification command after any edits in the
///   same command (e.g., `pytest`, `cargo test`, `npm test`, `python3 verify.py`, `grep -q`).
/// - `masks_failure`: swallows a check's non-zero exit code (e.g., `pytest || true`,
///   `pytest -q; echo done`, or `pytest | tail -n 20` without `pipefail`).
#[cfg(test)]
#[cold]
#[inline(never)]
fn classify_author_bash(cmd: &str) -> (bool, bool, bool) {
    classify_author_bash_in(cmd, None)
}

#[cold]
#[inline(never)]
fn classify_author_bash_in(cmd: &str, project_root: Option<&Path>) -> (bool, bool, bool) {
    classify_author_bash_depth(cmd, 0, project_root, project_root)
}

#[cold]
#[inline(never)]
fn classify_author_bash_depth(
    cmd: &str,
    depth: u8,
    initial_dir: Option<&Path>,
    project_root: Option<&Path>,
) -> (bool, bool, bool) {
    let (mut edited, mut checked, mut masked) = (false, false, false);
    let (mut pending_op, mut in_or_fallback) = (BashOp::Start, false);
    let (mut has_errexit, mut has_pipefail, mut unguarded_check, mut pipe_checked) = (false, false, false, false);
    let mut current_dir = initial_dir.map(Path::to_path_buf);

    let has_short_flag = |args: &[String], prefix: char, ch: char| {
        args.iter().any(|a| a.starts_with(prefix) && !a.starts_with("--") && a[1..].contains(ch))
    };
    let has_set_opt = |args: &[String], prefix: char, opt: &str| {
        args.windows(2).any(|w| {
            w[0].starts_with(prefix) && !w[0].starts_with("--") && w[0].ends_with('o') && w[1] == opt
        })
    };

    for (line, body) in split_heredoc_lines(cmd) {
        let line_trimmed = line.trim();
        if line_trimmed.is_empty() || line_trimmed.starts_with('#') {
            continue;
        }
        let (segs, next_op) = split_shell_ops(&line, pending_op);
        pending_op = next_op;
        for (op, raw, unq) in segs {
            match op {
                BashOp::Start | BashOp::Seq => {
                    in_or_fallback = false;
                    pipe_checked = false;
                }
                BashOp::Or => {
                    in_or_fallback = true;
                    pipe_checked = false;
                }
                BashOp::And => {
                    pipe_checked = false;
                }
                BashOp::Pipe => {}
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (words, ws_redirect) = parse_shell_segment(&raw);
            let Some((raw_prog, prog, args)) = shell_prog_and_args(&words) else {
                if ws_redirect {
                    edited = true;
                    checked = false;
                    masked = false;
                    unguarded_check = false;
                    pipe_checked = false;
                }
                continue;
            };
            if prog == "set" {
                if has_short_flag(args, '-', 'e') || has_set_opt(args, '-', "errexit") {
                    has_errexit = true;
                } else if has_short_flag(args, '+', 'e') || has_set_opt(args, '+', "errexit") {
                    has_errexit = false;
                }
                if has_set_opt(args, '-', "pipefail") {
                    has_pipefail = true;
                } else if has_set_opt(args, '+', "pipefail") {
                    has_pipefail = false;
                }
                continue;
            }

            let has_heredoc = unq.contains("<<") && (!body.is_empty() || unq.contains("<<<"));
            let (inner_raw, inner_prog, inner_args) = unwrap_runner_prog(raw_prog, prog, args);
            let script_outcome = inspect_invoked_script(
                inner_raw,
                inner_prog,
                inner_args,
                depth,
                current_dir.as_deref(),
                project_root,
            );
            let args_joined = args.join(" ");
            let inner_args_joined = inner_args.join(" ");
            let script_edits = matches!(script_outcome, ScriptOutcome::Writes | ScriptOutcome::Unverifiable)
                || script_writes_files_in(prog, &args_joined, project_root)
                || script_writes_files_in(inner_prog, &inner_args_joined, project_root)
                || (!body.is_empty()
                    && unq.contains("<<")
                    && (script_writes_files_in(prog, &body, project_root)
                        || script_writes_files_in(inner_prog, &body, project_root)));
            let prog_edits = matches!(prog, "patch")
                || (matches!(prog, "rm" | "rmdir" | "mkdir" | "touch" | "chmod" | "chown" | "ln" | "truncate" | "tee" | "mv" | "cp" | "install" | "dd")
                    && shell_targets_workspace(prog, args))
                || (prog == "sed" && args.iter().any(|a| a == "--in-place" || a.starts_with("--in-place=") || has_short_flag(std::slice::from_ref(a), '-', 'i')))
                || (prog == "perl" && has_short_flag(args, '-', 'i'))
                || (prog == "git" && git_subcommand(args).is_some_and(|s| {
                    matches!(s, "apply" | "revert" | "cherry-pick" | "merge" | "rebase" | "am" | "checkout" | "switch" | "restore" | "reset" | "stash" | "clean" | "rm" | "mv")
                }))
                || is_pkg_mutating_cmd(prog, args);
            let seg_edits = script_edits || prog_edits || ws_redirect;

            if in_or_fallback {
                let fallback_edits = seg_edits
                    || matches!(script_outcome, ScriptOutcome::ShellResult { edited: true, .. });
                if fallback_edits {
                    edited = true;
                    checked = false;
                    masked = false;
                    unguarded_check = false;
                    pipe_checked = false;
                } else if checked {
                    if prog == "exit" || prog == "return" {
                        if args.first().is_some_and(|a| a == "0") {
                            masked = true;
                        } else {
                            // Explicit non-zero exit (or bare `exit` propagating `$?`) is fail-fast, not masking.
                            unguarded_check = false;
                        }
                    } else {
                        // Any other `|| <cmd>` fallback can exit 0 and swallow the check failure.
                        masked = true;
                    }
                }
                continue;
            }
            if unguarded_check && !has_errexit && op == BashOp::Seq {
                masked = true;
            }
            if op == BashOp::Pipe && pipe_checked && !has_pipefail {
                masked = true;
            }
            if !ws_redirect && prog == "cd" {
                let target = args.iter().find(|a| !matches!(a.as_str(), "-L" | "-P" | "--"));
                match target.map(String::as_str) {
                    Some(t) if !t.is_empty() && t != "-" && !t.starts_with('$') && !t.starts_with('~') => {
                        let p = Path::new(t);
                        current_dir = if p.is_absolute() {
                            Some(p.to_path_buf())
                        } else {
                            current_dir.as_ref().map(|d| d.join(p))
                        };
                    }
                    _ => current_dir = None,
                }
                continue;
            }

            // Unwrap one level of `sh -c '...'` / `bash -c '...'` when there is no outer redirect.
            if depth == 0 && !ws_redirect && matches!(prog, "sh" | "bash" | "dash" | "zsh") {
                if let Some(pos) = args.iter().position(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c')) {
                    if let Some(script) = args.get(pos + 1) {
                        let (sub_e, sub_c, sub_m) =
                            classify_author_bash_depth(script, depth + 1, current_dir.as_deref(), project_root);
                        if sub_e && !sub_c {
                            edited = true;
                            checked = false;
                            masked = false;
                            unguarded_check = false;
                            pipe_checked = false;
                        } else {
                            if sub_e {
                                edited = true;
                            }
                            if sub_c {
                                checked = true;
                                masked |= sub_m;
                                unguarded_check = !sub_m;
                                pipe_checked = true;
                            }
                        }
                        continue;
                    }
                }
            }

            if seg_edits {
                edited = true;
                checked = false;
                masked = false;
                unguarded_check = false;
                pipe_checked = false;
            } else if let ScriptOutcome::ShellResult { edited: sub_e, checked: sub_c, masked: sub_m } = script_outcome {
                if sub_e {
                    edited = true;
                }
                if sub_c {
                    checked = true;
                    masked |= sub_m;
                    unguarded_check = !sub_m;
                    pipe_checked = true;
                }
            } else if script_outcome == ScriptOutcome::InspectOnly {
                // Assertion-less non-mutating temp/scratch script: read-only inspection only.
            } else if is_verification_cmd(raw_prog, prog, args, has_heredoc, &body, project_root) {
                checked = true;
                unguarded_check = true;
                pipe_checked = true;
            }
        }
    }
    (edited, checked, masked)
}

#[cold]
fn bash_output_looks_failed(output: &str) -> bool {
    let first = output.trim_start().lines().next().unwrap_or("");
    if let Some(rest) = first.strip_prefix("exit code ") {
        if rest.split_whitespace().next().unwrap_or("") != "0" {
            return true;
        }
    }
    first.starts_with("killed by signal ")
        || first.starts_with("command timed out")
        || first.starts_with("command stopped")
        || first.starts_with("command cancelled")
        || first.starts_with("failed to spawn shell")
        || first.starts_with("command failed:")
        || first.starts_with("Not run:")
        || first.starts_with("missing required argument:")
        || first.starts_with("tool cancelled")
        || first.starts_with("tool execution failed:")
        || first.starts_with("blocked by ")
        || first.starts_with("denied ")
        || first.starts_with("permission denied")
}

#[cold]
fn bash_commands_output_looks_failed(output: &str, count: usize) -> bool {
    if bash_output_looks_failed(output)
        || output.lines().any(|l| l.starts_with("[stopped after command "))
    {
        return true;
    }
    let has_sections = output.lines().any(|l| l.starts_with("[1] ") && l.ends_with(')'));
    if !has_sections {
        return false;
    }
    for idx in 1..=count {
        let prefix = format!("[{idx}] ");
        let mut saw_ok = false;
        for line in output.lines().filter(|l| l.starts_with(&prefix)) {
            if line.ends_with(" (exit 0)") {
                saw_ok = true;
            } else if line.ends_with(')')
                && (line.contains(" (exit ")
                    || line.ends_with(" (error)")
                    || line.ends_with(" (cancelled)")
                    || line.contains(" (timed out after ")
                    || line.contains(" (stopped after ")
                    || line.contains(" (killed by "))
            {
                return true;
            }
        }
        if !saw_ok {
            return true;
        }
    }
    false
}

#[cold]
fn apply_author_bash_cmd(
    cmd: &str,
    passed: bool,
    output: &str,
    project_root: Option<&Path>,
    verified_after_last_edit: &mut bool,
    last_check: &mut Option<(String, bool, String)>,
) {
    let (edited, checked, masked) = classify_author_bash_in(cmd, project_root);
    if edited {
        *verified_after_last_edit = false;
    }
    if checked {
        *last_check = Some((cmd.to_string(), passed, output.to_string()));
        if passed {
            if !masked {
                *verified_after_last_edit = true;
            }
        } else {
            *verified_after_last_edit = false;
        }
    }
}

#[cold]
fn truncate_head_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

#[cold]
fn truncate_tail_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "(no output)".to_string();
    }
    let total = trimmed.chars().count();
    if total <= max_chars {
        return trimmed.to_string();
    }
    let tail: String = trimmed.chars().skip(total - max_chars).collect();
    format!("...\n{tail}")
}

#[cold]
fn format_last_check_summary(cmd: &str, passed: bool, output: &str) -> String {
    let cmd_line = truncate_head_chars(&one_space(cmd), LAST_CHECK_CMD_CHARS);
    let status = if passed { "passed" } else { "failed" };
    let tail = truncate_tail_chars(output, LAST_CHECK_OUTPUT_CHARS);
    format!("Command: {cmd_line}\nStatus: {status}\nOutput tail:\n{tail}")
}

/// Inspect the author's executed tool calls from `events.jsonl` (falling back to
/// saved `messages` when no paired events exist) to determine whether a passing,
/// unmasked non-inspect `bash` check ran after the author's final mutating edit,
/// extract a bounded summary of the last non-inspect check command, and return
/// the raw last check output for caveat inspection.
#[cold]
#[inline(never)]
fn inspect_author_verification_detail(
    events_log: &str,
    messages: &[open_max_core::types::ChatMessage],
    project_root: Option<&Path>,
) -> (bool, Option<String>, Option<String>) {
    let mut calls: Vec<(String, Value, bool, String)> = Vec::new();
    let mut started: HashMap<String, (String, Value)> = HashMap::new();
    for ev in events_log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match ev["type"].as_str() {
            Some("tool_start") => {
                if let (Some(id), Some(name)) = (ev["call_id"].as_str(), ev["name"].as_str()) {
                    started.insert(id.to_string(), (name.to_string(), ev["args"].clone()));
                }
            }
            Some("tool_end") => {
                let Some(id) = ev["call_id"].as_str() else { continue };
                let Some((name, args)) = started.remove(id) else { continue };
                let ok = ev["ok"].as_bool().unwrap_or(false);
                let output = ev["output"].as_str().unwrap_or("").to_string();
                calls.push((name, args, ok, output));
            }
            _ => {}
        }
    }
    let has_unfinished_mutating = started
        .values()
        .any(|(name, _)| matches!(name.as_str(), "edit_file" | "write_file" | "bash"));
    if calls.is_empty() && !has_unfinished_mutating {
        let mut pending: HashMap<&str, (&str, Value)> = HashMap::new();
        for msg in messages {
            if let Some(tcs) = &msg.tool_calls {
                for tc in tcs {
                    let args = serde_json::from_str::<Value>(&tc.function.arguments).unwrap_or(Value::Null);
                    pending.insert(tc.id.as_str(), (tc.function.name.as_str(), args));
                }
            }
            if msg.role == "tool" {
                if let Some(id) = msg.tool_call_id.as_deref() {
                    if let Some((name, args)) = pending.remove(id) {
                        let output = msg.content.clone().unwrap_or_default();
                        let ok = !bash_output_looks_failed(&output);
                        calls.push((name.to_string(), args, ok, output));
                    }
                }
            }
        }
    }

    let mut verified_after_last_edit = false;
    let mut last_bash_failed = false;
    let mut last_check: Option<(String, bool, String)> = None;

    for (name, args, ok, output) in calls {
        match name.as_str() {
            "edit_file" | "write_file" => {
                verified_after_last_edit = false;
                if let Some(verify_cmd) = open_max_core::tools::verify_command(&args) {
                    if ok {
                        if let Some((_, rest)) = output.split_once("\n[verify ") {
                            let header = rest.lines().next().unwrap_or("");
                            if !header.starts_with("skipped:") && !header.starts_with("cancelled]") {
                                let body = rest.split_once('\n').map_or("", |(_, b)| b);
                                let passed = header == "exit 0]";
                                last_bash_failed = !passed;
                                apply_author_bash_cmd(
                                    verify_cmd,
                                    passed,
                                    body,
                                    project_root,
                                    &mut verified_after_last_edit,
                                    &mut last_check,
                                );
                            }
                        }
                    }
                }
            }
            "bash" => {
                if !args["commands"].is_null() {
                    match open_max_core::tools::parse_bash_commands(&args) {
                        Ok(cmds) => {
                            let passed = ok && !bash_commands_output_looks_failed(&output, cmds.len());
                            last_bash_failed = !passed;
                            if !passed {
                                verified_after_last_edit = false;
                            }
                            for cmd in &cmds {
                                apply_author_bash_cmd(
                                    cmd,
                                    passed,
                                    &output,
                                    project_root,
                                    &mut verified_after_last_edit,
                                    &mut last_check,
                                );
                            }
                        }
                        Err(_) => {
                            last_bash_failed = true;
                            verified_after_last_edit = false;
                        }
                    }
                } else {
                    let cmd = args["command"].as_str().unwrap_or("");
                    let passed = ok && !bash_output_looks_failed(&output);
                    last_bash_failed = !passed;
                    apply_author_bash_cmd(
                        cmd,
                        passed,
                        &output,
                        project_root,
                        &mut verified_after_last_edit,
                        &mut last_check,
                    );
                }
            }
            _ => {}
        }
    }

    let verified = verified_after_last_edit && !last_bash_failed && !has_unfinished_mutating;
    let (summary, last_output) = match last_check {
        Some((cmd, passed, output)) => {
            let summary = format_last_check_summary(&cmd, passed, &output);
            (Some(summary), Some(output))
        }
        None => (None, None),
    };
    (verified, summary, last_output)
}

#[cfg(test)]
fn inspect_author_verification(
    events_log: &str,
    messages: &[open_max_core::types::ChatMessage],
) -> (bool, Option<String>) {
    let (verified, summary, _) = inspect_author_verification_detail(events_log, messages, None);
    (verified, summary)
}

/// Read the author's recorded stats and last verification summary from
/// `usage.jsonl`, `events.jsonl`, and saved messages. Returns `None` for stats
/// when usage data is unavailable (e.g. endpoints that omit `usage`) so the
/// checker falls back to the standard 8-request budget and `medium` effort.
#[cold]
#[inline(never)]
fn collect_author_audit_in(
    core: &Core,
    root: Option<&Path>,
    author: &str,
    messages: &[open_max_core::types::ChatMessage],
) -> (Option<AuthorStats>, Option<String>) {
    let log = std::fs::read_to_string(
        core.data_dir.join("sessions").join(format!("{author}.events.jsonl")),
    )
    .unwrap_or_default();
    let (verified_after_last_edit, last_check_summary, last_check_output) =
        inspect_author_verification_detail(&log, messages, root);
    let requests = open_max_core::sessions::load_usage(core, author).len();
    if requests == 0 {
        return (None, last_check_summary);
    }
    let (mut cuts, mut compactions, mut images) = (0usize, 0usize, 0usize);
    for ev in log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match ev["type"].as_str() {
            Some("compacted") => compactions += 1,
            Some("harness_note") => {
                let text = ev["text"].as_str().unwrap_or("");
                if text.starts_with("[reply cut:") {
                    cuts += 1;
                } else if text.contains("older images are now lines") {
                    images += 1;
                }
            }
            Some("tool_end") => {
                let out = ev["output"].as_str().unwrap_or("");
                if out.contains("Not run: your reply reached the output limit") {
                    cuts += 1;
                }
                if out.contains("shown to you as an image") {
                    images += 1;
                }
            }
            _ => {}
        }
    }
    if compactions > 0
        && messages.iter().any(open_max_core::is_obs_prune_stub)
        && open_max_core::sessions::last_compaction(core, author).is_none()
        && !messages.iter().any(open_max_core::is_compaction_digest)
    {
        compactions = 0;
    }
    let msg_images: usize = messages
        .iter()
        .map(|m| {
            let attached = m.images.as_ref().map_or(0, Vec::len);
            if attached > 0 {
                attached
            } else {
                usize::from(
                    m.role == "tool"
                        && m.content.as_deref().is_some_and(|c| {
                            c.contains("shown to you as an image")
                                || (c.contains("[image ") && c.contains("not shown:"))
                        }),
                )
            }
        })
        .sum();
    images = images.max(msg_images);
    let final_message = messages
        .iter()
        .rev()
        .find(|m| m.role == "assistant" && m.content.as_deref().is_some_and(|c| !c.trim().is_empty()))
        .and_then(|m| m.content.as_deref())
        .unwrap_or("");
    let reported_no_caveats =
        author_reported_no_caveats(final_message, last_check_output.as_deref());
    (
        Some(AuthorStats {
            requests,
            cuts,
            compactions,
            images,
            verified_after_last_edit,
            reported_no_caveats,
        }),
        last_check_summary,
    )
}

#[cfg(test)]
fn collect_author_audit(
    core: &Core,
    author: &str,
    messages: &[open_max_core::types::ChatMessage],
) -> (Option<AuthorStats>, Option<String>) {
    collect_author_audit_in(core, None, author, messages)
}

#[cfg(test)]
fn collect_author_stats(
    core: &Core,
    author: &str,
    messages: &[open_max_core::types::ChatMessage],
) -> Option<AuthorStats> {
    collect_author_audit(core, author, messages).0
}

/// Compute the checker's reasoning effort override, or `None` to keep the
/// author's effort unchanged. When `--check-effort` is unset and the author
/// runs at `high`, `xhigh`, or `max`, defaults to `low` (falling back to
/// `medium`) on clean short turns (`fast_path`), and `medium` on risky, long,
/// or image turns.
#[cold]
#[inline(never)]
fn resolve_checker_effort(
    core: &Core,
    requested: Option<Option<ReasoningEffort>>,
    fast_path: bool,
) -> Option<Option<ReasoningEffort>> {
    let settings = core.settings.lock().unwrap().clone();
    let try_target = |target: Option<ReasoningEffort>| -> Option<Option<ReasoningEffort>> {
        if target == settings.reasoning_effort {
            return None;
        }
        let mut candidate = settings.clone();
        candidate.reasoning_effort = target;
        open_max_core::providers::resolve_endpoint(&candidate, &core.data_dir).ok().map(|_| target)
    };
    match requested {
        Some(explicit) => try_target(explicit),
        None => match settings.reasoning_effort {
            Some(ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max) => {
                if fast_path {
                    try_target(Some(ReasoningEffort::Low))
                        .or_else(|| try_target(Some(ReasoningEffort::Medium)))
                } else {
                    try_target(Some(ReasoningEffort::Medium))
                }
            }
            _ => None,
        },
    }
}

/// Temporarily overrides `max_agent_iterations`, `max_tokens`, and optionally
/// `reasoning_effort` for the checker session, restoring all on drop.
struct CheckerSettingsGuard<'a> {
    core: &'a Core,
    was_iterations: usize,
    was_effort: Option<ReasoningEffort>,
    was_max_tokens: usize,
    effective_effort: Option<ReasoningEffort>,
}

impl<'a> CheckerSettingsGuard<'a> {
    #[cold]
    fn enter(
        core: &'a Core,
        requests: usize,
        effort_override: Option<Option<ReasoningEffort>>,
        fast_path: bool,
    ) -> Self {
        let mut settings = core.settings.lock().unwrap();
        let was_iterations = settings.max_agent_iterations;
        let was_effort = settings.reasoning_effort;
        let was_max_tokens = settings.max_tokens;
        settings.max_agent_iterations = was_iterations.clamp(1, requests);
        if let Some(target) = effort_override {
            settings.reasoning_effort = target;
        }
        let effective_effort = settings.reasoning_effort;
        let checker_cap = if matches!(
            effective_effort,
            Some(ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low)
        ) || fast_path
        {
            CHECKER_MAX_TOKENS_LOW
        } else {
            CHECKER_MAX_TOKENS_MEDIUM
        };
        let default_max_tokens = open_max_core::config::Settings::default().max_tokens;
        settings.max_tokens = if was_max_tokens == default_max_tokens {
            default_max_tokens
        } else {
            was_max_tokens.min(checker_cap)
        };
        Self { core, was_iterations, was_effort, was_max_tokens, effective_effort }
    }

    #[cold]
    fn set_requests(&self, requests: usize) {
        let mut settings = self.core.settings.lock().unwrap();
        settings.max_agent_iterations = self.was_iterations.clamp(1, requests);
    }
}

impl Drop for CheckerSettingsGuard<'_> {
    #[cold]
    fn drop(&mut self) {
        let mut settings = self.core.settings.lock().unwrap();
        settings.max_agent_iterations = self.was_iterations;
        settings.reasoning_effort = self.was_effort;
        settings.max_tokens = self.was_max_tokens;
    }
}

/// Temporarily caps `max_agent_iterations` to `min(prev, cap)`, pins
/// `max_tokens` to at most `max_tokens_cap` (or `HANDBACK_LOW_MAX_TOKENS` when
/// `max_tokens` is at its default under `None`/`Minimal`/`Low` effort, staying
/// distinct from `Settings::default().max_tokens == 4_096` so
/// `providers::reply_asks` stays pinned), and binds a shared cumulative
/// `max_agent_output_tokens` ceiling enforced before every request across
/// hand-back turns without modifying `reasoning_effort`, restoring all original
/// settings on drop.
struct HandbackIterationsGuard<'a> {
    core: &'a Core,
    was_iterations: usize,
    was_max_tokens: usize,
    was_output_tokens: Option<(usize, Arc<std::sync::atomic::AtomicUsize>)>,
}

impl<'a> HandbackIterationsGuard<'a> {
    #[cfg(test)]
    fn enter(core: &'a Core, cap: usize) -> Self {
        Self::enter_with_budget(
            core,
            cap,
            HANDBACK_MAX_TOKENS,
            HANDBACK_MAX_OUTPUT_TOKENS as usize,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
    }

    #[cold]
    fn enter_with_budget(
        core: &'a Core,
        cap: usize,
        max_tokens_cap: usize,
        output_budget: usize,
        spent: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        let mut settings = core.settings.lock().unwrap();
        let was_iterations = settings.max_agent_iterations;
        let was_max_tokens = settings.max_tokens;
        let was_output_tokens = settings.max_agent_output_tokens.take();
        settings.max_agent_iterations = was_iterations.clamp(1, cap);
        let default_max_tokens = open_max_core::config::Settings::default().max_tokens;
        let default_cap = if matches!(
            settings.reasoning_effort,
            Some(ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low)
        ) {
            max_tokens_cap.min(HANDBACK_LOW_MAX_TOKENS)
        } else {
            max_tokens_cap
        };
        settings.max_tokens = if was_max_tokens == default_max_tokens {
            default_cap
        } else {
            was_max_tokens.min(max_tokens_cap)
        };
        settings.max_agent_output_tokens = Some((output_budget, spent));
        Self { core, was_iterations, was_max_tokens, was_output_tokens }
    }
}

impl Drop for HandbackIterationsGuard<'_> {
    #[cold]
    fn drop(&mut self) {
        let mut settings = self.core.settings.lock().unwrap();
        settings.max_agent_iterations = self.was_iterations;
        settings.max_tokens = self.was_max_tokens;
        settings.max_agent_output_tokens = self.was_output_tokens.take();
    }
}

/// Pinned per-request `max_tokens` ceiling for a follow-up hand-back turn given
/// `spent` output tokens already consumed in hand-back #1. Never exceeds the
/// remaining cumulative budget (`HANDBACK_MAX_OUTPUT_TOKENS - spent`), staying
/// within `[1, HANDBACK_MAX_TOKENS]` and distinct from
/// `Settings::default().max_tokens == 4_096` so `providers::reply_asks` stays
/// pinned.
#[cold]
fn handback_remaining_max_tokens(spent: u64) -> usize {
    let remaining = HANDBACK_MAX_OUTPUT_TOKENS.saturating_sub(spent) as usize;
    let clamped = remaining.clamp(1, HANDBACK_MAX_TOKENS);
    let default_max_tokens = open_max_core::config::Settings::default().max_tokens;
    if clamped == default_max_tokens {
        clamped.saturating_sub(1)
    } else {
        clamped
    }
}

/// Normalize a hand-back budget/iteration stop (`4`) to `0` once `last_look`
/// deterministically proves every previously failing check actually ran and passed.
#[cold]
fn verified_handback_exit_code(code: i32, passed: usize, checked: usize, still_failing: usize) -> i32 {
    if code == 4 && checked > 0 && passed == checked && still_failing == 0 {
        0
    } else {
        code
    }
}

/// True when hand-back #1 exited cleanly so deterministic re-verify hand-back #2
/// may run without spiraling after a round-limit stop (`4`).
#[cold]
fn allows_second_handback(code: i32) -> bool {
    code == 0
}

/// Whether a background process command line is a short-lived helper (e.g.
/// `sleep 5`, `curl ...`, `sh -c "sleep 2"`) that naturally exits during
/// verification rather than a daemon (or long-running `sleep`) the checker killed.
#[cold]
fn is_transient_process_cmd(cmd: &str) -> bool {
    const TRANSIENT: &[&str] = &[
        "timeout", "curl", "wget", "ps", "pgrep", "cat", "tail", "head", "echo", "true", "false",
        "date", "test", "[",
    ];
    const MAX_TRANSIENT_SLEEP_SECS: f64 = 60.0;
    fn basename(tok: &str) -> &str {
        let t = tok.trim_matches(['"', '\'']);
        t.rsplit('/').next().unwrap_or(t)
    }
    fn is_short_sleep<'a>(args: impl Iterator<Item = &'a str>) -> bool {
        let (mut total, mut saw) = (0.0_f64, false);
        for raw in args {
            let tok = raw.trim_matches(['"', '\'']);
            if tok.is_empty() || tok == "--" {
                continue;
            }
            saw = true;
            let (num, mult) = if let Some(n) = tok.strip_suffix('s') {
                (n, 1.0)
            } else if let Some(n) = tok.strip_suffix('m') {
                (n, 60.0)
            } else if let Some(n) = tok.strip_suffix('h') {
                (n, 3600.0)
            } else if let Some(n) = tok.strip_suffix('d') {
                (n, 86_400.0)
            } else {
                (tok, 1.0)
            };
            let Ok(v) = num.parse::<f64>() else {
                return false;
            };
            if !v.is_finite() || v < 0.0 {
                return false;
            }
            total += v * mult;
            if total > MAX_TRANSIENT_SLEEP_SECS {
                return false;
            }
        }
        saw && total <= MAX_TRANSIENT_SLEEP_SECS
    }
    fn matches_transient<'a>(mut tokens: impl Iterator<Item = &'a str>) -> bool {
        let Some(first) = tokens.next() else {
            return false;
        };
        let prog = basename(first);
        if prog == "sleep" {
            return is_short_sleep(tokens);
        }
        TRANSIENT.contains(&prog)
    }
    let trimmed = cmd.trim();
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let prog = basename(first);
    if prog == "sleep" {
        return is_short_sleep(parts);
    }
    if TRANSIENT.contains(&prog) {
        return true;
    }
    if matches!(prog, "sh" | "bash" | "dash" | "zsh") {
        let mut rest = trimmed[first.len()..].trim_start();
        while let Some(flag) = rest.split_whitespace().next() {
            if !flag.starts_with('-') || flag == "--" {
                break;
            }
            rest = rest[flag.len()..].trim_start();
            if !flag.starts_with("--") && flag.contains('c') {
                let inner = rest
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                    .unwrap_or(rest)
                    .trim();
                if inner.is_empty() || inner.contains([';', '|', '&', '\n']) {
                    return false;
                }
                let inner_tokens = inner.split_whitespace().skip_while(|t| t.contains('='));
                return matches_transient(inner_tokens);
            }
        }
    }
    false
}

fn turn(args: &HeadlessArgs, prompt: String, session: Option<String>, internal_checker: bool) -> HeadlessArgs {
    HeadlessArgs {
        prompts: vec![prompt],
        project: args.project.clone(),
        continue_session: session.is_some(),
        session,
        json: args.json,
        second_look: false,
        check_options: CheckOptions::default(),
        internal_checker,
        quit: args.quit.clone(),
    }
}

/// What the author left, read once it ended: the tree's copy, the paths,
/// optional commit summary, referenced outside-project regular files, diff to
/// show, the task text and final message.
struct End {
    snap: Arc<Snapshot>,
    paths: Vec<String>,
    commits: Option<String>,
    outside_files: Vec<String>,
    outside_dirs_truncated: bool,
    diff: String,
    task: String,
    message: String,
    running: Vec<(i32, String)>,
    author_stats: Option<AuthorStats>,
    last_check_summary: Option<String>,
}

impl End {
    fn clean_verified_skip_stats(&self) -> Option<AuthorStats> {
        if self.outside_dirs_truncated {
            return None;
        }
        self.author_stats.filter(|s| s.can_skip_clean_verified(None, &self.outside_files))
    }
}

#[cold]
fn walk_json_strings(val: &Value, visit: &mut impl FnMut(&str)) {
    match val {
        Value::String(s) => visit(s),
        Value::Array(items) => {
            for item in items {
                walk_json_strings(item, visit);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                walk_json_strings(v, visit);
            }
        }
        _ => {}
    }
}

#[cold]
fn is_outside_path_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(ch, '"' | '\'' | '`' | '(' | '=' | ':' | ',' | ';' | '<' | '>' | '|' | '&' | '[' | '{')
}

#[cold]
fn extract_outside_paths_from_text(
    text: &str,
    root: &Path,
    canon_root: &Path,
    skip: &[PathBuf],
    canon_skip: &[PathBuf],
    found: &mut BTreeMap<PathBuf, u64>,
) {
    let consider = |raw: &str, found: &mut BTreeMap<PathBuf, u64>| -> bool {
        if !OUTSIDE_PREFIXES.iter().any(|p| raw.starts_with(p) && raw.len() > p.len()) {
            return false;
        }
        let path = Path::new(raw);
        if path.starts_with(root)
            || path.starts_with(canon_root)
            || skip.iter().any(|s| path.starts_with(s))
            || canon_skip.iter().any(|s| path.starts_with(s))
        {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.file_type().is_file() {
            return false;
        }
        if let Ok(canon) = std::fs::canonicalize(path) {
            if canon.starts_with(canon_root) || canon_skip.iter().any(|s| canon.starts_with(s)) {
                return false;
            }
        }
        found.insert(path.to_path_buf(), meta.len());
        true
    };

    for prefix in OUTSIDE_PREFIXES {
        for (at, _) in text.match_indices(prefix) {
            if at > 0 && !text[..at].chars().next_back().is_some_and(is_outside_path_boundary) {
                continue;
            }
            let cand: &str = match text[at..].find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | '`' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '{' | '}' | '[' | ']' | ',' | '\\')
            }) {
                Some(len) => &text[at..at + len],
                None => &text[at..],
            };
            if !consider(cand, found) {
                let trimmed = cand.trim_end_matches(['.', ',', ':', ';', '!', '?']);
                if trimmed != cand {
                    let _ = consider(trimmed, found);
                }
            }
        }
    }
}

/// Extract candidate outside-project paths under `OUTSIDE_PREFIXES` from `text`
/// (whether they currently exist or not), excluding paths inside `root` or `skip`.
#[cold]
fn extract_outside_candidates_from_text(
    text: &str,
    root: &Path,
    canon_root: &Path,
    skip: &[PathBuf],
    canon_skip: &[PathBuf],
    found: &mut BTreeSet<PathBuf>,
) {
    let consider = |raw: &str, found: &mut BTreeSet<PathBuf>| -> bool {
        if !OUTSIDE_PREFIXES.iter().any(|p| raw.starts_with(p) && raw.len() > p.len()) {
            return false;
        }
        let path = Path::new(raw);
        if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return false;
        }
        if path.starts_with(root)
            || path.starts_with(canon_root)
            || skip.iter().any(|s| path.starts_with(s))
            || canon_skip.iter().any(|s| path.starts_with(s))
        {
            return false;
        }
        if let Ok(canon) = std::fs::canonicalize(path) {
            if canon.starts_with(canon_root) || canon_skip.iter().any(|s| canon.starts_with(s)) {
                return false;
            }
        } else if let Some(parent) = path.parent() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                if canon_parent.starts_with(canon_root)
                    || canon_skip.iter().any(|s| canon_parent.starts_with(s))
                {
                    return false;
                }
            }
        }
        found.insert(path.to_path_buf());
        true
    };

    for prefix in OUTSIDE_PREFIXES {
        for (at, _) in text.match_indices(prefix) {
            if at > 0 && !text[..at].chars().next_back().is_some_and(is_outside_path_boundary) {
                continue;
            }
            let cand: &str = match text[at..].find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | '`' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '{' | '}' | '[' | ']' | ',' | '\\')
            }) {
                Some(len) => &text[at..at + len],
                None => &text[at..],
            };
            let trimmed = cand.trim_end_matches(['.', ',', ':', ';', '!', '?']);
            let chosen = if std::fs::symlink_metadata(cand).is_ok() {
                cand
            } else if !trimmed.is_empty() {
                trimmed
            } else {
                cand
            };
            let _ = consider(chosen, found);
        }
    }
}

#[cold]
fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

#[cold]
fn same_bytes_nofollow_with_buf(a: &Path, b: &Path, x: &mut [u8], y: &mut [u8]) -> bool {
    let (Ok(mut a), Ok(mut b)) = (open_regular_nofollow(a), open_regular_nofollow(b)) else {
        return false;
    };
    loop {
        let (Ok(n), Ok(m)) = (read_full(&mut a, x), read_full(&mut b, y)) else {
            return false;
        };
        if n != m || x[..n] != y[..m] {
            return false;
        }
        if n == 0 {
            return true;
        }
    }
}

/// Resolve an outside-project path under its canonical `OUTSIDE_PREFIXES` root
/// (so OS root symlinks like macOS `/tmp -> /private/tmp` work) while walking
/// EVERY intermediate parent component via `symlink_metadata` so a symlinked
/// parent directory is never traversed.
///
/// Returns `Ok(None)` when `create_missing_parents` is false and an intermediate
/// parent does not exist yet; `Err` if any intermediate parent is a symlink or
/// non-directory or cannot be created/inspected.
#[cold]
#[inline(never)]
fn verified_outside_target(path: &Path, create_missing_parents: bool) -> Result<Option<PathBuf>, String> {
    let raw = path.to_str().ok_or_else(|| format!("non-UTF-8 outside path {}", path.display()))?;
    let prefix = OUTSIDE_PREFIXES
        .iter()
        .copied()
        .find(|p| raw.starts_with(p) && raw.len() > p.len())
        .ok_or_else(|| format!("outside path {} is not under a tracked prefix", path.display()))?;
    let prefix_root = Path::new(prefix.trim_end_matches('/'));
    let rel = Path::new(&raw[prefix.len()..]);
    let file_name = match rel.components().next_back() {
        Some(std::path::Component::Normal(name)) => name,
        _ => return Err(format!("invalid outside path {}", path.display())),
    };
    let trusted_root = std::fs::canonicalize(prefix_root)
        .map_err(|e| format!("could not resolve {}: {e}", prefix_root.display()))?;
    let root_meta = std::fs::symlink_metadata(&trusted_root)
        .map_err(|e| format!("could not inspect {}: {e}", trusted_root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!("outside root {} is not a directory", trusted_root.display()));
    }
    let mut cur = trusted_root;
    if let Some(parent_rel) = rel.parent() {
        for comp in parent_rel.components() {
            let std::path::Component::Normal(seg) = comp else {
                return Err(format!("invalid parent component in {}", path.display()));
            };
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(format!("parent directory {} is a symlink", cur.display()));
                }
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(format!("parent path {} is not a directory", cur.display()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !create_missing_parents {
                        return Ok(None);
                    }
                    std::fs::create_dir(&cur)
                        .map_err(|err| format!("could not create parent {}: {err}", cur.display()))?;
                    let created_meta = std::fs::symlink_metadata(&cur)
                        .map_err(|err| format!("could not verify parent {}: {err}", cur.display()))?;
                    if created_meta.file_type().is_symlink() || !created_meta.is_dir() {
                        return Err(format!("parent {} is not a real directory", cur.display()));
                    }
                }
                Err(e) => {
                    return Err(format!("could not inspect parent {}: {e}", cur.display()));
                }
            }
        }
    }
    Ok(Some(cur.join(file_name)))
}

#[cold]
fn copy_regular_nofollow_mode(from: &Path, to: &Path, file_mode: u32) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    }
    let mut dst = opts.open(to)?;
    let mut src = open_regular_nofollow(from)?;
    std::io::copy(&mut src, &mut dst)?;
    #[cfg(unix)]
    let _ = dst.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(file_mode));
    Ok(())
}

/// Replace `verified_target` with a brand-new inode written into a private
/// sibling temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`) and atomically renamed
/// into place, so rollback never truncates or overwrites a hard-link target
/// or follows a symlinked parent directory.
#[cold]
#[inline(never)]
fn atomic_replace_outside_file(
    original_path: &Path,
    backup: &Path,
    verified_target: &Path,
    file_mode: u32,
    seq: usize,
) -> std::io::Result<()> {
    let parent = verified_target
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(".openmax-restore-{}-{nanos}-{seq}.tmp", std::process::id()));
    if let Err(e) = copy_regular_nofollow_mode(backup, &tmp, file_mode) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if verified_outside_target(original_path, false).ok().flatten().as_deref() != Some(verified_target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "parent directory changed"));
    }
    if let Ok(meta) = std::fs::symlink_metadata(verified_target) {
        if meta.is_dir() && !remove(verified_target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "could not remove directory"));
        }
    }
    if let Err(e) = std::fs::rename(&tmp, verified_target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum OutsideState {
    Absent,
    File {
        backup: PathBuf,
        len: u64,
        mode: u32,
        #[cfg(unix)]
        id: (u64, u64),
    },
}

/// Snapshot of tracked outside-project deliverables (under `OUTSIDE_PREFIXES`)
/// so clean-slate recovery can reset modified task deliverables before Attempt 2
/// and monotonically restore Attempt 1's outside files if Attempt 2 loses.
#[derive(Clone, Debug, Default)]
struct OutsideSnapshot {
    entries: BTreeMap<PathBuf, OutsideState>,
}

#[cold]
fn is_tmp_outside_path(path: &Path) -> bool {
    path.starts_with("/tmp/")
        || path.starts_with("/var/tmp/")
        || path.starts_with("/var/folders/")
        || path.starts_with(std::env::temp_dir())
}

#[cold]
#[inline(never)]
fn snapshot_outside_paths(
    paths: &BTreeMap<PathBuf, bool>,
    backup_dir: &Path,
) -> Result<OutsideSnapshot, String> {
    let mut entries = BTreeMap::new();
    let mut total_bytes = 0u64;
    let mut made_dir = false;
    for (idx, (path, &strict)) in paths.iter().enumerate() {
        let verified = match verified_outside_target(path, false) {
            Ok(Some(v)) => v,
            Ok(None) => {
                entries.insert(path.clone(), OutsideState::Absent);
                continue;
            }
            Err(why) => {
                if strict || is_tmp_outside_path(path) {
                    return Err(why);
                }
                continue;
            }
        };
        match std::fs::symlink_metadata(&verified) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                entries.insert(path.clone(), OutsideState::Absent);
            }
            Err(e) => {
                if strict || is_tmp_outside_path(path) {
                    return Err(format!(
                        "outside-project path {} could not be inspected: {e}",
                        path.display()
                    ));
                }
            }
            Ok(meta) if meta.file_type().is_file() => {
                let len = meta.len();
                if len > MAX_OUTSIDE_FILE_BYTES || total_bytes.saturating_add(len) > MAX_OUTSIDE_TOTAL_BYTES {
                    if strict || is_tmp_outside_path(path) {
                        return Err(format!(
                            "outside-project file {} ({len} bytes) exceeds recovery snapshot limit",
                            path.display()
                        ));
                    }
                    continue;
                }
                if !made_dir {
                    ensure_private_dir(backup_dir)
                        .map_err(|e| format!("outside snapshot directory could not be created: {e}"))?;
                    made_dir = true;
                }
                let backup = backup_dir.join(format!("file-{idx}"));
                match copy_regular_nofollow_mode(&verified, &backup, 0o600) {
                    Ok(()) => {
                        total_bytes += len;
                        entries.insert(
                            path.clone(),
                            OutsideState::File {
                                backup,
                                len,
                                mode: mode(&meta),
                                #[cfg(unix)]
                                id: file_id(&meta),
                            },
                        );
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&backup);
                        if strict || is_tmp_outside_path(path) {
                            return Err(format!(
                                "outside-project file {} could not be snapshotted: {e}",
                                path.display()
                            ));
                        }
                    }
                }
            }
            Ok(meta) => {
                // Directories or symlinks referenced as explicit task/failure
                // deliverables (or writable tmp paths) cannot be safely
                // snapshotted/restored; skip clean-slate recovery instead of
                // risking un-restorable outside damage.
                if strict && (meta.file_type().is_symlink() || is_tmp_outside_path(path)) {
                    return Err(format!(
                        "outside-project path {} is not a regular file and cannot be safely snapshotted",
                        path.display()
                    ));
                }
            }
        }
    }
    Ok(OutsideSnapshot { entries })
}

#[cold]
#[inline(never)]
fn collect_recovery_outside_paths(
    core: &Core,
    root: &Path,
    skip: &[PathBuf],
    author: &str,
    task: &str,
    failures: &[Failure],
    extra: &[PathBuf],
) -> BTreeMap<PathBuf, bool> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_skip: Vec<PathBuf> = skip
        .iter()
        .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let mut strict_paths = BTreeSet::new();
    let mut loose_paths = BTreeSet::new();
    extract_outside_candidates_from_text(task, root, &canon_root, skip, &canon_skip, &mut strict_paths);
    for (objection, ..) in failures {
        let cmd = field(objection, "command");
        extract_outside_candidates_from_text(&cmd, root, &canon_root, skip, &canon_skip, &mut strict_paths);
    }
    for path in extra {
        strict_paths.insert(path.clone());
    }
    let messages = open_max_core::sessions::load_messages(core, author).ok().flatten().unwrap_or_default();
    let mut scan_loose = |s: &str| {
        extract_outside_candidates_from_text(s, root, &canon_root, skip, &canon_skip, &mut loose_paths);
    };
    for msg in &messages {
        if let Some(content) = &msg.content {
            scan_loose(content);
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                if let Ok(val) = serde_json::from_str::<Value>(&call.function.arguments) {
                    walk_json_strings(&val, &mut scan_loose);
                } else {
                    scan_loose(&call.function.arguments);
                }
            }
        }
    }
    let log = std::fs::read_to_string(core.data_dir.join("sessions").join(format!("{author}.events.jsonl")))
        .unwrap_or_default();
    for line in log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["type"] == "tool_start")
    {
        walk_json_strings(&line["args"], &mut scan_loose);
    }
    let mut out = BTreeMap::new();
    for path in loose_paths {
        out.insert(path, false);
    }
    for path in strict_paths {
        out.insert(path, true);
    }
    out
}

impl OutsideSnapshot {
    /// Restore every tracked outside-project path that differs from this
    /// snapshot (unchanged files with matching file identity are never written,
    /// so read-only system files never trigger permission errors). Verifies
    /// every intermediate parent component is a real non-symlink directory and
    /// replaces changed files via sibling temp file + atomic rename so rollback
    /// never overwrites hard-link or symlink targets. Returns paths that could
    /// not be restored.
    #[cold]
    #[inline(never)]
    fn restore(&self) -> Vec<String> {
        let mut failed = Vec::new();
        let (mut buf_a, mut buf_b) = (vec![0u8; 64 << 10], vec![0u8; 64 << 10]);
        for (seq, (path, state)) in self.entries.iter().enumerate() {
            match state {
                OutsideState::Absent => match verified_outside_target(path, false) {
                    Ok(None) => {}
                    Ok(Some(verified_target)) => {
                        if std::fs::symlink_metadata(&verified_target).is_ok() && !remove(&verified_target) {
                            failed.push(path.display().to_string());
                        }
                    }
                    Err(_) => failed.push(path.display().to_string()),
                },
                OutsideState::File {
                    backup,
                    len,
                    mode: want_mode,
                    #[cfg(unix)]
                    id,
                } => {
                    let verified_target = match verified_outside_target(path, true) {
                        Ok(Some(v)) => v,
                        Ok(None) | Err(_) => {
                            failed.push(path.display().to_string());
                            continue;
                        }
                    };
                    let unchanged = std::fs::symlink_metadata(&verified_target).ok().is_some_and(|meta| {
                        #[cfg(unix)]
                        let same_id = file_id(&meta) == *id;
                        #[cfg(not(unix))]
                        let same_id = true;
                        meta.file_type().is_file()
                            && same_id
                            && meta.len() == *len
                            && mode(&meta) == *want_mode
                            && same_bytes_nofollow_with_buf(&verified_target, backup, &mut buf_a, &mut buf_b)
                    });
                    if unchanged {
                        continue;
                    }
                    if atomic_replace_outside_file(path, backup, &verified_target, *want_mode, seq).is_err() {
                        failed.push(path.display().to_string());
                    }
                }
            }
        }
        failed
    }
}

#[cold]
fn text_mentions_dir(text: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        return false;
    }
    text.match_indices(dir).any(|(at, _)| {
        let left_ok = at == 0 || text[..at].chars().next_back().is_some_and(is_outside_path_boundary);
        let rest = &text[at + dir.len()..];
        let right_ok = rest.is_empty()
            || rest.starts_with('/')
            || rest.chars().next().is_some_and(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '`' | '.' | ',' | ':' | ';' | '!' | '?' | ')' | ']' | '}' | '>' | '|' | '&'
                    )
            });
        left_ok && right_ok
    })
}

#[cold]
fn is_temp_outside_path(
    path: &Path,
    canon_tmp: Option<&Path>,
    temp_dir: &Path,
    canon_temp_dir: Option<&Path>,
) -> bool {
    if path.starts_with("/tmp")
        || path.starts_with(temp_dir)
        || canon_tmp.is_some_and(|t| path.starts_with(t))
        || canon_temp_dir.is_some_and(|t| path.starts_with(t))
    {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if canon.starts_with("/tmp")
            || canon.starts_with(temp_dir)
            || canon_tmp.is_some_and(|t| canon.starts_with(t))
            || canon_temp_dir.is_some_and(|t| canon.starts_with(t))
        {
            return true;
        }
    }
    false
}

const MAX_OUTSIDE_DIR_DEPTH: usize = 8;
const MAX_OUTSIDE_DIR_ENTRIES: usize = 4_096;

#[cold]
fn outside_file_stamp(meta: &std::fs::Metadata) -> OutsideFileStamp {
    #[cfg(unix)]
    let (ctime, id) = {
        use std::os::unix::fs::MetadataExt;
        ((meta.ctime(), meta.ctime_nsec()), file_id(meta))
    };
    OutsideFileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        id,
    }
}

#[cold]
fn metadata_ctime(meta: &std::fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = meta.ctime();
        let nsec = u32::try_from(meta.ctime_nsec()).ok()?;
        if secs >= 0 {
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs as u64, nsec))
        } else {
            SystemTime::UNIX_EPOCH
                .checked_sub(Duration::new(secs.unsigned_abs(), 0))?
                .checked_add(Duration::new(0, nsec))
        }
    }
    #[cfg(not(unix))]
    {
        meta.created().ok()
    }
}

#[cold]
fn is_broad_outside_dir(
    path: &Path,
    temp_dir: &Path,
    canon_tmp: Option<&Path>,
    canon_temp_dir: Option<&Path>,
) -> bool {
    let check_one = |p: &Path| -> bool {
        if p == temp_dir
            || canon_tmp.is_some_and(|t| p == t)
            || canon_temp_dir.is_some_and(|t| p == t)
        {
            return true;
        }
        let normals: Vec<&str> = p
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        matches!(
            normals.as_slice(),
            [] | [_] | ["private", "tmp" | "var"] | ["var", "tmp" | "folders"] | ["home" | "Users", _]
        )
    };
    if check_one(path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if check_one(&canon) {
            return true;
        }
    }
    false
}

#[cold]
fn scan_outside_dir(
    dir: &Path,
    root: &Path,
    canon_root: &Path,
    skip: &[PathBuf],
    canon_skip: &[PathBuf],
    budget: &mut usize,
) -> (BTreeMap<PathBuf, OutsideFileStamp>, bool) {
    let mut out = BTreeMap::new();
    if *budget == 0 {
        return (out, true);
    }
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return (out, false);
    };
    if !meta.file_type().is_dir() {
        return (out, false);
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut truncated = false;
    while let Some((cur, depth)) = stack.pop() {
        if *budget == 0 {
            truncated = true;
            break;
        }
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if *budget == 0 {
                truncated = true;
                break;
            }
            *budget -= 1;
            let path = cur.join(entry.file_name());
            if path.starts_with(root)
                || path.starts_with(canon_root)
                || skip.iter().any(|s| path.starts_with(s))
                || canon_skip.iter().any(|s| path.starts_with(s))
            {
                continue;
            }
            let Ok(emeta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = emeta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if canon.starts_with(canon_root) || canon_skip.iter().any(|s| canon.starts_with(s)) {
                    continue;
                }
            }
            if ft.is_dir() {
                if depth < MAX_OUTSIDE_DIR_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() {
                out.insert(path, outside_file_stamp(&emeta));
            }
        }
    }
    (out, truncated)
}

#[cold]
#[inline(never)]
fn snapshot_task_outside_dirs_with_budget(
    task: &str,
    root: &Path,
    skip: &[PathBuf],
    max_entries: usize,
) -> (Vec<TaskOutsideDirBaseline>, bool) {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_skip: Vec<PathBuf> = skip
        .iter()
        .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let mut cands = BTreeSet::new();
    extract_outside_candidates_from_text(task, root, &canon_root, skip, &canon_skip, &mut cands);

    let temp_dir = std::env::temp_dir();
    let canon_tmp = std::fs::canonicalize("/tmp").ok();
    let canon_temp_dir = std::fs::canonicalize(&temp_dir).ok();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut budget = max_entries;
    let mut any_truncated = false;
    let mut out = Vec::new();
    for raw_cand in cands {
        let trimmed = raw_cand.to_str().map(|s| s.trim_end_matches('/')).unwrap_or("");
        if trimmed.is_empty() {
            continue;
        }
        let dir = PathBuf::from(trimmed);
        if !seen.insert(dir.clone()) {
            continue;
        }
        if is_broad_outside_dir(&dir, &temp_dir, canon_tmp.as_deref(), canon_temp_dir.as_deref()) {
            continue;
        }
        let before = match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_dir() => {
                let (entries, truncated) =
                    scan_outside_dir(&dir, root, &canon_root, skip, &canon_skip, &mut budget);
                if truncated {
                    any_truncated = true;
                    continue;
                }
                entries
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(_) => continue,
        };
        out.push(TaskOutsideDirBaseline { dir, before });
    }
    (out, any_truncated)
}

#[cold]
#[inline(never)]
fn snapshot_task_outside_dirs(
    task: &str,
    root: &Path,
    skip: &[PathBuf],
) -> (Vec<TaskOutsideDirBaseline>, bool) {
    snapshot_task_outside_dirs_with_budget(task, root, skip, MAX_OUTSIDE_DIR_ENTRIES)
}

#[cold]
fn bash_may_write_outside_depth(cmd: &str, depth: u8) -> bool {
    let has_short_flag = |args: &[String], ch: char| {
        args.iter().any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains(ch))
    };
    let mut pending_op = BashOp::Start;
    for (line, body) in split_heredoc_lines(cmd) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (segs, next_op) = split_shell_ops(&line, pending_op);
        pending_op = next_op;
        for (_, raw, unq) in segs {
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let (words, _, any_out_redirect) = parse_shell_segment_flags(&raw);
            if any_out_redirect {
                return true;
            }
            let Some((_, prog, args)) = shell_prog_and_args(&words) else {
                continue;
            };
            if depth == 0 && matches!(prog, "sh" | "bash" | "dash" | "zsh") {
                if let Some(pos) = args.iter().position(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c')) {
                    if let Some(script) = args.get(pos + 1) {
                        if bash_may_write_outside_depth(script, depth + 1) {
                            return true;
                        }
                        continue;
                    }
                }
            }
            let is_writer = matches!(
                prog,
                "cp" | "rsync" | "mv" | "install" | "tar" | "unzip" | "dd" | "tee" | "ln"
                    | "touch" | "patch" | "chmod" | "chown" | "truncate" | "scp" | "curl" | "wget"
            ) || (prog == "sed"
                && args.iter().any(|a| {
                    a == "--in-place" || a.starts_with("--in-place=") || has_short_flag(std::slice::from_ref(a), 'i')
                }))
                || (prog == "perl" && has_short_flag(args, 'i'))
                || script_writes_files_mode(prog, &raw, None, false)
                || (!body.is_empty() && unq.contains("<<") && script_writes_files_mode(prog, &body, None, false));
            if is_writer {
                return true;
            }
        }
    }
    false
}

#[cold]
fn collect_successful_author_outside_writes(
    events_log: &str,
    messages: &[open_max_core::types::ChatMessage],
    root: &Path,
    canon_root: &Path,
    skip: &[PathBuf],
    canon_skip: &[PathBuf],
) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    let mut executed: Vec<(String, Value, bool, String)> = Vec::new();
    let mut started: HashMap<String, (String, Value)> = HashMap::new();
    for ev in events_log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match ev["type"].as_str() {
            Some("tool_start") => {
                if let (Some(id), Some(name)) = (ev["call_id"].as_str(), ev["name"].as_str()) {
                    started.insert(id.to_string(), (name.to_string(), ev["args"].clone()));
                }
            }
            Some("tool_end") => {
                let Some(id) = ev["call_id"].as_str() else { continue };
                let Some((name, args)) = started.remove(id) else { continue };
                let ok = ev["ok"].as_bool().unwrap_or(false);
                let output = ev["output"].as_str().unwrap_or("").to_string();
                executed.push((name, args, ok, output));
            }
            _ => {}
        }
    }
    if executed.is_empty() {
        let mut pending: HashMap<&str, (&str, Value)> = HashMap::new();
        for msg in messages {
            if let Some(tcs) = &msg.tool_calls {
                for tc in tcs {
                    let args = serde_json::from_str::<Value>(&tc.function.arguments).unwrap_or(Value::Null);
                    pending.insert(tc.id.as_str(), (tc.function.name.as_str(), args));
                }
            }
            if msg.role == "tool" {
                if let Some(id) = msg.tool_call_id.as_deref() {
                    if let Some((name, args)) = pending.remove(id) {
                        let output = msg.content.clone().unwrap_or_default();
                        let ok = !bash_output_looks_failed(&output);
                        executed.push((name.to_string(), args, ok, output));
                    }
                }
            }
        }
    }
    let mut written_files: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut written_cands: BTreeSet<PathBuf> = BTreeSet::new();
    for (name, args, ok, output) in executed {
        if name == "bash" && ok && !bash_output_looks_failed(&output) {
            let cmd = args["command"].as_str().unwrap_or("");
            if bash_may_write_outside_depth(cmd, 0) {
                extract_outside_paths_from_text(cmd, root, canon_root, skip, canon_skip, &mut written_files);
                extract_outside_candidates_from_text(cmd, root, canon_root, skip, canon_skip, &mut written_cands);
            }
        }
    }
    let mut written_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for cand in written_cands {
        let trimmed = cand.to_str().map(|s| s.trim_end_matches('/')).unwrap_or("");
        if trimmed.is_empty() {
            continue;
        }
        let p = PathBuf::from(trimmed);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_dir()) {
            if let Ok(canon) = std::fs::canonicalize(&p) {
                written_dirs.insert(canon);
            }
            written_dirs.insert(p);
        }
    }
    (written_files.into_keys().collect(), written_dirs)
}

/// Extract outside-project regular files referenced in the task, author tool
/// calls (`events.jsonl`), or author messages that currently exist on disk, plus
/// newly delivered or modified files under task-named outside directories.
///
/// Paths explicitly named in `task` are kept unconditionally. Files newly
/// created or changed under task-named outside directories are detected by
/// diffing against the pre-run baseline even when copy tools (`cp -p`,
/// `rsync -a`, `shutil.copy2`) preserve older modification times. Other paths
/// referenced only by the author must have a fresh `mtime` (`>= started_at - 1s`)
/// or come from a successful write/copy command with a fresh inode `ctime`, and
/// paths under `/tmp/` (or `std::env::temp_dir()`) are excluded unless `task`
/// explicitly mentions that temporary directory.
#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn collect_outside_files_with_budget(
    core: &Core,
    root: &Path,
    skip: &[PathBuf],
    author: &str,
    task: &str,
    messages: &[open_max_core::types::ChatMessage],
    started_at: SystemTime,
    outside_dirs: &[TaskOutsideDirBaseline],
    max_entries: usize,
) -> (Vec<String>, bool) {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_skip: Vec<PathBuf> = skip
        .iter()
        .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
        .collect();
    let mut task_found: BTreeMap<PathBuf, u64> = BTreeMap::new();
    extract_outside_paths_from_text(task, root, &canon_root, skip, &canon_skip, &mut task_found);

    let mut author_found: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut scan_author = |s: &str| {
        extract_outside_paths_from_text(s, root, &canon_root, skip, &canon_skip, &mut author_found);
    };
    for msg in messages {
        if let Some(content) = &msg.content {
            scan_author(content);
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                if let Ok(val) = serde_json::from_str::<Value>(&call.function.arguments) {
                    walk_json_strings(&val, &mut scan_author);
                } else {
                    scan_author(&call.function.arguments);
                }
            }
        }
    }
    let log = std::fs::read_to_string(core.data_dir.join("sessions").join(format!("{author}.events.jsonl")))
        .unwrap_or_default();
    for line in log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|l| l["type"] == "tool_start")
    {
        walk_json_strings(&line["args"], &mut scan_author);
    }

    let (written_by_author, written_dirs) =
        collect_successful_author_outside_writes(&log, messages, root, &canon_root, skip, &canon_skip);
    let temp_dir = std::env::temp_dir();
    let canon_tmp = std::fs::canonicalize("/tmp").ok();
    let canon_temp_dir = std::fs::canonicalize(&temp_dir).ok();
    let task_mentions_tmp = text_mentions_dir(task, "/tmp")
        || canon_tmp.as_deref().and_then(Path::to_str).is_some_and(|t| text_mentions_dir(task, t))
        || temp_dir.to_str().is_some_and(|t| text_mentions_dir(task, t))
        || canon_temp_dir.as_deref().and_then(Path::to_str).is_some_and(|t| text_mentions_dir(task, t));
    let cutoff = started_at.checked_sub(Duration::from_secs(1)).unwrap_or(started_at);

    let mut found = task_found;
    let mut seen_canon: HashSet<PathBuf> = found
        .keys()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let mut baseline_stamps: HashMap<PathBuf, OutsideFileStamp> = HashMap::new();
    let mut dir_budget = max_entries;
    let mut post_truncated = false;
    for baseline in outside_dirs {
        for (p, stamp) in &baseline.before {
            let key = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            baseline_stamps.entry(key).or_insert_with(|| stamp.clone());
        }
        let (after, truncated) =
            scan_outside_dir(&baseline.dir, root, &canon_root, skip, &canon_skip, &mut dir_budget);
        post_truncated |= truncated;
        for (path, stamp) in after {
            if baseline.before.get(&path) != Some(&stamp) {
                let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if !found.contains_key(&path) && seen_canon.insert(canon) {
                    found.insert(path, stamp.len);
                }
            }
        }
    }

    for (path, size) in author_found {
        let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if found.contains_key(&path) || seen_canon.contains(&canon) {
            continue;
        }
        if !task_mentions_tmp
            && is_temp_outside_path(&path, canon_tmp.as_deref(), &temp_dir, canon_temp_dir.as_deref())
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let mtime_fresh = meta.modified().is_ok_and(|mtime| mtime >= cutoff);
        let targeted_by_write = written_by_author.contains(&path)
            || written_dirs.iter().any(|d| path.starts_with(d) || canon.starts_with(d));
        let written_fresh = targeted_by_write
            && metadata_ctime(&meta).is_some_and(|ct| ct >= cutoff)
            && baseline_stamps.get(&canon) != Some(&outside_file_stamp(&meta));
        if mtime_fresh || written_fresh {
            seen_canon.insert(canon);
            found.insert(path, size);
        }
    }

    let total = found.len();
    let mut out: Vec<String> = found
        .into_iter()
        .take(MAX_OUTSIDE_FILES)
        .map(|(path, size)| format!("{} ({size} bytes)", path.display()))
        .collect();
    if total > MAX_OUTSIDE_FILES {
        out.push(format!("and {} more", total - MAX_OUTSIDE_FILES));
    }
    (out, post_truncated)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn collect_outside_files(
    core: &Core,
    root: &Path,
    skip: &[PathBuf],
    author: &str,
    task: &str,
    messages: &[open_max_core::types::ChatMessage],
    started_at: SystemTime,
    outside_dirs: &[TaskOutsideDirBaseline],
) -> Vec<String> {
    collect_outside_files_with_budget(
        core,
        root,
        skip,
        author,
        task,
        messages,
        started_at,
        outside_dirs,
        MAX_OUTSIDE_DIR_ENTRIES,
    )
    .0
}

#[cold]
#[inline(never)]
fn format_checker_prompt(shown: &str, budget: usize, left: &End) -> String {
    let paths = if left.paths.is_empty() { "(none)".to_string() } else { left.paths.join("\n") };
    let commits = match left.commits.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => format!("\n\nCommits since start:\n{c}"),
        None => String::new(),
    };
    let outside = if left.outside_files.is_empty() {
        String::new()
    } else {
        format!("\n\nOutside-project files referenced and present:\n{}", left.outside_files.join("\n"))
    };
    let last_check = match left.last_check_summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => format!(
            "\n\nLast author check (unverified; do not trust as proof, use only to avoid redundant discovery):\n{s}"
        ),
        None => String::new(),
    };
    format!(
        "{}\nThe request:\n{}\n\nThe paths they created, changed or removed:\n{}{commits}{outside}\n\nWhat changed in their text files, cut short where long:\n{}\n\nTheir final message:\n{}{last_check}",
        RUN.replace("{dir}", shown).replace("{budget}", &budget.to_string()),
        left.task.trim_end(),
        paths,
        left.diff.trim_end(),
        left.message.trim_end(),
    )
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn end(core: &Core, root: &Path, skip: &[PathBuf], start: &Start, mark: &Mark, author: &str, task: String, copy: PathBuf) -> Result<End, String> {
    let tree = scan(root, skip, MAX_FILES).ok_or(format!("the project holds more than {MAX_FILES} files, or one of its directories could not be read"))?;
    let snap = Arc::new(snapshot(root, tree, copy)?);
    let (paths, commits, diff) = summarize_changes(root, start, &snap.tree);
    let messages = open_max_core::sessions::load_messages(core, author).ok().flatten().unwrap_or_default();
    let (outside_files, post_truncated) = collect_outside_files_with_budget(
        core,
        root,
        skip,
        author,
        &task,
        &messages,
        start.started_at,
        &start.outside_dirs,
        MAX_OUTSIDE_DIR_ENTRIES,
    );
    let outside_dirs_truncated = start.outside_dirs_truncated || post_truncated;
    let (author_stats, last_check_summary) = collect_author_audit_in(core, Some(root), author, &messages);
    let last = messages.iter().rev().find(|m| m.role == "assistant" && m.content.as_deref().is_some_and(|c| !c.trim().is_empty()));
    let message = cut(last.and_then(|m| m.content.as_deref()).unwrap_or(""), MESSAGE_BYTES);
    Ok(End {
        snap,
        paths,
        commits,
        outside_files,
        outside_dirs_truncated,
        diff,
        task,
        message,
        running: mark.running(),
        author_stats,
        last_check_summary,
    })
}

/// The URLs named in the commands of session `id`, from its event log.
fn urls(core: &Core, id: &str) -> Vec<String> {
    let log = std::fs::read_to_string(core.data_dir.join("sessions").join(format!("{id}.events.jsonl"))).unwrap_or_default();
    let mut found = Vec::new();
    for line in log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|l| l["type"] == "tool_start") {
        let text = line["args"].to_string();
        for (at, _) in text.match_indices("http") {
            let url: String = text[at..].chars().take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\' | '`' | ')' | '>')).collect();
            if (url.starts_with("http://") || url.starts_with("https://")) && !found.contains(&url) {
                found.push(url);
            }
        }
    }
    found
}

/// Stop what the check started and put the project back, to the end
/// whatever stops the run: this is what the check promises.
async fn guard_once(mark: &Mark, root: &Path, snap: &Arc<Snapshot>, skip: &[PathBuf], step: &str) -> (Vec<i32>, Vec<String>, Vec<String>, Vec<String>) {
    let (mark, root, snap, skip) = (mark.clone(), root.to_path_buf(), snap.clone(), skip.to_vec());
    let (stopped, (fixed, removed, failed)) = tokio::task::spawn_blocking(move || (mark.stop(), restore_with_removed(&root, &snap, &skip))).await.unwrap_or_default();
    if !stopped.is_empty() {
        eprintln!("openmax: check: stopped {} process{} the {step} started", stopped.len(), if stopped.len() == 1 { "" } else { "es" });
    }
    if !fixed.is_empty() {
        eprintln!("openmax: check: put back {} path{} the {step} changed: {}", fixed.len(), if fixed.len() == 1 { "" } else { "s" }, cut(&fixed.join(", "), 400).trim_end());
    }
    for path in &failed {
        eprintln!("openmax: check: could not put back {path}");
    }
    (stopped, fixed, removed, failed)
}

async fn guard(mark: &Mark, root: &Path, snap: &Arc<Snapshot>, skip: &[PathBuf], record: &mut Value, step: &str, cleanup: &mut SnapshotCleanup) -> Vec<String> {
    let (stopped, fixed, removed, failed) = guard_once(mark, root, snap, skip, step).await;
    if !failed.is_empty() {
        cleanup.keep();
    }
    record[step] = json!({ "stopped": stopped, "put_back": fixed, "not_put_back": failed });
    removed
}

fn save(dir: &Path, record: &Value) {
    let _ = open_max_core::sessions::write_atomic(&dir.join("record.json"), serde_json::to_vec_pretty(record).unwrap_or_default());
}

/// The run's status once a stop ended the check: a signal's, else the
/// author's, whose output was all written.
fn stopped(code: i32) -> i32 {
    if crate::stopped_by_a_signal() { crate::quit_status() } else { code }
}

/// A print run with `--second-look`: the author's turn, then the check.
/// Kept cold behind a boxed trait object so runs without `--second-look`
/// never fault in the checker's future layout or poll code.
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
async fn run_inner(core: Arc<Core>, mut rx: mpsc::UnboundedReceiver<AgentEventEnvelope>, args: HeadlessArgs) -> i32 {
    let project = args.project.clone();
    let checks = std::env::temp_dir().join("openmax-check");
    let skip = vec![core.data_dir.clone(), checks.clone()];
    let mode = core.approval_mode(&project);
    let recovery_enabled = args.check_options.recovery
        && std::env::var_os("OPENMAX_CHECK_NO_RECOVERY").is_none_or(|v| v != "1");
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let id = format!("{}-{nanos}", std::process::id());
    let (dir, kept) = (checks.join(&id), core.data_dir.join("checks").join(&id));
    let start_recovery_dir = kept.join("start-recovery");
    let mut start_cleanup: Option<SnapshotCleanup> = None;
    let (begun, mut start_recovery) = match mode {
        ApprovalMode::Auto => {
            let (data_dir, root, skip, raw_prompt, recovery_dir) = (
                core.data_dir.clone(),
                project.clone(),
                skip.clone(),
                args.prompts.concat(),
                start_recovery_dir.clone(),
            );
            if recovery_enabled {
                start_cleanup = Some(SnapshotCleanup::new(start_recovery_dir.clone()));
            }
            match crate::until_stopped(args.quit.notified(), &mut None, move || {
                let mut begun = start(&root, &skip)?;
                if crate::signalled() {
                    return None;
                }
                let expanded = open_max_core::templates::expand_user_input(&data_dir, &root, &raw_prompt);
                let (outside_dirs, outside_dirs_truncated) =
                    snapshot_task_outside_dirs(&expanded, &root, &skip);
                begun.outside_dirs = outside_dirs;
                begun.outside_dirs_truncated = outside_dirs_truncated;
                let initial = if recovery_enabled {
                    snapshot(&root, begun.tree.clone(), recovery_dir.join("tree"))
                        .ok()
                        .map(|snap| {
                            let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
                            let canon_skip: Vec<PathBuf> = skip
                                .iter()
                                .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
                                .collect();
                            let mut task_outside = BTreeSet::new();
                            extract_outside_candidates_from_text(
                                &expanded,
                                &root,
                                &canon_root,
                                &skip,
                                &canon_skip,
                                &mut task_outside,
                            );
                            let strict_map: BTreeMap<PathBuf, bool> =
                                task_outside.into_iter().map(|p| (p, true)).collect();
                            let outside = snapshot_outside_paths(&strict_map, &recovery_dir.join("outside"));
                            (Arc::new(snap), outside)
                        })
                } else {
                    None
                };
                if crate::signalled() {
                    return None;
                }
                Some((begun, expanded, initial))
            })
            .await
            {
                Some(Some((begun, expanded, initial))) if !crate::signalled() => {
                    if initial.is_none() {
                        if let Some(cleanup) = start_cleanup.take() {
                            cleanup.clean().await;
                        }
                    }
                    (Some((begun, expanded)), initial)
                }
                Some(None) if !crate::signalled() => {
                    if let Some(cleanup) = start_cleanup.take() {
                        cleanup.clean().await;
                    }
                    (None, None)
                }
                _ => {
                    if let Some(cleanup) = start_cleanup.take() {
                        cleanup.clean().await;
                    }
                    return crate::quit_status();
                }
            }
        }
        _ => (None, None),
    };
    let (authors, checkers) = (Mark::new(&kept, format!("{id}-author")), Mark::new(&kept, id.clone()));
    let held = begun.as_ref().and_then(|_| ensure_private_dir(&kept).ok()).and_then(|()| authors.hold());
    let mut author = None;
    let code = run_session(&core, &mut rx, &args, Some(&mut author)).await;
    Mark::release(held);
    let (Some(author), true) = (author, code == 0 && !crate::signalled()) else {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        return code;
    };
    let Some((begun, expanded_task)) = begun else {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        match mode {
            ApprovalMode::Auto => eprintln!("openmax: check skipped: the project holds more than {MAX_FILES} files, or one of its directories could not be read"),
            mode => eprintln!("openmax: check skipped: the approval mode is {}, and the check runs commands only in auto", mode.as_str()),
        }
        return code;
    };
    core.refresh_saved_approval_modes();
    let live_mode = core.approval_mode(&project);
    if live_mode != ApprovalMode::Auto {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        eprintln!("openmax: check skipped: the approval mode is {}, and the check runs commands only in auto", live_mode.as_str());
        return code;
    }

    let author_snap_dir = kept.join("author-end");
    let mut author_cleanup = SnapshotCleanup::new(author_snap_dir.clone());
    let read = {
        let (core, root, skip, mark, author, task, copy) = (core.clone(), project.clone(), skip.clone(), authors.clone(), author.clone(), expanded_task, author_snap_dir);
        move || end(&core, &root, &skip, &begun, &mark, &author, task, copy)
    };
    let left = match crate::until_stopped(args.quit.notified(), &mut None, read).await {
        Some(_) | None if crate::signalled() => {
            if let Some(cleanup) = start_cleanup.take() {
                cleanup.clean().await;
            }
            return stopped(code);
        }
        None => {
            if let Some(cleanup) = start_cleanup.take() {
                cleanup.clean().await;
            }
            return stopped(code);
        }
        Some(Err(why)) => {
            if let Some(cleanup) = start_cleanup.take() {
                cleanup.clean().await;
            }
            eprintln!("openmax: check skipped: {why}");
            return code;
        }
        Some(Ok(left)) => left,
    };
    let mut record = json!({ "author_session": author, "paths": left.paths, "left_running": left.running });
    if let Some(commits) = &left.commits {
        record["commits"] = json!(commits);
    }
    if !left.outside_files.is_empty() {
        record["outside_files"] = json!(left.outside_files);
    }
    if args.check_options.effort.is_none() {
        if let Some(stats) = left.clean_verified_skip_stats() {
            record["skipped"] = json!("clean_verified");
            record["author_requests"] = json!(stats.requests);
            eprintln!("openmax: check: skipping clean verified run ({} reqs)", stats.requests);
            author_cleanup.clean().await;
            if let Some(cleanup) = start_cleanup.take() {
                cleanup.clean().await;
            }
            save(&kept, &record);
            return code;
        }
    }
    let _ = ensure_private_dir(&dir);
    let _ = install_record_objection(&dir);
    eprintln!("openmax: check: a new session checks the work; its files are in {}, the harness's record in {}", dir.display(), kept.display());

    // The checker: one bounded independent turn seeing the request, paths, commits, outside-project files, diff and final message.
    let shown = dir.display().to_string();
    let fast_path = left.author_stats.is_some_and(|s| s.is_clean_short());
    let check_requests = if fast_path { CHECK_REQUESTS_FAST } else { CHECK_REQUESTS };
    let text = format_checker_prompt(&shown, check_requests, &left);
    let checker_effort_override = resolve_checker_effort(&core, args.check_options.effort, fast_path);
    record["checker_requests"] = json!(check_requests);
    let held = checkers.hold();
    let mut checker = None;
    let mut before_repair: Option<LoadedObjections> = None;
    let effective_checker_effort = {
        let settings_guard = CheckerSettingsGuard::enter(&core, check_requests, checker_effort_override, fast_path);
        let checker_code = run_session(&core, &mut rx, &turn(&args, text, None, true), Some(&mut checker)).await;
        // If the checker exhausted its request budget before writing any objections,
        // grant one short warm-cache flush turn so confirmed findings are not lost.
        if let Some(sid) = checker.clone().filter(|_| checker_code == 4 && !crate::signalled()) {
            while core.is_running(&sid) && !crate::signalled() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if !crate::signalled() {
                let check_dir = dir.clone();
                let empty = crate::until_stopped(args.quit.notified(), &mut None, move || {
                    load_objections(&check_dir).is_empty()
                })
                .await
                .unwrap_or(false);
                if empty && !crate::signalled() {
                    let _ = install_record_objection(&dir);
                    let flush = format!(
                        "Your verification budget ran out before any objections were written. Do not run new exploratory checks; record every failure you already confirmed using `{shown}/record-objection --quote ... --command ... --expected ... --observed ... [--kind fails|missing|reading]` (or append valid JSONL to {shown}/objections.jsonl) via bash, then reply with one line stating how many objections you wrote."
                    );
                    settings_guard.set_requests(2);
                    run_session(&core, &mut rx, &turn(&args, flush, Some(sid), true), None).await;
                }
            }
        }
        // If `{dir}/objections.jsonl` contains any malformed JSONL line(s), run
        // at most one warm-cache repair turn so confirmed findings are not lost.
        if let Some(sid) = checker.clone().filter(|_| !crate::signalled()) {
            while core.is_running(&sid) && !crate::signalled() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if !crate::signalled() {
                let check_dir = dir.clone();
                if let Some(initial) = crate::until_stopped(args.quit.notified(), &mut None, move || {
                    load_objections(&check_dir)
                })
                .await
                .filter(|_| !crate::signalled())
                {
                    if !initial.malformed.is_empty() {
                        eprintln!(
                            "openmax: check: {} malformed line{} in objections.jsonl; running 1 warm-cache repair turn",
                            initial.malformed.len(),
                            if initial.malformed.len() == 1 { "" } else { "s" }
                        );
                        let _ = install_record_objection(&dir);
                        let repair = format_jsonl_repair_prompt(&shown, &initial.malformed);
                        settings_guard.set_requests(1);
                        run_session(&core, &mut rx, &turn(&args, repair, Some(sid), true), None).await;
                        before_repair = Some(initial);
                    }
                }
            }
        }
        settings_guard.effective_effort
    };
    Mark::release(held);
    if let Some(effort) = effective_checker_effort {
        record["checker_effort"] = json!(effort.as_str());
    }
    // If cancellation left the checker turn settling an in-flight write tool on
    // a blocking thread, wait for it to finish before restoring the snapshot.
    if let Some(session) = &checker {
        if core.is_running(session) {
            core.cancel(session);
            let mark = checkers.clone();
            let _ = tokio::task::spawn_blocking(move || mark.stop()).await;
            while core.is_running(session) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
    let checker_removed = guard(&checkers, &project, &left.snap, &skip, &mut record, "checker", &mut author_cleanup).await;
    record["checker_session"] = json!(checker);
    if let Some(session) = &checker {
        let named = urls(&core, session);
        for url in &named {
            eprintln!("openmax: check: the checker named {url}");
        }
        record["urls"] = json!(named);
    }
    if crate::signalled() {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        save(&kept, &record);
        return stopped(code);
    }

    let check_dir = dir.clone();
    let Some(loaded) = crate::until_stopped(args.quit.notified(), &mut None, move || load_objections(&check_dir)).await
        .filter(|_| !crate::signalled())
    else {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        save(&kept, &record);
        return stopped(code);
    };
    let objections = match before_repair {
        Some(before) => {
            record["jsonl_repair"] = json!({
                "malformed_before": before.malformed.len(),
                "malformed_after": loaded.malformed.len(),
            });
            merge_repaired_objections(&before, loaded)
        }
        None => loaded.entries,
    };
    let (failures, readings) = filter(&core, &project, &author, &checkers, &left.snap, &skip, &left.task, &objections, &checker_removed, &kept, &args.quit, &mut author_cleanup, &mut record).await;
    author_cleanup.clean().await;
    let ended: Vec<&(i32, String)> = left
        .running
        .iter()
        .filter(|(pid, cmd)| !is_transient_process_cmd(cmd) && !alive(*pid))
        .collect();
    record["ended_while_checked"] = json!(ended);
    if crate::signalled() {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        save(&kept, &record);
        return stopped(code);
    }
    if failures.is_empty() && ended.is_empty() {
        if let Some(cleanup) = start_cleanup.take() {
            cleanup.clean().await;
        }
        eprintln!("openmax: check: the work stands as the author left it");
        let core = core.clone();
        let _ = crate::until_stopped(args.quit.notified(), &mut None, move || open_max_core::sessions::touch(&core, &author)).await;
        save(&kept, &record);
        return code;
    }

    // The hand-back: in the author's own session, with at most one deterministic
    // re-verify follow-up if any previously reported command still fails, and
    // monotonic clean-slate recovery if that still fails.
    let message = handback(&failures, &readings, &ended);
    eprintln!("openmax: check: handing {} objection{} back to the author", failures.len(), if failures.len() == 1 { "" } else { "s" });
    record["handed_back"] = json!(message);
    let hb_output_spent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let held = authors.hold();
    let mut final_code = {
        let _iterations_guard = HandbackIterationsGuard::enter_with_budget(
            &core,
            HANDBACK_MAX_REQUESTS,
            HANDBACK_MAX_TOKENS,
            HANDBACK_MAX_OUTPUT_TOKENS as usize,
            hb_output_spent.clone(),
        );
        run_session(&core, &mut rx, &turn(&args, message, Some(author.clone()), false), None).await
    };
    Mark::release(held);
    let hb1_output_tokens = hb_output_spent.load(std::sync::atomic::Ordering::Relaxed) as u64;
    if hb1_output_tokens > 0 {
        record["handback_output_tokens"] = json!(hb1_output_tokens);
    }
    if hb1_output_tokens >= HANDBACK_MAX_OUTPUT_TOKENS {
        record["handback_output_capped"] = json!(true);
    }
    if !crate::signalled() && !failures.is_empty() {
        let (passed_hb1, still_failing) = last_look(
            &core,
            &project,
            &author,
            &skip,
            &checkers,
            &kept,
            &failures,
            &args.quit,
            &mut record,
            "final",
            "last re-run",
            "last_re_run",
            "second",
        )
        .await;
        if !crate::signalled() {
            final_code = verified_handback_exit_code(final_code, passed_hb1, failures.len(), still_failing.len());
        }
        if !crate::signalled() && !still_failing.is_empty() {
            if hb1_output_tokens >= HANDBACK_MAX_OUTPUT_TOKENS {
                record["handback_output_capped"] = json!(true);
                eprintln!(
                    "openmax: check: skipping second hand-back (hand-back output cap reached: {hb1_output_tokens} >= {HANDBACK_MAX_OUTPUT_TOKENS} tokens)"
                );
            } else if allows_second_handback(final_code) {
                while core.is_running(&author) && !crate::signalled() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if !crate::signalled() {
                    let reverify = reverify_handback(&still_failing);
                    eprintln!(
                        "openmax: check: handing {} still-failing objection{} back to the author",
                        still_failing.len(),
                        if still_failing.len() == 1 { "" } else { "s" }
                    );
                    record["second_handed_back"] = json!(reverify);
                    let hb2_max_tokens = handback_remaining_max_tokens(hb1_output_tokens);
                    let held = authors.hold();
                    final_code = {
                        let _iterations_guard = HandbackIterationsGuard::enter_with_budget(
                            &core,
                            REVERIFY_MAX_REQUESTS,
                            hb2_max_tokens,
                            HANDBACK_MAX_OUTPUT_TOKENS as usize,
                            hb_output_spent.clone(),
                        );
                        run_session(&core, &mut rx, &turn(&args, reverify, Some(author.clone()), false), None).await
                    };
                    Mark::release(held);
                    let hb_total_output_tokens =
                        hb_output_spent.load(std::sync::atomic::Ordering::Relaxed) as u64;
                    if hb_total_output_tokens > 0 {
                        record["handback_output_tokens"] = json!(hb_total_output_tokens);
                    }
                    if hb_total_output_tokens >= HANDBACK_MAX_OUTPUT_TOKENS {
                        record["handback_output_capped"] = json!(true);
                    }
                    if !crate::signalled() {
                        let (passed_hb2, still_failing_2) = last_look(
                            &core,
                            &project,
                            &author,
                            &skip,
                            &checkers,
                            &kept,
                            &still_failing,
                            &args.quit,
                            &mut record,
                            "final-2",
                            "final re-run",
                            "final_re_run",
                            "final",
                        )
                        .await;
                        if !crate::signalled() {
                            final_code = verified_handback_exit_code(
                                final_code,
                                passed_hb2,
                                still_failing.len(),
                                still_failing_2.len(),
                            );
                        }
                        // Monotonic clean-slate recovery: ONLY when deterministic
                        // failing commands remain after hand-back #2 and we have a
                        // valid clean initial snapshot.
                        if !crate::signalled()
                            && !still_failing_2.is_empty()
                            && matches!(final_code, 0 | 4)
                        {
                            if let Some((initial_snap, start_outside)) = start_recovery.take() {
                                while core.is_running(&author) && !crate::signalled() {
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                }
                                if !crate::signalled() {
                                    // Re-score ALL original K commands on Attempt 1's actual
                                    // post-hand-back-#2 workspace when hand-back #2 only checked a
                                    // subset, so stale passes from hand-back #1 never inflate passed_1.
                                    let (passed_1, attempt1_failing) = if still_failing.len() == failures.len() {
                                        (passed_hb2, still_failing_2)
                                    } else {
                                        last_look(
                                            &core,
                                            &project,
                                            &author,
                                            &skip,
                                            &checkers,
                                            &kept,
                                            &failures,
                                            &args.quit,
                                            &mut record,
                                            "attempt1-full",
                                            "attempt1 full re-run",
                                            "attempt1_full_re_run",
                                            "attempt1",
                                        )
                                        .await
                                    };
                                    if !crate::signalled() && !attempt1_failing.is_empty() {
                                        final_code = run_clean_slate_recovery(
                                            &core,
                                            &mut rx,
                                            &args,
                                            &project,
                                            &skip,
                                            &kept,
                                            &id,
                                            &author,
                                            &left.task,
                                            &failures,
                                            &attempt1_failing,
                                            passed_1,
                                            final_code,
                                            initial_snap,
                                            start_outside,
                                            &mut start_cleanup,
                                            &authors,
                                            &checkers,
                                            &mut record,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(cleanup) = start_cleanup.take() {
        cleanup.clean().await;
    }
    save(&kept, &record);
    if crate::stopped_by_a_signal() { crate::quit_status() } else { final_code }
}

#[cold]
#[inline(never)]
fn format_recovery_prompt(task: &str, still_failing: &[Failure]) -> String {
    let mut message = task.trim_end().to_string();
    message.push_str(
        "\n\n[prior attempt failed verification]\n\
         A prior attempt at this task still failed the independent verification check(s) below after repair attempts, \
         and the workspace has been reset to its clean initial state. \
         Take a cleaner, simpler, genuinely different approach from scratch, and run every check below to prove exit 0 before stopping.",
    );
    push_failures(&mut message, still_failing);
    message
}

#[cold]
#[inline(never)]
async fn restore_attempt1_state(
    recovery_mark: Option<&Mark>,
    project: &Path,
    attempt1_snap: &Arc<Snapshot>,
    attempt1_outside: &Arc<OutsideSnapshot>,
    skip: &[PathBuf],
) -> Vec<String> {
    let (mark, root, snap, outside, skip) = (
        recovery_mark.cloned(),
        project.to_path_buf(),
        attempt1_snap.clone(),
        attempt1_outside.clone(),
        skip.to_vec(),
    );
    tokio::task::spawn_blocking(move || {
        if let Some(mark) = mark {
            let _ = mark.stop();
        }
        let mut failed = restore_with_removed(&root, &snap, &skip).2;
        failed.extend(outside.restore());
        failed
    })
    .await
    .unwrap_or_else(|_| vec![".".into()])
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
async fn run_clean_slate_recovery(
    core: &Arc<Core>,
    rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: &HeadlessArgs,
    project: &Path,
    skip: &[PathBuf],
    kept: &Path,
    id: &str,
    author: &str,
    task: &str,
    failures: &[Failure],
    still_failing_2: &[Failure],
    passed_1: usize,
    attempt1_code: i32,
    initial_snap: Arc<Snapshot>,
    start_outside: Result<OutsideSnapshot, String>,
    start_cleanup: &mut Option<SnapshotCleanup>,
    authors: &Mark,
    checkers: &Mark,
    record: &mut Value,
) -> i32 {
    let k = failures.len();
    let start_outside = match start_outside {
        Ok(outside) => Arc::new(outside),
        Err(why) => {
            eprintln!("openmax: check: clean-slate recovery skipped: {why}");
            record["recovery"] = json!({ "skipped": why, "kept": "attempt1" });
            return attempt1_code;
        }
    };
    let spool_path = kept.join("recovery-stdout.spool");
    let mut recovery_spool = match OutputSpool::create(spool_path)
        .or_else(|_| OutputSpool::create(std::env::temp_dir().join(format!("openmax-recovery-{id}.spool"))))
    {
        Ok(spool) => spool,
        Err(e) => {
            let why = format!("could not create recovery output spool: {e}");
            eprintln!("openmax: check: clean-slate recovery skipped: {why}");
            record["recovery"] = json!({ "skipped": why, "kept": "attempt1" });
            return attempt1_code;
        }
    };

    let attempt1_dir = kept.join("attempt1-end");
    let mut attempt1_cleanup = SnapshotCleanup::new(attempt1_dir.clone());
    let extra_outside: Vec<PathBuf> = start_outside.entries.keys().cloned().collect();
    let take_attempt1 = {
        let (core, root, skip, author, task, failures, copy) = (
            core.clone(),
            project.to_path_buf(),
            skip.to_vec(),
            author.to_string(),
            task.to_string(),
            failures.to_vec(),
            attempt1_dir.clone(),
        );
        move || -> Result<(Snapshot, OutsideSnapshot), String> {
            let tree = scan(&root, &skip, MAX_FILES)
                .ok_or_else(|| "the project tree could not be listed".to_string())?;
            let snap = snapshot(&root, tree, copy.join("tree"))?;
            let outside_paths = collect_recovery_outside_paths(
                &core,
                &root,
                &skip,
                &author,
                &task,
                &failures,
                &extra_outside,
            );
            let outside = snapshot_outside_paths(&outside_paths, &copy.join("outside"))?;
            Ok((snap, outside))
        }
    };
    let (attempt1_snap, attempt1_outside) =
        match crate::until_stopped(args.quit.notified(), &mut None, take_attempt1).await {
            Some(Ok((snap, outside))) if !crate::signalled() => (Arc::new(snap), Arc::new(outside)),
            Some(Err(why)) => {
                eprintln!("openmax: check: clean-slate recovery skipped: {why}");
                record["recovery"] = json!({ "skipped": why, "kept": "attempt1" });
                attempt1_cleanup.clean().await;
                return attempt1_code;
            }
            _ => {
                attempt1_cleanup.clean().await;
                return attempt1_code;
            }
        };

    // Stop any surviving detached processes started by Attempt 1 before resetting
    // the workspace so they cannot rewrite files or answer Attempt 2's checks.
    let stopped_attempt1 = {
        let mark = authors.clone();
        tokio::task::spawn_blocking(move || mark.stop()).await.unwrap_or_default()
    };
    if !stopped_attempt1.is_empty() {
        eprintln!(
            "openmax: check: stopped {} process{} from attempt 1 before clean-slate recovery",
            stopped_attempt1.len(),
            if stopped_attempt1.len() == 1 { "" } else { "es" }
        );
    }

    // Reset the workspace and modified task outside-project files back to their
    // clean initial state for Attempt 2.
    let reset_failed = {
        let (root, snap, outside, skip) = (
            project.to_path_buf(),
            initial_snap.clone(),
            start_outside.clone(),
            skip.to_vec(),
        );
        tokio::task::spawn_blocking(move || {
            let mut failed = restore_with_removed(&root, &snap, &skip).2;
            failed.extend(outside.restore());
            failed
        })
        .await
        .unwrap_or_else(|_| vec![".".into()])
    };
    if let Some(cleanup) = start_cleanup.take() {
        cleanup.clean().await;
    }
    if !reset_failed.is_empty() {
        eprintln!(
            "openmax: check: clean-slate recovery skipped: could not reset initial workspace ({})",
            cut(&reset_failed.join(", "), 200).trim_end()
        );
        let restore_failed = restore_attempt1_state(
            None,
            project,
            &attempt1_snap,
            &attempt1_outside,
            skip,
        )
        .await;
        if !restore_failed.is_empty() {
            attempt1_cleanup.keep();
            eprintln!(
                "openmax: check: clean-slate recovery fallback restore of attempt 1 failed ({}); backup kept in {}",
                cut(&restore_failed.join(", "), 200).trim_end(),
                attempt1_dir.display()
            );
            record["recovery"] = json!({
                "skipped": "initial_reset_failed",
                "reset_failed": reset_failed,
                "restore_failed": restore_failed,
                "stopped_attempt1": stopped_attempt1,
                "kept": "mixed",
            });
            attempt1_cleanup.clean().await;
            return 1;
        }
        record["recovery"] = json!({
            "skipped": "initial_reset_failed",
            "reset_failed": reset_failed,
            "stopped_attempt1": stopped_attempt1,
            "kept": "attempt1",
        });
        attempt1_cleanup.clean().await;
        return attempt1_code;
    }

    eprintln!("openmax: check: clean-slate recovery starting attempt 2 ({passed_1}/{k} passed in attempt 1)");
    let recovery_prompt = format_recovery_prompt(task, still_failing_2);
    let recovery_mark = Mark::new(kept, format!("{id}-recovery"));
    let held = recovery_mark.hold();
    let mut recovery_sid = None;
    let recovery_code = run_session_captured(
        core,
        rx,
        &turn(args, recovery_prompt, None, false),
        Some(&mut recovery_sid),
        &mut recovery_spool,
    )
    .await;
    Mark::release(held);

    if let Some(sid) = &recovery_sid {
        if core.is_running(sid) {
            if crate::signalled() {
                core.cancel(sid);
                let mark = recovery_mark.clone();
                let _ = tokio::task::spawn_blocking(move || mark.stop()).await;
            }
            while core.is_running(sid) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    if crate::signalled() {
        let failed = restore_attempt1_state(
            Some(&recovery_mark),
            project,
            &attempt1_snap,
            &attempt1_outside,
            skip,
        )
        .await;
        if !failed.is_empty() {
            attempt1_cleanup.keep();
            eprintln!(
                "openmax: check: clean-slate recovery interrupted and restoring attempt 1 failed ({}); backup kept in {}",
                cut(&failed.join(", "), 200).trim_end(),
                attempt1_dir.display()
            );
            record["recovery"] = json!({
                "session": recovery_sid,
                "passed_before": passed_1,
                "total": k,
                "restore_failed": failed,
                "stopped_attempt1": stopped_attempt1,
                "kept": "mixed",
            });
            attempt1_cleanup.clean().await;
            return 1;
        }
        attempt1_cleanup.clean().await;
        return attempt1_code;
    }

    // If the recovery session could not be opened, immediately restore Attempt 1
    // instead of scoring the empty reset tree against Attempt 1.
    let Some(eval_session) = recovery_sid.as_deref() else {
        let failed = restore_attempt1_state(
            Some(&recovery_mark),
            project,
            &attempt1_snap,
            &attempt1_outside,
            skip,
        )
        .await;
        if !failed.is_empty() {
            attempt1_cleanup.keep();
            eprintln!(
                "openmax: check: clean-slate recovery could not open a session (exit {recovery_code}), and restoring attempt 1 failed ({}); backup kept in {}",
                cut(&failed.join(", "), 200).trim_end(),
                attempt1_dir.display()
            );
            record["recovery"] = json!({
                "session": Value::Null,
                "launch_failed": true,
                "launch_exit": recovery_code,
                "passed_before": passed_1,
                "total": k,
                "restore_failed": failed,
                "stopped_attempt1": stopped_attempt1,
                "kept": "mixed",
            });
            attempt1_cleanup.clean().await;
            return 1;
        }
        let touch_core = core.clone();
        let touch_author = author.to_string();
        let _ = crate::until_stopped(args.quit.notified(), &mut None, move || {
            open_max_core::sessions::touch(&touch_core, &touch_author)
        })
        .await;
        eprintln!(
            "openmax: check: clean-slate recovery could not open a session (exit {recovery_code}); restored attempt 1"
        );
        record["recovery"] = json!({
            "session": Value::Null,
            "launch_failed": true,
            "launch_exit": recovery_code,
            "passed_before": passed_1,
            "total": k,
            "stopped_attempt1": stopped_attempt1,
            "kept": "attempt1",
        });
        attempt1_cleanup.clean().await;
        return attempt1_code;
    };

    let (passed_2, _) = last_look(
        core,
        project,
        eval_session,
        skip,
        checkers,
        kept,
        failures,
        &args.quit,
        record,
        "recovery",
        "recovery re-run",
        "recovery_re_run",
        "recovery",
    )
    .await;

    if crate::signalled() {
        let failed = restore_attempt1_state(
            Some(&recovery_mark),
            project,
            &attempt1_snap,
            &attempt1_outside,
            skip,
        )
        .await;
        if !failed.is_empty() {
            attempt1_cleanup.keep();
            eprintln!(
                "openmax: check: clean-slate recovery interrupted and restoring attempt 1 failed ({}); backup kept in {}",
                cut(&failed.join(", "), 200).trim_end(),
                attempt1_dir.display()
            );
            record["recovery"] = json!({
                "session": recovery_sid,
                "passed_before": passed_1,
                "passed_after": passed_2,
                "total": k,
                "restore_failed": failed,
                "stopped_attempt1": stopped_attempt1,
                "kept": "mixed",
            });
            attempt1_cleanup.clean().await;
            return 1;
        }
        attempt1_cleanup.clean().await;
        return attempt1_code;
    }

    let out_code = if passed_2 > passed_1 {
        match recovery_spool.write_to_stdout() {
            Ok(true) => {
                eprintln!(
                    "openmax: check: clean-slate recovery improved verification ({passed_1}/{k} -> {passed_2}/{k}); keeping attempt 2"
                );
                record["recovery"] = json!({
                    "session": recovery_sid,
                    "passed_before": passed_1,
                    "passed_after": passed_2,
                    "total": k,
                    "stopped_attempt1": stopped_attempt1,
                    "kept": "attempt2",
                });
                recovery_code
            }
            Ok(false) => {
                record["recovery"] = json!({
                    "session": recovery_sid,
                    "passed_before": passed_1,
                    "passed_after": passed_2,
                    "total": k,
                    "stopped_attempt1": stopped_attempt1,
                    "kept": "attempt2",
                });
                141
            }
            Err(why) => {
                eprintln!(
                    "openmax: check: clean-slate recovery improved verification ({passed_1}/{k} -> {passed_2}/{k}), but replaying attempt 2 output failed: {why}"
                );
                record["recovery"] = json!({
                    "session": recovery_sid,
                    "passed_before": passed_1,
                    "passed_after": passed_2,
                    "total": k,
                    "stopped_attempt1": stopped_attempt1,
                    "output_error": why.to_string(),
                    "kept": "attempt2",
                });
                1
            }
        }
    } else {
        let failed = restore_attempt1_state(
            Some(&recovery_mark),
            project,
            &attempt1_snap,
            &attempt1_outside,
            skip,
        )
        .await;
        if !failed.is_empty() {
            attempt1_cleanup.keep();
            eprintln!(
                "openmax: check: clean-slate recovery did not beat attempt 1 ({passed_2}/{k} <= {passed_1}/{k}), and restoring attempt 1 failed ({}); backup kept in {}",
                cut(&failed.join(", "), 200).trim_end(),
                attempt1_dir.display()
            );
            record["recovery"] = json!({
                "session": recovery_sid,
                "passed_before": passed_1,
                "passed_after": passed_2,
                "total": k,
                "restore_failed": failed,
                "stopped_attempt1": stopped_attempt1,
                "kept": "mixed",
            });
            1
        } else {
            let touch_core = core.clone();
            let touch_author = author.to_string();
            let _ = crate::until_stopped(args.quit.notified(), &mut None, move || {
                open_max_core::sessions::touch(&touch_core, &touch_author)
            })
            .await;
            eprintln!(
                "openmax: check: clean-slate recovery did not beat attempt 1 ({passed_2}/{k} <= {passed_1}/{k}); restored attempt 1"
            );
            record["recovery"] = json!({
                "session": recovery_sid,
                "passed_before": passed_1,
                "passed_after": passed_2,
                "total": k,
                "stopped_attempt1": stopped_attempt1,
                "kept": "attempt1",
            });
            attempt1_code
        }
    };
    attempt1_cleanup.clean().await;
    out_code
}

/// Maximum number of `.recorded/<seq>` objection directories loaded per check.
const MAX_RECORDED_OBJECTIONS: usize = 256;

/// Pure-POSIX `/bin/sh` helper written to `{dir}/record-objection` (mode 0700)
/// before launching the checker session so minimal containers lacking python/jq
/// never need hand-escaped JSONL.
const RECORD_OBJECTION_SH: &str = r#"#!/bin/sh
set -eu
umask 077
case "$0" in
  */*) base=${0%/*}; base=${base:-/} ;;
  *) base=. ;;
esac

quote=""
command=""
command_file=""
expected=""
observed=""
kind="fails"
has_quote=0
has_command=0
used_flags=0

if [ $# -gt 0 ]; then
  case "$1" in
    --quote|--quote=*|--command|--command=*|--command-file|--command-file=*|--expected|--expected=*|--observed|--observed=*|--kind|--kind=*)
      used_flags=1
      ;;
  esac
fi

if [ "$used_flags" -eq 1 ]; then
  while [ $# -gt 0 ]; do
    case "$1" in
      --quote)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --quote\n' >&2; exit 2; }
        quote=$2; has_quote=1; shift 2 ;;
      --quote=*)
        quote=${1#*=}; has_quote=1; shift ;;
      --command)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --command\n' >&2; exit 2; }
        command=$2; command_file=""; has_command=1; shift 2 ;;
      --command=*)
        command=${1#*=}; command_file=""; has_command=1; shift ;;
      --command-file)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --command-file\n' >&2; exit 2; }
        command_file=$2; command=""; has_command=1; shift 2 ;;
      --command-file=*)
        command_file=${1#*=}; command=""; has_command=1; shift ;;
      --expected)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --expected\n' >&2; exit 2; }
        expected=$2; shift 2 ;;
      --expected=*)
        expected=${1#*=}; shift ;;
      --observed)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --observed\n' >&2; exit 2; }
        observed=$2; shift 2 ;;
      --observed=*)
        observed=${1#*=}; shift ;;
      --kind)
        [ $# -ge 2 ] || { printf 'record-objection: missing value for --kind\n' >&2; exit 2; }
        kind=$2; shift 2 ;;
      --kind=*)
        kind=${1#*=}; shift ;;
      *)
        printf 'record-objection: unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
  done
else
  if [ $# -gt 0 ] && [ "$1" = "--" ]; then
    shift
  fi
  if [ $# -lt 4 ] || [ $# -gt 5 ]; then
    printf 'usage: record-objection --quote Q (--command C | --command-file F) --expected E --observed O [--kind fails|missing|reading]\n' >&2
    printf '   or: record-objection <quote> <command> <expected> <observed> [kind]\n' >&2
    exit 2
  fi
  quote=$1
  command=$2
  expected=$3
  observed=$4
  has_quote=1
  has_command=1
  if [ $# -eq 5 ]; then
    kind=$5
  fi
fi

if [ -z "$kind" ]; then
  kind="fails"
fi

if [ "$has_quote" -eq 0 ]; then
  printf 'record-objection: missing --quote\n' >&2
  exit 2
fi

case "$kind" in
  [Rr][Ee][Aa][Dd][Ii][Nn][Gg]) ;;
  *)
    if [ "$has_command" -eq 0 ]; then
      printf 'record-objection: missing --command or --command-file\n' >&2
      exit 2
    fi
    ;;
esac

if [ -n "$command_file" ] && [ "$command_file" != "-" ]; then
  if [ ! -r "$command_file" ] || [ -d "$command_file" ]; then
    printf 'record-objection: cannot read command file: %s\n' "$command_file" >&2
    exit 2
  fi
fi

rec="$base/.recorded"
mkdir -p -- "$rec"
seq=1
while ! mkdir -- "$rec/$seq" 2>/dev/null; do
  seq=$((seq + 1))
  if [ "$seq" -gt 10000 ]; then
    printf 'record-objection: failed to allocate sequence directory\n' >&2
    exit 1
  fi
done
d="$rec/$seq"
printf '%s' "$quote" > "$d/quote"
if [ "$command_file" = "-" ]; then
  cat > "$d/command"
elif [ -n "$command_file" ]; then
  cat -- "$command_file" > "$d/command"
else
  printf '%s' "$command" > "$d/command"
fi
printf '%s' "$expected" > "$d/expected"
printf '%s' "$observed" > "$d/observed"
printf '%s' "$kind" > "$d/kind"
printf 'recorded objection %s\n' "$seq"
"#;

/// Install the pure-POSIX `{dir}/record-objection` helper with mode `0700`
/// using `fchmod` (`File::set_permissions`) so no new libSystem import is added.
#[cold]
#[inline(never)]
fn install_record_objection(dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join("record-objection");
    if std::fs::symlink_metadata(&path).is_ok() {
        let _ = remove(&path);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o700);
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    }
    let mut dst = opts.open(&path)?;
    dst.write_all(RECORD_OBJECTION_SH.as_bytes())?;
    #[cfg(unix)]
    let _ = dst.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    Ok(path)
}

/// Read `path` only if it is a regular file (never a symlink or FIFO), bounded
/// to `*remaining` bytes and debiting bytes read from `*remaining`.
#[cold]
#[inline(never)]
fn read_regular_file_bounded(path: &Path, remaining: &mut u64) -> Option<String> {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut buf = Vec::new();
    let _ = file.take(*remaining).read_to_end(&mut buf);
    *remaining = remaining.saturating_sub(buf.len() as u64);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Default)]
struct LoadedObjections {
    entries: Vec<Value>,
    malformed: Vec<(usize, String)>,
}

impl LoadedObjections {
    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.malformed.is_empty()
    }
}

#[cold]
fn objection_dedup_key(v: &Value) -> Option<(String, String, String, String, String)> {
    v.is_object().then(|| {
        let raw_kind = field(v, "kind");
        let k = raw_kind.trim().to_ascii_lowercase();
        let kind = if k.is_empty() { "fails".to_string() } else { k };
        (
            field(v, "quote"),
            field(v, "command"),
            field(v, "expected"),
            field(v, "observed"),
            kind,
        )
    })
}

/// Load objections from BOTH `{dir}/objections.jsonl` and `{dir}/.recorded/<seq>/`
/// (sorted numerically by `<seq>`), tracking any non-empty malformed JSONL lines.
#[cold]
#[inline(never)]
fn load_objections(dir: &Path) -> LoadedObjections {
    let mut out = LoadedObjections::default();
    let mut seen_keys = HashSet::new();

    let mut jsonl_rem = OBJECTIONS_BYTES;
    if let Some(raw) = read_regular_file_bounded(&dir.join("objections.jsonl"), &mut jsonl_rem) {
        for (idx, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(val) => {
                    if let Some(key) = objection_dedup_key(&val) {
                        seen_keys.insert(key);
                    }
                    out.entries.push(val);
                }
                Err(err) => {
                    out.malformed.push((idx + 1, err.to_string()));
                    out.entries.push(Value::Null);
                }
            }
        }
    }

    let recorded_dir = dir.join(".recorded");
    if std::fs::symlink_metadata(&recorded_dir).is_ok_and(|m| m.file_type().is_dir()) {
        let mut seq_dirs: Vec<(u64, String, PathBuf)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&recorded_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let Ok(seq) = name.parse::<u64>() else { continue };
                let path = entry.path();
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
                    seq_dirs.push((seq, name, path));
                }
            }
        }
        seq_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut rec_rem = OBJECTIONS_BYTES;
        for (_, _, entry_dir) in seq_dirs.into_iter().take(MAX_RECORDED_OBJECTIONS) {
            if rec_rem == 0 {
                break;
            }
            let quote = read_regular_file_bounded(&entry_dir.join("quote"), &mut rec_rem);
            let command = read_regular_file_bounded(&entry_dir.join("command"), &mut rec_rem);
            let expected = read_regular_file_bounded(&entry_dir.join("expected"), &mut rec_rem);
            let observed = read_regular_file_bounded(&entry_dir.join("observed"), &mut rec_rem);
            let kind = read_regular_file_bounded(&entry_dir.join("kind"), &mut rec_rem);
            if quote.is_none()
                && command.is_none()
                && expected.is_none()
                && observed.is_none()
                && kind.is_none()
            {
                continue;
            }
            let raw_kind = kind.unwrap_or_default();
            let trimmed_kind = raw_kind.trim();
            let kind_str = if trimmed_kind.is_empty() { "fails" } else { trimmed_kind };
            let obj = json!({
                "quote": quote.unwrap_or_default(),
                "command": command.unwrap_or_default(),
                "expected": expected.unwrap_or_default(),
                "observed": observed.unwrap_or_default(),
                "kind": kind_str,
            });
            if let Some(key) = objection_dedup_key(&obj) {
                if seen_keys.insert(key) {
                    out.entries.push(obj);
                }
            }
        }
    }

    out
}

#[cold]
fn format_jsonl_repair_prompt(shown: &str, malformed: &[(usize, String)]) -> String {
    let mut details = String::new();
    for (line, err) in malformed.iter().take(5) {
        details.push_str(&format!("- line {line}: {}\n", truncate_head_chars(err, 200)));
    }
    if malformed.len() > 5 {
        details.push_str(&format!("- and {} more malformed line(s)\n", malformed.len() - 5));
    }
    format!(
        "Malformed JSONL detected in {shown}/objections.jsonl:\n{details}\
         Do not re-run exploratory checks. Re-record ONLY the failed objection(s) cleanly via bash using `{shown}/record-objection --quote <quote> --command <cmd> --expected <exp> --observed <obs> [--kind fails|missing|reading]` (or `--command-file <script>`, zero JSON escaping needed) or rewrite {shown}/objections.jsonl with valid JSONL, preserving any valid objections already recorded."
    )
}

/// Merge objections captured before and after a 1-shot JSONL repair turn so
/// previously valid entries are never lost, exact duplicates are collapsed, and
/// only still-unrepaired malformed lines emit `Value::Null` drop entries.
#[cold]
fn merge_repaired_objections(before: &LoadedObjections, after: LoadedObjections) -> Vec<Value> {
    let mut merged = Vec::new();
    let mut before_keys = HashSet::new();
    let mut seen = HashSet::new();
    for entry in &before.entries {
        if let Some(key) = objection_dedup_key(entry) {
            before_keys.insert(key.clone());
            if seen.insert(key) {
                merged.push(entry.clone());
            }
        }
    }
    let mut recovered_new = 0usize;
    for entry in after.entries {
        if let Some(key) = objection_dedup_key(&entry) {
            let is_new = !before_keys.contains(&key);
            if seen.insert(key) {
                if is_new {
                    recovered_new += 1;
                }
                merged.push(entry);
            }
        } else if !entry.is_null() {
            merged.push(entry);
        }
    }
    let unrepaired = after.malformed.len().saturating_sub(recovered_new);
    for _ in 0..unrepaired {
        merged.push(Value::Null);
    }
    merged
}

#[cfg(test)]
#[cold]
fn read_objections(path: &Path) -> String {
    let mut rem = OBJECTIONS_BYTES;
    read_regular_file_bounded(path, &mut rem).unwrap_or_default()
}

#[derive(Clone, Copy)]
enum FailOutcome {
    Exited(i32),
    Signalled,
    TimedOut,
}

impl FailOutcome {
    fn from_status(status: Option<i32>) -> Self {
        status.map_or(Self::Signalled, Self::Exited)
    }
}

/// An objection that the harness reproduced: the objection, how its command
/// failed, and what it printed.
type Failure = (Value, FailOutcome, String);

/// Keep the objections in `objections` whose quote is the request's and whose
/// command fails again in the harness's hands, at most `KEPT`, and the
/// readings aside; stops processes and restores the tree after every command so
/// checks never pollute later checks. Each verdict goes to the record.
#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
async fn filter(core: &Core, project: &Path, author: &str, mark: &Mark, snap: &Arc<Snapshot>, skip: &[PathBuf], task: &str, objections: &[Value], checker_removed: &[String], kept: &Path, quit: &Arc<Notify>, cleanup: &mut SnapshotCleanup, record: &mut Value) -> (Vec<Failure>, Vec<Value>) {
    let (mut failures, mut readings, mut verdicts, mut reruns, mut guarded) = (Vec::new(), Vec::new(), Vec::new(), 0, false);
    let (mut all_stopped, mut all_fixed, mut all_failed) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for objection in objections {
        let (quote, command, kind) = (
            field(objection, "quote"),
            field(objection, "command"),
            field(objection, "kind").trim().to_ascii_lowercase(),
        );
        let verdict = match kind.as_str() {
            _ if !objection.is_object() => "dropped: not a JSON object".to_string(),
            "reading" if !quoted_strict(task, &quote) => "dropped: its quote is not in the request".into(),
            "fails" | "missing" if !quoted(task, &quote) => "dropped: its quote is not in the request".into(),
            "reading" if readings.len() < KEPT => {
                readings.push(objection.clone());
                "aside: a reading".into()
            }
            "reading" => "dropped: past the readings kept".into(),
            "fails" | "missing" if command.trim().is_empty() || command.contains('\0') => "dropped: its command is empty".into(),
            "fails" | "missing" if command.len() > MAX_COMMAND_BYTES => "dropped: its command is too long".into(),
            "fails" | "missing" if failures.len() >= KEPT || reruns >= RERUNS => "dropped: past the commands run again".into(),
            "fails" | "missing" => {
                let ok = allowed(core, project, author, &command, mark, quit).await;
                let (ran, out_path) = if ok {
                    reruns += 1;
                    let out = kept.join(format!("rerun-{reruns}.out"));
                    let r = rerun(project, &command, mark, &out, quit).await;
                    (Some(r), Some(out))
                } else {
                    (None, None)
                };
                guarded = true;
                let (s, fx, _, fl) = guard_once(mark, project, snap, skip, "re-run").await;
                if !fl.is_empty() {
                    cleanup.keep();
                }
                all_stopped.extend(s);
                all_fixed.extend(fx);
                all_failed.extend(fl);
                let observed = field(objection, "observed");
                match ran {
                    None if crate::signalled() => break,
                    None => "dropped: a permission rule or hook refuses its command".into(),
                    Some(Ran::Stopped) => break,
                    Some(Ran::Unrun(why)) => format!("dropped: {why}"),
                    Some(Ran::TimedOut) => "dropped: its command did not finish".into(),
                    Some(ran @ Ran::Exited(..)) if is_checker_side_error(&ran, &observed, out_path.as_deref(), checker_removed) => {
                        "dropped: checker-side command error".into()
                    }
                    Some(ran @ Ran::Exited(..)) if !reproduced(&ran, &observed, out_path.as_deref(), checker_removed) => {
                        "dropped: its command passed".into()
                    }
                    Some(Ran::Exited(status, output)) => {
                        failures.push((objection.clone(), FailOutcome::from_status(status), output));
                        "kept".into()
                    }
                }
            }
            _ => "dropped: its kind is not one of the three".into(),
        };
        verdicts.push(json!({ "objection": objection, "verdict": verdict }));
    }
    if guarded {
        record["re-run"] = json!({
            "stopped": all_stopped,
            "put_back": all_fixed.into_iter().collect::<Vec<_>>(),
            "not_put_back": all_failed.into_iter().collect::<Vec<_>>(),
        });
    }
    eprintln!("openmax: check: {} of {} objection{} reproduced", failures.len(), verdicts.len(), if verdicts.len() == 1 { "" } else { "s" });
    record["objections"] = json!(verdicts);
    (failures, readings)
}

#[cold]
fn push_failures(message: &mut String, failures: &[Failure]) {
    for (n, (objection, outcome, output)) in failures.iter().enumerate() {
        let status = match outcome {
            FailOutcome::Exited(s) => format!("exited with status {s} and printed"),
            FailOutcome::TimedOut => "timed out and printed".to_string(),
            FailOutcome::Signalled => "was ended by a signal and printed".to_string(),
        };
        let quote = one_space(&field(objection, "quote"));
        let says = if quote.is_empty() { String::new() } else { format!(" The request says: \"{quote}\".") };
        let cmd = field(objection, "command");
        let cmd_block = if cmd.contains('\n') {
            format!("```sh\n{}\n```\n{status}:", cmd.trim_end())
        } else {
            format!("`{cmd}` {status}:")
        };
        message.push_str(&format!(
            "\n\n{}.{says}\n{cmd_block}\n```\n{}\n```\nThe check expected: {}",
            n + 1,
            output.trim_end(),
            one_space(&field(objection, "expected"))
        ));
    }
}

/// The message the author gets after the initial check: each reproduced
/// objection with the output the harness got, the readings as information, and
/// what the check ended that the author had left running.
#[cold]
#[inline(never)]
fn handback(failures: &[Failure], readings: &[Value], ended: &[&(i32, String)]) -> String {
    let parts: Vec<&str> = HANDBACK.split("\n%%\n").map(str::trim).collect();
    let mut message = String::new();
    if !failures.is_empty() {
        message.push_str(parts[0]);
        push_failures(&mut message, failures);
        if !readings.is_empty() {
            message.push_str(&format!("\n\n{}", parts[1]));
            for reading in readings {
                message.push_str(&format!("\n- The request says: \"{}\". The check read it as: {}", one_space(&field(reading, "quote")), one_space(&field(reading, "expected"))));
            }
        }
    }
    if !ended.is_empty() {
        message.push_str(&format!("\n\n{}", parts[2]));
        for (_, line) in ended {
            message.push_str(&format!("\n- `{line}`"));
        }
    }
    if !failures.is_empty() {
        message.push_str(&format!("\n\n{}", parts[3]));
    }
    message.trim().to_string()
}

/// Follow-up hand-back when one or more previously reported commands still fail
/// after the author's first fix turn: shows only the still-failing commands and
/// their fresh output from `last_look`.
#[cold]
#[inline(never)]
fn reverify_handback(failures: &[Failure]) -> String {
    let parts: Vec<&str> = HANDBACK.split("\n%%\n").map(str::trim).collect();
    let mut message = String::new();
    if !failures.is_empty() {
        message.push_str(parts[4]);
        push_failures(&mut message, failures);
        message.push_str(&format!("\n\n{}", parts[5]));
    }
    message.trim().to_string()
}

/// Whether a final rerun command genuinely passed (exited cleanly without
/// reproducing the objection; timeouts and stops are never passing).
fn final_passed(ran: &Ran, observed: &str, out: Option<&Path>) -> bool {
    let needle = observed.trim();
    match ran {
        Ran::Exited(Some(0), output) => needle.is_empty() || !output_has(output, out, needle),
        _ => false,
    }
}

/// Run `failures`'s commands once more after an author turn, record which now
/// pass, put the tree back as the author left it, and return every objection
/// whose command still failed (excluding commands skipped by permissions/hooks,
/// stopped by a signal, or unrun).
#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
async fn last_look(
    core: &Core,
    project: &Path,
    author: &str,
    skip: &[PathBuf],
    mark: &Mark,
    kept: &Path,
    failures: &[Failure],
    quit: &Arc<Notify>,
    record: &mut Value,
    tag: &str,
    guard_key: &str,
    result_key: &str,
    end_label: &str,
) -> (usize, Vec<Failure>) {
    let snap_dir = kept.join(format!("{end_label}-end"));
    let mut snap_cleanup = SnapshotCleanup::new(snap_dir.clone());
    let take = {
        let (root, skip, copy) = (project.to_path_buf(), skip.to_vec(), snap_dir);
        move || scan(&root, &skip, MAX_FILES).ok_or_else(|| "the tree could not be listed".to_string()).and_then(|tree| snapshot(&root, tree, copy))
    };
    let snap = match crate::until_stopped(quit.notified(), &mut None, take).await {
        Some(Ok(snap)) if !crate::signalled() => Arc::new(snap),
        Some(Err(why)) => {
            eprintln!("openmax: check: the commands were not run again: {why}");
            return (0, Vec::new());
        }
        _ => return (0, Vec::new()),
    };
    let mut passing = Vec::new();
    let mut still_failing = Vec::new();
    let (mut all_stopped, mut all_fixed, mut all_failed) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for (n, (objection, ..)) in failures.iter().enumerate() {
        let command = field(objection, "command");
        let ok = allowed(core, project, author, &command, mark, quit).await;
        let (ran, out_path) = if ok {
            let out = kept.join(format!("{tag}-{}.out", n + 1));
            let r = rerun(project, &command, mark, &out, quit).await;
            (Some(r), Some(out))
        } else {
            (None, None)
        };
        let (s, fx, _, fl) = guard_once(mark, project, &snap, skip, guard_key).await;
        if !fl.is_empty() {
            snap_cleanup.keep();
        }
        all_stopped.extend(s);
        all_fixed.extend(fx);
        all_failed.extend(fl);
        match ran {
            None if crate::signalled() => break,
            None => passing.push(json!({ "command": command, "passes": false, "skipped": "refused by permission rule or hook" })),
            Some(Ran::Stopped) => break,
            Some(Ran::Unrun(why)) => passing.push(json!({ "command": command, "passes": false, "skipped": why })),
            Some(Ran::TimedOut) => {
                passing.push(json!({ "command": command, "passes": false, "timed_out": true }));
                let captured = out_path.as_deref().map_or_else(String::new, |p| read_head_tail(p, OUTPUT_BYTES));
                let output = if captured.trim().is_empty() { "command timed out (no output)".to_string() } else { captured };
                still_failing.push((objection.clone(), FailOutcome::TimedOut, output));
            }
            Some(ran @ Ran::Exited(..)) => {
                let passes = final_passed(&ran, &field(objection, "observed"), out_path.as_deref());
                passing.push(json!({ "command": command, "passes": passes, "timed_out": false }));
                if let (false, Ran::Exited(status, output)) = (passes, ran) {
                    still_failing.push((objection.clone(), FailOutcome::from_status(status), output));
                }
            }
        }
    }
    snap_cleanup.clean().await;
    record[guard_key] = json!({
        "stopped": all_stopped,
        "put_back": all_fixed.into_iter().collect::<Vec<_>>(),
        "not_put_back": all_failed.into_iter().collect::<Vec<_>>(),
    });
    let now = passing.iter().filter(|p| p["passes"] == true).count();
    eprintln!(
        "openmax: check: after the author's {end_label} end, {now} of {} command{} pass",
        failures.len(),
        if failures.len() == 1 { "" } else { "s" }
    );
    record[result_key] = json!(passing);
    (now, still_failing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quote_is_found_whitespace_and_ellipses_aside() {
        let task = "Write the two\nnames it prints,  one per line, to the file named below.";
        assert!(quoted(task, "two names it prints"));
        assert!(quoted(task, "\u{201c}the two names\u{201d}"));
        assert!(quoted(task, "two names ... one per line"));
        assert!(!quoted(task, "one per line ... two names"), "parts in another order are not a quote");
        assert!(!quoted(task, "three names"));
        assert!(!quoted(task, "  "), "an empty quote quotes nothing");
    }

    #[test]
    fn same_length_edits_and_bounded_output_and_timeouts_are_handled() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-unit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("flag.json");
        std::fs::write(&flag, "true").unwrap();
        let before = start(&dir, &[]).unwrap();
        std::fs::write(&flag, "null").unwrap();
        let after = scan(&dir, &[], MAX_FILES).unwrap();
        let (paths, diff) = changes(&dir, &before, &after);
        assert_eq!(paths, vec!["changed: flag.json"]);
        assert!(diff.contains("-true") && diff.contains("+null"), "{diff}");

        let noisy = dir.join("noisy.out");
        let payload = format!("{}{}{}{}{}", "A".repeat(200), "M".repeat(2500), "HIDDEN_MIDDLE_ERR", "M".repeat(2500), "Z".repeat(200));
        std::fs::write(&noisy, &payload).unwrap();
        let shown = read_head_tail(&noisy, 100);
        assert!(shown.starts_with(&"A".repeat(100)) && shown.ends_with(&"Z".repeat(100)) && !shown.contains("HIDDEN_MIDDLE_ERR"), "{shown}");
        assert!(reproduced(&Ran::Exited(Some(0), shown.clone()), "HIDDEN_MIDDLE_ERR", Some(&noisy), &[]));
        assert!(!final_passed(&Ran::Exited(Some(0), shown), "HIDDEN_MIDDLE_ERR", Some(&noisy)));

        assert!(!final_passed(&Ran::TimedOut, "err", None));
        assert!(!final_passed(&Ran::Stopped, "err", None));
        assert!(final_passed(&Ran::Exited(Some(0), "ok".into()), "err", None));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let snap_dir = dir.join("snap");
            let snap = snapshot(&dir, after, snap_dir.clone()).unwrap();
            assert_eq!(std::fs::metadata(&snap_dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(snap_dir.join("flag.json")).unwrap().permissions().mode() & 0o777, 0o600);
            let fifo = dir.join("pipe");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert!(scan(&dir, &[], MAX_FILES).is_none(), "named pipe must be rejected");
            // Symlink pointing to an external named pipe must not hang `changes`.
            let ext_fifo = dir.join("ext_pipe");
            let ec = std::ffi::CString::new(ext_fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(ec.as_ptr(), 0o600) }, 0);
            let link_to_fifo = dir.join("fifo_link");
            std::os::unix::fs::symlink(&ext_fifo, &link_to_fifo).unwrap();
            let after_link = scan(&dir, &[snap_dir.clone(), fifo.clone(), ext_fifo.clone()], MAX_FILES).unwrap();
            let (lpaths, ldiff) = changes(&dir, &before, &after_link);
            assert!(lpaths.iter().any(|p| p == "created: fifo_link") && ldiff.contains("symlink ->"), "{lpaths:?} {ldiff}");
            let _ = std::fs::remove_file(&link_to_fifo);
            let _ = std::fs::remove_file(&ext_fifo);
            // Cleanup walk still removes checker-created pipes and stray files.
            std::fs::write(dir.join("stray.txt"), "x").unwrap();
            let (fixed, failed) = restore(&dir, &snap, std::slice::from_ref(&snap_dir));
            assert!(failed.is_empty(), "{failed:?}");
            assert!(!fifo.exists() && !dir.join("stray.txt").exists(), "fixed={fixed:?}");

            // Hard links preserved on in-place edit, checker-replaced outside
            // hard link never clobbers target, and deleted siblings re-link.
            let link_a = dir.join("link_a.txt");
            let link_b = dir.join("link_b.txt");
            let outside = dir.join("outside.txt");
            std::fs::write(&link_a, "orig").unwrap();
            assert!(relink_file(&link_a, &link_b));
            std::fs::write(&outside, "secret").unwrap();
            let orig_id = file_id(&std::fs::symlink_metadata(&link_a).unwrap());
            let snap_links_dir = dir.join("snap_links");
            let tree_links = scan(&dir, &[snap_dir.clone(), snap_links_dir.clone(), outside.clone()], MAX_FILES).unwrap();
            let snap_links = snapshot(&dir, tree_links, snap_links_dir.clone()).unwrap();
            // 1. In-place write through one name keeps same inode and link.
            std::fs::write(&link_a, "mutated").unwrap();
            let (_, failed) = restore(&dir, &snap_links, &[snap_dir.clone(), snap_links_dir.clone(), outside.clone()]);
            assert!(failed.is_empty(), "{failed:?}");
            assert_eq!(std::fs::read_to_string(&link_a).unwrap(), "orig");
            assert_eq!(file_id(&std::fs::symlink_metadata(&link_a).unwrap()), orig_id);
            assert_eq!(file_id(&std::fs::symlink_metadata(&link_b).unwrap()), orig_id);
            // 2. Replace link_a with hard link to outside: outside stays intact, link_a re-links to link_b.
            std::fs::remove_file(&link_a).unwrap();
            assert!(relink_file(&outside, &link_a));
            let (_, failed) = restore(&dir, &snap_links, &[snap_dir.clone(), snap_links_dir.clone(), outside.clone()]);
            assert!(failed.is_empty(), "{failed:?}");
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
            assert_eq!(std::fs::read_to_string(&link_a).unwrap(), "orig");
            assert_eq!(file_id(&std::fs::symlink_metadata(&link_a).unwrap()), orig_id);
            // 3. Delete both siblings: both restore as hard links to one inode.
            std::fs::remove_file(&link_a).unwrap();
            std::fs::remove_file(&link_b).unwrap();
            let (_, failed) = restore(&dir, &snap_links, &[snap_dir, snap_links_dir, outside]);
            assert!(failed.is_empty(), "{failed:?}");
            assert_eq!(std::fs::read_to_string(&link_a).unwrap(), "orig");
            assert_eq!(file_id(&std::fs::symlink_metadata(&link_a).unwrap()), file_id(&std::fs::symlink_metadata(&link_b).unwrap()));

            // 4. Widened directory modes (including root) are restored to original modes.
            let priv_dir = dir.join("private_sub");
            ensure_private_dir(&priv_dir).unwrap();
            assert!(set_dir_mode(&dir, 0o700));
            let snap_modes_dir = dir.join("snap_modes");
            let tree_modes = scan(&dir, std::slice::from_ref(&snap_modes_dir), MAX_FILES).unwrap();
            let snap_modes = snapshot(&dir, tree_modes, snap_modes_dir.clone()).unwrap();
            assert!(set_dir_mode(&priv_dir, 0o755));
            assert!(set_dir_mode(&dir, 0o755));
            let (_, failed) = restore(&dir, &snap_modes, std::slice::from_ref(&snap_modes_dir));
            assert!(failed.is_empty(), "{failed:?}");
            assert_eq!(std::fs::symlink_metadata(&priv_dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);

            // 5. Replacing the project root with a symlink restores root without touching target.
            let root_proj = dir.join("proj_root");
            let ext_target = dir.join("ext_target");
            let snap_root_dir = dir.join("snap_root");
            std::fs::create_dir_all(&root_proj).unwrap();
            std::fs::create_dir_all(&ext_target).unwrap();
            std::fs::write(root_proj.join("keep.txt"), "inside").unwrap();
            std::fs::write(ext_target.join("untouched.txt"), "outside").unwrap();
            let tree_root = scan(&root_proj, &[], MAX_FILES).unwrap();
            let snap_root = snapshot(&root_proj, tree_root, snap_root_dir).unwrap();
            std::fs::remove_dir_all(&root_proj).unwrap();
            std::os::unix::fs::symlink(&ext_target, &root_proj).unwrap();
            let (fixed_root, failed_root) = restore(&root_proj, &snap_root, &[]);
            assert!(failed_root.is_empty(), "{failed_root:?}");
            assert!(fixed_root.iter().any(|p| p == "."), "{fixed_root:?}");
            assert!(std::fs::symlink_metadata(&root_proj).unwrap().is_dir());
            assert_eq!(std::fs::read_to_string(root_proj.join("keep.txt")).unwrap(), "inside");
            assert_eq!(std::fs::read_to_string(ext_target.join("untouched.txt")).unwrap(), "outside");
            assert!(!ext_target.join("keep.txt").exists());

            // 6. Locked (000) checker-created directories and sibling files are cleaned up.
            let blocked = dir.join("blocked");
            let locked_inner = dir.join("locked").join("inner");
            let stray_outside = dir.join("stray_outside.txt");
            std::fs::create_dir_all(&blocked).unwrap();
            std::fs::write(blocked.join("hidden.txt"), "x").unwrap();
            std::fs::create_dir_all(&locked_inner).unwrap();
            std::fs::write(locked_inner.join("deep.txt"), "y").unwrap();
            std::fs::write(&stray_outside, "z").unwrap();
            assert!(set_dir_mode(&blocked, 0o000));
            assert!(set_dir_mode(&locked_inner, 0o000));
            assert!(set_dir_mode(&dir.join("locked"), 0o000));
            let (_, failed_blocked) = restore(&dir, &snap_modes, std::slice::from_ref(&snap_modes_dir));
            assert!(failed_blocked.is_empty(), "{failed_blocked:?}");
            assert!(!blocked.exists() && !dir.join("locked").exists() && !stray_outside.exists());

            // 7. `read_objections` skips FIFOs and symlinks and bounds oversized files.
            let obj_fifo = dir.join("obj.fifo");
            let oc = std::ffi::CString::new(obj_fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(oc.as_ptr(), 0o600) }, 0);
            assert!(read_objections(&obj_fifo).is_empty(), "FIFO must not hang or read");
            let obj_real = dir.join("obj.real");
            let obj_link = dir.join("obj.link");
            std::fs::write(&obj_real, "a".repeat((OBJECTIONS_BYTES as usize) + 128)).unwrap();
            std::os::unix::fs::symlink(&obj_real, &obj_link).unwrap();
            assert!(read_objections(&obj_link).is_empty(), "symlink must be ignored");
            assert_eq!(read_objections(&obj_real).len(), OBJECTIONS_BYTES as usize);

            // 8. Own `--lifeline` watcher is matched and excluded from checker cleanup.
            assert!(matches_lifeline_argv(&["openmax", "--lifeline", "/tmp/data dir/run/42.groups", "99"], 42));
            assert!(!matches_lifeline_argv(&["openmax", "--lifeline", "/tmp/run/99.groups", "99"], 42));
            assert!(!matches_lifeline_argv(&["bash", "--lifeline", "/tmp/run/42.groups", "99"], 42));
            assert!(matches_lifeline_ps_line("42 openmax --lifeline /tmp/data dir/run/42.groups 99", 42));
            assert!(!matches_lifeline_ps_line("43 openmax --lifeline /tmp/run/42.groups 99", 42));
            assert!(!matches_lifeline_ps_line("42 openmax --lifeline /tmp/run/42.groups bad", 42));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checker_prompt_and_limits_enforce_independent_verification() {
        assert_eq!(MAX_FILES, 50_000);
        assert_eq!(MAX_BYTES, 2u64 << 30);
        assert_eq!(CHECK_REQUESTS, 8);
        assert_eq!(CHECK_REQUESTS_FAST, 5);
        assert_eq!(RERUN_LIMIT, Duration::from_secs(120));
        assert!(RUN.contains("unverified claim"), "{RUN}");
        assert!(RUN.contains("do not reuse or trust the author's own test scripts"), "{RUN}");
        assert!(RUN.contains("{budget}-request budget"), "{RUN}");
        assert!(RUN.contains("skip redundant directory discovery"), "{RUN}");
        assert!(RUN.contains("2-turn contract-first workflow"), "{RUN}");
        assert!(RUN.contains("Turn 1 (Inspect):"), "{RUN}");
        assert!(RUN.contains("never guess import paths, enum names, or helper signatures"), "{RUN}");
        assert!(RUN.contains("Turn 2 (Verify):"), "{RUN}");
        assert!(RUN.contains("error/exception contract, schema/format rule, and boundary/edge case"), "{RUN}");
        assert!(RUN.contains("stop cleanly once all checks pass"), "{RUN}");
        assert!(!RUN.contains("In Turn 1, write and run ONE"), "{RUN}");
        assert!(RUN.contains("pre-existing test suite"), "{RUN}");
        assert!(RUN.contains("passively reading diffs"), "{RUN}");
        assert!(RUN.contains("never spend turns debugging broken scratch scripts"), "{RUN}");
        assert!(RUN.contains("{dir}/record-objection"), "{RUN}");
        assert!(RUN.contains("{dir}/objections.jsonl"), "{RUN}");
        assert!(RUN.contains("via bash rather than write_file"), "{RUN}");
        assert!(RUN.contains("git branch or commit names"), "{RUN}");
        assert!(!RUN.contains("speculative"), "{RUN}");
        assert!(
            HANDBACK.contains("Fix the root cause directly and re-verify; avoid invasive environment workarounds or broad unrelated rewrites."),
            "{HANDBACK}"
        );
        let root_cause = "When an objection reveals a mismatch with a requirement, API contract, or invariant, re-derive and fix the underlying root cause from first principles rather than special-casing or working around the checker's reproduction command.";
        let parts: Vec<&str> = HANDBACK.split("\n%%\n").map(str::trim).collect();
        assert_eq!(parts.len(), 6, "{HANDBACK}");
        assert!(parts[3].contains(root_cause), "hand-back #1 footer missing first-principles guidance: {}", parts[3]);
        assert!(parts[5].contains(root_cause), "hand-back #2 footer missing first-principles guidance: {}", parts[5]);
        // `{dir}` precedes `{budget}` so prefix matching up to `{dir}` carries no placeholder.
        assert!(RUN.find("{dir}").unwrap() < RUN.find("{budget}").unwrap(), "{RUN}");
    }

    #[test]
    fn start_excludes_git_and_build_dirs_from_text_and_defers_lockfile_diffs() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-git-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".git/objects/blob"), "git-blob-bytes").unwrap();
        std::fs::write(dir.join("target/debug/out.txt"), "build-artifact").unwrap();
        std::fs::write(dir.join("Cargo.lock"), "version = 3\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let before = start(&dir, &[]).unwrap();
        assert!(before.tree.entries.contains_key(Path::new(".git/objects/blob")), "git stays tracked for restore");
        assert!(before.tree.entries.contains_key(Path::new("target/debug/out.txt")), "target stays tracked for restore");
        assert!(!before.text.contains_key(Path::new(".git/objects/blob")), "git must not consume TEXT_TOTAL");
        assert!(!before.hashes.contains_key(Path::new(".git/objects/blob")), "git must not be hashed");
        assert!(!before.text.contains_key(Path::new("target/debug/out.txt")), "target must not consume TEXT_TOTAL");
        assert!(before.text.contains_key(Path::new("src/main.rs")));

        std::fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();
        let after = scan(&dir, &[], MAX_FILES).unwrap();
        let (paths, diff) = changes(&dir, &before, &after);
        assert!(paths.iter().all(|p| !p.contains("under .git")), "untouched git files are not reported changed: {paths:?}");
        let src_at = diff.find("--- a/src/main.rs").expect("source diff present");
        let lock_at = diff.find("--- a/Cargo.lock").expect("lockfile diff present");
        assert!(src_at < lock_at, "source files must render before lockfiles:\n{diff}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn line_diff_emits_multiple_hunks_with_context() {
        let old_lines: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        let mut new_lines = old_lines.clone();
        new_lines[4] = "line 5 edited".into();
        new_lines[54] = "line 55 edited".into();
        let diff = line_diff("sample.txt", &old_lines.join("\n"), &new_lines.join("\n"));
        assert_eq!(diff.matches("@@ ").count(), 2, "far-apart edits emit two hunks:\n{diff}");
        assert!(diff.contains("-line 5\n+line 5 edited\n"), "{diff}");
        assert!(diff.contains("-line 55\n+line 55 edited\n"), "{diff}");
        assert!(!diff.contains("line 30"), "unchanged middle lines must be omitted:\n{diff}");

        // Close edits within 2*3 lines merge into a single hunk.
        let mut close_lines = old_lines.clone();
        close_lines[10] = "line 11 a".into();
        close_lines[15] = "line 16 b".into();
        let merged = line_diff("close.txt", &old_lines.join("\n"), &close_lines.join("\n"));
        assert_eq!(merged.matches("@@ ").count(), 1, "nearby edits merge into one hunk:\n{merged}");

        // Large file (> 500 lines) exercises Patience unique-anchor splitting.
        let big_old: Vec<String> = (1..=600).map(|i| format!("unique_row_{i:04}")).collect();
        let mut big_new = big_old.clone();
        big_new[10] = "unique_row_0011_changed".into();
        big_new[580] = "unique_row_0581_changed".into();
        let big_diff = line_diff("big.txt", &big_old.join("\n"), &big_new.join("\n"));
        assert_eq!(big_diff.matches("@@ ").count(), 2, "large file emits two hunks:\n{big_diff}");
        assert!(!big_diff.contains("unique_row_0300"), "large unchanged middle omitted:\n{big_diff}");
    }

    #[test]
    fn quoted_normalizes_case_punctuation_markdown_and_ellipses() {
        let task = "Write `out.json` with **exact** __count__ in range 1\u{2013}10; don't skip \"headers\"!";
        assert!(quoted(task, "write out.json with exact count in range 1-10"));
        assert!(quoted(task, "don\u{2019}t skip \u{201c}headers\u{201d}."));
        assert!(quoted(task, "write out.json [...] don't skip \"headers\""));
        assert!(quoted(task, "write out.json [\u{2026}] don't skip \"headers\""));
        assert!(!quoted(task, "don't skip \"headers\" [...] write out.json"), "order must still hold");
        assert!(quoted("Handle a\u{2014}b cleanly", "handle a-b cleanly."));
    }

    #[test]
    fn reproduced_drops_unambiguous_checker_side_errors_and_cleanup_respects_keep() {
        let removed = vec!["verify_tmp.py".to_string()];
        let exit127 = Ran::Exited(Some(127), "bash: missing_bin: command not found\n".into());
        assert!(is_checker_side_error(&exit127, "expected 42, got 41", None, &removed));
        assert!(!reproduced(&exit127, "expected 42, got 41", None, &removed));
        assert!(reproduced(&exit127, "missing_bin: command not found", None, &removed));
        assert!(!final_passed(&exit127, "expected 42, got 41", None), "exit 127 never counts as passing");

        // Author scripts that match `observed` or include program output are never dropped.
        let author_127_matched = Ran::Exited(Some(127), "bash: helper: command not found\nscript exit=127\n".into());
        assert!(!is_checker_side_error(&author_127_matched, "script exit=127", None, &removed));
        assert!(reproduced(&author_127_matched, "script exit=127", None, &removed));
        assert!(!is_checker_side_error(&author_127_matched, "author helper failed", None, &removed));
        assert!(reproduced(&author_127_matched, "author helper failed", None, &removed));

        let author_script_127 = Ran::Exited(Some(127), "bash: ./author.sh: line 2: helper: command not found\n".into());
        assert!(!is_checker_side_error(&author_script_127, "author helper failed", None, &removed));
        assert!(reproduced(&author_script_127, "author helper failed", None, &removed));

        let author_syntax_matched = Ran::Exited(Some(2), "bash: -c: line 1: syntax error\nscript exit=2\n".into());
        assert!(!is_checker_side_error(&author_syntax_matched, "script exit=2", None, &removed));
        assert!(reproduced(&author_syntax_matched, "script exit=2", None, &removed));

        let author_script_syntax = Ran::Exited(Some(2), "bash: ./author.sh: line 2: syntax error\n".into());
        assert!(!is_checker_side_error(&author_script_syntax, "script failed", None, &removed));
        assert!(reproduced(&author_script_syntax, "script failed", None, &removed));

        let non_bash_syntax = Ran::Exited(Some(1), "sqlite3.OperationalError: near \"FROM\": syntax error\n".into());
        assert!(!is_checker_side_error(&non_bash_syntax, "query failed", None, &removed));
        assert!(reproduced(&non_bash_syntax, "query failed", None, &removed));

        let top_level_127 = Ran::Exited(Some(127), "/bin/bash: nonexistent_tool: command not found\n".into());
        assert!(is_checker_side_error(&top_level_127, "expected 42, got 41", None, &removed));
        assert!(!reproduced(&top_level_127, "expected 42, got 41", None, &removed));

        let syntax = Ran::Exited(Some(2), "bash: -c: line 1: syntax error near unexpected token `)'\n".into());
        assert!(is_checker_side_error(&syntax, "wrong sum", None, &removed));
        assert!(!reproduced(&syntax, "wrong sum", None, &removed));
        assert!(reproduced(&syntax, "syntax error in output", None, &removed));

        let syntax_eval = Ran::Exited(
            Some(1),
            "/bin/bash: eval: line 0: syntax error near unexpected token `)'\n/bin/bash: eval: line 0: `unset OPENMAX_COMMAND; echo )'\n".into(),
        );
        assert!(is_checker_side_error(&syntax_eval, "wrong sum", None, &removed));
        assert!(!reproduced(&syntax_eval, "wrong sum", None, &removed));

        let missing_checker = Ran::Exited(Some(2), "python3: can't open file 'verify_tmp.py': [Errno 2] No such file or directory\n".into());
        assert!(is_checker_side_error(&missing_checker, "margin = -0.5", None, &removed));
        assert!(!reproduced(&missing_checker, "margin = -0.5", None, &removed));

        let missing_author = Ran::Exited(Some(1), "cat: deliverable.csv: No such file or directory\n".into());
        assert!(!is_checker_side_error(&missing_author, "file missing", None, &removed));
        assert!(reproduced(&missing_author, "file missing", None, &removed));

        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let kept = std::env::temp_dir().join(format!("openmax-check-clean-{}-{nanos}", std::process::id()));
        let copy = kept.join("author-end");
        std::fs::create_dir_all(&copy).unwrap();
        let big_out = kept.join("big.out");
        std::fs::write(&big_out, format!("{}\n{}", "log line\n".repeat(300), "/bin/bash: nonexistent_tool: command not found\n")).unwrap();
        assert!(!is_checker_side_error(&top_level_127, "expected 42", Some(&big_out), &removed));
        assert!(reproduced(&top_level_127, "expected 42", Some(&big_out), &removed));
        std::fs::write(copy.join("big.bin"), "payload").unwrap();
        std::fs::write(kept.join("record.json"), "{}").unwrap();
        {
            let _guard = SnapshotCleanup::new(copy.clone());
            assert!(copy.exists());
        }
        assert!(!copy.exists(), "SnapshotCleanup must remove temporary snapshot directory on drop");
        assert!(kept.join("record.json").exists(), "record.json must stay intact");

        let preserved = kept.join("author-end-keep");
        std::fs::create_dir_all(&preserved).unwrap();
        std::fs::write(preserved.join("recover.bin"), "keep-me").unwrap();
        {
            let mut guard = SnapshotCleanup::new(preserved.clone());
            guard.keep();
        }
        assert!(preserved.join("recover.bin").exists(), "SnapshotCleanup::keep must preserve snapshot directory on drop");
        let _ = std::fs::remove_dir_all(kept);
    }

    #[test]
    fn changes_ignores_timestamp_only_updates_and_identical_rewrites() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-mtime-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let untouched = dir.join("untouched.rs");
        let edited = dir.join("edited.rs");
        std::fs::write(&untouched, "fn keep() {}\n").unwrap();
        std::fs::write(&edited, "fn v1() {}\n").unwrap();

        let before = start(&dir, &[]).unwrap();
        std::fs::write(&untouched, "fn keep() {}\n").unwrap();
        #[cfg(unix)]
        {
            let touch = system_tool(&["/usr/bin/touch", "/bin/touch"], "touch");
            assert!(std::process::Command::new(touch).args(["-t", "202001010000"]).arg(&untouched).status().unwrap().success());
        }
        std::fs::write(&edited, "fn v2() {}\n").unwrap();

        let after = scan(&dir, &[], MAX_FILES).unwrap();
        #[cfg(unix)]
        {
            let Some(Kind::File { mtime: before_mtime, .. }) = before.tree.entries.get(Path::new("untouched.rs")) else {
                panic!("untouched.rs missing from before");
            };
            let Some(Kind::File { mtime: after_mtime, .. }) = after.entries.get(Path::new("untouched.rs")) else {
                panic!("untouched.rs missing from after");
            };
            assert_ne!(before_mtime, after_mtime, "test setup must change mtime");
        }
        let (paths, diff) = changes(&dir, &before, &after);
        assert_eq!(paths, vec!["changed: edited.rs"], "{paths:?}");
        assert!(!diff.contains("untouched.rs"), "unchanged file must not appear in diff:\n{diff}");
        assert!(diff.contains("+fn v2() {}"), "{diff}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vendor_dirs_are_skipped_without_hitting_file_limit_and_restore_cleans_checker_caches() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-vendor-{}-{nanos}", std::process::id()));
        let snap_dir = dir.parent().unwrap().join(format!("openmax-check-vendor-snap-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.join(".venv/lib")).unwrap();
        std::fs::write(dir.join("src/index.ts"), "export const v = 1;\n").unwrap();
        std::fs::write(dir.join(".venv/lib/mod.py"), "x = 1\n").unwrap();
        for i in 0..120 {
            std::fs::write(dir.join(format!("node_modules/pkg/f{i:03}.js")), "module.exports = 1;\n").unwrap();
        }

        // Strict scan with a limit below `node_modules` file count still succeeds.
        let small = scan(&dir, &[], 50).expect("heavy vendor dirs must not trip file limit");
        assert!(small.skipped_dirs.contains(Path::new("node_modules")));
        assert!(small.skipped_dirs.contains(Path::new(".venv")));
        assert!(small.entries.contains_key(Path::new("src/index.ts")));
        assert!(!small.entries.keys().any(|p| p.starts_with("node_modules")));

        let before = start(&dir, &[]).unwrap();
        assert!(before.head.is_none(), "non-git temp dir has no git HEAD");
        std::fs::write(dir.join("src/index.ts"), "export const v = 2;\n").unwrap();
        let after = scan(&dir, &[], 50).unwrap();
        let (paths, commits, diff) = summarize_changes(&dir, &before, &after);
        assert_eq!(paths, vec!["changed: src/index.ts"], "{paths:?}");
        assert!(commits.is_none(), "non-git repo must report no commits");
        assert!(diff.contains("+export const v = 2;") && !diff.contains("node_modules"), "{diff}");

        let snap = snapshot(&dir, after, snap_dir.clone()).unwrap();
        assert!(!snap_dir.join("node_modules").exists(), "skipped vendor dir is not copied into snapshot");
        let end = End {
            snap: Arc::new(snap),
            paths,
            commits,
            outside_files: Vec::new(),
            outside_dirs_truncated: false,
            diff,
            task: "update version".into(),
            message: "done".into(),
            running: Vec::new(),
            author_stats: None,
            last_check_summary: None,
        };
        let prompt = format_checker_prompt("/tmp/chk", CHECK_REQUESTS, &end);
        assert!(!prompt.contains("Commits since start:"), "{prompt}");
        assert!(!prompt.contains("Last author check"), "{prompt}");
        assert!(prompt.contains("8-request budget"), "{prompt}");

        // Checker mutates source, drops a stray file, and creates a new `.pytest_cache`.
        std::fs::write(dir.join("src/index.ts"), "broken").unwrap();
        std::fs::write(dir.join("stray.txt"), "extra").unwrap();
        std::fs::create_dir_all(dir.join(".pytest_cache/v/cache")).unwrap();
        std::fs::write(dir.join(".pytest_cache/v/cache/nodeids"), "[]").unwrap();

        let (_, failed) = restore(&dir, &end.snap, &[]);
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(std::fs::read_to_string(dir.join("src/index.ts")).unwrap(), "export const v = 2;\n");
        assert!(!dir.join("stray.txt").exists(), "checker stray file removed");
        assert!(!dir.join(".pytest_cache").exists(), "checker-created cache dir removed");
        assert!(dir.join("node_modules/pkg/f000.js").exists(), "author vendor dir stays intact");

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(snap_dir);
    }

    #[test]
    fn committed_git_branch_surfaces_commits_and_diff_without_git_noise() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-git-branch-{}-{nanos}", std::process::id()));
        let snap_dir = dir.parent().unwrap().join(format!("openmax-check-git-branch-snap-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 1 }\n").unwrap();
        std::fs::write(dir.join("src/removed.rs"), "pub fn old() {}\n").unwrap();
        std::fs::write(dir.join("bundle.min.js"), "var a=1;").unwrap();

        let git = system_tool(
            &["/usr/bin/git", "/usr/local/bin/git", "/opt/homebrew/bin/git", "/run/current-system/sw/bin/git"],
            "git",
        );
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new(git)
                .arg("-C")
                .arg(&dir)
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        let mut before = start(&dir, &[]).unwrap();
        assert!(before.head.is_some(), "git repo must record start HEAD");
        assert!(!before.text.contains_key(Path::new("bundle.min.js")), "minified bundles must not consume TEXT_TOTAL");

        // Author branches and commits changes.
        run_git(&["checkout", "-b", "feat/work"]);
        std::fs::write(dir.join("src/lib.rs"), "pub fn answer() -> i32 { 42 }\n").unwrap();
        run_git(&["add", "src/lib.rs"]);
        run_git(&["commit", "-m", "feat: update answer"]);

        let after = scan(&dir, &[], MAX_FILES).unwrap();
        let (paths, commits, diff) = summarize_changes(&dir, &before, &after);
        assert_eq!(paths, vec!["changed: src/lib.rs"], "committed diff must have no .git noise: {paths:?}");
        assert!(commits.as_deref().is_some_and(|c| c.contains("feat: update answer")), "{commits:?}");
        assert!(diff.contains("+pub fn answer() -> i32 { 42 }"), "{diff}");

        let snap = snapshot(&dir, after, snap_dir.clone()).unwrap();
        let end = End {
            snap: Arc::new(snap),
            paths,
            commits,
            outside_files: Vec::new(),
            outside_dirs_truncated: false,
            diff,
            task: "return 42".into(),
            message: "committed".into(),
            running: Vec::new(),
            author_stats: None,
            last_check_summary: Some("Command: cargo test\nStatus: passed\nOutput tail:\nok".into()),
        };
        let prompt = format_checker_prompt("/tmp/chk", CHECK_REQUESTS_FAST, &end);
        assert!(prompt.contains("5-request budget"), "{prompt}");
        assert!(prompt.contains("Commits since start:\n") && prompt.contains("feat: update answer"), "{prompt}");
        assert!(prompt.find("Commits since start:").unwrap() < prompt.find("What changed in their text files").unwrap());
        assert!(
            prompt.contains("Last author check (unverified; do not trust as proof, use only to avoid redundant discovery):\nCommand: cargo test\nStatus: passed\nOutput tail:\nok"),
            "{prompt}"
        );
        assert!(prompt.find("Their final message:").unwrap() < prompt.find("Last author check").unwrap());

        // Per-file git diff fallback recovers diffs even when earlier text was omitted from `start.text`.
        before.text.remove(Path::new("src/lib.rs"));
        let after_again = scan(&dir, &[], MAX_FILES).unwrap();
        let (_, _, recovered) = summarize_changes(&dir, &before, &after_again);
        assert!(recovered.contains("+pub fn answer() -> i32 { 42 }"), "git fallback must recover omitted text: {recovered}");

        // Whole-diff git fallback surfaces committed file deletions when working-tree diff is empty.
        let before_del = start(&dir, &[]).unwrap();
        run_git(&["rm", "src/removed.rs"]);
        run_git(&["commit", "-m", "chore: drop old file"]);
        let after_del = scan(&dir, &[], MAX_FILES).unwrap();
        let (del_paths, del_commits, del_diff) = summarize_changes(&dir, &before_del, &after_del);
        assert_eq!(del_paths, vec!["removed: src/removed.rs"], "{del_paths:?}");
        assert!(del_commits.as_deref().is_some_and(|c| c.contains("chore: drop old file")), "{del_commits:?}");
        assert!(del_diff.contains("-pub fn old() {}"), "git fallback must surface deleted file diff: {del_diff}");

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(snap_dir);
    }

    #[test]
    fn dirty_preexisting_edits_never_leak_into_git_diff_fallback() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-dirty-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/unrelated.rs"), "pub fn pre() -> i32 { 1 }\n").unwrap();
        std::fs::write(dir.join("src/also_dirty.rs"), "pub fn orig() {}\n").unwrap();
        std::fs::write(dir.join("src/deleted.rs"), "pub fn gone() {}\n").unwrap();

        let git = system_tool(
            &["/usr/bin/git", "/usr/local/bin/git", "/opt/homebrew/bin/git", "/run/current-system/sw/bin/git"],
            "git",
        );
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new(git)
                .arg("-C")
                .arg(&dir)
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        // Pre-existing uncommitted edits made by the user BEFORE `start()`.
        std::fs::write(dir.join("src/unrelated.rs"), "pub fn pre() -> i32 { 999 }\n").unwrap();
        std::fs::write(dir.join("src/also_dirty.rs"), "pub fn pre_dirty() {}\n").unwrap();

        let mut before = start(&dir, &[]).unwrap();
        let dirty = before.dirty.as_ref().expect("dirty set recorded for git repo");
        assert!(dirty.contains(Path::new("src/unrelated.rs")), "{dirty:?}");
        assert!(dirty.contains(Path::new("src/also_dirty.rs")), "{dirty:?}");
        assert!(!dirty.contains(Path::new("src/deleted.rs")), "{dirty:?}");

        // Author deletes `src/deleted.rs` and commits; working-tree text diff is empty,
        // triggering `git_diff_since`, which MUST include only `src/deleted.rs`.
        run_git(&["rm", "src/deleted.rs"]);
        run_git(&["commit", "-m", "chore: remove deleted.rs"]);
        let after_del = scan(&dir, &[], MAX_FILES).unwrap();
        let (paths, commits, diff) = summarize_changes(&dir, &before, &after_del);
        assert_eq!(paths, vec!["removed: src/deleted.rs"], "{paths:?}");
        assert!(commits.as_deref().is_some_and(|c| c.contains("chore: remove deleted.rs")), "{commits:?}");
        assert!(diff.contains("-pub fn gone() {}"), "{diff}");
        assert!(!diff.contains("unrelated.rs") && !diff.contains("999"), "pre-existing dirty edit leaked:\n{diff}");
        assert!(!diff.contains("also_dirty.rs") && !diff.contains("pre_dirty"), "pre-existing dirty edit leaked:\n{diff}");

        // Per-file git fallback must also skip paths that were already dirty at `start()`.
        before.text.remove(Path::new("src/also_dirty.rs"));
        std::fs::write(dir.join("src/also_dirty.rs"), "pub fn author_edit() {}\n").unwrap();
        let after_edit = scan(&dir, &[], MAX_FILES).unwrap();
        let (_, _, edit_diff) = summarize_changes(&dir, &before, &after_edit);
        assert!(edit_diff.contains("src/also_dirty.rs: changed; its earlier text was not kept"), "{edit_diff}");
        assert!(!edit_diff.contains("-pub fn orig() {}"), "dirty file must not diff against HEAD:\n{edit_diff}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stdout_enforces_deadline_and_kills_hanging_process_group() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-check-timeout-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let sh = system_tool(&["/bin/bash", "/usr/bin/bash", "/bin/sh"], "/bin/sh");

        // Hanging shell with a sleeping grandchild in the same process group.
        let mut hang = std::process::Command::new(sh);
        hang.args(["-c", "sleep 60 & echo $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait", "_"])
            .arg(&pid_file);
        let started = std::time::Instant::now();
        let res = run_bounded_stdout(hang, 1024, Duration::from_millis(500));
        assert!(res.is_none(), "hanging process group must time out");
        assert!(started.elapsed() < Duration::from_secs(3), "timeout took {:?}", started.elapsed());
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid should be recorded before timeout")
            .trim()
            .parse()
            .unwrap();
        for _ in 0..25 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "grandchild pid {pid} must be killed with its process group");

        // Truncated stdout kills the producer promptly and returns bounded bytes.
        let mut loud = std::process::Command::new(sh);
        loud.args(["-c", "i=0; while [ $i -lt 500 ]; do printf '0123456789abcdef'; i=$((i+1)); done"]);
        let (bytes, truncated) = run_bounded_stdout(loud, 64, Duration::from_secs(2)).expect("bounded read succeeds");
        assert!(truncated && bytes.len() == 64, "truncated={truncated} len={}", bytes.len());

        // Fast clean command succeeds without truncation.
        let mut fast = std::process::Command::new(sh);
        fast.args(["-c", "printf 'ok\\n'"]);
        let (bytes, truncated) = run_bounded_stdout(fast, 64, Duration::from_secs(2)).expect("fast command succeeds");
        assert!(!truncated && bytes == b"ok\n", "truncated={truncated} bytes={bytes:?}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reverify_handback_formats_only_still_failing_commands_and_timeouts() {
        assert!(reverify_handback(&[]).is_empty());
        let failing: Vec<Failure> = vec![
            (
                json!({
                    "quote": "return 42",
                    "command": "cat out.txt; grep -q 42 out.txt",
                    "expected": "42",
                    "observed": "41",
                    "kind": "fails"
                }),
                FailOutcome::Exited(1),
                "41\n".to_string(),
            ),
            (
                json!({
                    "quote": "finish promptly",
                    "command": "sleep 200",
                    "expected": "completes in 1s",
                    "observed": "timeout",
                    "kind": "fails"
                }),
                FailOutcome::TimedOut,
                "step 1 ok\nwaiting on lock...\n".to_string(),
            ),
        ];
        let msg = reverify_handback(&failing);
        assert!(msg.starts_with("After your edits, the harness re-ran"), "{msg}");
        assert!(msg.contains("`cat out.txt; grep -q 42 out.txt` exited with status 1 and printed:\n```\n41\n```"), "{msg}");
        assert!(msg.contains("`sleep 200` timed out and printed:\n```\nstep 1 ok\nwaiting on lock...\n```"), "{msg}");
        assert!(msg.contains("Fix every remaining defect"), "{msg}");
    }

    #[test]
    fn relaxed_quote_and_multiline_and_outside_files_and_recovery_prompt() {
        // Token-overlap quote matching accepts minor paraphrases (>= 60% of >= 3-char tokens, min 2),
        // while `quoted_strict` (used for "reading" objections) still requires substring order.
        let task = "Save the resulting JSON array to /tmp/results.json, sorted by timestamp.";
        assert!(quoted(task, "save resulting json array in /tmp/results.json sorted by timestamp"));
        assert!(!quoted_strict(task, "save resulting json array in /tmp/results.json sorted by timestamp"));
        assert!(!quoted(task, "the moon"), "unrelated quote must still be rejected");
        assert!(!quoted(task, "unrelated banana orange"));

        // Hardened prompts include anti-rationalization and anti-unfixed clauses.
        assert!(RUN.contains("benign race"), "{RUN}");
        assert!(RUN.contains("outside-project paths"), "{RUN}");
        assert!(HANDBACK.contains("valid bug, left unchanged"), "{HANDBACK}");

        // Multi-line command renders cleanly in fenced block in recovery prompt.
        let multi = vec![(
            json!({
                "quote": "return 42",
                "command": "python3 - <<'EOF'\nimport sys\nprint('got 41')\nsys.exit(1)\nEOF",
                "expected": "42",
                "observed": "got 41",
                "kind": "fails"
            }),
            FailOutcome::Exited(1),
            "got 41\n".to_string(),
        )];
        let rec = format_recovery_prompt("Compute the answer and write 42 to out.txt.", &multi);
        assert!(rec.starts_with("Compute the answer and write 42 to out.txt."), "{rec}");
        assert!(rec.contains("[prior attempt failed verification]"), "{rec}");
        assert!(rec.contains("```sh\npython3 - <<'EOF'"), "{rec}");
        assert!(rec.contains("got 41"), "{rec}");

        // Outside-project regular file extraction ignores project files and missing paths.
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("openmax-outside-unit-{}-{nanos}", std::process::id()));
        let proj = base.join("proj");
        let skip_dir = base.join("skip");
        let outside = base.join("deliverable.json");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&skip_dir).unwrap();
        std::fs::write(proj.join("inside.txt"), "in").unwrap();
        std::fs::write(skip_dir.join("hidden.txt"), "skip").unwrap();
        std::fs::write(&outside, "{\"ok\":true}\n").unwrap();

        let canon_proj = std::fs::canonicalize(&proj).unwrap();
        let canon_skip = vec![std::fs::canonicalize(&skip_dir).unwrap()];
        let mut found = BTreeMap::new();
        let sample = format!(
            "echo ok > '{}' && cat {} && cat {} && cat /tmp/nonexistent-openmax-xyz-99999.txt",
            outside.display(),
            proj.join("inside.txt").display(),
            skip_dir.join("hidden.txt").display(),
        );
        extract_outside_paths_from_text(&sample, &proj, &canon_proj, std::slice::from_ref(&skip_dir), &canon_skip, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found.get(&outside), Some(&12));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn author_stats_and_fast_path_adapt_budget_and_checker_effort() {
        let mk = |requests, cuts, compactions, images, verified_after_last_edit, reported_no_caveats| AuthorStats {
            requests,
            cuts,
            compactions,
            images,
            verified_after_last_edit,
            reported_no_caveats,
        };
        let no_outside: Vec<String> = Vec::new();
        let with_outside = vec!["/tmp/deliverable.json (12 bytes)".to_string()];

        // Fast path allows <= 16 requests, 0 cuts/compactions, and <= 4 images.
        assert!(mk(1, 0, 0, 0, false, true).is_clean_short());
        assert!(mk(16, 0, 0, 0, false, true).is_clean_short());
        assert!(mk(5, 0, 0, 1, false, true).is_clean_short());
        assert!(mk(5, 0, 0, 4, false, true).is_clean_short());
        assert!(!mk(0, 0, 0, 0, false, true).is_clean_short());
        assert!(!mk(17, 0, 0, 0, false, true).is_clean_short());
        assert!(!mk(5, 1, 0, 0, false, true).is_clean_short());
        assert!(!mk(5, 0, 1, 0, false, true).is_clean_short());
        assert!(!mk(5, 0, 0, 5, false, true).is_clean_short());

        // Evidence-based clean-verified skip: 3..=80 requests, no forced effort,
        // no outside files, <= 1 recovered cut, 0 compactions, <= 4 images for <= 16
        // reqs or 0 images for > 16 reqs, post-edit verification, and no caveats.
        assert!(mk(3, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(4, 0, 0, 1, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(10, 0, 0, 4, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(11, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(16, 0, 0, 4, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(17, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(45, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(5, 1, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(45, 1, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(80, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(mk(80, 1, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));

        // Guard rails that must still run `--second-look`:
        assert!(!mk(2, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(81, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(85, 0, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(5, 0, 0, 0, false, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(5, 2, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(5, 0, 1, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(5, 0, 0, 5, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(17, 0, 0, 1, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(45, 0, 0, 1, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(45, 2, 0, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(45, 0, 1, 0, true, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(45, 0, 0, 0, false, true).can_skip_clean_verified(None, &no_outside));
        assert!(!mk(45, 0, 0, 0, true, false).can_skip_clean_verified(None, &no_outside));
        assert!(
            !mk(45, 0, 0, 0, true, true)
                .can_skip_clean_verified(Some(Some(ReasoningEffort::Low)), &no_outside)
        );
        assert!(!mk(45, 0, 0, 0, true, true).can_skip_clean_verified(None, &with_outside));

        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let data = std::env::temp_dir().join(format!("openmax-check-stats-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = "https://api.example/v1".into();
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(128_000);
            s.reasoning_effort = Some(ReasoningEffort::High);
        }
        assert_eq!(resolve_checker_effort(&core, None, true), Some(Some(ReasoningEffort::Low)));
        assert_eq!(resolve_checker_effort(&core, None, false), Some(Some(ReasoningEffort::Medium)));
        assert_eq!(
            resolve_checker_effort(&core, Some(Some(ReasoningEffort::High)), true),
            None,
            "explicit --check-effort matching author stays unchanged"
        );
        assert_eq!(
            resolve_checker_effort(&core, Some(Some(ReasoningEffort::Medium)), true),
            Some(Some(ReasoningEffort::Medium)),
            "explicit --check-effort medium overrides fast-path low"
        );

        let sid = open_max_core::sessions::create(&core, data.display().to_string()).unwrap().id;
        assert_eq!(collect_author_stats(&core, &sid, &[]), None, "no usage.jsonl defaults to None");
        open_max_core::sessions::append_usage(
            &core,
            &sid,
            &open_max_core::sessions::TokenUsage {
                ts: 1,
                prompt_tokens: 1_000,
                completion_tokens: 200,
                cached_tokens: None,
                cache_write_tokens: None,
            },
        );
        let clean = collect_author_stats(&core, &sid, &[]).expect("usage recorded");
        assert_eq!(clean, mk(1, 0, 0, 0, false, true));
        assert!(clean.is_clean_short());

        // Cut and compaction events mark the author turn risky (disabling fast path).
        let events_path = data.join("sessions").join(format!("{sid}.events.jsonl"));
        std::fs::write(
            &events_path,
            concat!(
                "{\"format\":\"openmax-events/1\"}\n",
                "{\"type\":\"harness_note\",\"call_id\":\"\",\"text\":\"[reply cut: it reached max_tokens (4096)]\"}\n",
                "{\"type\":\"compacted\",\"tokens_before\":50000,\"tokens_after\":10000,\"compacted_messages\":8}\n",
                "{\"type\":\"tool_end\",\"call_id\":\"c1\",\"ok\":true,\"output\":\"pic.png: image/png, 10x10, 40 bytes, shown to you as an image\"}\n"
            ),
        )
        .unwrap();
        let risky = collect_author_stats(&core, &sid, &[]).expect("usage recorded");
        assert_eq!(risky, mk(1, 1, 1, 1, false, true));
        assert!(!risky.is_clean_short());

        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn author_reported_no_caveats_catches_failures_and_allows_zero_counts() {
        for (msg, out) in [
            ("Fixed bug and verified all tests pass.", Some("12 passed in 0.14s\n")),
            (
                "All checks passed (0 failed, 0 errors).",
                Some("test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"),
            ),
            (
                "Ran suite with no errors and without error in stderr.",
                Some("Tests: 0 failed, 0 skipped, 14 passed\n"),
            ),
            (
                "Updated std::error::Error handling in parser.rs and fixed 2 lint errors.",
                Some("test parser::test_failed_login ... ok\ntest parser::test_partial_read ... ok\n"),
            ),
            ("Done.", Some("passed: 8, failed: 0, errors: 0, skipped: 0\n")),
            ("Done.", Some("10 passed, 2 skipped in 0.4s\n")),
            ("Done.", Some("=== 269 passed, 4 skipped, 1 xfailed in 12.34s ===\n")),
            ("Done.", Some("2832 passed, 28 skipped in 45.1s\n")),
            ("Done.", Some("814 passed, 2 skipped\n")),
            ("Done.", Some("test result: ok. 42 passed; 0 failed; 3 skipped\n")),
            ("Done.", Some("12 ok, 3 skipped\n")),
            ("All tests ran cleanly; no tests failed and no failing checks remain.", None),
            ("Implemented fix; error: none reported.", Some("ok\n")),
            ("", None),
        ] {
            assert!(
                author_reported_no_caveats(msg, out),
                "expected clean (no caveats): msg={msg:?} out={out:?}"
            );
        }

        for (msg, out) in [
            ("Done, though 2 tests failed.", Some("ok\n")),
            ("Done.", Some("10 passed, 2 failed in 0.3s\n")),
            ("Done.", Some("10 failed\n")),
            ("Unit tests: 0 failed. Integration tests: 1 failed.", Some("ok\n")),
            ("One test is still failing.", Some("ok\n")),
            ("Finished, note error: connection refused during smoke check.", Some("ok\n")),
            ("Done.", Some("ERROR: schema mismatch\n")),
            ("Could not verify the daemon endpoint.", Some("5 passed\n")),
            ("Unable to run the full benchmark suite here.", Some("5 passed\n")),
            ("This is a partial implementation of the spec.", Some("5 passed\n")),
            ("Done.", Some("0 passed, 4 skipped in 0.4s\n")),
            ("Done.", Some("1 failed, 4 skipped in 0.4s\n")),
            ("Done.", Some("10 passed, 1 failed, 4 skipped in 0.4s\n")),
            ("Done.", Some("10 passed, 2 errors, 4 skipped in 0.4s\n")),
            ("Done; skipped tests in integration suite.", Some("10 passed\n")),
            ("Done; skipped verification.", Some("10 passed\n")),
            ("Done.", Some("269 passed, 4 skipped\nskipped verification\n")),
            ("Done.", Some("test result: ok. 10 passed; 0 failed; 3 ignored\n")),
            ("2 tests are broken after the refactor.", Some("ok\n")),
            ("Done.", Some("Completed with 2 errors\n")),
            ("Done.", Some("Traceback (most recent call last):\n  File \"x.py\", line 1\n")),
            ("Done, but integration tests were not verified.", Some("5 passed\n")),
        ] {
            assert!(
                !author_reported_no_caveats(msg, out),
                "expected caveat detected: msg={msg:?} out={out:?}"
            );
        }
    }

    #[test]
    fn collect_author_audit_ignores_tier1_obs_prune_without_destructive_compaction() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let data = std::env::temp_dir().join(format!("openmax-obs-prune-audit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();

        let make_session = || -> String {
            let sid = open_max_core::sessions::create(&core, data.display().to_string()).unwrap().id;
            for i in 0..5 {
                open_max_core::sessions::append_usage(
                    &core,
                    &sid,
                    &open_max_core::sessions::TokenUsage {
                        ts: (i + 1) as u64,
                        prompt_tokens: 4_000,
                        completion_tokens: 200,
                        cached_tokens: None,
                        cache_write_tokens: None,
                    },
                );
            }
            let events = format!(
                "{}\n{}\n{}\n{}\n{}\n",
                json!({"type": "tool_start", "call_id": "e1", "name": "write_file", "args": {"path": "app.py", "content": "x = 1\n"}}),
                json!({"type": "tool_end", "call_id": "e1", "ok": true, "output": "ok"}),
                json!({"type": "compacted", "tokens_before": 90_000, "tokens_after": 60_000, "compacted_messages": 3}),
                json!({"type": "tool_start", "call_id": "e2", "name": "bash", "args": {"command": "pytest -q"}}),
                json!({"type": "tool_end", "call_id": "e2", "ok": true, "output": "269 passed, 4 skipped, 1 xfailed\n"}),
            );
            std::fs::write(data.join("sessions").join(format!("{sid}.events.jsonl")), events).unwrap();
            sid
        };

        let obs_stub = open_max_core::types::ChatMessage::tool(
            "r1",
            "[read_file output elided (~18 KB) to save context; re-run if needed]",
        );
        let final_msg = open_max_core::types::ChatMessage::assistant(
            Some("Verified with pytest (269 passed, 4 skipped, 1 xfailed).".into()),
            None,
        );

        // Tier-1 obs-prune stub only (no compaction.jsonl record, no digest message) -> compactions == 0.
        let sid_obs = make_session();
        let obs_only_msgs = vec![obs_stub.clone(), final_msg.clone()];
        let stats_obs = collect_author_audit(&core, &sid_obs, &obs_only_msgs).0.unwrap();
        assert_eq!(stats_obs.compactions, 0);
        assert!(stats_obs.can_skip_clean_verified(None, &[]), "{stats_obs:?}");

        // Real destructive compaction digest present -> compactions >= 1 (blocks clean skip).
        let digest = open_max_core::types::ChatMessage::user("[context note: 12 earlier messages were compacted]");
        let digest_msgs = vec![digest, obs_stub.clone(), final_msg.clone()];
        let stats_digest = collect_author_audit(&core, &sid_obs, &digest_msgs).0.unwrap();
        assert!(stats_digest.compactions >= 1);
        assert!(!stats_digest.can_skip_clean_verified(None, &[]), "{stats_digest:?}");

        // Committed compaction record present -> compactions >= 1 even without digest in slice.
        let sid_committed = make_session();
        let rec = open_max_core::sessions::CompactionRecord {
            ts: 1,
            message_count: 12,
            tools: vec!["read_file".into()],
            paths: vec!["app.py".into()],
            user_snippets: vec!["fix app".into()],
            prompts: Vec::new(),
            prompts_omitted: 0,
            digest: "[context note: 12 earlier messages were compacted]".into(),
        };
        std::fs::write(
            data.join("sessions").join(format!("{sid_committed}.compaction.jsonl")),
            format!("{}\n", serde_json::to_string(&rec).unwrap()),
        )
        .unwrap();
        let stats_committed = collect_author_audit(&core, &sid_committed, &obs_only_msgs).0.unwrap();
        assert!(stats_committed.compactions >= 1);
        assert!(!stats_committed.can_skip_clean_verified(None, &[]), "{stats_committed:?}");

        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn collect_author_audit_gates_long_clean_verified_skip_on_evidence_and_caveats() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let data = std::env::temp_dir().join(format!("openmax-long-skip-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();

        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, output: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": output}),
            )
        };
        let make_45_req_session = |events: &str| -> String {
            let sid = open_max_core::sessions::create(&core, data.display().to_string()).unwrap().id;
            for i in 0..45 {
                open_max_core::sessions::append_usage(
                    &core,
                    &sid,
                    &open_max_core::sessions::TokenUsage {
                        ts: (i + 1) as u64,
                        prompt_tokens: 2_000,
                        completion_tokens: 150,
                        cached_tokens: None,
                        cache_write_tokens: None,
                    },
                );
            }
            std::fs::write(data.join("sessions").join(format!("{sid}.events.jsonl")), events).unwrap();
            sid
        };

        let base_events = format!(
            "{}{}",
            ev_pair("e1", "write_file", json!({"path": "app.py", "content": "x = 1\n"}), true, "ok"),
            ev_pair("e2", "bash", json!({"command": "pytest -q"}), true, "14 passed in 0.21s\n"),
        );
        let clean_msgs = vec![open_max_core::types::ChatMessage::assistant(
            Some("Implemented fix and verified with pytest (14 passed, 0 failed).".into()),
            None,
        )];
        let caveat_msgs = vec![open_max_core::types::ChatMessage::assistant(
            Some("Implemented fix, though 2 tests failed in the optional suite.".into()),
            None,
        )];

        // (a) Clean 45-req run with 0 cuts, 0 compactions, 0 images, unmasked passing pytest,
        // and clean final summary -> skips cleanly.
        let sid_clean = make_45_req_session(&base_events);
        let (stats_clean, _) = collect_author_audit(&core, &sid_clean, &clean_msgs);
        let stats_clean = stats_clean.expect("45 usage entries recorded");
        assert_eq!(stats_clean.requests, 45);
        assert!(stats_clean.can_skip_clean_verified(None, &[]), "{stats_clean:?}");

        // (b1) Same 45-req run with a caveat in the final message -> does NOT skip.
        let (stats_caveat, _) = collect_author_audit(&core, &sid_clean, &caveat_msgs);
        assert!(!stats_caveat.unwrap().can_skip_clean_verified(None, &[]));

        // (b2) 45-req run with 1 recovered cut skips cleanly; 2 cuts do NOT skip.
        let cut_note = json!({"type": "harness_note", "call_id": "", "text": "[reply cut: it reached max_tokens (4096)]"});
        let one_cut_events = format!("{base_events}{cut_note}\n");
        let sid_one_cut = make_45_req_session(&one_cut_events);
        assert!(collect_author_audit(&core, &sid_one_cut, &clean_msgs).0.unwrap().can_skip_clean_verified(None, &[]));
        let two_cut_events = format!("{base_events}{cut_note}\n{cut_note}\n");
        let sid_two_cuts = make_45_req_session(&two_cut_events);
        assert!(!collect_author_audit(&core, &sid_two_cuts, &clean_msgs).0.unwrap().can_skip_clean_verified(None, &[]));

        // (b3) 45-req run with 1 compaction -> does NOT skip.
        let compact_events = format!(
            "{base_events}{}\n",
            json!({"type": "compacted", "tokens_before": 90000, "tokens_after": 20000, "compacted_messages": 12}),
        );
        let sid_compact = make_45_req_session(&compact_events);
        assert!(
            !collect_author_audit(&core, &sid_compact, &clean_msgs)
                .0
                .unwrap()
                .can_skip_clean_verified(None, &[])
        );

        // (b4) 45-req run with 1 image -> does NOT skip (> 16 reqs require images == 0).
        let img_events = format!(
            "{base_events}{}\n",
            json!({"type": "tool_end", "call_id": "img1", "ok": true, "output": "plot.png: image/png, 10x10, 40 bytes, shown to you as an image"}),
        );
        let sid_img = make_45_req_session(&img_events);
        assert!(!collect_author_audit(&core, &sid_img, &clean_msgs).0.unwrap().can_skip_clean_verified(None, &[]));

        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn author_verification_extraction_tracks_post_edit_checks_and_bounds_summary() {
        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, output: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": output}),
            )
        };

        // 1. Edit followed by passing non-inspect bash check -> verified + summary captured.
        let passing_log = format!(
            "{}{}",
            ev_pair("c1", "write_file", json!({"path": "app.py", "content": "x=1"}), true, "wrote app.py"),
            ev_pair("c2", "bash", json!({"command": "pytest -q"}), true, "3 passed in 0.12s\n"),
        );
        let (verified, summary) = inspect_author_verification(&passing_log, &[]);
        assert!(verified, "passing post-edit pytest must mark verified");
        let summary = summary.expect("last check summary present");
        assert!(summary.contains("Command: pytest -q"), "{summary}");
        assert!(summary.contains("Status: passed"), "{summary}");
        assert!(summary.contains("3 passed in 0.12s"), "{summary}");

        // 2. Trailing shallow inspect (`git status`) after passing check preserves verified + summary.
        let with_status = format!(
            "{passing_log}{}",
            ev_pair("c3", "bash", json!({"command": "git status"}), true, "On branch main\n"),
        );
        let (verified, summary) = inspect_author_verification(&with_status, &[]);
        assert!(verified, "passing git status after check must keep verified");
        assert!(summary.as_deref().is_some_and(|s| s.contains("Command: pytest -q")), "{summary:?}");

        // 3. Edit followed ONLY by shallow inspect (`cat`) or pure bash edit -> unverified, no check summary.
        let inspect_only = format!(
            "{}{}",
            ev_pair("c1", "write_file", json!({"path": "out.txt", "content": "one\n"}), true, "wrote out.txt"),
            ev_pair("c2", "bash", json!({"command": "cat out.txt"}), true, "one\n"),
        );
        assert_eq!(inspect_author_verification(&inspect_only, &[]), (false, None));
        let pure_bash_edit = ev_pair("c1", "bash", json!({"command": "printf 'one\\n' > out.txt"}), true, "");
        assert_eq!(inspect_author_verification(&pure_bash_edit, &[]), (false, None));

        // 4. Trailing edit after a passing check invalidates verification.
        let edit_after_check = format!(
            "{passing_log}{}",
            ev_pair("c3", "edit_file", json!({"path": "app.py", "edits": []}), true, "edited"),
        );
        let (verified, summary) = inspect_author_verification(&edit_after_check, &[]);
        assert!(!verified, "edit after check must invalidate verification");
        assert!(summary.is_some(), "last check summary still available for checker");

        // 5. Trailing failing bash (even shallow inspect) invalidates verification.
        let fail_after_check = format!(
            "{passing_log}{}",
            ev_pair("c3", "bash", json!({"command": "cat missing.txt"}), false, "exit code 1\ncat: missing.txt: No such file\n"),
        );
        assert!(!inspect_author_verification(&fail_after_check, &[]).0);

        // 6. Failing check command records Status: failed and keeps verified = false.
        let failing_check = format!(
            "{}{}",
            ev_pair("c1", "write_file", json!({"path": "app.py", "content": "x=1"}), true, "ok"),
            ev_pair("c2", "bash", json!({"command": "pytest -q"}), false, "exit code 1\nFAILED test_core\n"),
        );
        let (verified, summary) = inspect_author_verification(&failing_check, &[]);
        assert!(!verified);
        let summary = summary.expect("failed check summary recorded");
        assert!(summary.contains("Status: failed") && summary.contains("FAILED test_core"), "{summary}");

        // 7. Masked checks (`|| true`, non-failfast `; echo` / newline after ANY check,
        // pipe without pipefail including `| jq` / `| grep -v` / `| head` / `| tail` / `| cat`)
        // do not mark verified, while `set -e` / `&&` / `|| exit 1` / `set -o pipefail` /
        // `set -euo pipefail`, separate post-`&&` inspection pipes, final-stage `cmp` pipes,
        // and heredoc verification scripts (`python3 - <<'EOF'`, `uv run python3 - <<'EOF'`) do.
        for masked_cmd in [
            "pytest || true",
            "pytest -q; echo done",
            "pytest -q\necho done",
            "python3 -c 'import sys; sys.exit(1)'; echo done",
            "cargo test; git status",
            "pytest -q && echo ok; echo after",
            "sh -c 'pytest -q; echo done'",
            "sh -c 'pytest -q'; echo done",
            "diff a b; echo done",
            "pytest | head",
            "pytest | cat",
            "pytest | tail -n 10",
            "pytest | grep -q passed",
            "pytest | grep -v DeprecationWarning",
            "python3 -c 'import sys; print(\"{}\"); sys.exit(1)' | jq .",
            "pytest | tee /tmp/test.log",
            "pytest -q || echo failed",
        ] {
            let log = format!(
                "{}{}",
                ev_pair("c1", "write_file", json!({"path": "a", "content": "1"}), true, "ok"),
                ev_pair("c2", "bash", json!({"command": masked_cmd}), true, "ok\n"),
            );
            assert!(!inspect_author_verification(&log, &[]).0, "masked check must not verify: {masked_cmd}");
        }
        for unmasked_cmd in [
            "set -o pipefail; pytest | tail -n 5",
            "set -o pipefail; pytest 2>&1 | grep -v DeprecationWarning",
            "set -o pipefail; python3 run.py | jq -e '.ok'",
            "set -euo pipefail; pytest -q | tail -n 5; echo done",
            "set -e; pytest -q; echo done",
            "set -e; pytest -q; ls -la",
            "pytest -q && echo done",
            "pytest -q && cat summary.txt | head -n 20",
            "cargo test && ls -la | wc -l",
            "pytest -q || exit 1; echo done",
            "pytest -q > /tmp/test.log",
            "set -o pipefail; pytest -q | tee /tmp/test.log",
            "cat out | decomp | cmp - ref",
            "set -o pipefail; cat out | ./decomp | cmp - ref",
            "python3 - <<'EOF'\nassert 1 + 1 == 2\nEOF",
            "python3 <<'EOF'\nassert True\nEOF",
            "uv run python3 - <<'EOF'\nassert True\nEOF",
            "node - <<'EOF'\nconsole.log('ok')\nEOF",
            "perl - <<'EOF'\nexit 0;\nEOF",
            "ruby - <<'EOF'\nexit 0\nEOF",
            "npm test",
            "npm run build",
            "uv run pytest -q",
            "cargo clippy",
            "cargo +nightly test",
            "cargo +1.97.0 clippy --workspace --all-targets -- -D warnings",
            "go test ./...",
            "cat out.txt | grep -q ok",
        ] {
            let log = format!(
                "{}{}",
                ev_pair("c1", "write_file", json!({"path": "a", "content": "1"}), true, "ok"),
                ev_pair("c2", "bash", json!({"command": unmasked_cmd}), true, "5 passed\n"),
            );
            assert!(inspect_author_verification(&log, &[]).0, "unmasked verification must verify: {unmasked_cmd}");
        }

        // 7b. Package installs, downloads, and non-verification commands never count as verification.
        for non_check_cmd in [
            "npm install",
            "npm ci",
            "yarn add lodash",
            "pnpm install",
            "bun install",
            "pip install requests",
            "pip3 install -r requirements.txt",
            "python3 -m pip install pytest",
            "python3 -m venv .venv",
            "python3 --version",
            "python3 -",
            "python3 --version <<'EOF'\nhi\nEOF",
            "uv sync",
            "uv pip install pytest",
            "uv run pip install pytest",
            "poetry install",
            "cargo fetch",
            "cargo add serde",
            "cargo +nightly add serde",
            "make install",
            "make clean",
            "curl -s https://example.com",
            "tar -xzf archive.tar.gz",
            "git push origin main",
        ] {
            let log = format!(
                "{}{}",
                ev_pair("c1", "write_file", json!({"path": "a", "content": "1"}), true, "ok"),
                ev_pair("c2", "bash", json!({"command": non_check_cmd}), true, "ok\n"),
            );
            assert_eq!(
                inspect_author_verification(&log, &[]),
                (false, None),
                "non-verification command must not verify or record check summary: {non_check_cmd}"
            );
        }

        // 7c. Test/build commands redirecting or tee-ing into a workspace file overwrite
        // workspace state and must never mark the run verified.
        for overwrite_cmd in [
            "pytest > out.txt",
            "cargo test > result.log",
            "npm test > report.json",
            "set -o pipefail; pytest | tee out.txt",
            "uv run python3 -c \"open('a.txt', 'w').write('x')\"",
            "python3 - <<'EOF'\nopen('a.txt', 'w').write('x')\nEOF",
            "uv run python3 - <<'EOF'\nopen('a.txt', 'w').write('x')\nEOF",
            "npx node - <<'EOF'\nrequire('fs').writeFileSync('a.txt', 'x')\nEOF",
        ] {
            let log = format!(
                "{}{}",
                ev_pair("c1", "write_file", json!({"path": "a", "content": "1"}), true, "ok"),
                ev_pair("c2", "bash", json!({"command": overwrite_cmd}), true, "ok\n"),
            );
            assert!(
                !inspect_author_verification(&log, &[]).0,
                "workspace-mutating test command must not mark verified: {overwrite_cmd}"
            );
        }
        assert_eq!(
            classify_author_bash("uv run python3 - <<'EOF'\nopen('a.txt', 'w').write('x')\nEOF"),
            (true, false, false),
            "wrapped mutating heredoc must classify as workspace edit"
        );

        // 8. Messages-only fallback works when events log has no paired tool events, and long command/output are bounded.
        let long_cmd = format!("python3 -c '{}'", "a".repeat(300));
        let long_out = format!("{}TAIL_MARKER_END", "x".repeat(900));
        let msgs = vec![
            open_max_core::types::ChatMessage::assistant(
                None,
                Some(vec![open_max_core::types::ToolCall {
                    id: "m1".into(),
                    kind: "function".into(),
                    function: open_max_core::types::ToolCallFunction {
                        name: "bash".into(),
                        arguments: json!({"command": long_cmd}).to_string(),
                    },
                    extra_content: None,
                }]),
            ),
            open_max_core::types::ChatMessage::tool("m1", long_out),
        ];
        let (verified, summary) = inspect_author_verification("", &msgs);
        assert!(verified, "messages fallback detects passing check");
        let summary = summary.expect("summary present");
        let cmd_line = summary.lines().next().unwrap();
        assert!(cmd_line.starts_with("Command: ") && cmd_line.ends_with("..."), "{cmd_line}");
        assert!(cmd_line.chars().count() <= "Command: ".len() + LAST_CHECK_CMD_CHARS + 3, "{cmd_line}");
        assert!(summary.contains("...\n") && summary.ends_with("TAIL_MARKER_END"), "{summary}");
    }

    /// Graphify finding: when opening the recovery session fails, clean-slate
    /// recovery MUST restore Attempt 1 immediately instead of scoring the empty
    /// reset tree (which might pass checks that Attempt 1 broke) and discarding
    /// Attempt 1's repaired workspace.
    #[tokio::test]
    async fn clean_slate_recovery_restores_attempt1_when_session_launch_fails() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("openmax-rec-launch-fail-{}-{nanos}", std::process::id()));
        let project = base.join("proj");
        let data = base.join("data");
        let kept = data.join("checks").join("t1");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&kept).unwrap();

        // Clean initial workspace PASSES `grep -q ok a.txt`.
        std::fs::write(project.join("a.txt"), "ok\n").unwrap();
        let initial_tree = scan(&project, &[], MAX_FILES).unwrap();
        let initial_snap = Arc::new(snapshot(&project, initial_tree, kept.join("start-recovery/tree")).unwrap());
        let mut start_cleanup = Some(SnapshotCleanup::new(kept.join("start-recovery")));

        // Attempt 1 workspace FAILS `grep -q ok a.txt` (passed_1 = 0), but holds
        // repaired work in `repaired.txt` that must not be discarded.
        std::fs::write(project.join("a.txt"), "broken\n").unwrap();
        std::fs::write(project.join("repaired.txt"), "keep-attempt1\n").unwrap();

        let (core, mut rx) = Core::new(data.clone()).unwrap();
        let core = Arc::new(core);
        open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
        let author = open_max_core::sessions::create(&core, project.display().to_string()).unwrap().id;
        // Corrupt sessions/index.json so `sessions::create` fails when recovery tries to open Attempt 2.
        std::fs::write(data.join("sessions").join("index.json"), "{corrupt").unwrap();

        let args = HeadlessArgs {
            prompts: vec!["ensure a.txt has ok".into()],
            project: project.clone(),
            continue_session: false,
            session: None,
            json: false,
            second_look: true,
            check_options: CheckOptions::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };
        let failures: Vec<Failure> = vec![(
            json!({
                "quote": "ensure a.txt has ok",
                "command": "grep -q ok a.txt",
                "expected": "ok in a.txt",
                "observed": "broken",
                "kind": "fails"
            }),
            FailOutcome::Exited(1),
            "broken\n".into(),
        )];
        let authors = Mark::new(&kept, "t1-author".into());
        let checkers = Mark::new(&kept, "t1".into());
        let mut record = json!({});

        let code = run_clean_slate_recovery(
            &core,
            &mut rx,
            &args,
            &project,
            std::slice::from_ref(&data),
            &kept,
            "t1",
            &author,
            "ensure a.txt has ok",
            &failures,
            &failures,
            0,
            0,
            initial_snap,
            Ok(OutsideSnapshot::default()),
            &mut start_cleanup,
            &authors,
            &checkers,
            &mut record,
        )
        .await;

        assert_eq!(code, 0);
        assert_eq!(std::fs::read_to_string(project.join("repaired.txt")).unwrap(), "keep-attempt1\n");
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "broken\n");
        assert_eq!(record["recovery"]["launch_failed"], true, "{record}");
        assert_eq!(record["recovery"]["kept"], "attempt1", "{record}");
        assert!(record.get("recovery_re_run").is_none(), "must not score reset tree on launch failure: {record}");

        let _ = std::fs::remove_dir_all(base);
    }

    /// Greptile findings #3 & #6:
    /// - When a referenced outside-project deliverable cannot be safely snapshotted
    ///   (e.g. a directory in `/tmp`), recovery skips cleanly without touching the tree.
    /// - When restoring Attempt 1 fails (either during losing Attempt 2 restore or
    ///   fallback restore after a failed initial reset), recovery records the failed
    ///   paths, keeps the backup, sets `kept: "mixed"`, and returns non-zero (`1`).
    #[tokio::test]
    async fn clean_slate_recovery_skips_unrestorable_outside_and_fails_nonzero_on_restore_error() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("openmax-rec-restore-err-{}-{nanos}", std::process::id()));
        let project = base.join("proj");
        let data = base.join("data");
        let kept = data.join("checks").join("t2");
        let outside_dir = std::env::temp_dir().join(format!("openmax-outside-unrestorable-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        // 1. Un-snapshottable outside directory in /tmp skips recovery cleanly.
        let strict_map: BTreeMap<PathBuf, bool> = [(outside_dir.clone(), true)].into_iter().collect();
        let outside_res = snapshot_outside_paths(&strict_map, &kept.join("start-outside"));
        assert!(outside_res.is_err(), "directory in /tmp must refuse snapshot: {outside_res:?}");

        std::fs::write(project.join("a.txt"), "initial\n").unwrap();
        let initial_tree = scan(&project, &[], MAX_FILES).unwrap();
        let initial_snap = Arc::new(snapshot(&project, initial_tree, kept.join("start-recovery/tree")).unwrap());
        let mut start_cleanup = Some(SnapshotCleanup::new(kept.join("start-recovery")));
        std::fs::write(project.join("a.txt"), "attempt1\n").unwrap();

        let (core, mut rx) = Core::new(data.clone()).unwrap();
        let core = Arc::new(core);
        open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
        let author = open_max_core::sessions::create(&core, project.display().to_string()).unwrap().id;
        let args = HeadlessArgs {
            prompts: vec![format!("write into {}", outside_dir.display())],
            project: project.clone(),
            continue_session: false,
            session: None,
            json: false,
            second_look: true,
            check_options: CheckOptions::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };
        let failures: Vec<Failure> = vec![(
            json!({
                "quote": "write into",
                "command": "false",
                "expected": "pass",
                "observed": "fail",
                "kind": "fails"
            }),
            FailOutcome::Exited(1),
            "fail\n".into(),
        )];
        let authors = Mark::new(&kept, "t2-author".into());
        let checkers = Mark::new(&kept, "t2".into());
        let mut record = json!({});

        let skip_code = run_clean_slate_recovery(
            &core,
            &mut rx,
            &args,
            &project,
            std::slice::from_ref(&data),
            &kept,
            "t2",
            &author,
            &args.prompts[0],
            &failures,
            &failures,
            0,
            0,
            initial_snap.clone(),
            outside_res,
            &mut start_cleanup,
            &authors,
            &checkers,
            &mut record,
        )
        .await;
        assert_eq!(skip_code, 0);
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "attempt1\n");
        assert!(record["recovery"]["skipped"].as_str().is_some(), "{record}");
        assert_eq!(record["recovery"]["kept"], "attempt1", "{record}");

        // 2. OutsideSnapshot::restore returns failed paths when parent becomes a regular file (ENOTDIR, fails even as root).
        let sub_dir = outside_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let report = sub_dir.join("report.json");
        std::fs::write(&report, "{\"v\":1}\n").unwrap();
        let snap_outside = snapshot_outside_paths(
            &[(report.clone(), true)].into_iter().collect(),
            &kept.join("outside-snap"),
        )
        .unwrap();
        // Replace `sub` directory with a regular file so restoring `sub/report.json` fails cleanly with ENOTDIR.
        std::fs::remove_dir_all(&sub_dir).unwrap();
        std::fs::write(&sub_dir, "blocking-file").unwrap();
        let failed = snap_outside.restore();
        assert_eq!(failed, vec![report.display().to_string()]);

        // 3. Fallback restore after failed initial reset: delete initial_snap's backup for `a.txt`
        // so initial reset fails, and verify fallback restore succeeds cleanly (returning attempt1_code)
        // when Attempt 1 is restorable, and fails non-zero (1, kept: "mixed") when restore fails.
        std::fs::remove_file(initial_snap.copy.join("a.txt")).unwrap();
        let mut record_reset = json!({});
        let reset_code = run_clean_slate_recovery(
            &core,
            &mut rx,
            &args,
            &project,
            std::slice::from_ref(&data),
            &kept,
            "t2-reset",
            &author,
            "plain task",
            &failures,
            &failures,
            0,
            0,
            initial_snap.clone(),
            Ok(OutsideSnapshot::default()),
            &mut start_cleanup,
            &authors,
            &checkers,
            &mut record_reset,
        )
        .await;
        assert_eq!(reset_code, 0, "{record_reset}");
        assert_eq!(record_reset["recovery"]["skipped"], "initial_reset_failed", "{record_reset}");
        assert_eq!(record_reset["recovery"]["kept"], "attempt1", "{record_reset}");

        let _ = std::fs::remove_dir_all(base);
        let _ = std::fs::remove_dir_all(outside_dir);
    }

    /// Greptile P1: `OutsideSnapshot::restore` must NEVER overwrite unrelated
    /// files when Attempt 2 replaces a tracked outside file with a hard link
    /// (to a different-content or same-content victim) or replaces an
    /// intermediate parent directory with a symlink (for both `File` and
    /// `Absent` entries).
    #[cfg(unix)]
    #[test]
    fn outside_snapshot_restore_never_overwrites_hardlink_or_symlink_parent_targets() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("openmax-outside-link-safety-{}-{nanos}", std::process::id()));
        let backup_dir = root.join("backups");
        let work_dir = root.join("output");
        let victim_dir = root.join("victim");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&victim_dir).unwrap();

        // 1. Hard-link replacement (different content AND same content):
        // rollback replaces the tracked path with a fresh inode without
        // mutating the hard-link victim inode.
        let report = work_dir.join("report.json");
        let same_report = work_dir.join("same.json");
        std::fs::write(&report, "{\"v\":1}\n").unwrap();
        std::fs::write(&same_report, "{\"v\":1}\n").unwrap();
        let snap = snapshot_outside_paths(
            &[(report.clone(), true), (same_report.clone(), true)].into_iter().collect(),
            &backup_dir.join("hardlink"),
        )
        .unwrap();

        let victim_diff = victim_dir.join("victim-diff.txt");
        let victim_same = victim_dir.join("victim-same.txt");
        std::fs::write(&victim_diff, "PRECIOUS_VICTIM_CONTENT\n").unwrap();
        std::fs::write(&victim_same, "{\"v\":1}\n").unwrap();
        std::fs::remove_file(&report).unwrap();
        std::fs::remove_file(&same_report).unwrap();
        std::fs::hard_link(&victim_diff, &report).unwrap();
        std::fs::hard_link(&victim_same, &same_report).unwrap();

        let failed = snap.restore();
        assert!(failed.is_empty(), "hard-link rollback should succeed cleanly: {failed:?}");
        assert_eq!(std::fs::read_to_string(&report).unwrap(), "{\"v\":1}\n");
        assert_eq!(
            std::fs::read_to_string(&victim_diff).unwrap(),
            "PRECIOUS_VICTIM_CONTENT\n",
            "rollback must NEVER truncate or overwrite hard-link victim"
        );
        assert_ne!(
            file_id(&std::fs::symlink_metadata(&same_report).unwrap()),
            file_id(&std::fs::symlink_metadata(&victim_same).unwrap()),
            "same-content hard-link swap must be decoupled to a fresh inode"
        );

        // 2. Parent directory replaced by a symlink (File entry):
        // rollback refuses to traverse the symlink, leaves victim_dir/report.json
        // untouched, and reports the tracked path as failed.
        let symlink_sub = root.join("sub_file");
        std::fs::create_dir_all(&symlink_sub).unwrap();
        let tracked_in_sub = symlink_sub.join("report.json");
        std::fs::write(&tracked_in_sub, "{\"saved\":true}\n").unwrap();
        let snap_parent = snapshot_outside_paths(
            &[(tracked_in_sub.clone(), true)].into_iter().collect(),
            &backup_dir.join("symlink-parent"),
        )
        .unwrap();
        let victim_in_dir = victim_dir.join("report.json");
        std::fs::write(&victim_in_dir, "UNRELATED_VICTIM_IN_DIR\n").unwrap();
        std::fs::remove_dir_all(&symlink_sub).unwrap();
        std::os::unix::fs::symlink(&victim_dir, &symlink_sub).unwrap();

        let failed_parent = snap_parent.restore();
        assert_eq!(
            failed_parent,
            vec![tracked_in_sub.display().to_string()],
            "symlinked parent directory must fail restore"
        );
        assert_eq!(
            std::fs::read_to_string(&victim_in_dir).unwrap(),
            "UNRELATED_VICTIM_IN_DIR\n",
            "rollback must NEVER write through a symlinked parent directory"
        );

        // 3. Parent directory replaced by a symlink (Absent entry):
        // rollback refuses to delete victim_dir/keep.txt through the symlink
        // and reports the tracked path as failed.
        let absent_sub = root.join("sub_absent");
        std::fs::create_dir_all(&absent_sub).unwrap();
        let tracked_absent = absent_sub.join("keep.txt");
        let snap_absent = snapshot_outside_paths(
            &[(tracked_absent.clone(), true)].into_iter().collect(),
            &backup_dir.join("symlink-absent"),
        )
        .unwrap();
        let victim_keep = victim_dir.join("keep.txt");
        std::fs::write(&victim_keep, "DO_NOT_DELETE\n").unwrap();
        std::fs::remove_dir_all(&absent_sub).unwrap();
        std::os::unix::fs::symlink(&victim_dir, &absent_sub).unwrap();

        let failed_absent = snap_absent.restore();
        assert_eq!(
            failed_absent,
            vec![tracked_absent.display().to_string()],
            "symlinked parent directory on Absent entry must fail restore"
        );
        assert_eq!(
            std::fs::read_to_string(&victim_keep).unwrap(),
            "DO_NOT_DELETE\n",
            "Absent rollback must NEVER delete through a symlinked parent directory"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn checker_settings_guard_caps_and_restores_max_tokens() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let data = std::env::temp_dir().join(format!("openmax-check-guard-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let default_mt = open_max_core::config::Settings::default().max_tokens;
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = "https://api.example/v1".into();
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(128_000);
            s.reasoning_effort = Some(ReasoningEffort::High);
            s.max_tokens = default_mt;
        }

        // Default max_tokens (4,096) stays UNPINNED across Low, Medium, Minimal, None,
        // and fast_path so `providers::reply_asks` starts at the 4,096 soft checkpoint
        // while preserving CutState escalation (`reply_ceiling > max_tokens`).
        assert_eq!(CHECKER_MAX_TOKENS_LOW, 12_288);
        assert_eq!(CHECKER_MAX_TOKENS_MEDIUM, 24_576);
        assert_ne!(CHECKER_MAX_TOKENS_LOW, default_mt);
        assert_ne!(CHECKER_MAX_TOKENS_MEDIUM, default_mt);
        {
            let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS_FAST, Some(Some(ReasoningEffort::Low)), true);
            let s = core.settings.lock().unwrap().clone();
            assert_eq!(s.max_tokens, default_mt, "default max_tokens must stay unpinned on fast_path");
            let ep = open_max_core::providers::resolve_endpoint(&s, &core.data_dir).unwrap();
            assert_eq!(ep.max_tokens, 4_096);
            assert!(ep.reply_ceiling > ep.max_tokens, "CutState escalation must stay enabled: {ep:?}");
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt);

        for effort in [ReasoningEffort::Low, ReasoningEffort::Minimal, ReasoningEffort::None] {
            let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS, Some(Some(effort)), false);
            assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt, "{effort:?}");
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt);

        {
            let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS, Some(Some(ReasoningEffort::Medium)), false);
            let s = core.settings.lock().unwrap().clone();
            assert_eq!(s.max_tokens, default_mt, "default max_tokens must stay unpinned on Medium");
            let ep = open_max_core::providers::resolve_endpoint(&s, &core.data_dir).unwrap();
            assert_eq!(ep.max_tokens, 4_096);
            assert!(ep.reply_ceiling > ep.max_tokens, "CutState escalation must stay enabled on Medium: {ep:?}");
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt);

        // Smaller user-pinned max_tokens is respected and restored on drop (both Low and Medium).
        for (pin, effort, fast) in [
            (1_024, ReasoningEffort::Low, true),
            (8_192, ReasoningEffort::Low, true),
            (8_192, ReasoningEffort::Medium, false),
            (12_000, ReasoningEffort::Medium, false),
        ] {
            core.settings.lock().unwrap().max_tokens = pin;
            {
                let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS, Some(Some(effort)), fast);
                assert_eq!(core.settings.lock().unwrap().max_tokens, pin, "pin={pin} effort={effort:?}");
            }
            assert_eq!(core.settings.lock().unwrap().max_tokens, pin);
        }

        // Larger user-pinned max_tokens clamps to min(was_max_tokens, checker_cap) and restores on drop.
        core.settings.lock().unwrap().max_tokens = 65_536;
        {
            let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS_FAST, Some(Some(ReasoningEffort::Low)), true);
            assert_eq!(core.settings.lock().unwrap().max_tokens, CHECKER_MAX_TOKENS_LOW);
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, 65_536);
        {
            let _g = CheckerSettingsGuard::enter(&core, CHECK_REQUESTS, Some(Some(ReasoningEffort::Medium)), false);
            assert_eq!(core.settings.lock().unwrap().max_tokens, CHECKER_MAX_TOKENS_MEDIUM);
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, 65_536);

        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn handback_iterations_guard_caps_and_restores_iterations_and_max_tokens_without_touching_effort() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let data = std::env::temp_dir().join(format!("openmax-hb-guard-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let default_mt = open_max_core::config::Settings::default().max_tokens;
        {
            let mut s = core.settings.lock().unwrap();
            s.base_url = "https://api.example/v1".into();
            s.api_key = Some("test-key".into());
            s.model = "test-model".into();
            s.context_tokens = Some(128_000);
            s.max_agent_iterations = 300;
            s.reasoning_effort = Some(ReasoningEffort::High);
            s.max_tokens = default_mt;
        }

        // Hand-back #1 caps max_agent_iterations at HANDBACK_MAX_REQUESTS (8) and pins
        // default max_tokens (4,096) to HANDBACK_MAX_TOKENS (32,768) while leaving effort untouched.
        assert_eq!(HANDBACK_MAX_REQUESTS, 8);
        assert_eq!(REVERIFY_MAX_REQUESTS, 8);
        assert_eq!(HANDBACK_MAX_OUTPUT_TOKENS, 32_768);
        assert_eq!(HANDBACK_MAX_TOKENS, 32_768);
        assert_eq!(HANDBACK_LOW_MAX_TOKENS, 16_384);
        assert_ne!(HANDBACK_MAX_TOKENS, default_mt);
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            let s = core.settings.lock().unwrap().clone();
            assert_eq!(s.max_agent_iterations, HANDBACK_MAX_REQUESTS);
            assert_eq!(s.reasoning_effort, Some(ReasoningEffort::High));
            assert_eq!(s.max_tokens, HANDBACK_MAX_TOKENS);
            assert_eq!(s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap), Some(HANDBACK_MAX_OUTPUT_TOKENS as usize));
            let ep = open_max_core::providers::resolve_endpoint(&s, &core.data_dir).unwrap();
            assert_eq!(ep.max_tokens, HANDBACK_MAX_TOKENS);
            assert_eq!(ep.reply_ceiling, HANDBACK_MAX_TOKENS);
        }
        {
            let s = core.settings.lock().unwrap();
            assert_eq!(s.max_agent_iterations, 300);
            assert_eq!(s.reasoning_effort, Some(ReasoningEffort::High));
            assert_eq!(s.max_tokens, default_mt);
            assert!(s.max_agent_output_tokens.is_none());
        }

        // Low, Minimal, and None effort with default max_tokens cap per-request max_tokens at
        // HANDBACK_LOW_MAX_TOKENS (16,384, never 8,192), bounded by remaining cumulative output budget (32,768).
        for effort in [ReasoningEffort::Low, ReasoningEffort::Minimal, ReasoningEffort::None] {
            core.settings.lock().unwrap().reasoning_effort = Some(effort);
            {
                let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
                let s = core.settings.lock().unwrap().clone();
                assert_eq!(s.max_tokens, HANDBACK_LOW_MAX_TOKENS, "{effort:?} hb1");
                assert_eq!(s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap), Some(HANDBACK_MAX_OUTPUT_TOKENS as usize));
                let ep = open_max_core::providers::resolve_endpoint(&s, &core.data_dir).unwrap();
                assert_eq!(ep.max_tokens, HANDBACK_LOW_MAX_TOKENS);
                assert_eq!(ep.reply_ceiling, HANDBACK_LOW_MAX_TOKENS);
            }
            {
                let _g = HandbackIterationsGuard::enter_with_budget(
                    &core,
                    REVERIFY_MAX_REQUESTS,
                    handback_remaining_max_tokens(10_000),
                    (HANDBACK_MAX_OUTPUT_TOKENS - 10_000) as usize,
                    Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                );
                let s = core.settings.lock().unwrap();
                assert_eq!(s.max_tokens, HANDBACK_LOW_MAX_TOKENS, "{effort:?} hb2 >16k remaining");
                assert_eq!(s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap), Some(22_768));
            }
            {
                let _g = HandbackIterationsGuard::enter_with_budget(
                    &core,
                    REVERIFY_MAX_REQUESTS,
                    handback_remaining_max_tokens(20_000),
                    (HANDBACK_MAX_OUTPUT_TOKENS - 20_000) as usize,
                    Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                );
                let s = core.settings.lock().unwrap();
                assert_eq!(s.max_tokens, 12_768, "{effort:?} hb2 <16k remaining");
                assert_eq!(s.max_agent_output_tokens.as_ref().map(|(cap, _)| *cap), Some(12_768));
            }
            assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt);
            assert!(core.settings.lock().unwrap().max_agent_output_tokens.is_none());
        }
        core.settings.lock().unwrap().reasoning_effort = Some(ReasoningEffort::High);

        // Smaller user-pinned max_tokens (12,000 < 32,768) is preserved and restored on drop.
        core.settings.lock().unwrap().max_tokens = 12_000;
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_tokens, 12_000);
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, 12_000);

        // Larger user-pinned max_tokens (49,152 > 32,768) is capped down to 32,768 and restored on drop.
        core.settings.lock().unwrap().max_tokens = 49_152;
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_tokens, HANDBACK_MAX_TOKENS);
        }
        assert_eq!(core.settings.lock().unwrap().max_tokens, 49_152);
        core.settings.lock().unwrap().max_tokens = default_mt;

        // Hand-back #2 (reverify) shares the same AtomicUsize spent counter and restores all caps on drop.
        {
            let shared_spent = Arc::new(std::sync::atomic::AtomicUsize::new(20_000));
            let _g = HandbackIterationsGuard::enter_with_budget(
                &core,
                REVERIFY_MAX_REQUESTS,
                handback_remaining_max_tokens(20_000),
                HANDBACK_MAX_OUTPUT_TOKENS as usize,
                shared_spent,
            );
            let s = core.settings.lock().unwrap();
            assert_eq!(s.max_agent_iterations, REVERIFY_MAX_REQUESTS);
            assert_eq!(s.max_tokens, 12_768);
            let (cap, counter) = s.max_agent_output_tokens.as_ref().unwrap();
            assert_eq!(*cap, 32_768);
            assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 20_000);
        }
        assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 300);
        assert_eq!(core.settings.lock().unwrap().max_tokens, default_mt);
        assert!(core.settings.lock().unwrap().max_agent_output_tokens.is_none());

        // Remaining hand-back max_tokens never exceeds remaining budget and never collides with default 4,096.
        assert_eq!(handback_remaining_max_tokens(0), 32_768);
        assert_eq!(handback_remaining_max_tokens(20_000), 12_768);
        assert_eq!(handback_remaining_max_tokens(28_672), 4_095);
        assert_ne!(handback_remaining_max_tokens(28_672), default_mt);
        assert_eq!(handback_remaining_max_tokens(31_000), 1_768);

        // Larger user iteration cap (12 > 8) is capped down to HANDBACK_MAX_REQUESTS (8) and restored on drop.
        core.settings.lock().unwrap().max_agent_iterations = 12;
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_agent_iterations, HANDBACK_MAX_REQUESTS);
        }
        assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 12);

        // Smaller user cap is preserved (`min(user_cap, cap)`) and restored on drop.
        core.settings.lock().unwrap().max_agent_iterations = 9;
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_agent_iterations, HANDBACK_MAX_REQUESTS);
        }
        assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 9);
        {
            let _g = HandbackIterationsGuard::enter(&core, REVERIFY_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_agent_iterations, REVERIFY_MAX_REQUESTS);
        }
        assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 9);

        core.settings.lock().unwrap().max_agent_iterations = 5;
        {
            let _g = HandbackIterationsGuard::enter(&core, HANDBACK_MAX_REQUESTS);
            assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 5);
        }
        assert_eq!(core.settings.lock().unwrap().max_agent_iterations, 5);

        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn verified_handback_exit_code_normalizes_budget_stop_and_gates_second_handback() {
        // Every checked command actually ran and passed -> normalize 4 to 0.
        assert_eq!(verified_handback_exit_code(4, 2, 2, 0), 0);
        // Unverified / skipped / snapshot-failed re-runs keep still_failing empty but
        // passed < checked: must NOT turn exit 4 into success.
        assert_eq!(verified_handback_exit_code(4, 0, 2, 0), 4);
        assert_eq!(verified_handback_exit_code(4, 1, 2, 0), 4);
        assert_eq!(verified_handback_exit_code(4, 0, 0, 0), 4);
        assert_eq!(verified_handback_exit_code(4, 1, 2, 1), 4);
        assert_eq!(verified_handback_exit_code(0, 2, 2, 0), 0);
        assert_eq!(verified_handback_exit_code(0, 0, 2, 2), 0);
        assert_eq!(verified_handback_exit_code(1, 2, 2, 0), 1);
        assert_eq!(verified_handback_exit_code(3, 2, 2, 0), 3);

        assert!(allows_second_handback(0));
        assert!(!allows_second_handback(4));
        assert!(!allows_second_handback(1));
        assert!(!allows_second_handback(2));
        assert!(!allows_second_handback(3));
    }

    #[test]
    fn collect_outside_files_filters_preexisting_system_and_unrequested_tmp_scratch() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("openmax-outside-filter-{}-{nanos}", std::process::id()));
        let proj = base.join("proj");
        let data = base.join("data");
        let scratch_dir = base.join("scratch");
        let kept = data.join("checks").join("t-outside");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&scratch_dir).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(proj.join("app.py"), "x = 1\n").unwrap();

        let (core, _rx) = Core::new(data.clone()).unwrap();
        let skip = vec![data.clone()];

        let make_session = |events: &str, reqs: usize| -> String {
            let sid = open_max_core::sessions::create(&core, proj.display().to_string()).unwrap().id;
            for i in 0..reqs {
                open_max_core::sessions::append_usage(
                    &core,
                    &sid,
                    &open_max_core::sessions::TokenUsage {
                        ts: (i + 1) as u64,
                        prompt_tokens: 1_000,
                        completion_tokens: 100,
                        cached_tokens: None,
                        cache_write_tokens: None,
                    },
                );
            }
            std::fs::write(data.join("sessions").join(format!("{sid}.events.jsonl")), events).unwrap();
            sid
        };

        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, output: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": output}),
            )
        };

        let bash_msg = |id: &str, cmd: &str, out: &str| {
            vec![
                open_max_core::types::ChatMessage::assistant(
                    None,
                    Some(vec![open_max_core::types::ToolCall {
                        id: id.into(),
                        kind: "function".into(),
                        function: open_max_core::types::ToolCallFunction {
                            name: "bash".into(),
                            arguments: json!({"command": cmd}).to_string(),
                        },
                        extra_content: None,
                    }]),
                ),
                open_max_core::types::ChatMessage::tool(id, out),
            ]
        };

        // 1. Pre-existing read-only system file (/etc/hosts) and stale pre-existing file
        // (mtime older than started_at - 10s) referenced by `cat` in author messages/events
        // are NOT included in outside_files and do NOT block clean-verified skip.
        let old_file = scratch_dir.join("preexisting.log");
        std::fs::write(&old_file, "old log\n").unwrap();
        let stale_mtime = SystemTime::now().checked_sub(Duration::from_secs(120)).unwrap();
        std::fs::File::options().write(true).open(&old_file).unwrap().set_modified(stale_mtime).unwrap();

        let mut begun_stale = start(&proj, &skip).unwrap();
        let cat_old_cmd = format!("cat {}", old_file.display());
        let events_stale = format!(
            "{}{}{}",
            ev_pair("c1", "write_file", json!({"path": "app.py", "content": "x = 2\n"}), true, "ok"),
            ev_pair("c2", "bash", json!({"command": cat_old_cmd}), true, "old log\n"),
            ev_pair("c3", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
        );
        let sid_stale = make_session(&events_stale, 4);
        let msgs_stale = bash_msg("c2", &cat_old_cmd, "old log\n");
        let task_mentions_tmp_dir = format!("Inspect logs under {} and fix app.py", scratch_dir.display());
        let (stale_dirs, stale_trunc) = snapshot_task_outside_dirs(&task_mentions_tmp_dir, &proj, &skip);
        begun_stale.outside_dirs = stale_dirs;
        begun_stale.outside_dirs_truncated = stale_trunc;
        let outside_stale = collect_outside_files(
            &core,
            &proj,
            &skip,
            &sid_stale,
            &task_mentions_tmp_dir,
            &msgs_stale,
            begun_stale.started_at,
            &begun_stale.outside_dirs,
        );
        assert!(outside_stale.is_empty(), "pre-existing stale file must be excluded: {outside_stale:?}");
        let mark = Mark::new(&kept, "t-outside-author".into());
        let left_stale = end(
            &core,
            &proj,
            &skip,
            &begun_stale,
            &mark,
            &sid_stale,
            task_mentions_tmp_dir,
            kept.join("snap-stale"),
        )
        .unwrap();
        assert!(left_stale.outside_files.is_empty(), "{:?}", left_stale.outside_files);
        assert!(
            left_stale
                .author_stats
                .is_some_and(|s| s.can_skip_clean_verified(None, &left_stale.outside_files)),
            "pre-existing file read must not block clean-verified skip: {:?}",
            left_stale.author_stats
        );

        #[cfg(unix)]
        if let Ok(hosts_meta) = std::fs::symlink_metadata("/etc/hosts") {
            if hosts_meta.file_type().is_file() {
                let hosts_mtime = hosts_meta.modified().unwrap();
                let hosts_ctime = metadata_ctime(&hosts_meta).unwrap_or(hosts_mtime);
                let after_hosts = SystemTime::now().max(hosts_mtime.max(hosts_ctime) + Duration::from_secs(60));
                let events_hosts = format!(
                    "{}{}{}",
                    ev_pair("h1", "write_file", json!({"path": "app.py", "content": "x = 3\n"}), true, "ok"),
                    ev_pair("h2", "bash", json!({"command": "cat /etc/hosts"}), true, "127.0.0.1 localhost\n"),
                    ev_pair("h3", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
                );
                let sid_hosts = make_session(&events_hosts, 5);
                let msgs_hosts = bash_msg("h2", "cat /etc/hosts", "127.0.0.1 localhost\n");
                let outside_hosts = collect_outside_files(
                    &core,
                    &proj,
                    &skip,
                    &sid_hosts,
                    "Fix app.py and verify tests pass",
                    &msgs_hosts,
                    after_hosts,
                    &[],
                );
                assert!(
                    outside_hosts.is_empty(),
                    "pre-existing /etc/hosts read must be excluded: {outside_hosts:?}"
                );
                let (stats, _) = collect_author_audit(&core, &sid_hosts, &msgs_hosts);
                assert!(
                    stats.is_some_and(|s| s.can_skip_clean_verified(None, &outside_hosts)),
                    "pre-existing /etc/hosts read must not block clean-verified skip: {stats:?}"
                );

                // Reading /etc/hosts as a source in `cp -p /etc/hosts ./hosts.bak` still excludes /etc/hosts.
                let events_cp_src = format!(
                    "{}{}",
                    ev_pair("hs1", "bash", json!({"command": "cp -p /etc/hosts ./hosts.bak"}), true, ""),
                    ev_pair("hs2", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
                );
                let sid_cp_src = make_session(&events_cp_src, 5);
                let msgs_cp_src = bash_msg("hs1", "cp -p /etc/hosts ./hosts.bak", "");
                let outside_cp_src = collect_outside_files(
                    &core,
                    &proj,
                    &skip,
                    &sid_cp_src,
                    "Fix app.py and verify tests pass",
                    &msgs_cp_src,
                    after_hosts,
                    &[],
                );
                assert!(
                    outside_cp_src.is_empty(),
                    "pre-existing /etc/hosts used as cp source must be excluded: {outside_cp_src:?}"
                );

                // 4. Freshly modified non-/tmp/ outside file (simulated fresh mtime where
                // started_at <= hosts_mtime) IS included in outside_files.
                let sim_started_before_hosts = hosts_mtime
                    .checked_sub(Duration::from_secs(5))
                    .unwrap_or(hosts_mtime);
                let outside_fresh_non_tmp = collect_outside_files(
                    &core,
                    &proj,
                    &skip,
                    &sid_hosts,
                    "Configure local host entries and verify",
                    &msgs_hosts,
                    sim_started_before_hosts,
                    &[],
                );
                assert!(
                    outside_fresh_non_tmp.iter().any(|entry| entry.starts_with("/etc/hosts (")),
                    "freshly modified non-/tmp/ outside file must be included: {outside_fresh_non_tmp:?}"
                );
            }
        }

        // 2. Author-created /tmp/... scratch file NOT mentioned in task is NOT included
        // in outside_files and does NOT block clean-verified skip.
        let begun_scratch = start(&proj, &skip).unwrap();
        let scratch_csv = scratch_dir.join("test.csv");
        std::fs::write(&scratch_csv, "a,b\n1,2\n").unwrap();
        let scratch_cmd = format!("printf 'a,b\\n1,2\\n' > {}", scratch_csv.display());
        let events_scratch = format!(
            "{}{}{}",
            ev_pair("s1", "write_file", json!({"path": "app.py", "content": "x = 4\n"}), true, "ok"),
            ev_pair("s2", "bash", json!({"command": scratch_cmd}), true, ""),
            ev_pair("s3", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
        );
        let sid_scratch = make_session(&events_scratch, 6);
        let msgs_scratch = bash_msg("s2", &scratch_cmd, "");
        let outside_scratch = collect_outside_files(
            &core,
            &proj,
            &skip,
            &sid_scratch,
            "Fix app.py and make sure pytest passes",
            &msgs_scratch,
            begun_scratch.started_at,
            &[],
        );
        assert!(
            outside_scratch.is_empty(),
            "unrequested /tmp/ scratch file must be excluded: {outside_scratch:?}"
        );
        let left_scratch = end(
            &core,
            &proj,
            &skip,
            &begun_scratch,
            &mark,
            &sid_scratch,
            "Fix app.py and make sure pytest passes".into(),
            kept.join("snap-scratch"),
        )
        .unwrap();
        assert!(left_scratch.outside_files.is_empty(), "{:?}", left_scratch.outside_files);
        assert!(
            left_scratch
                .author_stats
                .is_some_and(|s| s.can_skip_clean_verified(None, &left_scratch.outside_files)),
            "unrequested /tmp/ scratch file must not block clean-verified skip: {:?}",
            left_scratch.author_stats
        );

        // 3. A /tmp/... deliverable explicitly named in task IS included in outside_files
        // unconditionally (even if pre-existing), and when task mentions the temp dir,
        // freshly created author files there are also included.
        let deliverable = scratch_dir.join("deliverable.json");
        std::fs::write(&deliverable, "{\"ok\":true}\n").unwrap();
        std::fs::File::options().write(true).open(&deliverable).unwrap().set_modified(stale_mtime).unwrap();
        let task_named = format!("Write the verified report to {}", deliverable.display());
        let outside_named = collect_outside_files(
            &core,
            &proj,
            &skip,
            &sid_scratch,
            &task_named,
            &[],
            begun_scratch.started_at,
            &[],
        );
        assert!(
            outside_named.iter().any(|entry| entry.starts_with(&format!("{} (12 bytes)", deliverable.display()))),
            "task-named /tmp/ deliverable must be included unconditionally: {outside_named:?}"
        );

        let task_dir = format!("Save generated CSV files under {}", scratch_dir.display());
        let outside_dir_task = collect_outside_files(
            &core,
            &proj,
            &skip,
            &sid_scratch,
            &task_dir,
            &msgs_scratch,
            begun_scratch.started_at,
            &[],
        );
        assert!(
            outside_dir_task.iter().any(|entry| entry.starts_with(&format!("{} (8 bytes)", scratch_csv.display()))),
            "fresh author file under temp dir must be included when task mentions temp dir: {outside_dir_task:?}"
        );

        // 5. Deliverables copied with preserved old mtime (`cp -p`, `rsync -a`, `shutil.copy2`)
        // into a task-named output directory MUST still be detected (both via pre-run directory
        // baseline diffing — even when the command only names the directory — and via successful
        // write commands with fresh ctime), blocking clean-verified skip.
        let out_dir = base.join("deliverables");
        std::fs::create_dir_all(&out_dir).unwrap();
        let preexisting_out = out_dir.join("existing.txt");
        std::fs::write(&preexisting_out, "before\n").unwrap();
        std::fs::File::options().write(true).open(&preexisting_out).unwrap().set_modified(stale_mtime).unwrap();

        let task_deliver_dir = format!("Deliver built artifacts into {}/", out_dir.display());
        let mut begun_deliver = start(&proj, &skip).unwrap();
        let (deliver_dirs, deliver_trunc) = snapshot_task_outside_dirs(&task_deliver_dir, &proj, &skip);
        begun_deliver.outside_dirs = deliver_dirs;
        begun_deliver.outside_dirs_truncated = deliver_trunc;

        // 5a. Directory-level copy (`rsync -a dist/ <out_dir>/`) preserves old mtime and never
        // names the destination filename in the command.
        let rsync_delivered = out_dir.join("bundle.tar");
        std::fs::write(&rsync_delivered, "archive-bytes").unwrap();
        std::fs::File::options().write(true).open(&rsync_delivered).unwrap().set_modified(stale_mtime).unwrap();
        let rsync_cmd = format!("rsync -a dist/ {}/", out_dir.display());
        let events_rsync = format!(
            "{}{}{}",
            ev_pair("d1", "write_file", json!({"path": "app.py", "content": "x = 5\n"}), true, "ok"),
            ev_pair("d2", "bash", json!({"command": rsync_cmd}), true, ""),
            ev_pair("d3", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
        );
        let sid_rsync = make_session(&events_rsync, 5);
        let left_rsync = end(
            &core,
            &proj,
            &skip,
            &begun_deliver,
            &mark,
            &sid_rsync,
            task_deliver_dir.clone(),
            kept.join("snap-rsync"),
        )
        .unwrap();
        assert!(
            left_rsync.author_stats.is_some_and(|s| s.can_skip_clean_verified(None, &[])),
            "author qualifies as clean-verified so non-empty outside_files is what keeps --second-look active"
        );
        assert!(
            left_rsync.outside_files.iter().any(|e| e.starts_with(&format!("{} (13 bytes)", rsync_delivered.display()))),
            "rsync-copied deliverable with preserved old mtime must be detected: {:?}",
            left_rsync.outside_files
        );
        assert!(
            !left_rsync.outside_files.iter().any(|e| e.contains("existing.txt")),
            "untouched pre-existing file in output dir must stay excluded: {:?}",
            left_rsync.outside_files
        );

        // 5b. Direct `cp -p` / `shutil.copy2` naming the destination file with preserved old mtime
        // is also caught without a directory baseline (e.g. broad directory or direct call).
        let cp_delivered = out_dir.join("report.csv");
        std::fs::write(&cp_delivered, "col\n1\n").unwrap();
        std::fs::File::options().write(true).open(&cp_delivered).unwrap().set_modified(stale_mtime).unwrap();
        let cp_cmd = format!("cp -p src/report.csv {}", cp_delivered.display());
        let py_delivered = out_dir.join("summary.json");
        std::fs::write(&py_delivered, "{\"n\":1}\n").unwrap();
        std::fs::File::options().write(true).open(&py_delivered).unwrap().set_modified(stale_mtime).unwrap();
        let py_cmd = format!(
            "python3 -c \"import shutil; shutil.copy2('src/summary.json', '{}')\"",
            py_delivered.display()
        );
        let events_copy = format!(
            "{}{}{}{}",
            ev_pair("p1", "write_file", json!({"path": "app.py", "content": "x = 6\n"}), true, "ok"),
            ev_pair("p2", "bash", json!({"command": cp_cmd}), true, ""),
            ev_pair("p3", "bash", json!({"command": py_cmd}), true, ""),
            ev_pair("p4", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
        );
        let sid_copy = make_session(&events_copy, 5);
        let mut msgs_copy = bash_msg("p2", &cp_cmd, "");
        msgs_copy.extend(bash_msg("p3", &py_cmd, ""));
        let outside_copy_no_baseline = collect_outside_files(
            &core,
            &proj,
            &skip,
            &sid_copy,
            &task_deliver_dir,
            &msgs_copy,
            begun_deliver.started_at,
            &[],
        );
        assert!(
            outside_copy_no_baseline
                .iter()
                .any(|e| e.starts_with(&format!("{} (6 bytes)", cp_delivered.display()))),
            "cp -p deliverable with preserved old mtime must be detected: {outside_copy_no_baseline:?}"
        );
        assert!(
            outside_copy_no_baseline
                .iter()
                .any(|e| e.starts_with(&format!("{} (8 bytes)", py_delivered.display()))),
            "shutil.copy2 deliverable with preserved old mtime must be detected: {outside_copy_no_baseline:?}"
        );

        assert!(text_mentions_dir("Write files to /tmp/", "/tmp"));
        assert!(text_mentions_dir("Save under /tmp.", "/tmp"));
        assert!(!text_mentions_dir("Edit /app/tmp/data.csv", "/tmp"));
        assert!(!text_mentions_dir("Inspect /tmpfs/mount", "/tmp"));

        // 6. scan_outside_dir counts visited directories (including empty/excluded dirs)
        // against the shared scan budget, and an incomplete pre-run or post-run scan sets
        // `outside_dirs_truncated` so `clean_verified` skip never bypasses --second-look.
        let wide_dir = base.join("wide-empty");
        std::fs::create_dir_all(&wide_dir).unwrap();
        for i in 0..20 {
            let sub = wide_dir.join(format!("empty-{i:02}"));
            std::fs::create_dir_all(sub.join("nested")).unwrap();
        }
        let canon_proj = std::fs::canonicalize(&proj).unwrap_or_else(|_| proj.clone());
        let canon_skip: Vec<PathBuf> = skip
            .iter()
            .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.clone()))
            .collect();
        let mut small_budget = 8usize;
        let (scanned, truncated) =
            scan_outside_dir(&wide_dir, &proj, &canon_proj, &skip, &canon_skip, &mut small_budget);
        assert!(truncated, "empty directory tree past budget must truncate");
        assert_eq!(small_budget, 0, "visited directories must consume scan budget");
        assert!(scanned.is_empty());

        let task_wide = format!("Deliver outputs into {}/", wide_dir.display());
        let (wide_baselines, wide_pre_truncated) =
            snapshot_task_outside_dirs_with_budget(&task_wide, &proj, &skip, 8);
        assert!(wide_pre_truncated, "oversized task-named output dir must report pre-run truncation");
        assert!(wide_baselines.is_empty(), "incomplete pre-run baseline is not stored");
        let mut begun_wide = start(&proj, &skip).unwrap();
        begun_wide.outside_dirs = wide_baselines;
        begun_wide.outside_dirs_truncated = wide_pre_truncated;
        let rsync_wide_cmd = format!("rsync -a dist/ {}/", wide_dir.display());
        let events_wide = format!(
            "{}{}{}",
            ev_pair("w1", "write_file", json!({"path": "app.py", "content": "x = 7\n"}), true, "ok"),
            ev_pair("w2", "bash", json!({"command": rsync_wide_cmd}), true, ""),
            ev_pair("w3", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
        );
        let sid_wide = make_session(&events_wide, 5);
        let left_wide = end(
            &core,
            &proj,
            &skip,
            &begun_wide,
            &mark,
            &sid_wide,
            task_wide,
            kept.join("snap-wide"),
        )
        .unwrap();
        assert!(left_wide.outside_files.is_empty());
        assert!(left_wide.outside_dirs_truncated, "pre-run truncation propagates to End");
        assert!(left_wide.author_stats.is_some_and(|s| s.can_skip_clean_verified(None, &[])));
        assert!(
            left_wide.clean_verified_skip_stats().is_none(),
            "incomplete pre-run directory scan must block clean_verified skip"
        );

        let post_wide = base.join("post-wide");
        std::fs::create_dir_all(&post_wide).unwrap();
        let task_post_wide = format!("Deliver outputs into {}/", post_wide.display());
        let (post_baselines, post_pre_truncated) =
            snapshot_task_outside_dirs_with_budget(&task_post_wide, &proj, &skip, 8);
        assert!(!post_pre_truncated && post_baselines.len() == 1);
        for i in 0..12 {
            std::fs::create_dir_all(post_wide.join(format!("sub-{i:02}"))).unwrap();
        }
        let (_, post_truncated) = collect_outside_files_with_budget(
            &core,
            &proj,
            &skip,
            &sid_wide,
            &task_post_wide,
            &[],
            begun_wide.started_at,
            &post_baselines,
            8,
        );
        assert!(post_truncated, "post-run directory scan exceeding budget must report truncation");

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn transient_process_cmd_filters_helpers_and_keeps_daemons() {
        for cmd in [
            "sleep 5",
            "sleep 0.5",
            "sleep 60s",
            "sleep 1m",
            "/bin/sleep 10",
            "sh -c \"sleep 2\"",
            "sh -c sleep 2",
            "/bin/bash -c 'curl http://localhost:8000'",
            "curl http://localhost:8000",
            "wget -q http://localhost:8000",
            "timeout 5 cat out.log",
            "ps aux",
            "pgrep uvicorn",
            "tail -f server.log",
            "head -n 20 out.txt",
            "echo ready",
            "true",
            "false",
            "date +%s",
            "test -f ready",
            "[ -f ready ]",
        ] {
            assert!(is_transient_process_cmd(cmd), "expected transient: {cmd:?}");
        }
        for cmd in [
            "sleep 61",
            "sleep 300",
            "sleep 2m",
            "sleep 1h",
            "sleep infinity",
            "sleep",
            "/bin/sleep 600",
            "sh -c \"sleep 300\"",
            "nginx -g daemon off;",
            "python3 -m http.server",
            "uvicorn app:app",
            "node server.js",
            "postgres -D /var/lib/postgresql/data",
            "redis-server --port 6379",
            "sh -c \"sleep 1 && uvicorn app:app\"",
            "sh -c \"nginx -g 'daemon off;'\"",
            "",
        ] {
            assert!(!is_transient_process_cmd(cmd), "expected daemon/non-transient: {cmd:?}");
        }
    }

    #[test]
    fn inspect_author_verification_tracks_bash_commands_array_and_inline_verify() {
        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, out: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": out}),
            )
        };

        // 1. Passing check followed by a mutating bash `commands` call invalidates verification.
        let log_mut_after = format!(
            "{}{}{}",
            ev_pair("c1", "edit_file", json!({"path": "out.txt"}), true, "edited out.txt (+1 −1)"),
            ev_pair("c2", "bash", json!({"command": "pytest -q"}), true, "2 passed\n"),
            ev_pair("c3", "bash", json!({"commands": ["printf 'broken\\n' > out.txt"]}), true, "[1] printf 'broken\\n' > out.txt (exit 0)\n"),
        );
        let (verified, _) = inspect_author_verification(&log_mut_after, &[]);
        assert!(!verified, "mutating commands[] after passing check must invalidate verification");

        // 2. Single bash `commands` batch with check then mutation invalidates verification.
        let log_check_then_mut = ev_pair(
            "c1",
            "bash",
            json!({"commands": ["cargo test", "printf 'broken\\n' > out.txt"]}),
            true,
            "[1] cargo test (exit 0)\nok\n[2] printf 'broken\\n' > out.txt (exit 0)\n",
        );
        assert!(!inspect_author_verification(&log_check_then_mut, &[]).0);

        // 3. Single bash `commands` batch with mutation then passing unmasked check verifies.
        let log_mut_then_check = ev_pair(
            "c1",
            "bash",
            json!({"commands": ["printf 'ok\\n' > out.txt", "cargo test"]}),
            true,
            "[1] printf 'ok\\n' > out.txt (exit 0)\n\n[2] cargo test (exit 0)\n5 passed\n",
        );
        let (v, summary) = inspect_author_verification(&log_mut_then_check, &[]);
        assert!(v, "mutation followed by passing check inside commands[] must verify");
        assert!(summary.as_deref().is_some_and(|s| s.contains("cargo test") && s.contains("passed")));

        // 4. Failing command inside `commands[]` blocks verification in both events and messages fallback.
        let log_batch_fail = ev_pair(
            "c1",
            "bash",
            json!({"commands": ["cargo test", "false"]}),
            false,
            "[1] cargo test (exit 0)\nok\n[2] false (exit 1)\n",
        );
        assert!(!inspect_author_verification(&log_batch_fail, &[]).0);

        let msgs_batch_fail = vec![
            open_max_core::types::ChatMessage::assistant(
                None,
                Some(vec![open_max_core::types::ToolCall {
                    id: "m1".into(),
                    kind: "function".into(),
                    function: open_max_core::types::ToolCallFunction {
                        name: "bash".into(),
                        arguments: json!({"commands": ["cargo test", "false"]}).to_string(),
                    },
                    extra_content: None,
                }]),
            ),
            open_max_core::types::ChatMessage::tool(
                "m1",
                "[1] cargo test (exit 0)\nok\n[2] false (exit 1)\n",
            ),
        ];
        assert!(!inspect_author_verification("", &msgs_batch_fail).0);

        // 5. Inline verify on edit_file verifies on exit 0, fails on non-zero/mutating/skipped.
        let log_verify_ok = ev_pair(
            "e1",
            "edit_file",
            json!({"path": "a.rs", "verify": "cargo test"}),
            true,
            "edited a.rs (+1 −1)\n[verify exit 0]\n3 passed\n",
        );
        let (v_ok, sum_ok) = inspect_author_verification(&log_verify_ok, &[]);
        assert!(v_ok, "inline verify exit 0 on edit_file should verify");
        assert!(sum_ok.as_deref().is_some_and(|s| s.contains("cargo test") && s.contains("passed")));

        let log_verify_fail = ev_pair(
            "e1",
            "edit_file",
            json!({"path": "a.rs", "verify": "cargo test"}),
            true,
            "edited a.rs (+1 −1)\n[verify exit 1]\nFAILED\n",
        );
        assert!(!inspect_author_verification(&log_verify_fail, &[]).0);

        let log_verify_mut = ev_pair(
            "e1",
            "edit_file",
            json!({"path": "a.rs", "verify": "printf 'broken\\n' > a.rs"}),
            true,
            "edited a.rs (+1 −1)\n[verify exit 0]\n",
        );
        assert!(!inspect_author_verification(&log_verify_mut, &[]).0);

        let log_verify_skip = ev_pair(
            "e1",
            "edit_file",
            json!({"path": ".openmax/permissions.toml", "verify": "cargo test"}),
            true,
            "edited .openmax/permissions.toml (+1 −1)\n[verify skipped: editing .openmax/permissions.toml requires a separate bash call so updated rules apply]",
        );
        assert!(!inspect_author_verification(&log_verify_skip, &[]).0);
    }

    #[test]
    fn classify_author_bash_inspects_invoked_script_files_and_blocks_mutating_clean_skip() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let scratch_dir = std::env::temp_dir().join("openmax-scratch").join(format!("m25-check-{}-{nanos}", std::process::id()));
        let proj_dir = std::env::temp_dir().join(format!("openmax-m25-proj-{}-{nanos}", std::process::id()));
        let sub_dir = proj_dir.join("scripts");
        std::fs::create_dir_all(&scratch_dir).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();

        let gen_py = scratch_dir.join("gen.py");
        std::fs::write(&gen_py, "with open('/app/result.txt', 'w') as f:\n    f.write('answer\\n')\n").unwrap();
        let check_py = scratch_dir.join("check.py");
        std::fs::write(
            &check_py,
            "# open('/app/result.txt', 'w') comment must not false-positive\n\
             with open('/app/result.txt', 'r', encoding='utf-8') as f:\n\
                 data = f.read()\n\
             assert 'winner' in data and 'all ok' in data\n",
        )
        .unwrap();
        let missing_py = scratch_dir.join("deleted.py");
        let gen_sh = scratch_dir.join("gen.sh");
        std::fs::write(&gen_sh, "#!/bin/sh\necho done > /app/result.txt\n").unwrap();
        let check_sh = scratch_dir.join("check.sh");
        std::fs::write(&check_sh, "#!/bin/sh\nset -e\npytest -q\n").unwrap();
        let ws_gen = proj_dir.join("generate.py");
        std::fs::write(&ws_gen, "import json\njson.dump({'k': 1}, open('out.json', 'w'))\n").unwrap();
        let ws_sub_gen = sub_dir.join("emit.js");
        std::fs::write(&ws_sub_gen, "const fs = require('fs'); fs.writeFileSync('out.txt', 'hi');\n").unwrap();
        let ws_readonly = proj_dir.join("verify.py");
        std::fs::write(&ws_readonly, "from pathlib import Path\nassert Path('out.txt').read_text().strip() == 'world'\n").unwrap();

        // 1. Mutating scratch Python script -> (edited=true, checked=false) and blocks verification.
        let run_gen = format!("python {}", gen_py.display());
        assert_eq!(classify_author_bash(&run_gen), (true, false, false));
        let run_uv_gen = format!("uv run python3 -u {}", gen_py.display());
        assert_eq!(classify_author_bash(&run_uv_gen), (true, false, false));

        // 2. Exact mteb-retrieve pattern: `sed -i ... && python <scratch/gen.py>` -> (edited=true, checked=false).
        let mteb_cmd = format!("sed -i 's/answer/updated/' {} && python {}", gen_py.display(), gen_py.display());
        assert_eq!(classify_author_bash(&mteb_cmd), (true, false, false));

        // 3. Read-only scratch assertion script (even with 'winner' / 'all ok' string literals & comment) -> (false, true, false).
        let run_check = format!("python {}", check_py.display());
        assert_eq!(classify_author_bash(&run_check), (false, true, false));

        // 4. Missing or oversized (>64 KiB) scratch scripts cannot be proven read-only -> invalidate prior verification!
        let run_missing = format!("python {}", missing_py.display());
        assert_eq!(classify_author_bash(&run_missing), (true, false, false));
        let big_py = scratch_dir.join("big.py");
        let big_body = format!("{}open('/app/result.txt', 'w').write('x')\n", "# pad\n".repeat(12_000));
        std::fs::write(&big_py, big_body).unwrap();
        assert_eq!(
            classify_author_bash(&format!("cargo test && python {}", big_py.display())),
            (true, false, false),
            "oversized script invalidates earlier verification in compound command"
        );

        // 4b. Multibyte UTF-8 in long open() args never panics, dynamic positional mode counts as write, and `pytest; cd .` masks failure!
        let unicode_py = scratch_dir.join("unicode.py");
        let long_utf8 = "é".repeat(320);
        std::fs::write(&unicode_py, format!("assert open('{long_utf8}', 'r').read() is not None\n")).unwrap();
        assert_eq!(classify_author_bash(&format!("python {}", unicode_py.display())), (false, true, false));
        std::fs::write(&unicode_py, format!("open('{long_utf8}', 'r').read()\n")).unwrap();
        assert_eq!(classify_author_bash(&format!("python {}", unicode_py.display())), (false, false, false));
        std::fs::write(&unicode_py, format!("open('{long_utf8}', 'w').write('x')\n")).unwrap();
        assert_eq!(classify_author_bash(&format!("python {}", unicode_py.display())), (true, false, false));
        assert_eq!(
            classify_author_bash("python -c \"mode = 'w'; f = open('out.txt', mode); f.write('x')\""),
            (true, false, false),
            "dynamic positional mode variable must be treated as potentially writing"
        );
        assert_eq!(
            classify_author_bash("pytest; cd ."),
            (false, true, true),
            "unguarded `; cd .` masks failed pytest exit code"
        );
        assert_eq!(classify_author_bash("pytest && cd ."), (false, true, false));
        assert_eq!(classify_author_bash("set -e; pytest; cd ."), (false, true, false));

        // 5. Shell scripts on disk are recursively classified; syntax-only `bash -n` is not mutating.
        assert_eq!(classify_author_bash(&format!("bash {}", gen_sh.display())), (true, false, false));
        assert_eq!(classify_author_bash(&format!("bash -n {}", gen_sh.display())), (false, true, false));
        assert_eq!(classify_author_bash(&format!("sh {}", check_sh.display())), (false, true, false));

        // 6. Relative workspace scripts (including via `cd`) and direct `./script.py` are inspected against project_root.
        assert_eq!(classify_author_bash_in("python3 generate.py", Some(&proj_dir)), (true, false, false));
        assert_eq!(classify_author_bash_in("./generate.py", Some(&proj_dir)), (true, false, false));
        assert_eq!(classify_author_bash_in("cd scripts && node emit.js", Some(&proj_dir)), (true, false, false));
        assert_eq!(classify_author_bash_in("python3 verify.py", Some(&proj_dir)), (false, true, false));

        // 7. End-to-end audit: mutating scratch script blocks clean_verified_skip, while read-only assert script allows it.
        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, out: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": out}),
            )
        };
        let data = proj_dir.join("data");
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let seed_session = |events: &str| {
            let sid = open_max_core::sessions::create(&core, proj_dir.display().to_string()).unwrap().id;
            for _ in 0..5 {
                open_max_core::sessions::append_usage(
                    &core,
                    &sid,
                    &open_max_core::sessions::TokenUsage {
                        ts: 1,
                        prompt_tokens: 1000,
                        completion_tokens: 100,
                        cached_tokens: None,
                        cache_write_tokens: None,
                    },
                );
            }
            std::fs::write(data.join("sessions").join(format!("{sid}.events.jsonl")), events).unwrap();
            sid
        };
        let done_msgs = vec![open_max_core::types::ChatMessage::assistant(Some("Done.".into()), None)];
        let gen_events = format!(
            "{}{}",
            ev_pair("e1", "write_file", json!({"path": gen_py.display().to_string(), "content": "x"}), true, "ok"),
            ev_pair("b1", "bash", json!({"command": mteb_cmd}), true, "ok\n"),
        );
        let sid_gen = seed_session(&gen_events);
        let stats_gen = collect_author_audit_in(&core, Some(&proj_dir), &sid_gen, &done_msgs).0.unwrap();
        assert!(!stats_gen.verified_after_last_edit, "deliverable-generating scratch script must not mark verified");
        assert!(!stats_gen.can_skip_clean_verified(None, &[]), "must block clean_verified_skip");

        let check_events = format!(
            "{}{}",
            ev_pair("e1", "write_file", json!({"path": "out.txt", "content": "world\n"}), true, "ok"),
            ev_pair("b1", "bash", json!({"command": run_check}), true, "ok\n"),
        );
        let sid_check = seed_session(&check_events);
        let stats_check = collect_author_audit_in(&core, Some(&proj_dir), &sid_check, &done_msgs).0.unwrap();
        assert!(stats_check.verified_after_last_edit, "read-only scratch assert script verifies cleanly");
        assert!(stats_check.can_skip_clean_verified(None, &[]));

        let after_big_events = format!(
            "{}{}{}",
            ev_pair("e1", "write_file", json!({"path": "out.txt", "content": "world\n"}), true, "ok"),
            ev_pair("b1", "bash", json!({"command": "cargo test"}), true, "ok\n"),
            ev_pair("b2", "bash", json!({"command": format!("python {}", big_py.display())}), true, "ok\n"),
        );
        let sid_after_big = seed_session(&after_big_events);
        let stats_after_big = collect_author_audit_in(&core, Some(&proj_dir), &sid_after_big, &done_msgs).0.unwrap();
        assert!(!stats_after_big.verified_after_last_edit, "oversized script after passing test must invalidate verification");
        assert!(!stats_after_big.can_skip_clean_verified(None, &[]));

        let _ = std::fs::remove_dir_all(&scratch_dir);
        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn print_only_scratch_scripts_block_clean_verified_skip_while_asserting_and_workspace_scripts_verify() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let scratch_dir = std::env::temp_dir().join("openmax-scratch").join(format!("m26-assert-{}-{nanos}", std::process::id()));
        let proj_dir = std::env::temp_dir().join(format!("openmax-m26-proj-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch_dir).unwrap();
        std::fs::create_dir_all(&proj_dir).unwrap();

        // (a) Print-only scratch scripts (including fake comments/strings/docstrings mentioning assert/raise/throw/set -e)
        //     must return (edited=false, checked=false, masked=false).
        let validate_py = scratch_dir.join("validate.py");
        std::fs::write(
            &validate_py,
            "\"\"\"validate and assert metrics\"\"\"\n\
             # TODO: raise error if bad\n\
             ratio = 0.009\n\
             print(f'ratio std/mean {ratio} assert ok sys.exit(1)')\n",
        )
        .unwrap();
        assert_eq!(classify_author_bash(&format!("python {}", validate_py.display())), (false, false, false));
        assert_eq!(classify_author_bash_in(&format!("python3 {}", validate_py.display()), Some(&proj_dir)), (false, false, false));
        assert_eq!(
            classify_author_bash_in(&format!("cd {} && python validate.py", scratch_dir.display()), Some(&proj_dir)),
            (false, false, false),
            "relative scratch invocation via cd into /tmp must also require assertions"
        );
        // Print-only scratch script after passing cargo test must NOT claim an edit occurred.
        assert_eq!(
            classify_author_bash(&format!("cargo test && python {}", validate_py.display())),
            (false, true, false)
        );

        let validate_js = scratch_dir.join("validate.js");
        for non_check_js in [
            "// assert(ok); throw new Error();\n/* expect(1) */\nconsole.log('assert process.exit');\n",
            "const assert = require('assert');\nconsole.log(1);\n",
            "console.log(1); process.exit(0);\n",
            "console.log(1); process.exit();\n",
        ] {
            std::fs::write(&validate_js, non_check_js).unwrap();
            assert_eq!(classify_author_bash(&format!("node {}", validate_js.display())), (false, false, false), "{non_check_js}");
        }

        // Unchecked Python scripts (bare imports, sys.exit(0), sys.exit()) must NOT verify!
        let unchecked_py = scratch_dir.join("unchecked.py");
        for non_check_py in [
            "import unittest\nprint(1)\n",
            "import pytest\nprint(1)\n",
            "import sys\nprint(1)\nsys.exit(0)\n",
            "import sys\nprint(1)\nsys.exit()\n",
            "from numpy.testing import assert_allclose\nprint(1)\n",
        ] {
            std::fs::write(&unchecked_py, non_check_py).unwrap();
            assert_eq!(classify_author_bash(&format!("python {}", unchecked_py.display())), (false, false, false), "{non_check_py}");
        }

        let validate_sh = scratch_dir.join("validate.sh");
        for non_check_sh in [
            "#!/bin/sh\n# set -e\npython3 -c \"print('ratio 0.009')\"\necho \"exit 1\"\n",
            "#!/bin/sh\nset -e\npython3 -c \"print('ratio 0.009')\"\n",
            "#!/bin/sh\npython3 -c \"import sys; sys.exit(0)\"\n",
            "#!/bin/sh\necho ok\nexit 0\n",
        ] {
            std::fs::write(&validate_sh, non_check_sh).unwrap();
            assert_eq!(classify_author_bash(&format!("bash {}", validate_sh.display())), (false, false, false), "{non_check_sh}");
        }

        let validate_rb = scratch_dir.join("validate.rb");
        for non_check_rb in ["# raise 'bad'\nputs 'assert ok'\n", "puts 'ok'\nexit 0\n"] {
            std::fs::write(&validate_rb, non_check_rb).unwrap();
            assert_eq!(classify_author_bash(&format!("ruby {}", validate_rb.display())), (false, false, false), "{non_check_rb}");
        }

        let validate_pl = scratch_dir.join("validate.pl");
        for non_check_pl in ["# die 'bad'\nprint \"exit 1\\n\";\n", "print \"ok\\n\"; exit(0);\n"] {
            std::fs::write(&validate_pl, non_check_pl).unwrap();
            assert_eq!(classify_author_bash(&format!("perl {}", validate_pl.display())), (false, false, false), "{non_check_pl}");
        }

        // (b) Scratch scripts WITH failure-signaling assertions verify cleanly -> (false, true, false).
        let verify_py = scratch_dir.join("verify.py");
        for py_body in [
            "err = 1e-8\nassert abs(err) < 1e-6\n",
            "assert(True)\n",
            "import sys\nif 1 == 2: sys.exit(1)\n",
            "import sys\nif 1 == 2: sys.exit('bad')\n",
            "if False: raise ValueError('bad')\n",
            "import numpy as np\nnp.testing.assert_allclose([1.0], [1.0])\n",
            "from numpy.testing import assert_allclose\nassert_allclose([1.0], [1.0])\n",
            "import torch\ntorch.testing.assert_close(a, b)\n",
            "import unittest\nunittest.main ()\n",
            "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): self.assertEqual(1, 1)\n",
            "import pytest\npytest.main([])\n",
        ] {
            std::fs::write(&verify_py, py_body).unwrap();
            assert_eq!(
                classify_author_bash(&format!("python {}", verify_py.display())),
                (false, true, false),
                "asserting scratch Python script must verify: {py_body}"
            );
        }

        let verify_js = scratch_dir.join("verify.js");
        for js_body in [
            "const assert = require('assert'); assert.strictEqual(1, 1);\n",
            "const assert = require('assert'); assert (1 === 1);\n",
            "if (1 !== 1) process.exit(1);\n",
            "if (false) throw new Error('bad');\n",
            "expect (1).toBe(1);\n",
        ] {
            std::fs::write(&verify_js, js_body).unwrap();
            assert_eq!(classify_author_bash(&format!("node {}", verify_js.display())), (false, true, false), "{js_body}");
        }

        let verify_sh = scratch_dir.join("verify.sh");
        for sh_body in [
            "#!/bin/sh\npytest -q\n",
            "#!/bin/sh\nset -euo pipefail\npytest -q\n",
            "#!/bin/sh\ncd /app; set -u -o errexit\npytest -q\n",
            "#!/bin/sh\npython3 -c \"assert 1 == 1\"\n",
            "#!/bin/sh\n[ -f /app/out.txt ]\n",
            "#!/bin/sh\ntest -f /app/out.txt\n",
            "#!/bin/sh\ncmp a b\n",
            "#!/bin/sh\ndiff a b\n",
            "#!/bin/sh\ngrep -q ok /app/out.txt || exit 1\n",
        ] {
            std::fs::write(&verify_sh, sh_body).unwrap();
            assert_eq!(classify_author_bash(&format!("bash {}", verify_sh.display())), (false, true, false), "{sh_body}");
        }
        // Unmasked scratch wrapper ending with echo after pytest stays masked (checked=true, masked=true).
        std::fs::write(&verify_sh, "#!/bin/sh\npytest -q\necho done\n").unwrap();
        assert_eq!(classify_author_bash(&format!("bash {}", verify_sh.display())), (false, true, true));

        let verify_rb = scratch_dir.join("verify.rb");
        std::fs::write(&verify_rb, "raise 'mismatch' unless 1 == 1\n").unwrap();
        assert_eq!(classify_author_bash(&format!("ruby {}", verify_rb.display())), (false, true, false));
        let verify_pl = scratch_dir.join("verify.pl");
        std::fs::write(&verify_pl, "die 'mismatch' unless 1 == 1;\n").unwrap();
        assert_eq!(classify_author_bash(&format!("perl {}", verify_pl.display())), (false, true, false));

        // (c) Mutating scratch script still returns (true, false, false) (PR #711 preserved!).
        let gen_py = scratch_dir.join("gen.py");
        std::fs::write(&gen_py, "open('/app/out.txt', 'w').write('x')\nassert True\n").unwrap();
        assert_eq!(classify_author_bash(&format!("python {}", gen_py.display())), (true, false, false));

        // (d) Workspace scripts (even print-only inside project_root) and repo test runners stay unaffected.
        let ws_print = proj_dir.join("check_workspace.py");
        std::fs::write(&ws_print, "print('running repo helper')\n").unwrap();
        assert_eq!(classify_author_bash_in("python3 check_workspace.py", Some(&proj_dir)), (false, true, false));
        assert_eq!(
            classify_author_bash_in(&format!("python3 {}", ws_print.display()), Some(&proj_dir)),
            (false, true, false),
            "absolute workspace script inside project_root under /tmp stays unaffected"
        );
        assert_eq!(classify_author_bash(&format!("pytest {}", validate_py.display())), (false, true, false));

        // (e) End-to-end audit: `edit_file` inline `verify` running print-only `/tmp/openmax-scratch/validate.py`
        //     must NOT unlock clean_verified_skip, while asserting `verify.py` DOES!
        let ev_pair = |id: &str, name: &str, args: Value, ok: bool, out: &str| {
            format!(
                "{}\n{}\n",
                json!({"type": "tool_start", "call_id": id, "name": name, "args": args}),
                json!({"type": "tool_end", "call_id": id, "ok": ok, "output": out}),
            )
        };
        let data = proj_dir.join("data");
        let (core, _rx) = Core::new(data.clone()).unwrap();
        let seed_session = |events: &str| {
            let sid = open_max_core::sessions::create(&core, proj_dir.display().to_string()).unwrap().id;
            for _ in 0..5 {
                open_max_core::sessions::append_usage(
                    &core,
                    &sid,
                    &open_max_core::sessions::TokenUsage {
                        ts: 1,
                        prompt_tokens: 1000,
                        completion_tokens: 100,
                        cached_tokens: None,
                        cache_write_tokens: None,
                    },
                );
            }
            std::fs::write(data.join("sessions").join(format!("{sid}.events.jsonl")), events).unwrap();
            sid
        };
        let done_msgs = vec![open_max_core::types::ChatMessage::assistant(Some("Done.".into()), None)];
        let print_only_events = ev_pair(
            "e1",
            "edit_file",
            json!({"path": "solve.py", "verify": format!("python {}", validate_py.display())}),
            true,
            "edited solve.py (+1 -1)\n[verify exit 0]\nratio std/mean 0.009\n",
        );
        let sid_print = seed_session(&print_only_events);
        let stats_print = collect_author_audit_in(&core, Some(&proj_dir), &sid_print, &done_msgs).0.unwrap();
        assert!(!stats_print.verified_after_last_edit, "print-only scratch verify must NOT set verified_after_last_edit");
        assert!(!stats_print.can_skip_clean_verified(None, &[]), "print-only scratch verify must block clean_verified_skip");

        std::fs::write(&verify_py, "err = 1e-8\nassert abs(err) < 1e-6\n").unwrap();
        let assert_events = ev_pair(
            "e1",
            "edit_file",
            json!({"path": "solve.py", "verify": format!("python {}", verify_py.display())}),
            true,
            "edited solve.py (+1 -1)\n[verify exit 0]\nok\n",
        );
        let sid_assert = seed_session(&assert_events);
        let stats_assert = collect_author_audit_in(&core, Some(&proj_dir), &sid_assert, &done_msgs).0.unwrap();
        assert!(stats_assert.verified_after_last_edit, "asserting scratch verify must set verified_after_last_edit");
        assert!(stats_assert.can_skip_clean_verified(None, &[]));

        let _ = std::fs::remove_dir_all(&scratch_dir);
        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn record_objection_helper_and_malformed_jsonl_repair_loading() {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("openmax-rec-obj-{}-{nanos}", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let helper = install_record_objection(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&helper).unwrap().permissions().mode() & 0o777, 0o700);
        }

        // 1. Flag form with tricky quotes, backslashes, $vars, single quotes, %s, leading `-`, and newlines.
        let tricky_quote = "Print \"exact\" 'value' with \\backslash\\ and $HOME %s";
        let tricky_cmd = "printf '%s\\n' \"$HOME\" 'a\"b\\c' && exit 1";
        let tricky_exp = "-n expected \"quoted\"\nline 2";
        let tricky_obs = "got 'wrong' \\\"raw\\\" $PATH";
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper)
            .args([
                "--quote", tricky_quote,
                "--command", tricky_cmd,
                "--expected", tricky_exp,
                "--observed", tricky_obs,
            ])
            .status()
            .unwrap();
        assert!(status.success(), "flag form failed: {status}");

        // 2. Flag form with multi-line `--command-file` and omitted `--kind` (defaults to "fails").
        let script_file = dir.join("check_edge.sh");
        let multiline_cmd = "set -eu\nval=\"a'b\\\"c\\d\"\necho \"$val\" | grep -q 'nope'\n";
        std::fs::write(&script_file, multiline_cmd).unwrap();
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper)
            .args([
                "--quote=must match output",
                &format!("--command-file={}", script_file.display()),
                "--expected=match",
                "--observed=no match",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "--command-file form failed: {status}");

        // 3. Reading form omitting `--command` and `--observed`.
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper)
            .args(["--quote", "list hidden files", "--expected", "dotfiles too", "--kind", "reading"])
            .status()
            .unwrap();
        assert!(status.success(), "reading form failed: {status}");

        // 4. Positional form (4 args -> defaults to "fails", 5 args -> explicit "missing").
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper)
            .args(["pos quote 1", "false", "exp1", "obs1"])
            .status()
            .unwrap();
        assert!(status.success(), "4-arg positional failed: {status}");
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper)
            .args(["pos quote 2", "test -f out.bin", "out.bin exists", "missing", "missing"])
            .status()
            .unwrap();
        assert!(status.success(), "5-arg positional failed: {status}");

        // 5. Numeric sorting: manually create `.recorded/10/` (empty kind defaults to "fails")
        //    so numeric order places 1,2,3,4,5 before 10 (unlike lexicographic "1","10","2").
        let ten = dir.join(".recorded/10");
        std::fs::create_dir_all(&ten).unwrap();
        std::fs::write(ten.join("quote"), "tenth quote").unwrap();
        std::fs::write(ten.join("command"), "exit 2").unwrap();
        std::fs::write(ten.join("expected"), "0").unwrap();
        std::fs::write(ten.join("observed"), "2").unwrap();
        std::fs::write(ten.join("kind"), "   \n").unwrap();

        let loaded = load_objections(&dir);
        assert!(loaded.malformed.is_empty());
        assert_eq!(loaded.entries.len(), 6);
        assert_eq!(loaded.entries[0]["quote"], tricky_quote);
        assert_eq!(loaded.entries[0]["command"], tricky_cmd);
        assert_eq!(loaded.entries[0]["expected"], tricky_exp);
        assert_eq!(loaded.entries[0]["observed"], tricky_obs);
        assert_eq!(loaded.entries[0]["kind"], "fails");
        assert_eq!(loaded.entries[1]["command"], multiline_cmd);
        assert_eq!(loaded.entries[1]["kind"], "fails");
        assert_eq!(loaded.entries[2]["kind"], "reading");
        assert_eq!(loaded.entries[2]["command"], "");
        assert_eq!(loaded.entries[3]["quote"], "pos quote 1");
        assert_eq!(loaded.entries[3]["kind"], "fails");
        assert_eq!(loaded.entries[4]["quote"], "pos quote 2");
        assert_eq!(loaded.entries[4]["kind"], "missing");
        assert_eq!(loaded.entries[5]["quote"], "tenth quote");
        assert_eq!(loaded.entries[5]["kind"], "fails");

        // 6. Combined loading from BOTH `objections.jsonl` and `.recorded/<seq>/`,
        //    malformed JSONL detection (e.g. sed-broken `\"` escaping), and clean merge after repair.
        let dir2 = std::env::temp_dir().join(format!("openmax-rec-repair-{}-{nanos}", std::process::id()));
        ensure_private_dir(&dir2).unwrap();
        let helper2 = install_record_objection(&dir2).unwrap();
        let valid_line = json!({"quote": "keep valid", "command": "false", "expected": "ok", "observed": "bad", "kind": "fails"});
        let broken_line = r#"{"quote": "must handle \"quotes\"", "command": "python3 -c \"assert 1==2\"", "expected": "1", "observed": \"2\", "kind": "fails"}"#;
        std::fs::write(dir2.join("objections.jsonl"), format!("{valid_line}\n{broken_line}\n")).unwrap();

        let before = load_objections(&dir2);
        assert_eq!(before.malformed.len(), 1);
        assert_eq!(before.malformed[0].0, 2, "broken line is 1-based line 2");
        let repair_prompt = format_jsonl_repair_prompt(&dir2.display().to_string(), &before.malformed);
        assert!(repair_prompt.contains("line 2:") && repair_prompt.contains("record-objection"), "{repair_prompt}");

        // Case A: repair turn uses `record-objection` while broken line remains in `objections.jsonl`.
        let status = std::process::Command::new("/bin/sh")
            .arg(&helper2)
            .args(["--quote", "must handle \"quotes\"", "--command", "false", "--expected", "1", "--observed", "2"])
            .status()
            .unwrap();
        assert!(status.success());
        let after_a = load_objections(&dir2);
        let merged_a = merge_repaired_objections(&before, after_a);
        assert_eq!(merged_a.len(), 2, "valid preserved + repaired added, 0 spurious Nulls: {merged_a:?}");
        assert_eq!(merged_a[0]["quote"], "keep valid");
        assert_eq!(merged_a[1]["quote"], "must handle \"quotes\"");

        // Case B: repair turn overwrites `objections.jsonl` with ONLY the repaired line (forgetting valid line).
        let _ = std::fs::remove_dir_all(dir2.join(".recorded"));
        let repaired_only = json!({"quote": "must handle \"quotes\"", "command": "false", "expected": "1", "observed": "2", "kind": "fails"});
        std::fs::write(dir2.join("objections.jsonl"), format!("{repaired_only}\n")).unwrap();
        let after_b = load_objections(&dir2);
        assert!(after_b.malformed.is_empty());
        let merged_b = merge_repaired_objections(&before, after_b);
        assert_eq!(merged_b.len(), 2, "prior valid line must not be lost when repair overwrites jsonl: {merged_b:?}");
        assert_eq!(merged_b[0]["quote"], "keep valid");
        assert_eq!(merged_b[1]["quote"], "must handle \"quotes\"");

        // Case C: repair turn fails to repair malformed line -> Value::Null stays so filter drops transparently.
        std::fs::write(dir2.join("objections.jsonl"), format!("{valid_line}\n{broken_line}\n")).unwrap();
        let after_c = load_objections(&dir2);
        let merged_c = merge_repaired_objections(&before, after_c);
        assert_eq!(merged_c.len(), 2);
        assert_eq!(merged_c[0]["quote"], "keep valid");
        assert!(merged_c[1].is_null(), "unrepaired malformed line keeps Value::Null: {merged_c:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn caveat_precision_handles_technical_partial_resolved_past_and_zero_parentheticals() {
        // Clean messages / outputs (must NOT veto clean_verified_skip).
        for (msg, out) in [
            ("Implemented handling for partial writes and partial application.", Some("12 passed\n")),
            ("Added partial read buffering in stream.rs.", Some("ok\n")),
            ("Fixed the test that previously failed in coldstart.", Some("14 passed\n")),
            ("Fixed src/coldstart.rs where coldstart previously failed.", Some("14 passed\n")),
            ("The test that previously failed in coldstart now passes.", Some("14 passed\n")),
            ("Repaired the formerly broken import and enabled the initially skipped test.", Some("14 passed\n")),
            ("Resolved the originally failing assertion and what earlier failed on Linux.", Some("14 passed\n")),
            ("All tests pass.", Some("18 passed\n0 tests not started (parent test skipped or failed)\n")),
            ("All tests pass.", Some("   0 tests not started (parent test skipped or failed)\n")),
        ] {
            assert!(
                author_reported_no_caveats(msg, out),
                "expected clean (no caveat): msg={msg:?} out={out:?}"
            );
        }

        // Real caveats (MUST veto clean_verified_skip).
        for phrase in [
            "partial fix",
            "partial solution",
            "partial implementation",
            "partial pass",
            "partial result",
            "partial results",
            "only partial",
            "partially implemented",
            "partially fixed",
            "partially verified",
            "partially working",
            "partially complete",
        ] {
            let msg = format!("Done with {phrase} for now.");
            assert!(!author_reported_no_caveats(&msg, Some("5 passed\n")), "expected caveat for {phrase:?}");
        }
        for (msg, out) in [
            ("All done.", Some("test previously failed in coldstart\n")),
            ("Previously passed, now failed.", Some("ok\n")),
            ("Test failed previously.", Some("ok\n")),
            ("Previously failed and is still failing.", Some("ok\n")),
            ("The previously failing integration test still needs a fix.", Some("5 passed\n")),
            ("The previously failing test is not passing.", Some("5 passed\n")),
            ("Never fixed the previously failing test.", Some("5 passed\n")),
            ("Fixed the parser; the previously failing integration test still needs a fix.", Some("5 passed\n")),
            ("Previously failed in coldstart.", Some("5 passed\n")),
            ("The previously failed migration remains unfixed.", Some("5 passed\n")),
            ("All tests ran.", Some("2 tests not started (parent test skipped or failed)\n")),
            ("All tests ran.", Some("0 passed, 2 failed (parent test skipped)\n")),
            ("All tests ran.", Some("0 tests not started (2 tests failed)\n")),
            ("All tests ran.", Some("0 (failed)\n")),
        ] {
            assert!(
                !author_reported_no_caveats(msg, out),
                "expected caveat detected: msg={msg:?} out={out:?}"
            );
        }
    }

    #[test]
    fn script_writes_files_allows_explicit_tmp_literals_and_blocks_workspace_or_ambiguous_writes() {
        // Explicit `/tmp/` and `/var/tmp/` string literals without `..` do NOT count as workspace edits.
        for (prog, code) in [
            ("python3", "import cv2\ncv2.imwrite('/tmp/openmax-scratch/overlay.png', canvas)\n"),
            ("python3", "with open(\"/tmp/out.txt\", \"w\") as f:\n    f.write('ok')\n"),
            ("python3", "open('/var/tmp/debug.log', 'a').write('x')\n"),
            ("python3", "open(file='/tmp/a.txt', mode='w').write('x')\n"),
            ("python3", "Path('/tmp/openmax-scratch/out.txt').write_text('ok')\n"),
            ("python3", "Path('/tmp/openmax-scratch/out.bin').write_bytes(b'ok')\n"),
            ("python3", "Path('/tmp/a.txt').open('w').write('ok')\n"),
            ("python3", "Path('/tmp/a.txt').unlink()\nPath('/tmp/a.txt').rename('/tmp/b.txt')\n"),
            ("python3", "import os, shutil\nos.unlink('/tmp/a.txt')\nos.rename('/tmp/a', '/tmp/b')\nshutil.copy2('src.txt', '/tmp/dst.txt')\n"),
            ("python3", "import torch\ntorch.save(model, '/tmp/model.pt')\n"),
            ("python3", "df.to_csv('/tmp/out.csv', index=False)\nplt.savefig('/tmp/plot.png')\n"),
            ("node", "const fs = require('fs'); fs.writeFileSync('/tmp/out.json', '{}');\n"),
            ("node", "fs.copyFileSync('src.txt', '/var/tmp/copy.txt'); fs.renameSync('/tmp/a', '/tmp/b');\n"),
            ("ruby", "File.write('/tmp/out.txt', 'ok')\nFile.open('/tmp/a.txt', 'w') { |f| f.puts 1 }\nFile.delete('/tmp/a.log', '/var/tmp/b.log')\n"),
            ("perl", "open(my $fh, '>', '/tmp/out.txt') or die $!;\n"),
            ("perl", "open(my $fh, '>>/var/tmp/out.txt'); unlink('/tmp/a.txt'); rename('/tmp/a', '/tmp/b');\n"),
        ] {
            assert!(!script_writes_files(prog, code), "scratch /tmp literal must not count as workspace edit: ({prog}) {code}");
        }

        // Workspace paths, relative paths, variables, `..` traversal, interpolation, and mixed multi-call lines MUST return true!
        for (prog, code) in [
            ("python3", "open(bashrc, \"a\").write('x')\n"),
            ("python3", "df.to_csv(out_path)\n"),
            ("python3", "open('out.txt', 'w').write('x')\n"),
            ("python3", "open('/app/out.txt', 'w').write('x')\n"),
            ("python3", "open('/tmp/openmax-scratch/../out.txt', 'w').write('x')\n"),
            ("python3", "open('/tmp/' + name, 'w').write('x')\n"),
            ("python3", "open(f'/tmp/{name}', 'w').write('x')\n"),
            ("python3", "cv2.imwrite('/tmp/a.png', c); cv2.imwrite('ws.png', c)\n"),
            ("python3", "open('/tmp/a.txt', 'w'); open('ws.txt', 'w')\n"),
            ("python3", "shutil.copy('/tmp/a.txt', 'ws.txt')\n"),
            ("python3", "shutil.move('ws.txt', '/tmp/b.txt')\n"),
            ("python3", "os.rename('ws.txt', '/tmp/b.txt')\n"),
            ("python3", "Path('/tmp/a.txt').rename('ws.txt')\n"),
            ("python3", "Path('ws.txt').rename('/tmp/b.txt')\n"),
            ("python3", "open('/tmp//', 'w').write('x')\n"),
            ("python3", "Path('/tmp/a').parent.write_text('x')\n"),
            ("python3", "workspace.Path('/tmp/a').write_text('x')\n"),
            ("python3", "torch.save(model, 'model.pt')\n"),
            ("node", "fs.writeFileSync(`/tmp/${name}`, 'x');\n"),
            ("node", "fs.writeFileSync('/tmp/' + name, 'x');\n"),
            ("node", "fs.writeFileSync('/tmp/../ws.txt', 'x');\n"),
            ("node", "fs.writeFileSync('out.txt', 'x');\n"),
            ("node", "fs.writeFileSync('/tmp/a.txt', 'x'); fs.writeFileSync('b.txt', 'y');\n"),
            ("node", "fs.renameSync('ws.txt', '/tmp/b.txt');\n"),
            ("ruby", "File.write(\"/tmp/#{name}\", 'x')\n"),
            ("ruby", "File.write('out.txt', 'x')\n"),
            ("ruby", "File.open(\"/tmp/#{name}\", 'w')\n"),
            ("ruby", "File.delete('/tmp/check.log', 'out.txt')\n"),
            ("ruby", "File.unlink('/tmp/check.log', 'out.txt')\n"),
            ("perl", "open(my $fh, '>', \"/tmp/$name\");\n"),
            ("perl", "open(my $fh, '>', 'out.txt');\n"),
            ("perl", "unlink('/tmp/a.txt', 'ws.txt');\n"),
        ] {
            assert!(script_writes_files(prog, code), "must count as workspace edit: ({prog}) {code}");
        }

        // Outside-deliverable mode (`allow_tmp = false`) MUST still flag `/tmp/` writes.
        assert!(script_writes_files_mode(
            "python3",
            "shutil.copy2('src.json', '/tmp/deliverable/out.json')",
            None,
            false
        ));

        // When the project itself lives under `/tmp/`, writes targeting files inside
        // `project_root` MUST count as workspace edits, while writes outside it stay scratch.
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_proj = Path::new("/tmp").join(format!("openmax-m28-tmpproj-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&tmp_proj).unwrap();
        let proj_out = tmp_proj.join("out.txt");
        let in_proj_cmd = format!("python3 -c \"open('{}', 'w').write('bad')\"", proj_out.display());
        assert_eq!(
            classify_author_bash_in(&in_proj_cmd, Some(&tmp_proj)),
            (true, false, false),
            "write into /tmp project_root must count as workspace edit"
        );
        let outside_scratch_cmd = "python3 -c \"open('/tmp/openmax-scratch/ok.txt', 'w').write('ok'); assert True\"";
        assert_eq!(
            classify_author_bash_in(outside_scratch_cmd, Some(&tmp_proj)),
            (false, true, false),
            "write into /tmp scratch outside /tmp project_root stays non-edit"
        );
        let _ = std::fs::remove_dir_all(&tmp_proj);

        // End-to-end: asserting scratch Python script that also writes a debug overlay to `/tmp/openmax-scratch/`
        // counts as clean verification `(edited=false, checked=true, masked=false)`.
        let scratch = std::env::temp_dir().join("openmax-scratch").join(format!("m28-tmpwrite-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let vis_check = scratch.join("check_vis.py");
        std::fs::write(
            &vis_check,
            "import cv2\ncv2.imwrite('/tmp/openmax-scratch/overlay.png', canvas)\nassert score > 0.9\n",
        )
        .unwrap();
        assert_eq!(classify_author_bash(&format!("python3 {}", vis_check.display())), (false, true, false));
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
