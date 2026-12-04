use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use open_max_core::config::ApprovalMode;
use open_max_core::state::Core;
use open_max_core::text::one_line;
use open_max_core::types::AgentEventEnvelope;
use tokio::sync::{mpsc, Notify};

const DIR: &str = ".worktrees";
const EXCLUDE: &str = ".worktrees/";
const SETTLE_CHECK: Duration = Duration::from_millis(500);
const STOP_CHECK: Duration = Duration::from_millis(20);
const STOP_GRACE: Duration = Duration::from_millis(250);
const STOPPED: &str = "a signal stopped it";

const REPOSITORY_VARIABLES: &str = "GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CONFIG \
    GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT GIT_OBJECT_DIRECTORY GIT_DIR GIT_WORK_TREE \
    GIT_IMPLICIT_WORK_TREE GIT_GRAFT_FILE GIT_INDEX_FILE GIT_NO_REPLACE_OBJECTS \
    GIT_REPLACE_REF_BASE GIT_PREFIX GIT_SHALLOW_FILE GIT_COMMON_DIR";

pub fn clear_repository_variables() {
    for name in REPOSITORY_VARIABLES.split_whitespace() {
        std::env::remove_var(name);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub worktree: bool,
    pub readonly: bool,
    pub json: bool,
}

pub async fn run(
    core: Arc<Core>,
    core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    project: &Path,
    task: String,
    opts: Options,
    quit: Arc<Notify>,
) -> i32 {
    let worktree = if opts.worktree {
        match Worktree::create(project, &task) {
            Ok(wt) => {
                let (r, b) = (wt.root.display(), &wt.branch);
                eprintln!("openmax: sub-agent working in {r} on branch {b}");
                Some(wt)
            }
            Err((code, reason)) => {
                eprintln!("openmax: {}", one_line(&reason));
                return crate::signalled().then(crate::quit_status).unwrap_or(code);
            }
        }
    } else {
        eprintln!(
            "openmax: sub-agent working read-only in {}",
            project.display()
        );
        None
    };
    let run_dir = worktree.as_ref().map_or(project, |w| &w.project);
    let mode = if opts.worktree && !opts.readonly {
        core.approval_mode(project)
    } else {
        ApprovalMode::Readonly
    };
    core.hold_approval_mode(run_dir, mode);
    let code = if crate::signalled() {
        crate::quit_status()
    } else {
        let args = crate::headless::HeadlessArgs {
            prompts: vec![task.clone()],
            project: run_dir.to_path_buf(),
            continue_session: false,
            session: None,
            json: opts.json,
            second_look: false,
            check_options: crate::check::CheckOptions::default(),
            internal_checker: false,
            quit: quit.clone(),
        };
        crate::headless::run(core.clone(), core_rx, args).await
    };
    open_max_core::execution::kill_process_groups();
    let kept = match worktree {
        Some(wt) => {
            let (kept, line) = if settled(&core) {
                wt.finish(&task)
            } else {
                let (r, b) = (wt.root.display(), &wt.branch);
                (false, format!("the sub-agent's turn did not stop in time, so its work stays as it is in {r} on branch {b}"))
            };
            eprintln!("openmax: {}", one_line(&line));
            kept
        }
        None => true,
    };
    drop(quit);
    if crate::stopped_by_a_signal() {
        crate::quit_status()
    } else if !kept && code == 0 {
        1
    } else {
        code
    }
}

fn settled(core: &Core) -> bool {
    use std::sync::TryLockError;
    let deadline = Instant::now() + SETTLE_CHECK;
    loop {
        match core.running.try_lock() {
            Ok(r) => return r.is_empty(),
            Err(TryLockError::Poisoned(r)) => return r.into_inner().is_empty(),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return false,
        }
    }
}

struct Worktree {
    parent: PathBuf,
    root: PathBuf,
    project: PathBuf,
    branch: String,
    base: String,
}

impl Worktree {
    fn create(project: &Path, task: &str) -> Result<Self, (i32, String)> {
        let parent = std::fs::canonicalize(project)
            .map_err(|e| (1, format!("cannot resolve {}: {e}", project.display())))?;
        let raw_prefix = run_git(&parent, &["rev-parse", "--show-prefix"], Step::Settled)
            .map_err(|e| {
                let d = parent.display();
                (2, format!("--subagent --worktree runs its child in a git worktree, and {d} is not in a git repository: {e}"))
            })?;
        let prefix = raw_prefix.strip_suffix(b"\n").unwrap_or(&raw_prefix);
        let prefix = path_from_bytes(prefix.strip_suffix(b"/").unwrap_or(prefix));
        let base = git(&parent, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .map_err(|_| (2, "--subagent --worktree starts its child from HEAD, and this repository has no commit yet".into()))?;
        if run_git(&parent, &["status", "--porcelain"], Step::Launch).is_ok_and(|s| !s.is_empty()) {
            let short = &base[..base.len().min(12)];
            eprintln!("openmax: the sub-agent starts from HEAD ({short}); uncommitted changes in this tree are not in its worktree");
        }
        let slug = name(task);
        let root = parent.join(DIR).join(&slug);
        let wt_project = if prefix.as_os_str().is_empty() {
            root.clone()
        } else {
            root.join(&prefix)
        };
        let wt = Self {
            parent,
            root,
            project: wt_project,
            branch: format!("subagent/{slug}"),
            base,
        };
        let o = OsStr::new;
        let add = [
            o("worktree"),
            o("add"),
            o("--quiet"),
            o("-b"),
            o(&wt.branch),
            wt.root.as_os_str(),
            o(&wt.base),
        ];
        if let Err(e) = run_git(&wt.parent, &add, Step::Checkout) {
            let left = if wt.remove().is_ok() || !wt.root.exists() {
                wt.drop_branch();
                String::new()
            } else {
                format!(
                    "; it stays at {} on branch {}",
                    wt.root.display(),
                    wt.branch
                )
            };
            return Err((
                1,
                format!("cannot make the sub-agent's worktree: {e}{left}"),
            ));
        }
        let reason = match (std::fs::canonicalize(&wt.root), std::fs::canonicalize(&wt.project)) {
            (Ok(r), Ok(p)) if r.starts_with(&wt.parent) && p.starts_with(&r) => {
                exclude(&wt.parent);
                return Ok(wt);
            }
            (_, Ok(p)) => format!("the sub-agent's directory resolved to {}, outside its worktree in this project", p.display()),
            (_, Err(_)) => format!("HEAD has no {}, so the sub-agent's worktree has no copy of this directory; run --subagent from one HEAD has", prefix.display()),
        };
        if wt.remove().is_ok() {
            wt.drop_branch();
        }
        Err((2, reason))
    }

    fn finish(self, task: &str) -> (bool, String) {
        let (br, root) = (&self.branch, self.root.display());
        let branch = format!("refs/heads/{br}");
        // Never commit onto another branch the child checked out.
        let detached = match git(&self.root, &["symbolic-ref", "-q", "HEAD"]) {
            Ok(head) if head == branch => Ok(()),
            _ => git(&self.root, &["update-ref", "--no-deref", "HEAD", "HEAD"]).map(drop),
        };
        let tip = detached
            .and_then(|()| git(&self.root, &["add", "--all"]))
            .and_then(|_| {
                if git(
                    &self.root,
                    &["diff", "--cached", "--quiet", "--ignore-submodules=none"],
                )
                .is_ok()
                {
                    return Ok(());
                }
                let msg = format!("openmax sub-agent: {}", headline(task));
                let args = [
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--quiet",
                    "-m",
                    &msg,
                ];
                git(&self.root, &args).map(drop)
            })
            .and_then(|()| git(&self.root, &["rev-parse", "HEAD"]))
            .and_then(|tip| git(&self.root, &["update-ref", &branch, &tip]).map(|_| tip));
        let tip = match tip {
            Ok(tip) => tip,
            Err(e) => {
                return (
                    false,
                    format!(
                        "the sub-agent's changes are not on branch {br} ({e}); they stay in {root}"
                    ),
                )
            }
        };
        match self.unsaved(&tip) {
            Ok(left) if left.is_empty() => {}
            Ok(left) => {
                let paths = left.join(", ");
                return (false, format!("the sub-agent's work in {paths} is not on branch {br}, as no commit here can hold it; it stays in {root}"));
            }
            Err(e) => {
                return (
                    false,
                    format!(
                    "the sub-agent's work may not all be on branch {br} ({e}); it stays in {root}"
                ),
                )
            }
        }
        let removed = self.remove();
        let unchanged = tip == self.base;
        let mut line = if unchanged {
            "the sub-agent changed nothing".to_string()
        } else {
            let stat = match git(&self.parent, &["diff", "--shortstat", &self.base, &tip]) {
                Ok(s) if s.is_empty() => ": no net change".into(),
                Ok(s) => format!(": {s}"),
                Err(_) => String::new(),
            };
            format!("the sub-agent's changes are on branch {br}{stat}")
        };
        match removed {
            Ok(()) if unchanged => {
                self.drop_branch();
                line.push_str(", so no branch was kept");
            }
            Ok(()) => {}
            Err(e) => {
                line.push_str(&format!("; its worktree stays at {root}: {e}"));
                return (false, line);
            }
        }
        (true, line)
    }

    fn unsaved(&self, tip: &str) -> Result<Vec<String>, String> {
        let status = run_git(
            &self.root,
            &["status", "--porcelain", "-z", "--ignore-submodules=none"],
            Step::Settled,
        )?;
        let (mut left, mut recs) = (
            Vec::new(),
            status.split(|&b| b == 0).filter(|r| !r.is_empty()),
        );
        while let Some(rec) = recs.next() {
            if let Some(path) = rec.get(3..) {
                left.push(path);
            }
            if matches!(rec.first(), Some(b'R' | b'C')) {
                let _ = recs.next();
            }
        }
        let changes = run_git(
            &self.root,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--ignore-submodules=none",
                &self.base,
                tip,
            ],
            Step::Settled,
        )?;
        let mut fields = changes.split(|&b| b == 0);
        while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
            let Ok(change) = std::str::from_utf8(change) else {
                continue;
            };
            let mut parts = change.split(' ');
            if parts.nth(1) != Some("160000") {
                continue;
            }
            let Some(commit) = parts.nth(1) else { continue };
            let refs = [
                "for-each-ref",
                "--count=1",
                "--contains",
                commit,
                "refs/remotes/",
            ];
            let held =
                git(&self.root.join(path_from_bytes(path)), &refs).is_ok_and(|s| !s.is_empty());
            if !held && !left.contains(&path) {
                left.push(path);
            }
        }
        Ok(left.into_iter().map(path_report).collect())
    }

    fn remove(&self) -> Result<(), String> {
        let o = OsStr::new;
        let removed = git(
            &self.parent,
            &[
                o("worktree"),
                o("remove"),
                o("--force"),
                self.root.as_os_str(),
            ],
        );
        let _ = std::fs::remove_dir(self.parent.join(DIR));
        removed.map(drop)
    }

    fn drop_branch(&self) {
        let branch = format!("refs/heads/{}", self.branch);
        let _ = git(&self.parent, &["update-ref", "-d", &branch, &self.base]);
    }
}

