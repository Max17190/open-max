//! `openmax --subagent "<task>" --worktree` or `--readonly`: one task, run by
//! one child session in a new git worktree or in-place in `readonly` mode.
//!
//! The child runs in this process, on print mode's path, so its events print
//! as `-p` prints them and nothing reaches any request: no tool, no prompt
//! line, no scheduler. With `--worktree`, the worktree is made under the
//! project (`.worktrees/<name>`), so the trust the human granted the project
//! covers it as it covers any subdirectory, and the child is held to the
//! project's approval mode or a stricter one; however the child ends, its
//! tools are stopped, its changes are committed to its branch, and the
//! worktree is removed. With `--readonly` (without `--worktree`), the child
//! runs in place under `ApprovalMode::Readonly` without requiring a git
//! repository or creating a worktree.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use open_max_core::state::Core;
use open_max_core::text::one_line;
use open_max_core::types::AgentEventEnvelope;
use tokio::sync::{mpsc, Notify};

/// The directory under the project that holds sub-agent worktrees.
const DIR: &str = ".worktrees";

/// The pattern a run adds to the repository's own exclude file
/// (`info/exclude`, which is never committed) when it is not there yet: the
/// worktrees stay out of the project's `git status`, and out of its glob and
/// grep, which read the same file. It is never removed, so no run can take it
/// from another. Git and the walker stop at a worktree's own root, so the
/// child still sees its files.
const EXCLUDE: &str = ".worktrees/";

/// The variables that choose a repository, a working tree or an index for
/// git, as `git rev-parse --local-env-vars` names them: git clears them
/// itself when it works in another repository.
const REPOSITORY_VARIABLES: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Clear `REPOSITORY_VARIABLES` from this process's environment. Set by a
/// caller (a git hook, a script run by git), they would point the sub-agent's
/// git commands, and its child's tools, at another repository, working tree
/// or index than the worktree's. Called before any thread starts, so the
/// change races no reader of the environment.
pub fn clear_repository_variables() {
    for name in REPOSITORY_VARIABLES {
        std::env::remove_var(name);
    }
}

/// Execution options for `--subagent`.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub worktree: bool,
    pub readonly: bool,
    pub json: bool,
}

