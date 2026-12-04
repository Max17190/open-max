use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use crate::notes::{rehydrate_approval_mode, rehydrate_policy_notices};
use crate::prompt::{agents_md_cap, session_context, trailing_note, PromptBreakdown};
use crate::registry::Registry;
use crate::sessions;
use crate::state::{Core, SessionData};
use crate::types::ChatMessage;

pub(crate) fn build_session_data(core: &Arc<Core>, session_id: &str, project_root: &Path) -> Result<SessionData, String> {
    sessions::ensure_owned(core, session_id)?;
    let cap = || agents_md_cap(&core.settings.lock().unwrap(), &core.data_dir);
    let from_manifest = |m| {
        let mut r = Registry::from_manifest(m);
        r.scan_memory(project_root);
        r
    };
    Ok(if let Some(mut messages) = sessions::load_messages(core, session_id)? {
        let count = messages.len();
        let needs_system = messages.first().map(|m| m.role.as_str()) != Some("system");
        let persisted = messages.first().filter(|m| m.role == "system").and_then(|m| m.content.as_deref());
        let manifest = sessions::load_manifest(core, session_id).filter(|m| persisted.is_some_and(|p| m.prompt_index.describes(p)));
        let rebuild_prompt = manifest.is_none();
        let (registry, note, breakdown) = match manifest {
            Some(m) => {
                let r = from_manifest(m);
                let (note, rows) = trailing_note(project_root, &r);
                let bd = PromptBreakdown::from_persisted(persisted.unwrap_or_default(), &r, project_root).with_note(rows);
                (r, note, bd)
            }
            None => {
                let mut r = Registry::build(&core.data_dir, project_root);
                let (prompt, note, bd) = session_context(project_root, &mut r, cap());
                if needs_system { messages.insert(0, ChatMessage::system(prompt)); } else { messages[0] = ChatMessage::system(prompt); }
                sessions::save_manifest(core, session_id, &r.to_manifest());
                (r, note, bd)
            }
        };
        let stubs = complete_pending_tool_replies(&mut messages, INTERRUPTED_TOOL_CALL);
        let strays = drop_stray_tool_replies(&mut messages);
        let edits: Vec<_> = needs_system.then_some(0).into_iter().chain(stubs)
            .map(|at| sessions::ResumeEdit::Insert(at as u64))
            .chain(strays.into_iter().map(|at| sessions::ResumeEdit::Remove(at as u64)))
            .collect();
        let (persisted_count, saved) = if edits.is_empty() && !rebuild_prompt {
            (count, true)
        } else {
            let mut p = 0usize;
            if sessions::save_messages(core, session_id, &messages, &mut p, true) { (p, true) }
            else { (sessions::PERSISTED_STALE, false) }
        };
        let mut data = SessionData {
            reported_policy_notices: rehydrate_policy_notices(&messages),
            reported_approval_mode: rehydrate_approval_mode(&messages),
            messages, registry: Arc::new(registry), trailing_note: note.map(Arc::from),
            prompt_breakdown: Arc::new(breakdown), persisted_count, deferred_resume_edits: edits,
            ..SessionData::default()
        };
        land_deferred_resume_edits(core, session_id, &mut data, saved);
        data
    } else {
        let mut r = sessions::load_manifest(core, session_id).map_or_else(|| Registry::build(&core.data_dir, project_root), from_manifest);
        let (prompt, note, bd) = session_context(project_root, &mut r, cap());
        sessions::save_manifest(core, session_id, &r.to_manifest());
        SessionData {
            messages: vec![ChatMessage::system(prompt)], registry: Arc::new(r),
            trailing_note: note.map(Arc::from), prompt_breakdown: Arc::new(bd), ..SessionData::default()
        }
    })
}

pub(crate) async fn ensure_session_hydrated(core: &Arc<Core>, session_id: &str, project_root: &Path) -> Result<(), String> {
    if core.sessions.lock().await.contains_key(session_id) { return Ok(()); }
    let (c, sid, root) = (core.clone(), session_id.to_string(), project_root.to_path_buf());
    let built = tokio::task::spawn_blocking(move || build_session_data(&c, &sid, &root))
        .await.map_err(|e| format!("session hydration failed: {e}"))??;
    core.sessions.lock().await.entry(session_id.into()).or_insert(built);
    Ok(())
}

pub(crate) const INTERRUPTED_TOOL_CALL: &str = "This call was interrupted before its result was recorded, so whether it ran and what it changed are unknown. Check before repeating it.";

pub(crate) fn complete_pending_tool_replies(messages: &mut Vec<ChatMessage>, note: &str) -> Vec<usize> {
    let (mut inserted, mut i) = (Vec::new(), 0);
    while i < messages.len() {
        let ids: Vec<_> = if messages[i].role == "assistant" {
            messages[i].tool_calls.iter().flatten().map(|c| c.id.clone()).collect()
        } else { Vec::new() };
        i += 1;
        if ids.is_empty() { continue; }
        let mut end = i;
        while messages.get(end).is_some_and(|m| m.role == "tool") { end += 1; }
        let missing: Vec<_> = {
            let answered: BTreeSet<&str> = messages[i..end].iter().filter_map(|m| m.tool_call_id.as_deref()).collect();
            ids.into_iter().filter(|id| !answered.contains(id.as_str())).collect()
        };
        for id in missing {
            messages.insert(end, ChatMessage::tool(id, note));
            inserted.push(end);
            end += 1;
        }
        i = end;
    }
    inserted
}

