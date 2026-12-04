use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{mpsc, oneshot};

use crate::config::{ApprovalMode, ReasoningEffort, RunOnly, Settings};
use crate::registry::Registry;
use crate::types::{AgentEvent, AgentEventEnvelope, ChatMessage};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default, Clone)]
pub struct SessionData {
    pub messages: Vec<ChatMessage>,
    pub registry: Arc<Registry>,
    pub trailing_note: Option<Arc<str>>,
    pub prompt_breakdown: Arc<crate::prompt::PromptBreakdown>,
    pub persisted_count: usize,
    pub deferred_resume_edits: Vec<crate::sessions::ResumeEdit>,
    pub take_seq: u64,
    pub schemas_over_budget_reported: bool,
    pub reported_policy_notices: HashSet<u64>,
    pub reported_approval_mode: Option<ApprovalMode>,
    pub prompt_ratio: Option<(String, f64)>,
    pub image_bytes: Option<usize>,
}

#[derive(Default)]
pub struct CancelToken {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
    pub(crate) progress: Mutex<Option<crate::execution::Progress>>,
}

impl CancelToken {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

pub struct Core {
    pub data_dir: PathBuf,
    pub settings: Mutex<Settings>,
    project_approval_modes: Mutex<ProjectModes>,
    pub sessions: tokio::sync::Mutex<HashMap<String, SessionData>>,
    pub running: Mutex<HashSet<String>>,
    pub cancel_flags: Mutex<HashMap<String, Arc<CancelToken>>>,
    pub(crate) steers: Mutex<HashMap<String, Vec<String>>>,
    pub approvals: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    pub(crate) sessions_lock: Mutex<crate::sessions::StoreMemo>,
    pub(crate) session_owners: Mutex<HashMap<String, crate::sessions::SessionOwner>>,
    pub(crate) message_restorations: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    // Lock order: settings -> run_only -> settings_disk_fingerprint (leaf-only).
    settings_disk_fingerprint: Mutex<SettingsFingerprint>,
    run_only: Mutex<Option<RunOnly>>,
    pub(crate) event_log: Mutex<crate::sessions::EventLog>,
    pub(crate) tool_starts: Mutex<HashMap<(String, String), std::time::Instant>>,
    events: mpsc::UnboundedSender<AgentEventEnvelope>,
}

#[derive(Default)]
struct ProjectModes {
    live: BTreeMap<PathBuf, ApprovalMode>,
    stamp: Option<crate::sessions::Stamp>,
}

fn tightened(
    live: &BTreeMap<PathBuf, ApprovalMode>,
    saved: &BTreeMap<PathBuf, ApprovalMode>,
    default: ApprovalMode,
) -> BTreeMap<PathBuf, ApprovalMode> {
    let governing = |modes, root| crate::trust::nearest_approval_mode(modes, root).unwrap_or(default);
    live.keys()
        .chain(saved.keys())
        .map(|root| (root.clone(), governing(live, root).stricter(governing(saved, root))))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SettingsFingerprint {
    Missing,
    Unreadable,
    Bytes(u64),
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn settings_file_fingerprint(data_dir: &Path) -> SettingsFingerprint {
    match std::fs::read(crate::config::settings_path(data_dir)) {
        Ok(bytes) => SettingsFingerprint::Bytes(hash_bytes(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SettingsFingerprint::Missing,
        Err(_) => SettingsFingerprint::Unreadable,
    }
}

pub fn canonical_root(project_root: &Path) -> PathBuf {
    std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf())
}

impl Core {
    // Never call while holding `self.settings`.
    pub fn approval_mode(&self, project_root: &Path) -> ApprovalMode {
        self.approval_mode_canonical(&canonical_root(project_root))
    }

    pub fn approval_mode_canonical(&self, canonical_root: &Path) -> ApprovalMode {
        crate::trust::nearest_approval_mode(&lock(&self.project_approval_modes).live, canonical_root)
            .unwrap_or_else(|| lock(&self.settings).approval_mode)
    }

    pub fn set_project_approval_mode(&self, project_root: &Path, mode: ApprovalMode) -> Result<(), String> {
        let mut modes = lock(&self.project_approval_modes);
        let (canonical, _) = crate::trust::set_approval_mode(&self.data_dir, project_root, mode)?;
        modes.live.insert(canonical, mode);
        Ok(())
    }

    pub fn hold_approval_mode(&self, project_root: &Path, mode: ApprovalMode) {
        let canonical = canonical_root(project_root);
        let default = lock(&self.settings).approval_mode;
        let mut modes = lock(&self.project_approval_modes);
        let now = crate::trust::nearest_approval_mode(&modes.live, &canonical).unwrap_or(default);
        modes.live.insert(canonical, now.stricter(mode));
    }

    pub fn refresh_saved_approval_modes(&self) {
        let default = lock(&self.settings).approval_mode;
        let mut modes = lock(&self.project_approval_modes);
        // Stamp before read so concurrent writes re-trigger refresh.
        let seen = crate::sessions::stamp(&crate::trust::trust_path(&self.data_dir));
        if seen.is_some() && seen == modes.stamp {
            return;
        }
        if let Ok(saved) = crate::trust::approval_modes(&self.data_dir) {
            modes.live = tightened(&modes.live, &saved, default);
        }
        modes.stamp = seen;
    }

    pub fn new(
        data_dir: PathBuf,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<AgentEventEnvelope>), String> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = std::fs::create_dir_all(&data_dir);
        let settings = crate::config::load(&data_dir)?;
        let stamp = crate::sessions::stamp(&crate::trust::trust_path(&data_dir));
        let modes = crate::trust::approval_modes(&data_dir)?;
        Ok((Self::with(data_dir, settings, ProjectModes { live: modes, stamp }, tx), rx))
    }

    fn with(
        data_dir: PathBuf,
        settings: Settings,
        modes: ProjectModes,
        events: mpsc::UnboundedSender<AgentEventEnvelope>,
    ) -> Arc<Self> {
        Arc::new(Self {
            settings_disk_fingerprint: Mutex::new(settings_file_fingerprint(&data_dir)),
            data_dir,
            settings: Mutex::new(settings),
            project_approval_modes: Mutex::new(modes),
            sessions: Default::default(),
            running: Default::default(),
            cancel_flags: Default::default(),
            steers: Default::default(),
            approvals: Default::default(),
            sessions_lock: Default::default(),
            session_owners: Default::default(),
            message_restorations: Default::default(),
            run_only: Mutex::new(None),
            event_log: Default::default(),
            tool_starts: Default::default(),
            events,
        })
    }

    pub fn read_only(
        data_dir: PathBuf,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<AgentEventEnvelope>, Option<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = std::fs::create_dir_all(&data_dir);
        let (settings, unreadable) = match crate::config::load(&data_dir) {
            Ok(settings) => (settings, None),
            Err(reason) => (Settings::default(), Some(reason)),
        };
        (Self::with(data_dir, settings, Default::default(), tx), rx, unreadable)
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        self.save_selected_settings(settings, false).map(|_| ())
    }

    pub fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>, save: bool) -> Result<bool, String> {
        let mut live = lock(&self.settings);
        let mut next = live.clone();
        next.reasoning_effort = effort;
        if let Err(crate::providers::ResolveError::ReasoningEffort(error)) =
            crate::providers::resolve(&next, &self.data_dir)
        {
            return Err(error);
        }
        let persisted = if save {
            self.save_selected_settings(&next, true)?
        } else {
            RunOnly::hold_session_effort(&mut lock(&self.run_only), &live);
            false
        };
        *live = next;
        Ok(persisted)
    }

    pub fn reset_session_effort(&self) {
        let mut live = lock(&self.settings);
        if let Some(held) = lock(&self.run_only).as_mut() {
            held.reset_session_effort(&mut live);
        }
    }

    fn save_selected_settings(&self, settings: &Settings, effort_selected: bool) -> Result<bool, String> {
        let mut run_only = lock(&self.run_only);
        let held = run_only
            .as_ref()
            .map(|r| if effort_selected { r.select_effort(settings) } else { r.save(settings) });
        let persisted = held.as_ref().is_none_or(|(_, next)| !next.holds_endpoint(settings));
        let settings = held.as_ref().map_or(settings, |(kept, _)| kept);
        // Hold fingerprint lock across write so concurrent drift checks cannot observe unclaimed bytes.
        let mut seen = lock(&self.settings_disk_fingerprint);
        let written = crate::config::save_bytes(&self.data_dir, settings)?;
        *seen = SettingsFingerprint::Bytes(hash_bytes(&written));
        if let Some((_, next)) = held {
            *run_only = Some(next);
        }
        Ok(persisted)
    }

    pub fn apply_key_flags(&self, flags: &crate::config::KeyFlags) -> Result<crate::config::Applied, String> {
        let mut live = lock(&self.settings);
        let mut file = live.clone();
        let (run, applied) = flags.apply(&mut file);
        if flags.reasoning_effort.is_some() {
            if let Err(crate::providers::ResolveError::ReasoningEffort(error)) =
                crate::providers::resolve(&run, &self.data_dir)
            {
                return Err(error);
            }
        }
        if !applied.written.is_empty() {
            self.save_settings(&file)?;
        }
        *lock(&self.run_only) = RunOnly::new(file, run.clone(), &applied);
        *live = run;
        Ok(applied)
    }

    pub fn run_only(&self, key: &str) -> bool {
        lock(&self.run_only).as_ref().is_some_and(|r| r.keys.contains(&key))
    }

    pub fn settings_disk_changed(&self) -> Option<Result<(), String>> {
        let current = settings_file_fingerprint(&self.data_dir);
        let mut seen = lock(&self.settings_disk_fingerprint);
        if *seen == current {
            return None;
        }
        *seen = current;
        drop(seen);
        Some(crate::config::load(&self.data_dir).map(|_| ()))
    }

    pub fn send_agent(&self, session_id: &str, mut event: AgentEvent) {
        if let AgentEvent::ToolStart { call_id, name, .. } = &event {
            let key = (name == "bash").then(|| self.settings.lock().unwrap().api_key.clone());
            let progress = key.map(|key| crate::execution::Progress {
                events: self.events.clone(),
                ids: (session_id.into(), call_id.clone()),
                found: crate::providers::credentials(key.as_deref(), &self.data_dir),
                seen: Mutex::default(),
            });
            if let Some(token) = self.cancel_flags.lock().unwrap().get(session_id) {
                *token.progress.lock().unwrap() = progress;
            }
            lock(&self.tool_starts).insert((session_id.into(), call_id.clone()), std::time::Instant::now());
        }
        if let AgentEvent::ToolEnd { call_id, duration_ms, .. } = &mut event {
            *duration_ms = lock(&self.tool_starts)
                .remove(&(session_id.into(), call_id.clone()))
                .map(|at| at.elapsed().as_millis() as u64);
        }
        let envelope = AgentEventEnvelope { session_id: session_id.to_string(), event };
        let mut log = lock(&self.event_log);
        crate::sessions::record_event(&mut log, self, &envelope);
        let _ = self.events.send(envelope);
    }

    pub(crate) fn send_recorded(&self, receipt: AgentEventEnvelope) {
        let _ = self.events.send(receipt);
    }

    pub fn respond_approval(&self, approval_id: &str, approved: bool) {
        if let Some(tx) = self.approvals.lock().unwrap().remove(approval_id) {
            let _ = tx.send(approved);
        }
    }

    pub fn cancel(&self, session_id: &str) {
        if let Some(token) = self.cancel_flags.lock().unwrap().get(session_id) {
            token.cancel();
        }
    }

    pub fn steer(&self, session_id: &str, text: String) -> Result<(), String> {
        let mut steers = self.steers.lock().unwrap();
        let queue = steers
            .get_mut(session_id)
            .ok_or_else(|| "no turn is running in this session to steer".to_string())?;
        let waiting: usize = queue.iter().map(String::len).sum();
        if waiting + text.len() > MAX_WAITING_STEER_BYTES {
            return Err(format!(
                "the steers waiting for this turn would pass {MAX_WAITING_STEER_BYTES} bytes; send this again after the next steer_accepted, steer_blocked, or done"
            ));
        }
        queue.push(text);
        Ok(())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.running.lock().unwrap().contains(session_id)
    }
}

pub const MAX_WAITING_STEER_BYTES: usize = 8 * 1024 * 1024;

pub fn default_data_dir() -> Result<PathBuf, &'static str> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".openmax"))
        .ok_or("no home directory found; set HOME to your home directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steers wait in memory until the turn's next boundary takes them, so
    /// together they hold at most `MAX_WAITING_STEER_BYTES`: one that would
    /// pass it is refused and leaves the queue as it was, and once the turn
    /// takes what waits there is room again.
    #[test]
    fn steers_waiting_for_one_turn_are_capped_in_bytes() {
        let dir = std::env::temp_dir().join(format!("omx-steer-cap-{}", uuid::Uuid::new_v4()));
        assert_eq!(MAX_WAITING_STEER_BYTES, 8 * 1024 * 1024, "docs/stdio-protocol.md and --spec stdio say 8 MiB");
        let (core, _) = Core::new(dir.clone()).unwrap();
        core.steers.lock().unwrap().insert("s".into(), Vec::new());
        core.steer("s", "x".repeat(MAX_WAITING_STEER_BYTES - 1)).unwrap();
        core.steer("s", "y".into()).expect("exactly at the cap is taken");
        assert!(core.steer("s", "z".into()).is_err(), "one byte past the cap is refused");
        assert_eq!(core.steers.lock().unwrap()["s"].len(), 2, "a refused steer is not queued");
        std::mem::take(core.steers.lock().unwrap().get_mut("s").unwrap());
        core.steer("s", "z".into()).expect("taken steers free their room");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn project_mode_is_scoped_and_saved_before_activation() {
        use crate::config::ApprovalMode;
        let dir = std::env::temp_dir().join(format!("omx-mode-{}", uuid::Uuid::new_v4()));
        let project = dir.join("project");
        let other = dir.join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let data = dir.join("data");
        let (core, _) = Core::new(data.clone()).unwrap();
        assert!(core.set_project_approval_mode(&project, ApprovalMode::Auto).is_err());
        crate::trust::trust_project(&data, &project).unwrap();
        core.set_project_approval_mode(&project, ApprovalMode::Auto).unwrap();
        let (restarted, _) = Core::new(data.clone()).unwrap();
        assert_eq!(restarted.approval_mode(&project), ApprovalMode::Auto);
        assert_eq!(restarted.approval_mode(&other), ApprovalMode::Ask);
        crate::trust::set_approval_mode(&data, &project, ApprovalMode::Readonly).unwrap();
        assert_eq!(core.approval_mode(&project), ApprovalMode::Auto, "a read alone never goes to the disk");
        assert_eq!(Core::new(data.clone()).unwrap().0.approval_mode(&project), ApprovalMode::Readonly);
        std::fs::remove_file(data.join("trust.json")).unwrap();
        std::fs::create_dir(data.join("trust.json")).unwrap();
        assert!(core.set_project_approval_mode(&project, ApprovalMode::Ask).is_err());
        assert_eq!(core.approval_mode(&project), ApprovalMode::Auto, "a failed save must leave the live policy unchanged");
        assert!(Core::new(data).is_err(), "unreadable authority state fails closed at launch");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A process started in a worktree of a project gates its tools with the
    /// project's choice, from the launch snapshot and after a live selection;
    /// otherwise a delegated headless child under auto declines every write.
    #[test]
    fn project_mode_covers_sessions_in_its_subdirectories() {
        use crate::config::ApprovalMode;
        let dir = std::env::temp_dir().join(format!("omx-mode-sub-{}", uuid::Uuid::new_v4()));
        let project = dir.join("project");
        let worktree = project.join(".worktrees").join("task-a");
        std::fs::create_dir_all(&worktree).unwrap();
        let data = dir.join("data");
        crate::trust::trust_project(&data, &project).unwrap();
        let (core, _) = Core::new(data.clone()).unwrap();
        core.set_project_approval_mode(&project, ApprovalMode::Auto).unwrap();
        assert_eq!(core.approval_mode(&worktree), ApprovalMode::Auto, "live selection");
        assert_eq!(Core::new(data).unwrap().0.approval_mode(&worktree), ApprovalMode::Auto, "launch snapshot");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A held worktree runs at the stricter of the hold and the choice that
    /// governs it: a looser choice saved for a path inside it never loosens
    /// the hold, a stricter one still applies, the hold saves nothing, and a
    /// refresh keeps it.
    #[test]
    fn a_held_mode_is_the_stricter_of_the_hold_and_the_saved_choice() {
        use crate::config::ApprovalMode::{Ask, Auto, Readonly};
        let dir = std::env::temp_dir().join(format!("omx-mode-hold-{}", uuid::Uuid::new_v4()));
        let (project, data) = (dir.join("project"), dir.join("data"));
        let (loose, strict) = (project.join(".worktrees").join("loose"), project.join(".worktrees").join("strict"));
        std::fs::create_dir_all(loose.join("sub")).unwrap();
        std::fs::create_dir_all(&strict).unwrap();
        crate::trust::grant_trust(&data, &project, Readonly).unwrap();
        crate::trust::set_approval_mode(&data, &loose, Auto).unwrap();
        crate::trust::set_approval_mode(&data, &strict, Readonly).unwrap();
        let (core, _) = Core::new(data.clone()).unwrap();
        let store = std::fs::read(crate::trust::trust_path(&data)).unwrap();

        core.hold_approval_mode(&loose, Ask);
        assert_eq!(core.approval_mode(&loose), Ask, "a looser saved choice does not loosen the hold");
        assert_eq!(core.approval_mode(&loose.join("sub")), Ask, "the hold covers the worktree's subdirectories");
        core.hold_approval_mode(&strict, Ask);
        assert_eq!(core.approval_mode(&strict), Readonly, "a stricter saved choice still applies");
        assert_eq!(std::fs::read(crate::trust::trust_path(&data)).unwrap(), store, "a hold saves nothing");

        crate::trust::set_approval_mode(&data, &project, Auto).unwrap();
        core.refresh_saved_approval_modes();
        assert_eq!(core.approval_mode(&loose), Ask, "a refresh never loosens the hold");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every frontend on a data dir saves to one trust store. A save rereads
    /// the store under trust.lock, so a process that loaded it at launch
    /// never writes back a stale copy over another's save. A running process
    /// reads the store back and takes another's choice wherever it is
    /// stricter, so ask selected in one TUI does not leave a sibling session
    /// on the project running auto. It never takes a looser one: the store
    /// is a file a tool can write, and only its own selection loosens it.
    #[test]
    fn a_mode_another_process_saved_applies_only_where_it_is_stricter() {
        use crate::config::ApprovalMode::{Ask, Auto, Readonly};
        let dir = std::env::temp_dir().join(format!("omx-mode-sibling-{}", uuid::Uuid::new_v4()));
        let (project, other, data) = (dir.join("project"), dir.join("other"), dir.join("data"));
        let nested = project.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        crate::trust::grant_trust(&data, &project, Auto).unwrap();
        crate::trust::grant_trust(&data, &other, Auto).unwrap();
        let (a, _) = Core::new(data.clone()).unwrap();
        let (b, _) = Core::new(data.clone()).unwrap();

        b.set_project_approval_mode(&project, Ask).unwrap();
        a.set_project_approval_mode(&other, Readonly).unwrap();
        let fresh = Core::new(data.clone()).unwrap().0;
        assert_eq!((fresh.approval_mode(&project), fresh.approval_mode(&other)), (Ask, Readonly), "interleaved saves keep both");

        a.refresh_saved_approval_modes();
        assert_eq!(a.approval_mode(&project), Ask, "the sibling's stricter choice applies here");
        assert_eq!(a.approval_mode(&other), Readonly, "next to this process's own");

        b.set_project_approval_mode(&project, Auto).unwrap();
        b.set_project_approval_mode(&other, Auto).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&project), a.approval_mode(&other)), (Ask, Readonly), "a looser saved choice is never taken");

        b.set_project_approval_mode(&nested, Readonly).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&nested), a.approval_mode(&project)), (Readonly, Ask), "a nested root's choice covers its subtree only");

        a.set_project_approval_mode(&project, Auto).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&project), a.approval_mode(&nested)), (Auto, Readonly), "this process's own selection loosens it");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Launch flags fill the keys settings.json leaves unset through the
    /// core's own save (never drift), and override the rest for the run.
    /// An override stays the run's: a save from the session, as `/model`
    /// makes, writes the file's `api_key` and `context_tokens`, which no
    /// in-session command sets, and the model it is given; the run keeps its
    /// own values.
    #[test]
    fn launch_flags_fill_unset_keys_and_never_save_an_override() {
        let data = std::env::temp_dir().join(format!("omx-key-flags-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("settings.json"),
            r#"{"base_url":"http://file/v1","api_key":"$FILE_KEY","context_tokens":1000}"#,
        )
        .unwrap();
        let (core, _) = Core::new(data.clone()).unwrap();
        let flags = crate::config::KeyFlags {
            base_url: Some("http://file/v1".into()),
            api_key: Some("$FLAG_KEY".into()),
            model: Some("m".into()),
            context_tokens: Some(2000),
            ..Default::default()
        };
        let applied = core.apply_key_flags(&flags).unwrap();
        assert_eq!(applied.written, ["model"]);
        assert_eq!(applied.overridden, ["api_key", "context_tokens"]);
        assert!(core.settings_disk_changed().is_none(), "the core's own write is not drift");
        let file = |disk: crate::config::Settings| (disk.base_url, disk.api_key, disk.model, disk.context_tokens);
        let kept = |model: &str| ("http://file/v1".to_string(), Some("$FILE_KEY".to_string()), model.to_string(), Some(1000));
        assert_eq!(file(crate::config::load(&data).unwrap()), kept("m"), "only the unset key is written");

        let mut next = core.settings.lock().unwrap().clone();
        let run = ("http://file/v1".to_string(), Some("$FLAG_KEY".to_string()), "m".to_string(), Some(2000));
        assert_eq!(file(next.clone()), run, "the run uses every flag");
        next.model = "m2".into();
        core.save_settings(&next).unwrap();
        assert_eq!(file(crate::config::load(&data).unwrap()), kept("m2"), "a session save keeps the file's key and window");
        assert!(core.settings_disk_changed().is_none());

        // With nothing overridden, a save writes what it is given.
        let (plain, _) = Core::new(data.clone()).unwrap();
        let mut next = plain.settings.lock().unwrap().clone();
        next.base_url = "http://saved/v1".into();
        plain.save_settings(&next).unwrap();
        assert_eq!(crate::config::load(&data).unwrap().base_url, "http://saved/v1");
        let _ = std::fs::remove_dir_all(data);
    }

    /// A data dir holding `json` as settings.json, launched with `flags` the
    /// way `main` applies them.
    fn launched(json: &str, flags: crate::config::KeyFlags) -> (Arc<Core>, PathBuf) {
        let data = std::env::temp_dir().join(format!("omx-run-only-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.json"), json).unwrap();
        let (core, _) = Core::new(data.clone()).unwrap();
        core.apply_key_flags(&flags).unwrap();
        (core, data)
    }

    /// A save from the session as `/model` and `/provider` make one: the live
    /// settings with one change, adopted once written.
    fn session_save(core: &Core, change: impl FnOnce(&mut crate::config::Settings)) {
        let mut next = core.settings.lock().unwrap().clone();
        change(&mut next);
        core.save_settings(&next).unwrap();
        *core.settings.lock().unwrap() = next;
    }

    /// `--base-url` beside a `settings.provider` sets the provider aside for
    /// this run only. A `/model` save in that session carries the run's
    /// provider (none) and base_url, and must still leave the file selecting
    /// its provider, or the next plain launch has no endpoint. The model is
    /// picked on the run's server, so the file keeps its own.
    #[test]
    fn a_session_save_keeps_the_provider_a_flag_set_aside() {
        let flags = crate::config::KeyFlags {
            base_url: Some("http://local/v1".into()),
            context_tokens: Some(8000),
            ..Default::default()
        };
        let (core, data) = launched(r#"{"provider":"p","model":"x"}"#, flags);
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!(
            (disk.provider.as_deref(), disk.base_url.as_str(), disk.model.as_str(), disk.context_tokens),
            (Some("p"), "", "x", None),
            "the file is as launch left it"
        );
        let run = core.settings.lock().unwrap().clone();
        assert_eq!((run.provider, run.base_url.as_str(), run.model.as_str()), (None, "http://local/v1", "m2"));
        let _ = std::fs::remove_dir_all(data);
    }

    /// `--provider q` on a flat install picks another endpoint for this run
    /// only: a `/model` save carries the run's provider, and the file must
    /// stay flat, with its own model, since the one picked is q's.
    #[test]
    fn a_session_save_never_writes_a_provider_flag() {
        let flags = crate::config::KeyFlags { provider: Some("q".into()), ..Default::default() };
        let (core, data) = launched(r#"{"base_url":"http://file/v1","model":"x","context_tokens":1000}"#, flags);
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.provider.as_deref(), disk.base_url.as_str(), disk.model.as_str()), (None, "http://file/v1", "x"));
        assert_eq!(core.settings.lock().unwrap().provider.as_deref(), Some("q"), "the run keeps its provider");
        let _ = std::fs::remove_dir_all(data);
    }

    /// A model picked while the run talks to the command line's server
    /// belongs to that server, so a save keeps the file's model next to the
    /// file's endpoint. A flag that leaves the server as it is (`--api-key`)
    /// leaves the model the session's to save.
    #[test]
    fn a_model_picked_on_the_command_lines_server_stays_with_the_run() {
        let flat = r#"{"base_url":"http://file/v1","api_key":"$FILE_KEY","model":"x","context_tokens":1000}"#;
        let flags = crate::config::KeyFlags { base_url: Some("http://flag/v1".into()), ..Default::default() };
        let (core, data) = launched(flat, flags);
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.base_url.as_str(), disk.model.as_str()), ("http://file/v1", "x"));
        let _ = std::fs::remove_dir_all(data);

        let flags = crate::config::KeyFlags { api_key: Some("$FLAG_KEY".into()), ..Default::default() };
        let (core, data) = launched(flat, flags);
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.api_key.as_deref(), disk.model.as_str()), (Some("$FILE_KEY"), "m2"));
        let _ = std::fs::remove_dir_all(data);
    }

    /// A key the session sets to another value is the session's from then on:
    /// `/model` after `--model` saves each model picked, the launch value
    /// included once the session has moved off it. `/provider r` on a run
    /// whose provider the command line chose saves r and its model, and the
    /// file then selects the run's server, so later picks are saved too,
    /// while a flag the session never set (`--context-tokens`) stays the
    /// run's through every later save.
    #[test]
    fn a_key_the_session_sets_is_saved_from_then_on() {
        let flags = crate::config::KeyFlags { model: Some("m".into()), ..Default::default() };
        let (core, data) = launched(r#"{"base_url":"http://file/v1","model":"x","context_tokens":1000}"#, flags);
        let model = |data: &PathBuf| crate::config::load(data).unwrap().model;
        session_save(&core, |s| s.approval_mode = crate::config::ApprovalMode::Readonly);
        assert_eq!(model(&data), "x", "a save that leaves the model alone keeps the file's");
        session_save(&core, |s| s.model = "m2".into());
        assert_eq!(model(&data), "m2");
        session_save(&core, |s| s.model = "m".into());
        assert_eq!(model(&data), "m");
        let _ = std::fs::remove_dir_all(data);

        let flags = crate::config::KeyFlags { provider: Some("q".into()), context_tokens: Some(9000), ..Default::default() };
        let (core, data) = launched(r#"{"provider":"p","model":"x"}"#, flags);
        session_save(&core, |s| {
            s.provider = Some("r".into());
            s.model = "r1".into();
        });
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.provider.as_deref(), disk.model.as_str()), (Some("r"), "r1"));
        session_save(&core, |s| s.model = "r2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!(disk.model, "r2", "the file selects the run's server now");
        assert_eq!(disk.context_tokens, None, "the window flag stays the run's");
        let _ = std::fs::remove_dir_all(data);

        // `/provider r` keeps the run's model when r serves it too. Saved, r
        // runs that model: the file's may be one r does not serve.
        let both = crate::config::KeyFlags { provider: Some("q".into()), model: Some("common".into()), ..Default::default() };
        let model_only = crate::config::KeyFlags { model: Some("common".into()), ..Default::default() };
        for flags in [both, model_only] {
            let (core, data) = launched(r#"{"provider":"p","model":"x"}"#, flags.clone());
            session_save(&core, |s| s.provider = Some("r".into()));
            let disk = crate::config::load(&data).unwrap();
            assert_eq!((disk.provider.as_deref(), disk.model.as_str()), (Some("r"), "common"), "{flags:?}");
            let _ = std::fs::remove_dir_all(data);
        }
    }

    #[tokio::test]
    async fn cancel_token_wakes_waiters_immediately() {
        let token = Arc::new(CancelToken::default());
        let waiter_token = token.clone();
        let waiter = tokio::spawn(async move { waiter_token.cancelled().await });
        tokio::task::yield_now().await;
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(100), waiter)
            .await
            .expect("waiter must wake without polling delay")
            .unwrap();
        // An already-cancelled token resolves without waiting at all.
        tokio::time::timeout(std::time::Duration::from_millis(10), token.cancelled())
            .await
            .expect("immediate resolution");
        assert!(token.is_cancelled());
    }
}