/// Run `task` in a new worktree of the repository `project` is in (or in place
/// in `readonly` mode when `opts.worktree` is false), and return the exit
/// status: the child's, as print mode's, or 128 plus a signal's number. `quit`
/// is held until cleanup is done, so a signal then is read as the stop it is,
/// and only a second one exits at once.
pub async fn run(
    core: Arc<Core>,
    core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    project: &Path,
    task: String,
    opts: Options,
    quit: Arc<Notify>,
) -> i32 {
    if !opts.worktree {
        // In-place read-only subagent: requires no git repository and creates no worktree.
        core.hold_approval_mode(project, open_max_core::config::ApprovalMode::Readonly);
        eprintln!("openmax: sub-agent working read-only in {}", project.display());
        let code = if crate::signalled() {
            crate::quit_status()
        } else {
            let args = crate::headless::HeadlessArgs {
                prompts: vec![task],
                project: project.to_path_buf(),
                continue_session: false,
                session: None,
                json: opts.json,
                second_look: false,
                check_options: crate::check::CheckOptions::default(),
                internal_checker: false,
                quit: quit.clone(),
            };
            crate::headless::run(core, core_rx, args).await
        };
        open_max_core::execution::kill_process_groups();
        drop(quit);
        return if crate::stopped_by_a_signal() { crate::quit_status() } else { code };
    }
    let worktree = match Worktree::create(project, &task) {
        Ok(worktree) => worktree,
        Err((code, reason)) => {
            eprintln!("openmax: {}", one_line(&reason));
            return if crate::signalled() { crate::quit_status() } else { code };
        }
    };
    eprintln!(
        "openmax: sub-agent working in {} on branch {}",
        worktree.root.display(),
        worktree.branch
    );
    // The project's own mode, or stricter (`readonly` if requested): never a
    // looser choice saved for a path inside the worktree.
    let held_mode = if opts.readonly {
        open_max_core::config::ApprovalMode::Readonly
    } else {
        core.approval_mode(project)
    };
    core.hold_approval_mode(&worktree.project, held_mode);
    // A signal while the worktree was made leaves no turn to run.
    let code = if crate::signalled() {
        crate::quit_status()
    } else {
        let args = crate::headless::HeadlessArgs {
            prompts: vec![task.clone()],
            project: worktree.project.clone(),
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
    // A turn that did not settle in time still owns its tool groups, and no
    // tool may write in the worktree while it is committed and removed.
    open_max_core::execution::kill_process_groups();
    // A turn the stop's deadline left behind can have a file tool, which
    // runs in this process, still writing in the worktree: its work stays
    // where it is.
    let (kept, line) = match settled(&core) {
        true => worktree.finish(&task),
        false => (false, format!(
            "the sub-agent's turn did not stop in time, so its work stays as it is in {} on branch {}",
            worktree.root.display(),
            worktree.branch
        )),
    };
    eprintln!("openmax: {}", one_line(&line));
    drop(quit);
    if crate::stopped_by_a_signal() {
        crate::quit_status()
    } else if !kept && code == 0 {
        1
    } else {
        code
    }
}

/// How long `settled` waits for the running list's lock: a turn that
/// settles holds it for the moment it takes to send its last event.
const SETTLE_CHECK: Duration = Duration::from_millis(500);

/// Whether the child's turn has settled. A turn takes itself off the
/// running list before its last event, so one still listed is one the stop's
/// deadline left behind. A turn still starting holds the list's lock while
/// it waits on the session index, for as long as another openmax keeps it,
/// so a lock still held after `SETTLE_CHECK` counts as a turn that has not
/// settled, and the check never waits on it.
fn settled(core: &Core) -> bool {
    use std::sync::TryLockError;
    let deadline = Instant::now() + SETTLE_CHECK;
    loop {
        match core.running.try_lock() {
            Ok(running) => return running.is_empty(),
            Err(TryLockError::Poisoned(running)) => return running.into_inner().is_empty(),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return false,
        }
    }
}

struct Worktree {
    /// The canonical project the command ran in.
    parent: PathBuf,
    /// The worktree's root, in the parent's `.worktrees`.
    root: PathBuf,
    /// Where the child runs: the parent's place in the repository, inside
    /// the worktree.
    project: PathBuf,
    branch: String,
    /// The commit the worktree was made at.
    base: String,
}

impl Worktree {
    /// Make a worktree of HEAD on a new branch, or say why not, with the
    /// exit status: 2 outside a git repository, before its first commit, or
    /// where the worktree would have no copy of this directory inside the
    /// project; 1 when git or the filesystem fails.
    fn create(project: &Path, task: &str) -> Result<Self, (i32, String)> {
        let parent = std::fs::canonicalize(project)
            .map_err(|e| (1, format!("cannot resolve {}: {e}", project.display())))?;
        let prefix = run_git(&parent, &["rev-parse", "--show-prefix"], Step::Settled).map_err(|e| {
            (2, format!("--subagent --worktree runs its child in a git worktree, and {} is not in a git repository: {e}", parent.display()))
        })?;
        // This directory's path in the repository, byte for byte as git
        // wrote it: only the newline and the trailing slash are git's.
        let prefix = prefix.strip_suffix(b"\n").unwrap_or(&prefix);
        let prefix = path_from_bytes(prefix.strip_suffix(b"/").unwrap_or(prefix));
        let base = git(&parent, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).map_err(|_| {
            (2, "--subagent --worktree starts its child from HEAD, and this repository has no commit yet".to_string())
        })?;
        if run_git(&parent, &["status", "--porcelain"], Step::Launch).is_ok_and(|status| !status.is_empty()) {
            eprintln!(
                "openmax: the sub-agent starts from HEAD ({}); uncommitted changes in this tree are not in its worktree",
                &base[..base.len().min(12)]
            );
        }
        let dir = parent.join(DIR);
        let name = name(task);
        let root = dir.join(&name);
        let project = match prefix.as_os_str().is_empty() {
            true => root.clone(),
            false => root.join(&prefix),
        };
        let worktree = Worktree { parent, root, project, branch: format!("subagent/{name}"), base };
        let add = [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--quiet"),
            OsStr::new("-b"),
            OsStr::new(&worktree.branch),
            worktree.root.as_os_str(),
            OsStr::new(&worktree.base),
        ];
        if let Err(e) = run_git(&worktree.parent, &add, Step::Checkout) {
            // A post-checkout hook that fails does so once the worktree and
            // its branch exist, with nothing in them yet.
            let left = match worktree.remove().is_ok() || !worktree.root.exists() {
                true => {
                    worktree.drop_branch();
                    String::new()
                }
                false => format!("; it stays at {} on branch {}", worktree.root.display(), worktree.branch),
            };
            return Err((1, format!("cannot make the sub-agent's worktree: {e}{left}")));
        }
        // The child's directory lies inside its worktree, which lies inside
        // the project: that place is what extends the project's trust to it,
        // and keeps its edits out of the project's tree. A link can point out
        // of either, as a `.worktrees` that is one does, or a directory HEAD
        // holds as one.
        let root = std::fs::canonicalize(&worktree.root);
        let reason = match (root, std::fs::canonicalize(&worktree.project)) {
            (Ok(root), Ok(path)) if root.starts_with(&worktree.parent) && path.starts_with(&root) => {
                // Only for a worktree that stays: a refusal leaves nothing.
                exclude(&worktree.parent);
                return Ok(worktree);
            }
            (_, Ok(path)) => format!(
                "the sub-agent's directory resolved to {}, outside its worktree in this project",
                path.display()
            ),
            (_, Err(_)) => format!(
                "HEAD has no {}, so the sub-agent's worktree has no copy of this directory; run --subagent from one HEAD has",
                prefix.display()
            ),
        };
        if worktree.remove().is_ok() {
            worktree.drop_branch();
        }
        Err((2, reason))
    }

    /// Commit what the child changed to its branch and remove the worktree.
    /// Returns whether all of that happened (the changes safe on the branch,
    /// or none, and the worktree gone), and the line that says where things
    /// are.
    fn finish(self, task: &str) -> (bool, String) {
        let branch = format!("refs/heads/{}", self.branch);
        // The snapshot goes on this branch or on a detached HEAD, never on a
        // branch the child switched to, which can be one of the user's.
        let detached = match git(&self.root, &["symbolic-ref", "-q", "HEAD"]) {
            Ok(head) if head == branch => Ok(()),
            _ => git(&self.root, &["update-ref", "--no-deref", "HEAD", "HEAD"]).map(drop),
        };
        let committed = detached.and_then(|()| git(&self.root, &["add", "--all"])).and_then(|_| {
            // Exits 1 when something is staged, a nested repository included
            // whatever the repository's settings ignore.
            if git(&self.root, &["diff", "--cached", "--quiet", "--ignore-submodules=none"]).is_ok() {
                return Ok(());
            }
            let message = format!("openmax sub-agent: {}", headline(task));
            // A snapshot of the child's work, made on the way out, possibly
            // under a stop: commit signing could wait on a person, so it is
            // off, as the repository's hooks are (`run_git`).
            let commit = ["-c", "commit.gpgsign=false", "commit", "--quiet", "-m"];
            git(&self.root, &[&commit[..], &[message.as_str()]].concat()).map(drop)
        });
        // A child that switched branches or detached HEAD still leaves its
        // work on this branch. Until it is there, the worktree is the only
        // place that holds it, so a step that fails keeps the worktree.
        let kept = committed
            .and_then(|()| git(&self.root, &["rev-parse", "HEAD"]))
            .and_then(|tip| git(&self.root, &["update-ref", branch.as_str(), tip.as_str()]).map(|_| tip));
        let tip = match kept {
            Ok(tip) => tip,
            Err(e) => {
                let line = format!("the sub-agent's changes are not on branch {} ({e}); they stay in {}", self.branch, self.root.display());
                return (false, line);
            }
        };
        let line = match self.unsaved(&tip) {
            Ok(left) if left.is_empty() => None,
            Ok(left) => Some(format!(
                "the sub-agent's work in {} is not on branch {}, as no commit here can hold it; it stays in {}",
                left.join(", "),
                self.branch,
                self.root.display()
            )),
            Err(e) => Some(format!(
                "the sub-agent's work may not all be on branch {} ({e}); it stays in {}",
                self.branch,
                self.root.display()
            )),
        };
        if let Some(line) = line {
            return (false, line);
        }
        let removed = self.remove();
        let unchanged = tip == self.base;
        let mut line = if unchanged {
            "the sub-agent changed nothing".to_string()
        } else {
            let stat = match git(&self.parent, &["diff", "--shortstat", self.base.as_str(), tip.as_str()]) {
                Ok(stat) if stat.is_empty() => ": no net change".to_string(),
                Ok(stat) => format!(": {stat}"),
                Err(_) => String::new(),
            };
            format!("the sub-agent's changes are on branch {}{stat}", self.branch)
        };
        match removed {
            Ok(()) if unchanged => {
                self.drop_branch();
                line.push_str(", so no branch was kept");
            }
            Ok(()) => {}
            Err(e) => {
                line.push_str(&format!("; its worktree stays at {}: {e}", self.root.display()));
                return (false, line);
            }
        }
        (true, line)
    }

    /// What the snapshot `tip` could not put on the branch, by path, which
    /// would go with the worktree: work inside a nested repository or a
    /// submodule, of which a commit here records only that repository's
    /// commit, checked whatever the repository's settings ignore; and a
    /// commit the child made in one, clean or not, which the branch records
    /// only by its id, unless a remote-tracking branch there holds it, as it
    /// does a commit the child fetched.
    fn unsaved(&self, tip: &str) -> Result<Vec<String>, String> {
        let status = run_git(&self.root, &["status", "--porcelain", "-z", "--ignore-submodules=none"], Step::Settled)?;
        // Each record ends in NUL: two status letters, a space, then the path
        // bytes, which are kept exactly as git wrote them, so a name that is
        // not UTF-8 still names the directory the child worked in. A rename
        // or copy gives its new path, then the one it came from.
        let mut left: Vec<&[u8]> = Vec::new();
        let mut records = status.split(|byte| *byte == 0).filter(|record| !record.is_empty());
        while let Some(record) = records.next() {
            if let Some(path) = record.get(3..) {
                left.push(path);
            }
            if matches!(record.first(), Some(&b'R') | Some(&b'C')) {
                let _ = records.next();
            }
        }
        let changes = ["diff-tree", "-r", "-z", "--ignore-submodules=none", self.base.as_str(), tip];
        let changes = run_git(&self.root, &changes, Step::Settled)?;
        // `:<mode> <mode> <id> <id> <status>`, then the path, each ending in
        // NUL; a repository's commit has mode 160000.
        let mut fields = changes.split(|byte| *byte == 0);
        while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
            let Ok(change) = std::str::from_utf8(change) else {
                continue;
            };
            let [_, "160000", _, commit, _] = change.split(' ').collect::<Vec<_>>()[..] else {
                continue;
            };
            let refs = ["for-each-ref", "--count=1", "--contains", commit, "refs/remotes/"];
            let held = git(&self.root.join(path_from_bytes(path)), &refs).is_ok_and(|held| !held.is_empty());
            if !held && !left.contains(&path) {
                left.push(path);
            }
        }
        // A path is reported, not resolved: the line renders it with every
        // byte that is not printable escaped, so two paths never read alike
        // and the line stays one line.
        Ok(left.iter().map(|path| path_report(path)).collect())
    }

    /// Remove the worktree, ignored files included, then `.worktrees` if it
    /// is empty.
    fn remove(&self) -> Result<(), String> {
        let remove = [OsStr::new("worktree"), OsStr::new("remove"), OsStr::new("--force"), self.root.as_os_str()];
        let removed = git(&self.parent, &remove);
        self.remove_dir();
        removed.map(drop)
    }

    /// Delete the branch, only while it still points at the base commit.
    fn drop_branch(&self) {
        let branch = format!("refs/heads/{}", self.branch);
        let _ = git(&self.parent, &["update-ref", "-d", branch.as_str(), self.base.as_str()]);
    }

    /// Remove `.worktrees` if it is empty: the call does nothing to one that
    /// another run or the user still keeps anything in.
    fn remove_dir(&self) {
        let _ = std::fs::remove_dir(self.parent.join(DIR));
    }
}

/// Add `EXCLUDE` to the repository's exclude file unless a line there is it
/// already. Best effort: a file that cannot be read or written leaves the
/// worktrees visible to the project's status, glob and grep, nothing worse.
fn exclude(parent: &Path) {
    use std::io::{Read, Write};
    // Held while the file is read and written, so runs that start together
    // add the line once.
    let Some(mut file) = lock(parent, Step::Settled) else { return };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return;
    }
    if text.lines().any(|line| line.trim() == EXCLUDE) {
        return;
    }
    let separator = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    let _ = file.write_all(format!("{separator}# openmax sub-agent worktrees\n{EXCLUDE}\n").as_bytes());
}

