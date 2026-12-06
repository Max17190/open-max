use crate::lock;
use crate::notes::{rehydrate_approval_mode, rehydrate_policy_notices};
use crate::prompt::{agents_md_cap, session_context, trailing_note, PromptBreakdown};
use crate::registry::Registry;
use crate::sessions::{self, ResumeEdit};
use crate::state::{Core, SessionData};
use crate::types::ChatMessage;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::task::JoinHandle;
type Res<T> = Result<T, String>;
type Msgs = Vec<ChatMessage>;
pub(crate) const INTERRUPTED_TOOL_CALL: &str = "This call was interrupted before its result was recorded, so whether it ran and what it changed are unknown. Check before repeating it.";
static TAKE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn build_session_data(core: &Arc<Core>, sid: &str, root: &Path) -> Res<SessionData> {
    let built = build_inner(core, sid, root);
    sessions::settle_manifest(core, sid);
    built
}
fn build_inner(core: &Arc<Core>, sid: &str, root: &Path) -> Res<SessionData> {
    sessions::ensure_owned(core, sid)?;
    let cap = || agents_md_cap(&lock(&core.settings), &core.data_dir);
    let from_m = |m| {
        let mut r = Registry::from_manifest(m);
        r.scan_memory(root);
        r
    };
    let mut data = SessionData::default();
    let (reg, note, bd, saved) = if let Some(mut msgs) = sessions::load_messages(core, sid)? {
        let (count, sys) = (msgs.len(), msgs.first().filter(|m| m.role == "system"));
        let (needs_sys, persisted) = (sys.is_none(), sys.and_then(|m| m.content.as_deref()));
        let mf = sessions::load_manifest(core, sid);
        let manifest = mf.filter(|m| persisted.is_some_and(|p| m.prompt_index.describes(p)));
        let rebuild = manifest.is_none();
        let (reg, note, bd) = if let Some(m) = manifest {
            let r = from_m(m);
            let (note, rows) = trailing_note(root, &r);
            let p = persisted.unwrap_or_default();
            let bd = PromptBreakdown::from_persisted(p, &r, root).with_note(rows);
            (r, note, bd)
        } else {
            let mut r = Registry::build(&core.data_dir, root);
            let (prompt, note, bd) = session_context(root, &mut r, cap());
            let s = ChatMessage::system(prompt);
            if needs_sys {
                msgs.insert(0, s);
            } else {
                msgs[0] = s;
            }
            sessions::save_manifest(core, sid, &r.to_manifest());
            (r, note, bd)
        };
        let stubs = complete_pending_tool_replies(&mut msgs, INTERRUPTED_TOOL_CALL);
        let ins = needs_sys
            .then_some(0)
            .into_iter()
            .chain(stubs)
            .map(|i| ResumeEdit::Insert(i as u64));
        let rem = drop_stray_tool_replies(&mut msgs)
            .into_iter()
            .map(|i| ResumeEdit::Remove(i as u64));
        data.deferred_resume_edits = ins.chain(rem).collect();
        let (mut p, dirty) = (0, !data.deferred_resume_edits.is_empty() || rebuild);
        let saved = !dirty || sessions::save_messages(core, sid, &msgs, &mut p, true);
        let p_saved = if saved { p } else { sessions::PERSISTED_STALE };
        data.persisted_count = if dirty { p_saved } else { count };
        data.messages = msgs;
        (reg, note, bd, saved)
    } else {
        let mf = sessions::load_manifest(core, sid);
        let mut r = mf.map_or_else(|| Registry::build(&core.data_dir, root), from_m);
        let (prompt, note, bd) = session_context(root, &mut r, cap());
        sessions::defer_manifest(core, sid, &r.to_manifest());
        data.messages.push(ChatMessage::system(prompt));
        (r, note, bd, false)
    };
    data.reported_policy_notices = rehydrate_policy_notices(&data.messages);
    data.reported_approval_mode = rehydrate_approval_mode(&data.messages);
    data.registry = Arc::new(reg);
    data.trailing_note = note.map(Arc::from);
    data.prompt_breakdown = Arc::new(bd);
    land_deferred_resume_edits(core, sid, &mut data, saved);
    Ok(data)
}
pub(crate) async fn ensure_session_hydrated(core: &Arc<Core>, sid: &str, root: &Path) -> Res<()> {
    hydrate(core, sid, root, build_session_data).await
}
pub(crate) async fn hydrate_for_turn(core: &Arc<Core>, sid: &str, root: &Path) -> Res<()> {
    hydrate(core, sid, root, build_inner).await
}
async fn hydrate(
    c: &Arc<Core>,
    sid: &str,
    root: &Path,
    f: fn(&Arc<Core>, &str, &Path) -> Res<SessionData>,
) -> Res<()> {
    if c.sessions.lock().await.contains_key(sid) {
        return Ok(());
    }
    let (core, id, r) = (c.clone(), sid.to_string(), root.to_path_buf());
    let built = tokio::task::spawn_blocking(move || f(&core, &id, &r))
        .await
        .map_err(|e| format!("session hydration failed: {e}"))??;
    c.sessions.lock().await.entry(sid.into()).or_insert(built);
    Ok(())
}
fn call_ids(m: &ChatMessage) -> Vec<String> {
    if m.role != "assistant" {
        return Vec::new();
    }
    m.tool_calls
        .iter()
        .flatten()
        .map(|c| c.id.clone())
        .collect()
}
pub(crate) fn complete_pending_tool_replies(msgs: &mut Msgs, note: &str) -> Vec<usize> {
    let (mut inserted, mut i) = (Vec::new(), 0);
    while i < msgs.len() {
        let ids = call_ids(&msgs[i]);
        i += 1;
        if ids.is_empty() {
            continue;
        }
        let mut end = i + msgs[i..].iter().take_while(|m| m.role == "tool").count();
        let seen = |id: &String| {
            msgs[i..end]
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some(id))
        };
        let missing: Vec<_> = ids.into_iter().filter(|id| !seen(id)).collect();
        for id in missing {
            msgs.insert(end, ChatMessage::tool(id, note));
            inserted.push(end);
            end += 1;
        }
        i = end;
    }
    inserted
}
fn drop_stray_tool_replies(msgs: &mut Msgs) -> Vec<usize> {
    let (mut removed, mut ids, mut i) = (Vec::new(), Vec::new(), 0);
    while i < msgs.len() {
        if msgs[i].role != "tool" {
            (ids, i) = (call_ids(&msgs[i]), i + 1);
            continue;
        }
        let tid = msgs[i].tool_call_id.as_deref();
        if let Some(p) = tid.and_then(|id| ids.iter().position(|x| x == id)) {
            ids.remove(p);
            i += 1;
        } else {
            msgs.remove(i);
            removed.push(i);
        }
    }
    removed
}
pub(crate) async fn save_messages(
    core: &Arc<Core>,
    sid: &str,
    msgs: &[ChatMessage],
    rw: bool,
) -> bool {
    let mut map = core.sessions.lock().await;
    let Some(data) = map.get_mut(sid) else {
        return false;
    };
    let saved = sessions::save_messages(core, sid, msgs, &mut data.persisted_count, rw);
    land_deferred_resume_edits(core, sid, data, saved);
    saved
}
pub(crate) fn land_deferred_resume_edits(core: &Core, sid: &str, d: &mut SessionData, saved: bool) {
    let e = &d.deferred_resume_edits;
    if saved && !e.is_empty() && sessions::apply_resume_edits(core, sid, e).is_ok() {
        d.deferred_resume_edits.clear();
    }
}
pub(crate) fn take_messages(data: &mut SessionData) -> (Msgs, u64) {
    let seq = TAKE_SEQ.fetch_add(1, Ordering::Relaxed);
    data.take_seq = seq;
    (std::mem::take(&mut data.messages), seq)
}
fn restore(map: &mut HashMap<String, SessionData>, sid: &str, seq: u64, msgs: Msgs) {
    if let Some(d) = map
        .get_mut(sid)
        .filter(|d| d.take_seq == seq && d.messages.is_empty())
    {
        d.messages = msgs;
    }
}
pub(crate) struct MessageGuard(Arc<Core>, String, Option<Msgs>, u64);
impl MessageGuard {
    pub(crate) fn new(core: Arc<Core>, sid: &str, msgs: Msgs, seq: u64) -> Self {
        Self(core, sid.into(), Some(msgs), seq)
    }
    pub(crate) fn messages(&mut self) -> &mut Msgs {
        self.2.as_mut().expect("messages already committed")
    }
    pub(crate) async fn commit(mut self) {
        if let Some(m) = self.2.take() {
            restore(&mut *self.0.sessions.lock().await, &self.1, self.3, m);
        }
    }
}
impl Drop for MessageGuard {
    fn drop(&mut self) {
        let Some(mut msgs) = self.2.take() else {
            return;
        };
        complete_pending_tool_replies(&mut msgs, INTERRUPTED_TOOL_CALL);
        match self.0.sessions.try_lock() {
            Ok(mut map) => restore(&mut map, &self.1, self.3, msgs),
            Err(_) => {
                let (core, sid, seq) = (self.0.clone(), self.1.clone(), self.3);
                await_before_done(&self.0, &self.1, async move {
                    restore(&mut *core.sessions.lock().await, &sid, seq, msgs);
                });
            }
        }
    }
}
fn await_before_done(core: &Core, sid: &str, work: impl Future<Output = ()> + Send + 'static) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let mut pending = lock(&core.message_restorations);
    let before = pending.remove(sid);
    let task = handle.spawn(async move {
        work.await;
        if let Some(b) = before {
            let _ = b.await;
        }
    });
    pending.insert(sid.into(), task);
}
pub(crate) struct Deferred(Arc<Core>, String, Option<JoinHandle<()>>);
impl Deferred {
    pub(crate) fn spawn(
        core: &Arc<Core>,
        sid: &str,
        work: impl FnOnce(&Core, &str) + Send + 'static,
    ) -> Self {
        let (c, id) = (core.clone(), sid.to_string());
        let task = tokio::task::spawn_blocking(move || work(&c, &id));
        Self(core.clone(), sid.into(), Some(task))
    }
    pub(crate) async fn join(&mut self) {
        if let Some(task) = self.2.take() {
            let _ = task.await;
        }
    }
}
impl Drop for Deferred {
    fn drop(&mut self) {
        if let Some(task) = self.2.take() {
            await_before_done(&self.0, &self.1, async move {
                let _ = task.await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new session's prompt carries AGENTS.md as far as the window it will
    /// run in allows: the 16 KB file on record whole in a large window, its
    /// rule past the old 2,000-byte cut included, and the old cut in a 16k
    /// window, where `agents_md_bytes` also lands when set.
    #[test]
    fn a_new_session_carries_agents_md_as_its_window_allows() {
        let dir = std::env::temp_dir().join(format!("openmax-agents-md-{}", uuid::Uuid::new_v4()));
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let rule = "## Type safety\n\nNever cast through `as unknown as T`.\n";
        let file = format!(
            "# Project\n\n{}{rule}",
            "Run the linters before every commit.\n".repeat(440)
        );
        assert!((16_000..16_500).contains(&file.len()), "{}", file.len());
        std::fs::write(project.join("AGENTS.md"), &file).unwrap();
        let (core, _rx) = Core::new(dir.join("data")).unwrap();
        let prompt = |window: usize, bytes: Option<usize>| {
            {
                let mut settings = core.settings.lock().unwrap();
                (settings.base_url, settings.model) = ("http://127.0.0.1:9/v1".into(), "m".into());
                (settings.context_tokens, settings.agents_md_bytes) = (Some(window), bytes);
            }
            let id = sessions::create(&core, project.display().to_string())
                .unwrap()
                .id;
            build_session_data(&core, &id, &project).unwrap().messages[0]
                .content
                .clone()
                .unwrap()
        };
        let large = prompt(1_048_576, None);
        assert!(
            large.contains(file.trim()) && !large.contains("[AGENTS.md cut: "),
            "the file rides whole"
        );
        let small = prompt(16_384, None);
        assert!(!small.contains("as unknown as T"));
        assert!(
            small.contains(" of 16") && small.contains("Sections not shown: Type safety."),
            "the cut names the rule's section"
        );
        assert_eq!(
            prompt(1_048_576, Some(2_000)),
            small,
            "the setting restores the 2,000-byte cut"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
