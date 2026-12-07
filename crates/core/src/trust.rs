use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use crate::config::ApprovalMode;
const TRUST_VERSION: u32 = 1;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    version: u32,
    #[serde(default)]
    projects: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    approval_modes: BTreeMap<PathBuf, ApprovalMode>,
}
impl Default for TrustFile {
    fn default() -> Self { Self { version: TRUST_VERSION, projects: Vec::new(), approval_modes: BTreeMap::new() } }
}
impl TrustFile {
    fn covers(&self, path: &Path) -> bool { self.projects.iter().any(|p| path.starts_with(p)) }
}
pub(crate) fn trust_path(data_dir: &Path) -> PathBuf { data_dir.join("trust.json") }
fn canonical_project(project_root: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(project_root).map_err(|e| format!("cannot resolve project root {} for trust: {e}", project_root.display()))
}
fn load(data_dir: &Path) -> Result<TrustFile, String> {
    let path = trust_path(data_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(TrustFile::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let file: TrustFile = serde_json::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))?;
    if file.version != TRUST_VERSION {
        return Err(format!("unsupported trust file version {} in {}", file.version, path.display()));
    }
    Ok(file)
}
pub fn is_trusted(data_dir: &Path, project_root: &Path) -> Result<bool, String> {
    Ok(load(data_dir)?.covers(&canonical_project(project_root)?))
}
pub fn trust_project(data_dir: &Path, project_root: &Path) -> Result<PathBuf, String> {
    Ok(grant(data_dir, project_root, None)?.0)
}
pub fn grant_trust(data_dir: &Path, project_root: &Path, mode: ApprovalMode) -> Result<(PathBuf, Option<ApprovalMode>), String> {
    grant(data_dir, project_root, Some(mode))
}
fn check_human(in_agent: bool, what: &str) -> Result<(), String> {
    if in_agent {
        return Err(format!("{what} require a human-controlled frontend; this process was started by an agent"));
    }
    Ok(())
}
fn grant(data_dir: &Path, project_root: &Path, mode: Option<ApprovalMode>) -> Result<(PathBuf, Option<ApprovalMode>), String> {
    grant_with(data_dir, project_root, mode, std::env::var_os("OPENMAX_SESSION").is_some())
}
fn grant_with(data_dir: &Path, project_root: &Path, mode: Option<ApprovalMode>, in_agent: bool) -> Result<(PathBuf, Option<ApprovalMode>), String> {
    check_human(in_agent, "trust grants")?;
    let (canonical, mut recorded) = (canonical_project(project_root)?, None);
    update(data_dir, |file| {
        if let Some(m) = mode.filter(|_| !file.covers(&canonical)) {
            file.approval_modes.insert(canonical.clone(), m);
            recorded = Some(m);
        }
        file.projects.push(canonical.clone());
        file.projects.sort();
        file.projects.dedup();
        Ok(())
    })?;
    Ok((canonical, recorded))
}
pub(crate) fn approval_modes(data_dir: &Path) -> Result<BTreeMap<PathBuf, ApprovalMode>, String> {
    let file = load(data_dir)?;
    Ok(file.approval_modes.into_iter().filter(|(r, _)| file.projects.iter().any(|t| r.starts_with(t))).collect())
}
pub(crate) fn nearest_approval_mode(modes: &BTreeMap<PathBuf, ApprovalMode>, canonical: &Path) -> Option<ApprovalMode> {
    canonical.ancestors().find_map(|root| modes.get(root).copied())
}
pub(crate) fn approval_mode(data_dir: &Path, project_root: &Path, default: ApprovalMode) -> Result<ApprovalMode, String> {
    Ok(nearest_approval_mode(&approval_modes(data_dir)?, &canonical_project(project_root)?).unwrap_or(default))
}
pub fn set_approval_mode(data_dir: &Path, project_root: &Path, mode: ApprovalMode) -> Result<(PathBuf, bool), String> {
    check_human(std::env::var_os("OPENMAX_SESSION").is_some(), "approval mode changes")?;
    let (canonical, mut saved) = (canonical_project(project_root)?, false);
    update(data_dir, |file| {
        if !file.covers(&canonical) { return Err(format!("project {} is not trusted", canonical.display())); }
        saved = file.approval_modes.insert(canonical.clone(), mode) != Some(mode);
        Ok(())
    })?;
    Ok((canonical, saved))
}
fn update(data_dir: &Path, change: impl FnOnce(&mut TrustFile) -> Result<(), String>) -> Result<(), String> {
    let err = |op, p: &Path, e| format!("cannot {op} {}: {e}", p.display());
    std::fs::create_dir_all(data_dir).map_err(|e| err("create", data_dir, e))?;
    let lock_path = data_dir.join("trust.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)
        .map_err(|e| err("open", &lock_path, e))?;
    let _lock = crate::sessions::FileLock::wait(lock).map_err(|e| err("lock", &lock_path, e))?;
    let mut file = load(data_dir)?;
    let before = file.clone();
    change(&mut file)?;
    if file != before {
        crate::sessions::write_atomic(&trust_path(data_dir), serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?)?;
    }
    Ok(())
}

#[cfg(test)]
fn trust_lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("trust.lock")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-trust-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn trust_hierarchy_symlinks_fail_closed_and_grant_semantics() {
        let (data, root, other) = (temp_dir("data"), temp_dir("root"), temp_dir("other"));
        let sub = root.join("sub");
        let deep = sub.join("dir");
        std::fs::create_dir_all(&deep).unwrap();
        let sibling = root.parent().unwrap().join(format!("{}-evil", root.file_name().unwrap().to_str().unwrap()));
        std::fs::create_dir_all(&sibling).unwrap();

        assert!(!is_trusted(&data, &root).unwrap());
        let (canon, recorded) = grant_trust(&data, &root, ApprovalMode::Auto).unwrap();
        assert_eq!((canon, recorded), (std::fs::canonicalize(&root).unwrap(), Some(ApprovalMode::Auto)));
        assert!(is_trusted(&data, &deep).unwrap());
        assert!(!is_trusted(&data, &other).unwrap() && !is_trusted(&data, &sibling).unwrap());
        assert_eq!(approval_mode(&data, &deep, ApprovalMode::Ask).unwrap(), ApprovalMode::Auto);
        assert_eq!(approval_mode(&data, &sibling, ApprovalMode::Ask).unwrap(), ApprovalMode::Ask);

        // Nearest trusted ancestor wins; re-granting never overwrites mode or rewrites unchanged inode.
        set_approval_mode(&data, &root, ApprovalMode::Readonly).unwrap();
        assert_eq!(grant_trust(&data, &root, ApprovalMode::Auto).unwrap().1, None);
        assert_eq!(grant_trust(&data, &sub, ApprovalMode::Ask).unwrap().1, None);
        assert_eq!(approval_mode(&data, &sub, ApprovalMode::Ask).unwrap(), ApprovalMode::Readonly);
        set_approval_mode(&data, &sub, ApprovalMode::Ask).unwrap();
        assert_eq!(approval_mode(&data, &deep, ApprovalMode::Readonly).unwrap(), ApprovalMode::Ask);
        assert_eq!(approval_mode(&data, &root, ApprovalMode::Auto).unwrap(), ApprovalMode::Readonly);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let alias = data.join("alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            assert!(is_trusted(&data, &alias).unwrap());
            assert_eq!(approval_mode(&data, &alias, ApprovalMode::Ask).unwrap(), ApprovalMode::Readonly);
            let ino = std::fs::metadata(trust_path(&data)).unwrap().ino();
            trust_project(&data, &root).unwrap();
            set_approval_mode(&data, &root, ApprovalMode::Readonly).unwrap();
            assert_eq!(std::fs::metadata(trust_path(&data)).unwrap().ino(), ino);
        }

        // Untrusted outer root's stale approval mode is ignored.
        let untrusted = temp_dir("untrusted");
        let (outer, inner) = (std::fs::canonicalize(&root).unwrap(), std::fs::canonicalize(&sub).unwrap());
        update(&untrusted, |f| {
            f.projects.push(inner);
            f.approval_modes.insert(outer, ApprovalMode::Auto);
            Ok(())
        })
        .unwrap();
        assert_eq!(approval_mode(&untrusted, &deep, ApprovalMode::Ask).unwrap(), ApprovalMode::Ask);

        // Malformed or unsupported store fails closed.
        for bad in [r#"{"version":1,"projectz":[]}"#, r#"{"version":2,"projects":[]}"#] {
            std::fs::write(data.join("trust.json"), bad).unwrap();
            assert!(is_trusted(&data, &root).is_err() && trust_project(&data, &root).is_err());
        }
        for d in [data, untrusted, root, other, sibling] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn concurrent_trust_and_mode_writes_preserve_all_entries() {
        let (data, a, b) = (temp_dir("conc-d"), temp_dir("conc-a"), temp_dir("conc-b"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let handles: Vec<_> = [(a.clone(), ApprovalMode::Auto), (b.clone(), ApprovalMode::Readonly)]
            .into_iter()
            .map(|(root, mode)| {
                let (data, barrier) = (data.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    trust_project(&data, &root).unwrap();
                    set_approval_mode(&data, &root, mode).unwrap();
                })
            })
            .collect();
        barrier.wait();
        for h in handles {
            h.join().unwrap();
        }
        assert!(is_trusted(&data, &a).unwrap() && is_trusted(&data, &b).unwrap());
        assert_eq!(approval_mode(&data, &a, ApprovalMode::Ask).unwrap(), ApprovalMode::Auto);
        assert_eq!(approval_mode(&data, &b, ApprovalMode::Ask).unwrap(), ApprovalMode::Readonly);
        for d in [data, a, b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[cfg(unix)]
    #[test]
    fn trust_lock_flock_protocol_and_refused_spawn_release() {
        let (data, project) = (temp_dir("flock-d"), temp_dir("flock-p"));
        let older = crate::sessions::raw_flock(&trust_lock_path(&data)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (d2, p2) = (data.clone(), project.clone());
        let writer = std::thread::spawn(move || {
            trust_project(&d2, &p2).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(250)).is_err());
        drop(older);
        writer.join().unwrap();
        assert!(is_trusted(&data, &project).unwrap());

        let mut spawning = None;
        let refused = update(&data, |_| {
            spawning = Some(crate::execution::PausedSpawn::start());
            Err("refused".into())
        });
        assert_eq!(refused, Err("refused".to_string()));
        assert!(crate::sessions::raw_flock(&trust_lock_path(&data)).is_some());
        drop(spawning);
        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn agent_session_guard_blocks_trust_grants() {
        let (data, project) = (temp_dir("agent-d"), temp_dir("agent-p"));
        for mode in [None, Some(ApprovalMode::Auto)] {
            let err = grant_with(&data, &project, mode, true).unwrap_err();
            assert!(err.contains("human-controlled"), "err={err}");
        }
        assert!(!is_trusted(&data, &project).unwrap());
        assert!(!trust_path(&data).exists());
        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(project);
    }
}