/// The repository's exclude file, open and locked once no other run holds it,
/// or None: it cannot be had, or a stop came while another run held it (or,
/// for a `step` of the launch, before).
fn lock(parent: &Path, step: Step) -> Option<std::fs::File> {
    let path = run_git(parent, &["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"], step).ok()?;
    let path = path_from_bytes(path.strip_suffix(b"\n").unwrap_or(&path));
    let _ = path.parent().map(std::fs::create_dir_all);
    let file = std::fs::OpenOptions::new().read(true).append(true).create(true).open(&path).ok()?;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if !crate::signalled() => std::thread::sleep(STOP_CHECK),
            Err(_) => return None,
        }
    }
}

/// The worktree's directory and its branch's last part: the task's first
/// words, for a person reading `git branch`, then eight hex digits of the
/// process and the clock, which keep runs apart.
fn name(task: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut slug = String::new();
    for word in task.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| !word.is_empty()) {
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

/// The task's first line, short enough for a commit subject.
fn headline(task: &str) -> String {
    let line = one_line(task.trim().lines().next().unwrap_or_default());
    match line.char_indices().nth(60) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// How a git command of the run meets a stop and the repository's hooks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// One a stop waits for, as the snapshot and the cleanup are, for up to
    /// `STOP_SETTLE`: it runs no hook and no file-system monitor of the
    /// repository's, which could hold it up, or veto the snapshot, but can
    /// run its filters (`git add` runs its clean filters), which can take as
    /// long as they like.
    Settled,
    /// One of the launch, before anything of the child's exists, which a
    /// stop ends instead of waiting for; no hook either.
    Launch,
    /// The launch's `git worktree add`, which a stop ends too, and which
    /// runs the repository's hooks, `post-checkout` included, as any new
    /// checkout does.
    Checkout,
}

/// `run_git`'s stdout as text, trimmed.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, String> {
    run_git(dir, args, Step::Settled).map(|stdout| String::from_utf8_lossy(&stdout).trim().to_string())
}