fn exclude(parent: &Path) {
    let Some(mut file) = lock(parent, Step::Settled) else {
        return;
    };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() || text.lines().any(|l| l.trim() == EXCLUDE) {
        return;
    }
    let sep = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let _ = file.write_all(format!("{sep}# openmax sub-agent worktrees\n{EXCLUDE}\n").as_bytes());
}

fn lock(parent: &Path, step: Step) -> Option<std::fs::File> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "info/exclude",
    ];
    let raw = run_git(parent, &args, step).ok()?;
    let path = path_from_bytes(raw.strip_suffix(b"\n").unwrap_or(&raw));
    let _ = path.parent().map(std::fs::create_dir_all);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)
        .ok()?;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if !crate::signalled() => {
                std::thread::sleep(STOP_CHECK);
            }
            Err(_) => return None,
        }
    }
}

fn name(task: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut slug = String::new();
    for word in task
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if slug.len() + word.len() > 32 {
            break;
        }
        slug.push_str(&word.to_ascii_lowercase());
        slug.push('-');
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (std::process::id(), std::time::SystemTime::now()).hash(&mut hash);
    format!("{slug}{:08x}", hash.finish() as u32)
}

fn headline(task: &str) -> String {
    let line = one_line(task.trim().lines().next().unwrap_or_default());
    match line.char_indices().nth(60) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Settled,
    Launch,
    Checkout,
}

fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, String> {
    run_git(dir, args, Step::Settled).map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

fn drain_pipe<R: Read + Send + 'static>(
    pipe: Option<R>,
    idx: usize,
    tx: std::sync::mpsc::Sender<(usize, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut bytes);
        }
        let _ = tx.send((idx, bytes));
    });
}

fn run_git<S: AsRef<OsStr>>(dir: &Path, args: &[S], step: Step) -> Result<Vec<u8>, String> {
    let grace = if step == Step::Settled {
        crate::STOP_SETTLE
    } else {
        Duration::ZERO
    };
    // Serialize concurrent `git worktree` ops against the shared exclude lock.
    let _turn = args
        .first()
        .filter(|a| a.as_ref() == OsStr::new("worktree"))
        .and_then(|_| lock(dir, step));
    if grace.is_zero() && crate::signalled() {
        return Err(STOPPED.into());
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    if step != Step::Checkout {
        cmd.args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="]);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    let (tx, drained) = std::sync::mpsc::channel();
    drain_pipe(child.stdout.take(), 0, tx.clone());
    drain_pipe(child.stderr.take(), 1, tx);
    let (mut output, mut open, mut stop_at) = ([Vec::new(), Vec::new()], 2usize, None);
    while open > 0 {
        match drained.recv_timeout(STOP_CHECK) {
            Ok((idx, bytes)) => {
                output[idx] = bytes;
                open -= 1;
            }
            Err(_) if crate::signalled() => {
                if Instant::now() >= *stop_at.get_or_insert_with(|| Instant::now() + grace) {
                    stop_group(&mut child, &drained, open);
                    return Err(STOPPED.into());
                }
            }
            Err(_) => {}
        }
    }
    let status = child.wait().map_err(|e| format!("cannot run git: {e}"))?;
    let [stdout, stderr] = output;
    if !status.success() {
        return Err(one_line(String::from_utf8_lossy(&stderr).trim()));
    }
    Ok(stdout)
}

fn stop_group(
    child: &mut std::process::Child,
    drained: &std::sync::mpsc::Receiver<(usize, Vec<u8>)>,
    mut open: usize,
) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: group id is the pid of this process's own unreaped child.
        unsafe { libc::kill(-group, libc::SIGTERM) };
        let deadline = Instant::now() + STOP_GRACE;
        while open > 0
            && drained
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok()
        {
            open -= 1;
        }
        // SAFETY: child is reaped only below.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = (drained, &mut open);
    let _ = child.kill();
    let _ = child.wait();
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn path_report(path: &[u8]) -> String {
    let printable = |b: u8| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\';
    if path.iter().all(|&b| printable(b)) {
        return String::from_utf8_lossy(path).into_owned();
    }
    let mut out = String::from("\"");
    for &b in path {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            b if printable(b) => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch name is a slug of the task's first words (as many as fit in
    /// 32 characters) and eight hex digits, so it is a valid ref whatever
    /// the task holds.
    #[test]
    fn a_name_is_the_tasks_first_words_and_a_suffix() {
        let hex = |suffix: &str| suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_hexdigit());
        let name = name("Fix the flaky retry test in crates/core, then run `cargo test`!");
        let (slug, suffix) = name.rsplit_once('-').unwrap();
        assert_eq!(
            slug, "fix-the-flaky-retry-test-in",
            "adding crates would pass 32 characters"
        );
        assert!(hex(suffix), "{name}");
        let bare = super::name("修正 ¿? ü");
        assert!(
            hex(&bare),
            "a task with no ascii word is the suffix alone: {bare}"
        );
        let long = super::name(&"a".repeat(40));
        assert!(hex(&long), "a first word past the cap is left out: {long}");
        // The branch the recipe's example shows is the one its task gets.
        let example = super::name("make the flaky retry test deterministic");
        let recipe = open_max_core::spec::render("subagent").unwrap();
        assert!(
            recipe.contains(&format!("subagent/{}", &example[..example.len() - 8])),
            "{example}"
        );
    }

    /// A turn still starting holds the running list's lock while it waits on
    /// the session index, as long as another openmax keeps it: the settle
    /// check counts a lock held past its bound as a turn that has not
    /// settled, instead of waiting with it, and waits out a lock held for a
    /// moment. A listed turn has not settled either.
    #[test]
    fn the_settle_check_never_waits_on_a_held_running_list() {
        let dir = crate::test_temp_dir("openmax-settled");
        let (core, _events) = Core::new(dir.clone()).unwrap();
        assert!(settled(&core), "no turn is listed");
        core.running.lock().unwrap().insert("s".into());
        assert!(!settled(&core), "a listed turn has not settled");
        core.running.lock().unwrap().clear();
        // A turn that settles holds the lock only to send its last event.
        let (taken, holding) = std::sync::mpsc::channel();
        let briefly = {
            let core = core.clone();
            std::thread::spawn(move || {
                let running = core.running.lock().unwrap();
                let _ = taken.send(());
                std::thread::sleep(Duration::from_millis(10));
                drop(running);
            })
        };
        holding.recv().unwrap();
        assert!(settled(&core), "a lock held for a moment is waited for");
        briefly.join().unwrap();
        let held = core.running.lock().unwrap();
        let (sent, verdict) = std::sync::mpsc::channel();
        let checking = core.clone();
        std::thread::spawn(move || sent.send(settled(&checking)));
        let verdict = verdict.recv_timeout(Duration::from_secs(2));
        drop(held);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(
            verdict,
            Ok(false),
            "a list held past the bound counts as a turn not settled"
        );
    }

    /// The commit subject is the task's first line on one line, cut at 60
    /// characters.
    #[test]
    fn a_headline_is_the_first_line_cut_short() {
        assert_eq!(headline("  fix it\nthen the rest"), "fix it");
        assert_eq!(headline(&"é".repeat(70)), format!("{}…", "é".repeat(60)));
        assert_eq!(headline(&"x".repeat(60)), "x".repeat(60));
    }

    /// A reported path keeps one line and one reading: a byte that is not
    /// printable, or one a quoted name escapes, is written as an escape, and
    /// a path of plain bytes is not quoted at all.
    #[test]
    fn a_reported_path_escapes_what_would_break_the_line() {
        assert_eq!(path_report(b"notes.txt"), "notes.txt");
        assert_eq!(path_report(b"dir/notes.txt"), "dir/notes.txt");
        assert_eq!(path_report(b"a\nb"), "\"a\\nb\"");
        assert_eq!(path_report(b"inner\xff"), "\"inner\\xff\"");
        assert_eq!(path_report(b"q\"uote"), "\"q\\\"uote\"");
        assert_eq!(path_report(b"back\\slash"), "\"back\\\\slash\"");
        assert_ne!(
            path_report(b"a b"),
            path_report(b"a\nb"),
            "two paths read the same"
        );
    }

    /// A nested repository whose directory name is not UTF-8 is looked up
    /// where it is. Its commit is held by a remote-tracking ref there, as one
    /// the child fetched is, so the branch's record of it carries the work
    /// and the report names nothing. Read as text before the lookup, the name
    /// would be a different directory, the lookup would fail, and the run
    /// would keep a worktree whose work is safe. Linux only: a name is bytes
    /// there, and a macOS volume refuses one that is not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_nested_repository_is_found_by_the_bytes_of_its_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::process::Command;
        let base = std::env::temp_dir().join(format!("omx-subagent-bytes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let run = |dir: &Path, args: &[&OsStr]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .args(args)
                // The machine's identity and config are not this test's.
                .env("GIT_AUTHOR_NAME", "openmax test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "openmax test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let o = OsStr::new;
        run(&base, &[o("init"), o("-q"), o(".")]);
        std::fs::write(base.join("a.txt"), "outer\n").unwrap();
        run(&base, &[o("add"), o("a.txt")]);
        run(&base, &[o("commit"), o("-qm"), o("outer")]);
        let made = run(&base, &[o("rev-parse"), o("HEAD")]);

        // The nested repository, at a name git records and reports byte for
        // byte, with a commit its remote holds.
        let name = OsStr::from_bytes(b"inner\xff");
        let nested = base.join(name);
        std::fs::create_dir_all(&nested).unwrap();
        run(&nested, &[o("init"), o("-q"), o(".")]);
        std::fs::write(nested.join("b.txt"), "inner\n").unwrap();
        run(&nested, &[o("add"), o("b.txt")]);
        run(&nested, &[o("commit"), o("-qm"), o("inner")]);
        let inner = run(&nested, &[o("rev-parse"), o("HEAD")]);
        run(
            &nested,
            &[o("update-ref"), o("refs/remotes/origin/main"), o(&inner)],
        );
        // The outer repository records the nested one by its commit.
        run(&base, &[o("add"), name]);
        run(&base, &[o("commit"), o("-qm"), o("nested")]);
        let tip = run(&base, &[o("rev-parse"), o("HEAD")]);

        let tree = Worktree {
            parent: base.clone(),
            root: base.clone(),
            project: base.clone(),
            branch: "subagent/bytes".into(),
            base: made,
        };
        let left = tree.unsaved(&tip).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            left.is_empty(),
            "a nested commit its remote holds is reported as left behind: {left:?}"
        );
    }
}
