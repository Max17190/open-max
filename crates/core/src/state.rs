use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{mpsc, oneshot};
use crate::config::{ApprovalMode, ReasoningEffort, RunOnly, Settings};
use crate::registry::Registry;
use crate::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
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
tokio::task_local! { pub(crate) static CALL_ID: String; }
#[derive(Default)]
pub struct CancelToken {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
    pub(crate) progress: Mutex<HashMap<String, crate::execution::Progress>>,
}
impl CancelToken {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool { self.flag.load(Ordering::Acquire) }
    pub(crate) fn take_progress(&self) -> Option<crate::execution::Progress> {
        let mut m = self.progress.lock().unwrap();
        let id = CALL_ID.try_with(Clone::clone).ok().or_else(|| m.keys().next().cloned())?;
        m.remove(&id)
    }
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() { return; }
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            if self.is_cancelled() { return; }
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
    settings_disk_fingerprint: Mutex<SettingsFingerprint>,
    run_only: Mutex<Option<RunOnly>>,
    pub(crate) event_log: Mutex<crate::sessions::EventLog>,
    pub(crate) tool_starts: Mutex<HashMap<(String, String), std::time::Instant>>,
    pub(crate) sent_lens: Mutex<HashMap<String, usize>>,
    redactor_cache: Mutex<Option<(Option<String>, Arc<crate::providers::Redactor>)>>,
    events: mpsc::UnboundedSender<AgentEventEnvelope>,
}
#[derive(Default)]
struct ProjectModes {
    live: BTreeMap<PathBuf, ApprovalMode>,
    stamp: Option<Option<crate::sessions::Stamp>>,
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
enum SettingsFingerprint { Missing, Unreadable, Bytes(u64) }
type SettingsFpCache = HashMap<PathBuf, (crate::tools::StatStamp, u64)>;
static SETTINGS_FP_CACHE: std::sync::OnceLock<Mutex<SettingsFpCache>> = std::sync::OnceLock::new();
fn invalidate_settings_fp_cache(data_dir: &Path) {
    if let Some(m) = SETTINGS_FP_CACHE.get() {
        lock(m).remove(&crate::config::settings_path(data_dir));
    }
}
fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}
fn read_settings_file(path: &Path) -> Result<(Vec<u8>, u64), std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    let pre = file.metadata().ok().as_ref().and_then(crate::tools::stat_stamp);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    let h = hash_bytes(&bytes);
    let post = pre.filter(|s| file.metadata().ok().as_ref().and_then(crate::tools::stat_stamp) == Some(*s));
    let mut g = lock(SETTINGS_FP_CACHE.get_or_init(Default::default));
    if let Some(st) = post {
        if g.len() >= 64 && !g.contains_key(path) { g.clear(); }
        g.insert(path.to_path_buf(), (st, h));
    } else { g.remove(path); }
    Ok((bytes, h))
}
fn settings_file_fingerprint(data_dir: &Path) -> SettingsFingerprint {
    let path = crate::config::settings_path(data_dir);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SettingsFingerprint::Missing,
        Err(_) => return SettingsFingerprint::Unreadable,
    };
    if let Some(cur) = crate::tools::stat_stamp(&meta) {
        if let Some(&(_, h)) = lock(SETTINGS_FP_CACHE.get_or_init(Default::default)).get(&path).filter(|&&(st, _)| st == cur) {
            return SettingsFingerprint::Bytes(h);
        }
    }
    match read_settings_file(&path) {
        Ok((_, h)) => SettingsFingerprint::Bytes(h),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SettingsFingerprint::Missing,
        Err(_) => SettingsFingerprint::Unreadable,
    }
}
fn load_settings_and_fp(data_dir: &Path) -> (Result<Settings, String>, SettingsFingerprint) {
    let path = crate::config::settings_path(data_dir);
    let (bytes, h) = match read_settings_file(&path) {
        Ok(x) => x,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Ok(Settings::default()), SettingsFingerprint::Missing),
        Err(e) => return (Err(format!("cannot read {}: {e}", path.display())), SettingsFingerprint::Unreadable),
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
        .and_then(|t| serde_json::from_str::<Settings>(t).map_err(|e| format!("invalid settings file {}: {e}", path.display())));
    if let Ok(settings) = &parsed { let _ = crate::providers::resolve(settings, data_dir); }
    (parsed, SettingsFingerprint::Bytes(h))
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
        if modes.stamp == Some(seen) {
            return;
        }
        if let Ok(saved) = crate::trust::approval_modes(&self.data_dir) {
            modes.live = tightened(&modes.live, &saved, default);
            modes.stamp = Some(seen);
        }
    }
    pub fn new(
        data_dir: PathBuf,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<AgentEventEnvelope>), String> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = std::fs::create_dir_all(&data_dir);
        let (settings, fp) = load_settings_and_fp(&data_dir);
        let settings = settings?;
        let stamp = Some(crate::sessions::stamp(&crate::trust::trust_path(&data_dir)));
        let modes = crate::trust::approval_modes(&data_dir)?;
        Ok((Self::with(data_dir, settings, fp, ProjectModes { live: modes, stamp }, tx), rx))
    }
    fn with(
        data_dir: PathBuf,
        settings: Settings,
        fp: SettingsFingerprint,
        modes: ProjectModes,
        events: mpsc::UnboundedSender<AgentEventEnvelope>,
    ) -> Arc<Self> {
        Arc::new(Self {
            settings_disk_fingerprint: Mutex::new(fp),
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
            sent_lens: Default::default(),
            redactor_cache: Default::default(),
            events,
        })
    }
    pub fn read_only(
        data_dir: PathBuf,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<AgentEventEnvelope>, Option<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = std::fs::create_dir_all(&data_dir);
        let (res, fp) = load_settings_and_fp(&data_dir);
        let (settings, unreadable) = match res {
            Ok(settings) => (settings, None),
            Err(reason) => (Settings::default(), Some(reason)),
        };
        (Self::with(data_dir, settings, fp, Default::default(), tx), rx, unreadable)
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
        invalidate_settings_fp_cache(&self.data_dir);
        *seen = SettingsFingerprint::Bytes(hash_bytes(&written));
        if let Some((_, next)) = held {
            *run_only = Some(next);
        }
        self.invalidate_redactor();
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
        self.invalidate_redactor();
        Ok(applied)
    }
    pub(crate) fn invalidate_redactor(&self) {
        *lock(&self.redactor_cache) = None;
    }
    pub(crate) fn redactor(&self) -> Arc<crate::providers::Redactor> {
        let key = lock(&self.settings).api_key.clone();
        {
            let cache = lock(&self.redactor_cache);
            if let Some((ref k, ref r)) = *cache {
                if *k == key {
                    return Arc::clone(r);
                }
            }
        }
        let r = Arc::new(crate::providers::Redactor::new(crate::providers::credentials(key.as_deref(), &self.data_dir)));
        *lock(&self.redactor_cache) = Some((key, Arc::clone(&r)));
        r
    }
    pub(crate) fn refresh_redactor(&self) -> Arc<crate::providers::Redactor> {
        let key = lock(&self.settings).api_key.clone();
        let r = Arc::new(crate::providers::Redactor::new(crate::providers::credentials(key.as_deref(), &self.data_dir)));
        *lock(&self.redactor_cache) = Some((key, Arc::clone(&r)));
        r
    }
    pub(crate) fn set_sent_len(&self, session_id: &str, len: usize) {
        lock(&self.sent_lens).insert(session_id.to_string(), len);
    }
    pub(crate) fn sent_len(&self, session_id: &str) -> usize {
        lock(&self.sent_lens).get(session_id).copied().unwrap_or(0)
    }
    pub(crate) fn clear_sent_len(&self, session_id: &str) {
        lock(&self.sent_lens).remove(session_id);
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
            if name == "bash" {
                let found = self.redactor().credentials_vec();
                let p = crate::execution::Progress { events: self.events.clone(), ids: (session_id.into(), call_id.clone()), found, seen: Mutex::default() };
                if let Some(t) = self.cancel_flags.lock().unwrap().get(session_id) { t.progress.lock().unwrap().insert(call_id.clone(), p); }
            }
            lock(&self.tool_starts).insert((session_id.into(), call_id.clone()), std::time::Instant::now());
        }
        if let AgentEvent::ToolEnd { call_id, duration_ms, .. } = &mut event {
            if let Some(t) = self.cancel_flags.lock().unwrap().get(session_id) { t.progress.lock().unwrap().remove(call_id); }
            *duration_ms = lock(&self.tool_starts).remove(&(session_id.into(), call_id.clone())).map(|at| at.elapsed().as_millis() as u64);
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
    use crate::config::{ApprovalMode, KeyFlags};
    fn launched(json: &str, flags: KeyFlags) -> (Arc<Core>, PathBuf) {
        let data = std::env::temp_dir().join(format!("omx-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.json"), json).unwrap();
        let (core, _) = Core::new(data.clone()).unwrap();
        core.apply_key_flags(&flags).unwrap();
        (core, data)
    }

    fn session_save(core: &Core, change: impl FnOnce(&mut crate::config::Settings)) {
        let mut next = core.settings.lock().unwrap().clone();
        change(&mut next);
        core.save_settings(&next).unwrap();
        *core.settings.lock().unwrap() = next;
    }

    #[test]
    fn steers_waiting_for_one_turn_are_capped_in_bytes() {
        let dir = std::env::temp_dir().join(format!("omx-steer-{}", uuid::Uuid::new_v4()));
        assert_eq!(MAX_WAITING_STEER_BYTES, 8 * 1024 * 1024);
        let (core, _) = Core::new(dir.clone()).unwrap();
        core.steers.lock().unwrap().insert("s".into(), Vec::new());
        core.steer("s", "x".repeat(MAX_WAITING_STEER_BYTES - 1)).unwrap();
        core.steer("s", "y".into()).unwrap();
        assert!(core.steer("s", "z".into()).is_err());
        assert_eq!(core.steers.lock().unwrap()["s"].len(), 2);
        std::mem::take(core.steers.lock().unwrap().get_mut("s").unwrap());
        core.steer("s", "z".into()).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn approval_mode_scoping_inheritance_hold_and_fail_closed() {
        use ApprovalMode::{Ask, Auto, Readonly};
        let dir = std::env::temp_dir().join(format!("omx-mode-{}", uuid::Uuid::new_v4()));
        let (project, other, data) = (dir.join("project"), dir.join("other"), dir.join("data"));
        let loose = project.join(".worktrees/loose");
        let strict = project.join(".worktrees/strict");
        std::fs::create_dir_all(loose.join("sub")).unwrap();
        std::fs::create_dir_all(&strict).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let (core, _) = Core::new(data.clone()).unwrap();
        assert!(core.set_project_approval_mode(&project, Auto).is_err());
        crate::trust::trust_project(&data, &project).unwrap();
        core.set_project_approval_mode(&project, Auto).unwrap();
        assert_eq!(core.approval_mode(&loose), Auto);
        let restarted = Core::new(data.clone()).unwrap().0;
        assert_eq!((restarted.approval_mode(&loose), restarted.approval_mode(&other)), (Auto, Ask));

        // Hold takes stricter of hold and saved choice, covers subdirs, saves nothing, survives refresh.
        crate::trust::set_approval_mode(&data, &loose, Auto).unwrap();
        crate::trust::set_approval_mode(&data, &strict, Readonly).unwrap();
        let (held, _) = Core::new(data.clone()).unwrap();
        let before = std::fs::read(crate::trust::trust_path(&data)).unwrap();
        held.hold_approval_mode(&loose, Ask);
        held.hold_approval_mode(&strict, Ask);
        assert_eq!((held.approval_mode(&loose), held.approval_mode(&loose.join("sub")), held.approval_mode(&strict)), (Ask, Ask, Readonly));
        assert_eq!(std::fs::read(crate::trust::trust_path(&data)).unwrap(), before);
        held.refresh_saved_approval_modes();
        assert_eq!(held.approval_mode(&loose), Ask);

        // Failed save leaves live policy unchanged; unreadable trust store fails closed at launch.
        std::fs::remove_file(data.join("trust.json")).unwrap();
        std::fs::create_dir(data.join("trust.json")).unwrap();
        assert!(core.set_project_approval_mode(&project, Ask).is_err());
        assert_eq!(core.approval_mode(&project), Auto);
        assert!(Core::new(data).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sibling_process_refresh_ratchets_stricter_only() {
        use ApprovalMode::{Ask, Auto, Readonly};
        let dir = std::env::temp_dir().join(format!("omx-sib-{}", uuid::Uuid::new_v4()));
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
        assert_eq!((fresh.approval_mode(&project), fresh.approval_mode(&other)), (Ask, Readonly));

        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&project), a.approval_mode(&other)), (Ask, Readonly));
        b.set_project_approval_mode(&project, Auto).unwrap();
        b.set_project_approval_mode(&other, Auto).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&project), a.approval_mode(&other)), (Ask, Readonly));

        b.set_project_approval_mode(&nested, Readonly).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&nested), a.approval_mode(&project)), (Readonly, Ask));
        a.set_project_approval_mode(&project, Auto).unwrap();
        a.refresh_saved_approval_modes();
        assert_eq!((a.approval_mode(&project), a.approval_mode(&nested)), (Auto, Readonly));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn key_flags_run_only_isolation_across_session_saves() {
        let flat = r#"{"base_url":"http://file/v1","api_key":"$FILE_KEY","context_tokens":1000}"#;
        let (core, data) = launched(flat, KeyFlags {
            base_url: Some("http://file/v1".into()),
            api_key: Some("$FLAG_KEY".into()),
            model: Some("m".into()),
            context_tokens: Some(2000),
            ..Default::default()
        });
        assert!(core.settings_disk_changed().is_none());
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.api_key.as_deref(), disk.model.as_str(), disk.context_tokens), (Some("$FILE_KEY"), "m2", Some(1000)));
        let _ = std::fs::remove_dir_all(data);

        // --base-url beside provider or another --provider keeps file endpoint & model intact.
        let (core, data) = launched(r#"{"provider":"p","model":"x"}"#, KeyFlags {
            base_url: Some("http://local/v1".into()),
            context_tokens: Some(8000),
            ..Default::default()
        });
        session_save(&core, |s| s.model = "m2".into());
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.provider.as_deref(), disk.base_url.as_str(), disk.model.as_str()), (Some("p"), "", "x"));
        let _ = std::fs::remove_dir_all(data);

        // Switching provider/model in-session adopts the new selection while untouched flags stay run-only.
        let (core, data) = launched(r#"{"provider":"p","model":"x"}"#, KeyFlags {
            provider: Some("q".into()),
            model: Some("common".into()),
            context_tokens: Some(9000),
            ..Default::default()
        });
        session_save(&core, |s| s.provider = Some("r".into()));
        let disk = crate::config::load(&data).unwrap();
        assert_eq!((disk.provider.as_deref(), disk.model.as_str(), disk.context_tokens), (Some("r"), "common", None));
        session_save(&core, |s| s.model = "r2".into());
        assert_eq!(crate::config::load(&data).unwrap().model, "r2");
        let _ = std::fs::remove_dir_all(data);
    }

    #[tokio::test]
    async fn cancel_token_wakes_waiters_immediately() {
        let token = Arc::new(CancelToken::default());
        let wt = token.clone();
        let waiter = tokio::spawn(async move { wt.cancelled().await });
        tokio::task::yield_now().await;
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(100), waiter).await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(10), token.cancelled()).await.unwrap();
        assert!(token.is_cancelled());
    }
}