/// How often a git command looks for a stop.
const STOP_CHECK: Duration = Duration::from_millis(20);

/// How long a stopped command's group has between SIGTERM and SIGKILL.
const STOP_GRACE: Duration = Duration::from_millis(250);

/// Why a command of the launch failed when a stop ended it.
const STOPPED: &str = "a signal stopped it";

/// Run git in `dir` with its output captured, in a process group of its own
/// so Ctrl+C at the terminal reaches openmax, whose stop finishes the work,
/// and never a git command halfway. Returns stdout as git wrote it, or git's
/// own reason on one line.
///
/// A stop does not wait on git for long. A command of the launch
/// (`Step::Launch`, `Step::Checkout`) has made nothing to keep yet: none
/// starts once a signal has asked openmax to stop, and one that is running is
/// stopped (`stop_group`) at once, with a hook git runs, which can take as
/// long as it likes. One of the snapshot or the cleanup is stopped once it
/// has run `STOP_SETTLE` past the stop, and the worktree then stays.
fn run_git<S: AsRef<OsStr>>(dir: &Path, args: &[S], step: Step) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let grace = if step == Step::Settled { crate::STOP_SETTLE } else { Duration::ZERO };
    // Git fails on a worktree whose entry another `git worktree add` is still
    // writing, so a run's worktree commands wait for other runs' to end.
    let _turn = args.first().filter(|arg| arg.as_ref() == OsStr::new("worktree")).and_then(|_| lock(dir, step));
    if grace.is_zero() && crate::signalled() {
        return Err(STOPPED.into());
    }
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    if step != Step::Checkout {
        command.args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="]);
    }
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    // Each pipe drains on a thread of its own, so neither fills while git
    // writes the other, and this thread is free to look for a stop.
    let (sent, drained) = std::sync::mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] =
        [child.stdout.take().map(|pipe| Box::new(pipe) as _), child.stderr.take().map(|pipe| Box::new(pipe) as _)];
    for (index, pipe) in pipes.into_iter().enumerate() {
        let sent = sent.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = sent.send((index, bytes));
        });
    }
    let mut output = [Vec::new(), Vec::new()];
    let mut open = output.len();
    let mut stop_at = None;
    while open > 0 {
        match drained.recv_timeout(STOP_CHECK) {
            Ok((index, bytes)) => {
                output[index] = bytes;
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

/// Stop a git command's process group, with whatever git started there:
/// SIGTERM, on which git removes what it had half made, then SIGKILL once
/// the group's pipes close or `STOP_GRACE` passes, for a hook that ignores
/// the first. Both reach the group before git is reaped, while its id can
/// name no other.
fn stop_group(child: &mut std::process::Child, drained: &std::sync::mpsc::Receiver<(usize, Vec<u8>)>, open: usize) {
    #[cfg(unix)]
    {
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            // SAFETY: kill only sends a signal, and the group's id is the pid
            // of this process's own unreaped child, so no other group has it.
            unsafe { libc::kill(-group, libc::SIGTERM) };
            let deadline = Instant::now() + STOP_GRACE;
            let mut open = open;
            while open > 0 && drained.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_ok() {
                open -= 1;
            }
            // SAFETY: as above; git is reaped only below.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
    #[cfg(not(unix))]
    let _ = (drained, open);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// A path as the report names it: quoted, with the bytes that are not
/// printable and the two a quoted name escapes written as escapes, so the
/// line stays one line and no two paths read the same. Git's own quoting
/// would do this, but the report no longer reads a quoted name: the paths
/// are kept as bytes to be looked up, and rendered only here.
fn path_report(path: &[u8]) -> String {
    let printable = |byte: &u8| (0x20..=0x7e).contains(byte) && *byte != b'"' && *byte != b'\\';
    if path.iter().all(printable) {
        return String::from_utf8_lossy(path).into_owned();
    }
    let mut out = String::from("\"");
    for &byte in path {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            b if printable(&b) => out.push(b as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push('"');
    out
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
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
        assert_eq!(slug, "fix-the-flaky-retry-test-in", "adding crates would pass 32 characters");
        assert!(hex(suffix), "{name}");
        let bare = super::name("修正 ¿? ü");
        assert!(hex(&bare), "a task with no ascii word is the suffix alone: {bare}");
        let long = super::name(&"a".repeat(40));
        assert!(hex(&long), "a first word past the cap is left out: {long}");
        // The branch the recipe's example shows is the one its task gets.
        let example = super::name("make the flaky retry test deterministic");
        let recipe = open_max_core::spec::render("subagent").unwrap();
        assert!(recipe.contains(&format!("subagent/{}", &example[..example.len() - 8])), "{example}");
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
        assert_eq!(verdict, Ok(false), "a list held past the bound counts as a turn not settled");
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
        assert_ne!(path_report(b"a b"), path_report(b"a\nb"), "two paths read the same");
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
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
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
        run(&nested, &[o("update-ref"), o("refs/remotes/origin/main"), o(&inner)]);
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
        assert!(left.is_empty(), "a nested commit its remote holds is reported as left behind: {left:?}");
    }
}
