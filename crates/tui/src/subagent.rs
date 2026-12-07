use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use open_max_core::{config::ApprovalMode, state::Core, text::one_line, types::AgentEventEnvelope};
use tokio::sync::{mpsc, Notify};

const DIR: &str = ".worktrees";
const EXCLUDE: &str = ".worktrees/";
const SETTLE_CHECK: Duration = Duration::from_millis(500);
const STOP_CHECK: Duration = Duration::from_millis(20);
const STOP_GRACE: Duration = Duration::from_millis(250);
const STOPPED: &str = "a signal stopped it";
const REPOSITORY_VARIABLES: &str = "GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CONFIG GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT GIT_OBJECT_DIRECTORY GIT_DIR GIT_WORK_TREE GIT_IMPLICIT_WORK_TREE GIT_GRAFT_FILE GIT_INDEX_FILE GIT_NO_REPLACE_OBJECTS GIT_REPLACE_REF_BASE GIT_PREFIX GIT_SHALLOW_FILE GIT_COMMON_DIR";

pub fn clear_repository_variables() {
    for name in REPOSITORY_VARIABLES.split(' ') {
        std::env::remove_var(name);
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub worktree: bool,
    pub readonly: bool,
    pub json: bool,
}
fn clean(s: &str) -> String {
    one_line(&crate::ui::text::strip_escapes(s))
}
fn effective_mode(core: &Core, project: &Path, opts: Options) -> ApprovalMode {
    if !opts.worktree || opts.readonly {
        return ApprovalMode::Readonly;
    }
    let canon = open_max_core::state::canonical_root(project);
    let mut mode = core
        .approval_mode_canonical(&canon)
        .stricter(core.approval_mode(&canon.join(DIR)));
    if let Some(repo) = canon.ancestors().find(|d| d.join(".git").exists()) {
        if repo != canon {
            mode = mode.stricter(core.approval_mode(&repo.join(DIR)));
        }
    }
    mode
}
fn prepare_worktree(
    core: &Core,
    project: &Path,
    task: &str,
    opts: Options,
) -> Result<(ApprovalMode, Option<Worktree>), i32> {
    let mode = effective_mode(core, project, opts);
    let wt = if opts.worktree && mode == ApprovalMode::Auto {
        match Worktree::create(project, task) {
            Ok(w) => {
                eprintln!(
                    "openmax: sub-agent working in {} on branch {}",
                    clean(&w.root.display().to_string()),
                    clean(&w.branch),
                );
                Some(w)
            }
            Err((code, reason)) => {
                eprintln!("openmax: {}", clean(&reason));
                return Err(crate::signalled().then(crate::quit_status).unwrap_or(code));
            }
        }
    } else if opts.worktree {
        eprintln!(
            "openmax: skipping --worktree because approval mode is {}; sub-agent working in {}",
            mode.as_str(),
            clean(&project.display().to_string()),
        );
        None
    } else {
        eprintln!(
            "openmax: sub-agent working read-only in {}",
            clean(&project.display().to_string()),
        );
        None
    };
    Ok((mode, wt))
}
pub async fn run(
    core: Arc<Core>,
    core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    project: &Path,
    task: String,
    opts: Options,
    quit: Arc<Notify>,
) -> i32 {
    let (mode, wt) = match prepare_worktree(&core, project, &task, opts) {
        Ok(ready) => ready,
        Err(code) => return code,
    };
    let dir = wt.as_ref().map_or(project, |w| &w.project);
    core.hold_approval_mode(dir, mode);
    let code = if crate::signalled() {
        crate::quit_status()
    } else {
        let args = crate::headless::HeadlessArgs {
            prompts: vec![task.clone()],
            project: dir.to_path_buf(),
            continue_session: false,
            session: None,
            json: opts.json,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: quit.clone(),
        };
        crate::headless::run(core.clone(), core_rx, args).await
    };
    open_max_core::execution::kill_process_groups();
    let kept = match wt {
        Some(w) => {
            let (kept, line) = if settled(&core) {
                w.finish(&task)
            } else {
                let m = format!("the sub-agent's turn did not stop in time, so its work stays as it is in {} on branch {}", w.root.display(), w.branch);
                (false, m)
            };
            eprintln!("openmax: {}", clean(&line));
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
    let dl = Instant::now() + SETTLE_CHECK;
    loop {
        match core.running.try_lock() {
            Ok(r) => return r.is_empty(),
            Err(TryLockError::Poisoned(r)) => return r.into_inner().is_empty(),
            Err(TryLockError::WouldBlock) if Instant::now() < dl => {
                std::thread::sleep(Duration::from_millis(5))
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
        let raw = run_git(&parent, &["rev-parse", "--show-prefix"], Step::Settled).map_err(|e| {
            (2, format!("--subagent --worktree runs its child in a git worktree, and {} is not in a git repository: {e}", parent.display()))
        })?;
        let p = raw.strip_suffix(b"\n").unwrap_or(&raw);
        let prefix = path_from_bytes(p.strip_suffix(b"/").unwrap_or(p));
        let base = git(&parent, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .map_err(|_| (2, "--subagent --worktree starts its child from HEAD, and this repository has no commit yet".into()))?;
        if run_git(&parent, &["status", "--porcelain"], Step::Launch).is_ok_and(|s| !s.is_empty()) {
            let short = &base[..base.len().min(12)];
            eprintln!("openmax: the sub-agent starts from HEAD ({short}); uncommitted changes in this tree are not in its worktree");
        }
        let slug = name(task);
        let root = parent.join(DIR).join(&slug);
        let project = if prefix.as_os_str().is_empty() {
            root.clone()
        } else {
            root.join(&prefix)
        };
        let wt = Self {
            parent,
            root,
            project,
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
            (Ok(r), Ok(p)) if r.starts_with(&wt.parent) && p.starts_with(&r) => { exclude(&wt.parent); return Ok(wt); }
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
        let det = match git(&self.root, &["symbolic-ref", "-q", "HEAD"]) {
            Ok(h) if h == branch => Ok(()),
            _ => git(&self.root, &["update-ref", "--no-deref", "HEAD", "HEAD"]).map(drop),
        };
        let tip = det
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
                git(
                    &self.root,
                    &[
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--quiet",
                        "-m",
                        &msg,
                    ],
                )
                .map(drop)
            })
            .and_then(|()| git(&self.root, &["rev-parse", "HEAD"]))
            .and_then(|tip| git(&self.root, &["update-ref", &branch, &tip]).map(|_| tip));
        let tip =
            match tip {
                Ok(t) => t,
                Err(e) => return (
                    false,
                    format!(
                        "the sub-agent's changes are not on branch {br} ({e}); they stay in {root}"
                    ),
                ),
            };
        match self.unsaved(&tip) {
            Ok(l) if l.is_empty() => {}
            Ok(l) => return (false, format!("the sub-agent's work in {} is not on branch {br}, as no commit here can hold it; it stays in {root}", l.join(", "))),
            Err(e) => return (false, format!("the sub-agent's work may not all be on branch {br} ({e}); it stays in {root}")),
        }
        let (removed, unchanged) = (self.remove(), tip == self.base);
        let mut line = if unchanged {
            "the sub-agent changed nothing".into()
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
        let st = run_git(
            &self.root,
            &["status", "--porcelain", "-z", "--ignore-submodules=none"],
            Step::Settled,
        )?;
        let (mut left, mut recs) = (Vec::new(), st.split(|&b| b == 0).filter(|r| !r.is_empty()));
        while let Some(rec) = recs.next() {
            if let Some(p) = rec.get(3..) {
                left.push(p);
            }
            if matches!(rec.first(), Some(b'R' | b'C')) {
                let _ = recs.next();
            }
        }
        let dt = [
            "diff-tree",
            "-r",
            "-z",
            "--ignore-submodules=none",
            &self.base,
            tip,
        ];
        let changes = run_git(&self.root, &dt, Step::Settled)?;
        let mut fields = changes.split(|&b| b == 0);
        while let (Some(ch), Some(p)) = (fields.next(), fields.next()) {
            let Ok(ch) = std::str::from_utf8(ch) else {
                continue;
            };
            let mut ps = ch.split(' ');
            if ps.nth(1) != Some("160000") {
                continue;
            }
            let Some(commit) = ps.nth(1) else { continue };
            let refs = [
                "for-each-ref",
                "--count=1",
                "--contains",
                commit,
                "refs/remotes/",
            ];
            let pushed =
                git(&self.root.join(path_from_bytes(p)), &refs).is_ok_and(|s| !s.is_empty());
            if !pushed && !left.contains(&p) {
                left.push(p);
            }
        }
        Ok(left.into_iter().map(path_report).collect())
    }
    fn remove(&self) -> Result<(), String> {
        let o = OsStr::new;
        let res = git(
            &self.parent,
            &[
                o("worktree"),
                o("remove"),
                o("--force"),
                self.root.as_os_str(),
            ],
        );
        let _ = std::fs::remove_dir(self.parent.join(DIR));
        res.map(drop)
    }
    fn drop_branch(&self) {
        let b = format!("refs/heads/{}", self.branch);
        let _ = git(&self.parent, &["update-ref", "-d", &b, &self.base]);
    }
}
fn exclude(parent: &Path) {
    let Some(mut f) = lock(parent, Step::Settled) else {
        return;
    };
    let mut text = String::new();
    if f.read_to_string(&mut text).is_err() || text.lines().any(|l| l.trim() == EXCLUDE) {
        return;
    }
    let sep = ["\n", ""][usize::from(text.is_empty() || text.ends_with('\n'))];
    let _ = f.write_all(format!("{sep}# openmax sub-agent worktrees\n{EXCLUDE}\n").as_bytes());
}
fn lock(parent: &Path, step: Step) -> Option<std::fs::File> {
    let raw = run_git(
        parent,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
        step,
    )
    .ok()?;
    let path = path_from_bytes(raw.strip_suffix(b"\n").unwrap_or(&raw));
    let _ = path.parent().map(std::fs::create_dir_all);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)
        .ok()?;
    loop {
        match f.try_lock() {
            Ok(()) => return Some(f),
            Err(std::fs::TryLockError::WouldBlock) if !crate::signalled() => {
                std::thread::sleep(STOP_CHECK)
            }
            Err(_) => return None,
        }
    }
}
fn name(task: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut slug = String::new();
    for w in task
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if slug.len() + w.len() > 32 {
            break;
        }
        slug.push_str(&w.to_ascii_lowercase());
        slug.push('-');
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (std::process::id(), std::time::SystemTime::now()).hash(&mut h);
    format!("{slug}{:08x}", h.finish() as u32)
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
    run_git(dir, args, Step::Settled).map(|o| String::from_utf8_lossy(&o).trim().into())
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
    let grace = [Duration::ZERO, crate::STOP_SETTLE][usize::from(step == Step::Settled)];
    let is_wt = |a: &&S| a.as_ref() == OsStr::new("worktree");
    let _turn = args.first().filter(is_wt).and_then(|_| lock(dir, step));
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
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    let (tx, drained) = std::sync::mpsc::channel();
    drain_pipe(child.stdout.take(), 0, tx.clone());
    drain_pipe(child.stderr.take(), 1, tx);
    let (mut out, mut open, mut stop_at) = ([Vec::new(), Vec::new()], 2usize, None);
    while open > 0 {
        match drained.recv_timeout(STOP_CHECK) {
            Ok((idx, bytes)) => {
                out[idx] = bytes;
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
    let st = child.wait().map_err(|e| format!("cannot run git: {e}"))?;
    let [stdout, stderr] = out;
    if !st.success() {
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
    if let Ok(g) = libc::pid_t::try_from(child.id()) {
        // SAFETY: group id is the pid of this process's own unreaped child.
        unsafe { libc::kill(-g, libc::SIGTERM) };
        let dl = Instant::now() + STOP_GRACE;
        while open > 0
            && drained
                .recv_timeout(dl.saturating_duration_since(Instant::now()))
                .is_ok()
        {
            open -= 1;
        }
        // SAFETY: child is reaped only below.
        unsafe { libc::kill(-g, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = (drained, &mut open);
    let _ = child.kill();
    let _ = child.wait();
}
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}
fn path_report(path: &[u8]) -> String {
    let ok = |b: u8| (0x20..=0x7e).contains(&b) && !matches!(b, b'"' | b'\\');
    if path.iter().all(|&b| ok(b)) {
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
            b if ok(b) => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_and_path_report_sanitize_inputs() {
        let hex = |s: &str| s.len() == 8 && s.chars().all(|c| c.is_ascii_hexdigit());
        let full = name("Fix the flaky retry test in crates/core, then run `cargo test`!");
        let (slug, suffix) = full.rsplit_once('-').unwrap();
        assert_eq!(slug, "fix-the-flaky-retry-test-in");
        assert!(hex(suffix) && hex(&name("修正 ¿? ü")) && hex(&name(&"a".repeat(40))));
        assert_eq!(path_report(b"dir/notes.txt"), "dir/notes.txt");
        assert_eq!(path_report(b"a\nb"), "\"a\\nb\"");
        assert_eq!(path_report(b"inner\xff"), "\"inner\\xff\"");
        assert_ne!(path_report(b"a b"), path_report(b"a\nb"));
    }

    #[test]
    fn the_settle_check_never_waits_on_a_held_running_list() {
        let dir = crate::test_temp_dir("openmax-settled");
        let (core, _events) = Core::new(dir.clone()).unwrap();
        assert!(settled(&core));
        core.running.lock().unwrap().insert("s".into());
        assert!(!settled(&core));
        core.running.lock().unwrap().clear();
        let (taken, holding) = std::sync::mpsc::channel();
        let c = core.clone();
        let briefly = std::thread::spawn(move || {
            let g = c.running.lock().unwrap();
            let _ = taken.send(());
            std::thread::sleep(Duration::from_millis(10));
            drop(g);
        });
        holding.recv().unwrap();
        assert!(settled(&core));
        briefly.join().unwrap();
        let held = core.running.lock().unwrap();
        let (sent, verdict) = std::sync::mpsc::channel();
        let c = core.clone();
        std::thread::spawn(move || sent.send(settled(&c)));
        let res = verdict.recv_timeout(Duration::from_secs(2));
        drop(held);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(res, Ok(false));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nested_repository_is_found_by_the_bytes_of_its_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::process::Command;
        let base = crate::test_temp_dir("omx-subagent-bytes");
        std::fs::create_dir_all(&base).unwrap();
        let run = |dir: &Path, args: &[&OsStr]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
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
        let nname = OsStr::from_bytes(b"inner\xff");
        let nested = base.join(nname);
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
        run(&base, &[o("add"), nname]);
        run(&base, &[o("commit"), o("-qm"), o("nested")]);
        let tip = run(&base, &[o("rev-parse"), o("HEAD")]);
        let left = Worktree {
            parent: base.clone(),
            root: base.clone(),
            project: base.clone(),
            branch: "subagent/bytes".into(),
            base: made,
        }
        .unsaved(&tip)
        .unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert!(left.is_empty(), "{left:?}");
    }

    #[cfg(unix)]
    #[test]
    fn worktree_is_skipped_without_running_hooks_outside_auto_mode() {
        use std::os::unix::fs::PermissionsExt;
        for (case_mode, wt_mode, readonly, expected) in [
            (ApprovalMode::Readonly, None, false, ApprovalMode::Readonly),
            (ApprovalMode::Ask, None, false, ApprovalMode::Ask),
            (ApprovalMode::Auto, None, true, ApprovalMode::Readonly),
            (ApprovalMode::Auto, Some(ApprovalMode::Readonly), false, ApprovalMode::Readonly),
            (ApprovalMode::Auto, Some(ApprovalMode::Ask), false, ApprovalMode::Ask),
        ] {
            let base = crate::test_temp_dir("omx-subagent-no-wt");
            let proj = base.join("proj");
            let data = base.join("data");
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            let g = |args: &[&str]| {
                let out = Command::new("git")
                    .current_dir(&proj)
                    .args(args)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@e")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@e")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}");
            };
            g(&["init", "-q"]);
            std::fs::write(proj.join("a.txt"), "hello\n").unwrap();
            g(&["add", "a.txt"]);
            g(&["commit", "-qm", "init"]);
            let marker = base.join("hook-ran");
            let hook = proj.join(".git/hooks/post-checkout");
            std::fs::write(&hook, format!("#!/bin/sh\necho ran > '{}'\n", marker.display())).unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

            open_max_core::trust::grant_trust(&data, &proj, case_mode).unwrap();
            if let Some(wm) = wt_mode {
                let canon = std::fs::canonicalize(&proj).unwrap();
                let wt_dir = canon.join(DIR);
                let mut v: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(data.join("trust.json")).unwrap()).unwrap();
                v["approval_modes"][wt_dir.display().to_string()] = serde_json::json!(wm.as_str());
                std::fs::write(data.join("trust.json"), v.to_string()).unwrap();
            }
            let (core, _rx) = Core::new(data.clone()).unwrap();
            let (mode, wt) = prepare_worktree(
                &core,
                &proj,
                "inspect",
                Options {
                    worktree: true,
                    readonly,
                    json: false,
                },
            )
            .unwrap();
            assert_eq!(mode, expected);
            assert!(wt.is_none(), "worktree must not be created for ({case_mode:?}, {wt_mode:?}, readonly={readonly})");
            assert!(!marker.exists(), "post-checkout hook must not run for ({case_mode:?}, {wt_mode:?}, readonly={readonly})");
            assert!(!proj.join(".worktrees").exists(), ".worktrees must not be created");
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
