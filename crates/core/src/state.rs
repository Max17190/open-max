use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

use crate::config::{self, ApprovalMode, ReasoningEffort, RunOnly, Settings};
use crate::providers::{self, Redactor};
use crate::registry::Registry;
use crate::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use crate::util::StatStamp;
use crate::{lock, trust};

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
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
    pub(crate) fn take_progress(&self) -> Option<crate::execution::Progress> {
        let mut m = lock(&self.progress);
        let id = CALL_ID.try_with(Clone::clone).ok().or_else(|| m.keys().next().cloned())?;
        m.remove(&id)
    }
    pub async fn cancelled(&self) {
        while !self.is_cancelled() {
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

type SettingsFp = Option<Option<[u8; 32]>>;
type EventRx = mpsc::UnboundedReceiver<AgentEventEnvelope>;
pub(crate) type CredsStamp = (Option<StatStamp>, Option<StatStamp>, Option<StatStamp>);
type RedactorCache = Option<(Option<String>, Option<CredsStamp>, Arc<Redactor>)>;
fn file_cold_stamp(p: &Path) -> Option<Option<StatStamp>> {
    match std::fs::metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Ok(m) => StatStamp::from_any_metadata(&m).map(Some),
        Err(_) => None,
    }
}
pub(crate) fn creds_files_stamp(data_dir: &Path) -> Option<CredsStamp> {
    Some((
        file_cold_stamp(&data_dir.join("providers.json"))?,
        file_cold_stamp(&data_dir.join("chatgpt.json"))?,
        file_cold_stamp(&data_dir.join("settings.json"))?,
    ))
}
#[derive(Default)]
struct ProjectModes {
    live: BTreeMap<PathBuf, ApprovalMode>,
    stamp: Option<Option<crate::sessions::Stamp>>,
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
    settings_disk_fingerprint: Mutex<SettingsFp>,
    run_only: Mutex<Option<RunOnly>>,
    pub(crate) event_log: Mutex<crate::sessions::EventLog>,
    pub(crate) tool_starts: Mutex<HashMap<(String, String), std::time::Instant>>,
    pub(crate) sent_lens: Mutex<HashMap<String, usize>>,
    redactor_cache: Mutex<RedactorCache>,
    events: mpsc::UnboundedSender<AgentEventEnvelope>,
}

fn tightened(live: &BTreeMap<PathBuf, ApprovalMode>, saved: &BTreeMap<PathBuf, ApprovalMode>, def: ApprovalMode) -> BTreeMap<PathBuf, ApprovalMode> {
    let gov = |m, r| trust::nearest_approval_mode(m, r).unwrap_or(def);
    live.keys().chain(saved.keys()).map(|r| (r.clone(), gov(live, r).stricter(gov(saved, r)))).collect()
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
        trust::nearest_approval_mode(&lock(&self.project_approval_modes).live, canonical_root)
            .unwrap_or_else(|| lock(&self.settings).approval_mode)
    }
    pub fn set_project_approval_mode(&self, root: &Path, mode: ApprovalMode) -> Result<(), String> {
        let mut modes = lock(&self.project_approval_modes);
        let (canon, _) = trust::set_approval_mode(&self.data_dir, root, mode)?;
        modes.live.insert(canon, mode);
        Ok(())
    }
    pub fn hold_approval_mode(&self, project_root: &Path, mode: ApprovalMode) {
        let canon = canonical_root(project_root);
        let def = lock(&self.settings).approval_mode;
        let mut modes = lock(&self.project_approval_modes);
        let cur = trust::nearest_approval_mode(&modes.live, &canon).unwrap_or(def);
        for (p, m) in &mut modes.live {
            if p.starts_with(&canon) {
                *m = m.stricter(mode);
            }
        }
        modes.live.insert(canon, cur.stricter(mode));
    }
    pub fn refresh_saved_approval_modes(&self) {
        let def = lock(&self.settings).approval_mode;
        let mut modes = lock(&self.project_approval_modes);
        // Stamp before read so concurrent writes re-trigger refresh.
        let seen = crate::sessions::stamp(&trust::trust_path(&self.data_dir));
        if modes.stamp == Some(seen) {
            return;
        }
        if let Ok(saved) = trust::approval_modes(&self.data_dir) {
            modes.live = tightened(&modes.live, &saved, def);
            modes.stamp = Some(seen);
        }
    }
    pub fn new(data_dir: PathBuf) -> Result<(Arc<Self>, EventRx), String> {
        let (core, rx, err) = Self::read_only(data_dir);
        if let Some(e) = err {
            return Err(e);
        }
        let stamp = Some(crate::sessions::stamp(&trust::trust_path(&core.data_dir)));
        let live = trust::approval_modes(&core.data_dir)?;
        *lock(&core.project_approval_modes) = ProjectModes { live, stamp };
        Ok((core, rx))
    }
    pub fn read_only(data_dir: PathBuf) -> (Arc<Self>, EventRx, Option<String>) {
        let mut db = std::fs::DirBuilder::new();
        db.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut db, 0o700);
        let _ = db.create(&data_dir);
        let (settings, fp, err) = match config::load_cached(&data_dir) {
            Ok(None) => (Settings::default(), None, None),
            Err(e) => (Settings::default(), Some(None), Some(e)),
            Ok(Some((r, sha))) => match r.as_ref() {
                Ok(s) => {
                    let _ = providers::resolve(s, &data_dir);
                    (s.clone(), Some(Some(sha)), None)
                }
                Err(e) => (Settings::default(), Some(Some(sha)), Some(e.clone())),
            },
        };
        let (events, rx) = mpsc::unbounded_channel();
        let core = Arc::new(Self {
            data_dir,
            settings: Mutex::new(settings),
            project_approval_modes: Default::default(),
            sessions: Default::default(),
            running: Default::default(),
            cancel_flags: Default::default(),
            steers: Default::default(),
            approvals: Default::default(),
            sessions_lock: Default::default(),
            session_owners: Default::default(),
            message_restorations: Default::default(),
            settings_disk_fingerprint: Mutex::new(fp),
            run_only: Default::default(),
            event_log: Default::default(),
            tool_starts: Default::default(),
            sent_lens: Default::default(),
            redactor_cache: Default::default(),
            events,
        });
        (core, rx, err)
    }
    fn check_effort(&self, s: &Settings) -> Result<(), String> {
        match providers::resolve(s, &self.data_dir) {
            Err(providers::ResolveError::ReasoningEffort(e)) => Err(e),
            _ => Ok(()),
        }
    }
    pub fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        self.save_selected_settings(settings, false).map(|_| ())
    }
    pub fn set_reasoning_effort(&self, effort: Option<ReasoningEffort>, save: bool) -> Result<bool, String> {
        let mut live = lock(&self.settings);
        let mut next = live.clone();
        next.reasoning_effort = effort;
        self.check_effort(&next)?;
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
    fn save_selected_settings(&self, s: &Settings, effort_sel: bool) -> Result<bool, String> {
        let mut ro = lock(&self.run_only);
        let held = ro.as_ref().map(|r| if effort_sel { r.select_effort(s) } else { r.save(s) });
        let persisted = held.as_ref().is_none_or(|(_, n)| !n.holds_endpoint(s));
        let to_save = held.as_ref().map_or(s, |(kept, _)| kept);
        // Hold fingerprint lock across write so concurrent drift checks cannot observe unclaimed bytes.
        let mut seen = lock(&self.settings_disk_fingerprint);
        let written = config::save_bytes(&self.data_dir, to_save)?;
        *seen = Some(Some(crate::util::sha256_bytes(&written)));
        if let Some((_, next)) = held {
            *ro = Some(next);
        }
        self.invalidate_redactor();
        Ok(persisted)
    }
    pub fn apply_key_flags(&self, flags: &config::KeyFlags) -> Result<config::Applied, String> {
        let mut live = lock(&self.settings);
        let mut file = live.clone();
        let (run, applied) = flags.apply(&mut file);
        if flags.reasoning_effort.is_some() {
            self.check_effort(&run)?;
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
    pub(crate) fn redactor(&self) -> Arc<Redactor> {
        let key = lock(&self.settings).api_key.clone();
        if let Some(stamp) = creds_files_stamp(&self.data_dir) {
            if let Some((_, _, r)) = lock(&self.redactor_cache)
                .as_ref()
                .filter(|(k, s, _)| *k == key && *s == Some(stamp))
            {
                return Arc::clone(r);
            }
        }
        self.refresh_redactor()
    }
    pub(crate) fn refresh_redactor(&self) -> Arc<Redactor> {
        let key = lock(&self.settings).api_key.clone();
        let stamp = creds_files_stamp(&self.data_dir);
        let mut raw = providers::credentials(key.as_deref(), &self.data_dir);
        if let Ok(Some((res, _))) = config::load_cached(&self.data_dir) {
            if let Ok(disk) = res.as_ref() {
                if disk.api_key != key {
                    if let Some(dk) = disk.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        let v = dk
                            .strip_prefix('$')
                            .and_then(|n| std::env::var(n).ok())
                            .unwrap_or_else(|| dk.to_string());
                        raw.push(("settings api_key".into(), v));
                    }
                }
            }
        }
        let r = Arc::new(Redactor::new(raw));
        *lock(&self.redactor_cache) = Some((key, stamp, Arc::clone(&r)));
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
        let loaded = config::load_cached(&self.data_dir);
        let cur = match &loaded {
            Ok(None) => None,
            Err(_) => Some(None),
            Ok(Some((_, sha))) => Some(Some(*sha)),
        };
        let mut seen = lock(&self.settings_disk_fingerprint);
        if *seen == cur {
            return None;
        }
        *seen = cur;
        drop(seen);
        Some(loaded.and_then(|o| match o {
            None => Ok(()),
            Some((r, _)) => (*r)
                .as_ref()
                .map(|s| {
                    let _ = providers::resolve(s, &self.data_dir);
                })
                .map_err(Clone::clone),
        }))
    }
    pub fn send_agent(&self, session_id: &str, mut event: AgentEvent) {
        match &mut event {
            AgentEvent::ToolStart { call_id, name, .. } => {
                if name == "bash" {
                    let found = self.redactor().credentials_vec();
                    let p = crate::execution::Progress {
                        events: self.events.clone(),
                        ids: (session_id.into(), call_id.clone()),
                        found,
                        seen: Mutex::default(),
                    };
                    if let Some(t) = lock(&self.cancel_flags).get(session_id) {
                        lock(&t.progress).insert(call_id.clone(), p);
                    }
                }
                lock(&self.tool_starts).insert((session_id.into(), call_id.clone()), std::time::Instant::now());
            }
            AgentEvent::ToolEnd { call_id, duration_ms, .. } => {
                if let Some(t) = lock(&self.cancel_flags).get(session_id) {
                    lock(&t.progress).remove(call_id);
                }
                *duration_ms = lock(&self.tool_starts)
                    .remove(&(session_id.into(), call_id.clone()))
                    .map(|at| at.elapsed().as_millis() as u64);
            }
            _ => {}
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
        if let Some(tx) = lock(&self.approvals).remove(approval_id) {
            let _ = tx.send(approved);
        }
    }
    pub fn cancel(&self, session_id: &str) {
        if let Some(token) = lock(&self.cancel_flags).get(session_id) {
            token.cancel();
        }
    }
    pub fn steer(&self, session_id: &str, text: String) -> Result<(), String> {
        let mut steers = lock(&self.steers);
        let queue = steers.get_mut(session_id).ok_or("no turn is running in this session to steer")?;
        if queue.iter().map(String::len).sum::<usize>() + text.len() > MAX_WAITING_STEER_BYTES {
            return Err(format!(
                "the steers waiting for this turn would pass {MAX_WAITING_STEER_BYTES} bytes; send this again after the next steer_accepted, steer_blocked, or done"
            ));
        }
        queue.push(text);
        Ok(())
    }
    pub fn is_running(&self, session_id: &str) -> bool {
        lock(&self.running).contains(session_id)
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

    #[test]
    fn security_read_only_dir_mode_descendant_hold_and_redactor_cache_refresh() {
        use ApprovalMode::{Ask, Auto, Readonly};
        let dir = std::env::temp_dir().join(format!("omx-sec-state-{}", uuid::Uuid::new_v4()));
        let data = dir.join("fresh-data");
        let (project, other) = (dir.join("project"), dir.join("other"));
        let loose = project.join(".worktrees/loose");
        let strict = project.join(".worktrees/strict");
        std::fs::create_dir_all(loose.join("sub")).unwrap();
        std::fs::create_dir_all(&strict).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        // H-16: Core::read_only creates data_dir with mode 0o700 on Unix.
        let (core, _, err) = Core::read_only(data.clone());
        assert!(err.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&data).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "Core::read_only must create data_dir with 0o700");
        }

        // L-01: hold_approval_mode clamps existing descendant entries in modes.live.
        crate::trust::grant_trust(&data, &project, Auto).unwrap();
        crate::trust::set_approval_mode(&data, &loose, Auto).unwrap();
        crate::trust::set_approval_mode(&data, &strict, Readonly).unwrap();
        crate::trust::grant_trust(&data, &other, Auto).unwrap();
        let (held, _) = Core::new(data.clone()).unwrap();
        assert_eq!(held.approval_mode(&loose), Auto);
        held.hold_approval_mode(&project, Ask);
        assert_eq!(
            (
                held.approval_mode(&project),
                held.approval_mode(&loose),
                held.approval_mode(&loose.join("sub")),
                held.approval_mode(&strict),
                held.approval_mode(&other),
            ),
            (Ask, Ask, Ask, Readonly, Auto)
        );
        held.refresh_saved_approval_modes();
        assert_eq!(held.approval_mode(&loose), Ask);

        // H-17: Core::redactor() picks up chatgpt.json, providers.json, and settings.json updates mid-turn.
        let tok1 = "cgpt-access-secret-token-v1-99999";
        let tok2 = "cgpt-access-secret-token-v2-88888";
        let prov_k = "sk-provider-rotated-secret-77777";
        let set_k = "sk-settings-rotated-secret-66666";
        assert_eq!(core.redactor().redact(tok1), tok1);

        let write_private = |name: &str, body: &str| {
            let p = data.join(name);
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
        };
        let cgpt_json = |tok: &str| {
            format!(
                r#"{{"host":"https://auth.openai.com","accounts":{{"work":{{"client_id":"cid","subject":"sub","email":"a@b.c","tokens":{{"access":"{tok}","refresh":"ref-secret-123456","id":"id-secret-123456","scopes":"chatgpt.tokens.use.direct","expires":9999999999}}}}}}}}"#
            )
        };
        write_private("chatgpt.json", &cgpt_json(tok1));
        assert!(!core.redactor().redact(tok1).contains(tok1), "chatgpt.json token 1 must be redacted");

        write_private("chatgpt.json", &cgpt_json(tok2));
        assert!(!core.redactor().redact(tok2).contains(tok2), "rotated chatgpt.json token 2 must be redacted");

        write_private(
            "providers.json",
            &format!(r#"{{"providers":{{"p":{{"base_url":"http://127.0.0.1/v1","api_key":"{prov_k}"}}}}}}"#),
        );
        assert!(!core.redactor().redact(prov_k).contains(prov_k), "updated providers.json key must be redacted");

        write_private("settings.json", &format!(r#"{{"api_key":"{set_k}"}}"#));
        assert!(!core.redactor().redact(set_k).contains(set_k), "updated settings.json api_key must be redacted");

        let _ = std::fs::remove_dir_all(dir);
    }
}