fn drop_stray_tool_replies(messages: &mut Vec<ChatMessage>) -> Vec<usize> {
    let (mut removed, mut ids, mut i) = (Vec::new(), Vec::<String>::new(), 0);
    while i < messages.len() {
        let m = &messages[i];
        if m.role != "tool" {
            ids = if m.role == "assistant" { m.tool_calls.iter().flatten().map(|c| c.id.clone()).collect() } else { Vec::new() };
            i += 1;
        } else if let Some(pos) = m.tool_call_id.as_ref().and_then(|id| ids.iter().position(|x| x == id)) {
            ids.remove(pos);
            i += 1;
        } else {
            messages.remove(i);
            removed.push(i);
        }
    }
    removed
}

pub(crate) async fn save_messages(core: &Arc<Core>, session_id: &str, messages: &[ChatMessage], rewrite: bool) -> bool {
    let mut map = core.sessions.lock().await;
    let Some(data) = map.get_mut(session_id) else { return false };
    let saved = sessions::save_messages(core, session_id, messages, &mut data.persisted_count, rewrite);
    land_deferred_resume_edits(core, session_id, data, saved);
    saved
}
pub(crate) fn land_deferred_resume_edits(core: &Core, session_id: &str, data: &mut SessionData, saved: bool) {
    if saved && !data.deferred_resume_edits.is_empty()
        && sessions::apply_resume_edits(core, session_id, &data.deferred_resume_edits).is_ok()
    {
        data.deferred_resume_edits.clear();
    }
}

// Starts at 1 so a freshly built SessionData (take_seq: 0) never matches a live guard.
static TAKE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn take_messages(data: &mut SessionData) -> (Vec<ChatMessage>, u64) {
    let seq = TAKE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    data.take_seq = seq;
    (std::mem::take(&mut data.messages), seq)
}

pub(crate) struct MessageGuard { core: Arc<Core>, session_id: String, messages: Option<Vec<ChatMessage>>, take_seq: u64 }

fn restore_if_current(map: &mut std::collections::HashMap<String, SessionData>, session_id: &str, take_seq: u64, messages: Vec<ChatMessage>) {
    if let Some(d) = map.get_mut(session_id).filter(|d| d.take_seq == take_seq && d.messages.is_empty()) {
        d.messages = messages;
    }
}
impl MessageGuard {
    pub(crate) fn new(core: Arc<Core>, session_id: &str, messages: Vec<ChatMessage>, take_seq: u64) -> Self {
        Self { core, session_id: session_id.into(), messages: Some(messages), take_seq }
    }
    pub(crate) fn messages(&mut self) -> &mut Vec<ChatMessage> {
        self.messages.as_mut().expect("messages already committed")
    }
    pub(crate) async fn commit(mut self) {
        if let Some(m) = self.messages.take() {
            restore_if_current(&mut *self.core.sessions.lock().await, &self.session_id, self.take_seq, m);
        }
    }
}
impl Drop for MessageGuard {
    fn drop(&mut self) {
        let Some(mut messages) = self.messages.take() else { return };
        complete_pending_tool_replies(&mut messages, INTERRUPTED_TOOL_CALL);
        match self.core.sessions.try_lock() {
            Ok(mut map) => restore_if_current(&mut map, &self.session_id, self.take_seq, messages),
            Err(_) => {
                // Contended mid-unwind: hand off to runtime so entry isn't stuck empty.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let (core, sid, seq) = (self.core.clone(), self.session_id.clone(), self.take_seq);
                    let task = handle.spawn(async move { restore_if_current(&mut *core.sessions.lock().await, &sid, seq, messages); });
                    self.core.message_restorations.lock().unwrap().insert(self.session_id.clone(), task);
                }
            }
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
        let file = format!("# Project\n\n{}{rule}", "Run the linters before every commit.\n".repeat(440));
        assert!((16_000..16_500).contains(&file.len()), "{}", file.len());
        std::fs::write(project.join("AGENTS.md"), &file).unwrap();
        let (core, _rx) = Core::new(dir.join("data")).unwrap();
        let prompt = |window: usize, bytes: Option<usize>| {
            {
                let mut settings = core.settings.lock().unwrap();
                (settings.base_url, settings.model) = ("http://127.0.0.1:9/v1".into(), "m".into());
                (settings.context_tokens, settings.agents_md_bytes) = (Some(window), bytes);
            }
            let id = sessions::create(&core, project.display().to_string()).unwrap().id;
            build_session_data(&core, &id, &project).unwrap().messages[0].content.clone().unwrap()
        };
        let large = prompt(1_048_576, None);
        assert!(large.contains(file.trim()) && !large.contains("[AGENTS.md cut: "), "the file rides whole");
        let small = prompt(16_384, None);
        assert!(!small.contains("as unknown as T"));
        assert!(small.contains(" of 16") && small.contains("Sections not shown: Type safety."), "the cut names the rule's section");
        assert_eq!(prompt(1_048_576, Some(2_000)), small, "the setting restores the 2,000-byte cut");
        let _ = std::fs::remove_dir_all(dir);
    }
}
