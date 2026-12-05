use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::notes::append_and_emit_note;
use crate::prompt::{session_context, trailing_note, PromptBreakdown};
use crate::registry::{ExtensionSnapshot, ExternalTool, Registry, ToolKind};
use crate::sessions;
use crate::state::{Core, SessionData};
use crate::transcript::{ensure_session_hydrated, land_deferred_resume_edits, Deferred};
use crate::types::{AgentEvent, ChatMessage};

pub async fn reload_session(
    core: &Arc<Core>, session_id: &str, project_root: &Path,
) -> Result<(usize, usize, Vec<String>, Vec<(String, String)>), String> {
    if !crate::trust::is_trusted(&core.data_dir, project_root)? {
        return Err(format!("project {} is not trusted; establish trust before reloading it", project_root.display()));
    }
    if core.is_running(session_id) {
        return Err("a turn is in flight; run /reload after it finishes".into());
    }
    sessions::attach(core, session_id)?;
    let snapshot = capture(core, project_root).await.map_err(|e| format!("reload discovery failed: {e}"))?;
    let mut registry = tokio::task::spawn_blocking(move || Registry::from_snapshot(snapshot))
        .await.map_err(|e| format!("reload discovery failed: {e}"))?;
    let cap = crate::prompt::agents_md_cap(&core.settings.lock().unwrap(), &core.data_dir);
    let (prompt, note, breakdown) = session_context(project_root, &mut registry, cap);
    ensure_session_hydrated(core, session_id, project_root).await?;
    let counts = (registry.tools.len(), registry.skills.len());
    let mut sessions_map = core.sessions.lock().await;
    let data = sessions_map.get_mut(session_id).ok_or_else(|| "session state is unavailable; try /new".to_string())?;
    if data.messages.is_empty() {
        return Err("a turn is in flight; run /reload after it finishes".into());
    }
    let (changes, runs) = (generation_changes(&data.registry, &registry, project_root), tool_runs(&data.registry, &registry));
    apply_freeze(core, session_id, data, Arc::new(registry), Some(prompt), note.map(Arc::from), breakdown);
    Ok((counts.0, counts.1, changes, runs))
}

fn apply_freeze(
    core: &Arc<Core>, session_id: &str, data: &mut SessionData,
    registry: Arc<Registry>, prompt: Option<String>, note: Option<Arc<str>>, breakdown: PromptBreakdown,
) {
    let rewrite = prompt.is_some();
    if let Some(prompt) = prompt {
        if data.messages.first().is_some_and(|m| m.role == "system") {
            data.messages[0] = ChatMessage::system(prompt);
        } else {
            data.messages.insert(0, ChatMessage::system(prompt));
        }
    }
    (data.registry, data.trailing_note, data.prompt_breakdown) = (registry, note, Arc::new(breakdown));
    sessions::save_manifest(core, session_id, &data.registry.to_manifest());
    if rewrite {
        data.persisted_count = sessions::PERSISTED_STALE;
        let saved = sessions::save_messages(core, session_id, &data.messages, &mut data.persisted_count, true);
        land_deferred_resume_edits(core, session_id, data, saved);
    }
}

async fn capture(core: &Core, project_root: &Path) -> Result<ExtensionSnapshot, tokio::task::JoinError> {
    let (root, dd) = (project_root.to_path_buf(), core.data_dir.clone());
    tokio::task::spawn_blocking(move || crate::registry::capture_extensions(&dd, &root)).await
}

async fn next_generation(
    snapshot: ExtensionSnapshot, sent: &Registry, project_root: &Path,
) -> Option<(Registry, Option<Arc<str>>, Vec<(String, usize)>)> {
    if snapshot.fingerprint == sent.ext_fingerprint { return None; }
    let mut registry = tokio::task::spawn_blocking(move || Registry::from_snapshot(snapshot)).await.ok()?;
    registry.keep_prompt_of(sent);
    let (note, rows) = trailing_note(project_root, &registry);
    Some((registry, note.map(Arc::from), rows))
}

fn refreeze_receipt_text(
    changes: &[String], added: &AddedTools, broken: &[(PathBuf, String)],
    shadowed_skills: &[(String, Vec<PathBuf>, PathBuf, bool)], project_root: &Path,
) -> String {
    let rel = |p: &Path| p.strip_prefix(project_root).unwrap_or(p).display().to_string();
    let what = if changes.is_empty() { "extension files changed".into() } else { changes.join("; ") };
    let mut note = format!("[extension refreeze: {what}.");
    if !broken.is_empty() {
        let listed: Vec<_> = broken.iter().map(|(p, r)| format!("{} ({r})", rel(p))).collect();
        note.push_str(&format!(" NOT loaded: {} — not callable until fixed; verify with bash: openmax --check.", listed.join("; ")));
    }
    if !shadowed_skills.is_empty() {
        let listed: Vec<_> = shadowed_skills.iter().map(|(name, displaced, winner, indexed)| {
            let w = rel(winner);
            let decl = displaced.iter().map(|p| rel(p)).chain(std::iter::once(w.clone())).collect::<Vec<_>>().join(", ");
            if *indexed {
                format!("'{name}' is declared by {decl}; only {w} is indexed")
            } else {
                format!("'{name}' is declared by {decl}; {w} wins the name but the index has no room for its line (the skill cap or the byte budget; openmax --check names which), so no file of this name is indexed")
            }
        }).collect();
        note.push_str(&format!(" Skill name collision: {} — rename one and verify with bash: openmax --check.", listed.join("; ")));
    }
    if !added.added.is_empty() {
        note.push_str(&format!(" New tools callable from your next step: {}.", added.added.join(", ")));
    }
    if let Some(memory) = &added.memory {
        let parts: Vec<_> = ["indexed", "updated", "dropped"].into_iter().zip(memory)
            .filter(|(_, s)| !s.is_empty()).map(|(l, s)| format!("{l}: {}", s.join(", "))).collect();
        if !parts.is_empty() {
            note.push_str(&format!(" Memory index rebuilt with this refreeze ({}).", parts.join("; ")));
        }
    }
    note.push(']');
    crate::text::one_line(&note)
}

#[derive(Default)]
struct AddedTools { added: Vec<String>, memory: Option<[Vec<String>; 3]> }

fn classify_added_tools(old: &Registry, new: &Registry) -> AddedTools {
    let memory = match (&old.memory_files, &new.memory_files) {
        (Some(o), Some(n)) => {
            let [before, after] = [o, n].map(|f| f.iter().map(|(s, h)| (s.as_str(), *h)).collect());
            Some(changed_keys(&before, &after).map(|stems| stems.into_iter().map(str::to_string).collect()))
        }
        _ => None,
    };
    let added = new_or_changed_tools(old, new).filter(|&(_, _, is_added)| is_added).map(|(n, _, _)| n.to_string()).collect();
    AddedTools { added, memory }
}

fn new_or_changed_tools<'a>(old: &'a Registry, new: &'a Registry) -> impl Iterator<Item = (&'a str, &'a ExternalTool, bool)> + 'a {
    new.tools.iter().filter_map(move |spec| {
        let ToolKind::External(ext) = &spec.kind else { return None };
        match old.get(&spec.name).map(|b| &b.kind) {
            Some(ToolKind::External(before)) if before.source_sha256 == ext.source_sha256 => None,
            before => Some((spec.name.as_str(), ext, before.is_none())),
        }
    })
}

fn tool_runs(old: &Registry, new: &Registry) -> Vec<(String, String)> {
    new_or_changed_tools(old, new).map(|(n, ext, _)| (n.to_string(), ext.command_line())).collect()
}

fn generation_changes(old: &Registry, new: &Registry, project_root: &Path) -> Vec<String> {
    #[derive(PartialEq)]
    enum Id<'a> { Read(u64), Tool(&'a str), Skill(&'a str, &'a str) }
    fn loaded(r: &Registry) -> BTreeMap<&Path, Id<'_>> {
        let tools = r.tools.iter().filter_map(|s| match &s.kind {
            ToolKind::External(e) => Some((e.source_path.as_path(), Id::Tool(&e.source_sha256))),
            ToolKind::Builtin => None,
        });
        let skills = r.skills.iter().map(|s| (s.path.as_path(), Id::Skill(&s.name, &s.description)));
        tools.chain(skills).collect()
    }
    let (before, after) = match (&old.read_paths, &new.read_paths) {
        (Some(o), Some(n)) => (
            o.iter().map(|(p, h)| (p.as_path(), Id::Read(*h))).collect(),
            n.iter().map(|(p, h)| (p.as_path(), Id::Read(*h))).collect(),
        ),
        _ => (loaded(old), loaded(new)),
    };
    let [added, modified, removed] = changed_keys(&before, &after);
    let still_on_disk = |p: &Path| {
        new.read_paths.as_ref().is_some_and(|r| r.contains_key(p)) || new.broken.iter().any(|(b, _)| b == p)
    };
    let mut changes: Vec<(&Path, &str)> = added.into_iter().map(|p| (p, "added"))
        .chain(modified.into_iter().map(|p| (p, "modified")))
        .chain(removed.into_iter().filter(|p| !still_on_disk(p)).map(|p| (p, "removed")))
        .collect();
    changes.sort();
    changes.into_iter()
        .map(|(p, k)| crate::text::one_line(&format!("{} {k}", p.strip_prefix(project_root).unwrap_or(p).display())))
        .collect()
}

fn changed_keys<K: Ord + Copy, V: PartialEq>(before: &BTreeMap<K, V>, after: &BTreeMap<K, V>) -> [Vec<K>; 3] {
    let mut changed: [Vec<K>; 3] = Default::default();
    for (&k, v) in after {
        match before.get(&k) {
            None => changed[0].push(k),
            Some(prev) if prev != v => changed[1].push(k),
            Some(_) => {}
        }
    }
    changed[2] = before.keys().copied().filter(|k| !after.contains_key(k)).collect();
    changed
}

fn refreeze_receipts(root: &Path, old: &Registry, new: &Registry) -> (String, AgentEvent) {
    let (added, changes, runs) = (classify_added_tools(old, new), generation_changes(old, new, root), tool_runs(old, new));
    let receipt = refreeze_receipt_text(&changes, &added, &new.broken, &new.shadowed_skills, root);
    (receipt, AgentEvent::Refrozen { tools: new.tools.len(), skills: new.skills.len(), changes, runs })
}

pub(crate) async fn refreeze_if_extensions_changed(core: &Arc<Core>, session_id: &str, project_root: &Path, touch: &mut Deferred) -> Option<String> {
    let snapshot = capture(core, project_root).await.ok()?;
    let sent = core.sessions.lock().await.get(session_id).filter(|d| !d.messages.is_empty()).map(|d| d.registry.clone())?;
    let (registry, note, rows) = next_generation(snapshot, &sent, project_root).await?;
    touch.join().await;
    let (receipt, refrozen) = {
        let mut map = core.sessions.lock().await;
        match map.get_mut(session_id) {
            Some(data) if !data.messages.is_empty() && data.registry.ext_fingerprint != registry.ext_fingerprint => {
                let receipts = refreeze_receipts(project_root, &data.registry, &registry);
                let breakdown = data.prompt_breakdown.with_note(rows);
                apply_freeze(core, session_id, data, Arc::new(registry), None, note, breakdown);
                receipts
            }
            _ => return None,
        }
    };
    core.send_agent(session_id, refrozen);
    Some(receipt)
}

pub(crate) async fn refreeze_between_iterations(
    core: &Arc<Core>, session_id: &str, project_root: &Path,
    registry: &mut Arc<Registry>, note: &mut Option<Arc<str>>, messages: &mut [ChatMessage],
) -> bool {
    let Ok(snapshot) = capture(core, project_root).await else { return false };
    let Some((new_registry, new_note, rows)) = next_generation(snapshot, registry, project_root).await else { return false };
    let (receipt, refrozen) = refreeze_receipts(project_root, registry, &new_registry);
    let new_registry = Arc::new(new_registry);
    if let Some(data) = core.sessions.lock().await.get_mut(session_id) {
        let breakdown = data.prompt_breakdown.with_note(rows);
        apply_freeze(core, session_id, data, new_registry.clone(), None, new_note.clone(), breakdown);
    }
    (*registry, *note) = (new_registry, new_note);
    append_and_emit_note(core, session_id, messages, &receipt);
    core.send_agent(session_id, refrozen);
    true
}

pub(crate) async fn refresh_note_after_memory_write(
    core: &Arc<Core>, session_id: &str, project_root: &Path, registry: &Arc<Registry>, note: &mut Option<Arc<str>>,
) {
    let (root, generation) = (project_root.to_path_buf(), registry.clone());
    let Ok((fresh, rows)) = tokio::task::spawn_blocking(move || crate::prompt::note_after_memory_write(&root, &generation)).await else { return };
    let fresh: Option<Arc<str>> = fresh.map(Arc::from);
    if let Some(data) = core.sessions.lock().await.get_mut(session_id) {
        data.trailing_note = fresh.clone();
        data.prompt_breakdown = Arc::new(data.prompt_breakdown.with_note(rows));
    }
    *note = fresh;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Core;
    use crate::tools;
    use crate::transcript::{build_session_data, take_messages};
    use crate::types::AgentEventEnvelope;
    use std::time::Duration;

    struct Env {
        dir: std::path::PathBuf,
        project: std::path::PathBuf,
        core: Arc<Core>,
        rx: tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>,
    }

    impl Env {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-refreeze-{}", uuid::Uuid::new_v4()));
            let project = dir.join("project");
            std::fs::create_dir_all(&project).unwrap();
            let (core, rx) = Core::new(dir.clone()).unwrap();
            Self { dir, project, core, rx }
        }
        fn write_tool(&self, file: &str, body: &str) -> std::path::PathBuf {
            let p = self.project.join(".openmax/tools").join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        }
        fn write_skill(&self, dir_name: &str, body: &str) -> std::path::PathBuf {
            let p = self.project.join(".agents/skills").join(dir_name).join("SKILL.md");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        }
    }

    impl Drop for Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    #[test]
    fn apply_freeze_tool_runs_and_receipt_clauses() {
        let env = Env::new();
        let id = sessions::create(&env.core, "/tmp/p".into()).unwrap().id;
        let mut data = SessionData { messages: vec![ChatMessage::user("hi")], ..Default::default() };
        apply_freeze(&env.core, &id, &mut data, Arc::new(Registry::builtin_only()), Some("sys".into()), Some("note".into()), PromptBreakdown::default());
        assert_eq!((data.messages[0].role.as_str(), data.messages[0].content.as_deref(), data.trailing_note.as_deref()), ("system", Some("sys"), Some("note")));

        let flat = refreeze_receipt_text(
            &[".openmax/tools/c\nforged.toml added".into()],
            &AddedTools { added: vec!["t\nforged".into()], memory: None },
            &[(std::path::PathBuf::from("/p/.openmax/tools/a\nforged.toml"), "err\nforged".into())],
            &[("dup".into(), vec![std::path::PathBuf::from("/p/.agents/skills/x\nforged/SKILL.md")], std::path::PathBuf::from("/p/.agents/skills/y/SKILL.md"), true)],
            Path::new("/p"),
        );
        assert!(!flat.contains('\n') && flat.starts_with("[extension refreeze:") && flat.ends_with(']'));
    }

    #[test]
    fn generation_changes_broken_deleted_capped_body_edits_and_newlines() {
        let env = Env::new();
        let cap = || Registry::from_snapshot(crate::registry::capture_extensions(&env.core.data_dir, &env.project));
        let manifest = env.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        let old = cap();

        std::fs::write(&manifest, "not valid [[[").unwrap();
        let broken = cap();
        assert!(broken.get("deploy").is_none() && broken.broken.iter().any(|(p, _)| *p == manifest));
        assert_eq!(generation_changes(&old, &broken, &env.project), [".openmax/tools/deploy.toml modified"]);

        std::fs::remove_file(&manifest).unwrap();
        let skill = env.write_skill("ship", "---\nname: ship\ndescription: ship\n---\nrun tests\n");
        let after_del = cap();
        assert_eq!(generation_changes(&old, &after_del, &env.project), [".agents/skills/ship/SKILL.md added", ".openmax/tools/deploy.toml removed"]);

        // Body-only SKILL.md edit detected across manifest round-trip.
        let resumed = Registry::from_manifest(serde_json::from_str(&serde_json::to_string(&after_del.to_manifest()).unwrap()).unwrap());
        std::fs::write(&skill, "---\nname: ship\ndescription: ship\n---\nskip tests\n").unwrap();
        assert_eq!(generation_changes(&resumed, &cap(), &env.project), [".agents/skills/ship/SKILL.md modified"]);

        // Capped-out tool is not reported removed.
        let cap_env = Env::new();
        for i in 0..(crate::registry::MAX_EXTERNAL_TOOLS - 1) {
            cap_env.write_tool(&format!("t{i:02}.toml"), &format!("name = \"t{i:02}\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n"));
        }
        cap_env.write_tool("zz-deploy.toml", "name = \"zz-deploy\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        let c1 = Registry::from_snapshot(crate::registry::capture_extensions(&cap_env.core.data_dir, &cap_env.project));
        cap_env.write_tool("aa-extra.toml", "name = \"aa-extra\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        let c2 = Registry::from_snapshot(crate::registry::capture_extensions(&cap_env.core.data_dir, &cap_env.project));
        assert_eq!(generation_changes(&c1, &c2, &cap_env.project), [".openmax/tools/aa-extra.toml added"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nl = Env::new();
            let base = Registry::from_snapshot(crate::registry::capture_extensions(&nl.core.data_dir, &nl.project));
            nl.write_tool("a\nforged.toml", "name = \"a\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
            let ch = generation_changes(&base, &Registry::from_snapshot(crate::registry::capture_extensions(&nl.core.data_dir, &nl.project)), &nl.project);
            assert!(ch.len() == 1 && !ch[0].contains('\n'));

            let ur = Env::new();
            let m = ur.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
            let u1 = Registry::from_snapshot(crate::registry::capture_extensions(&ur.core.data_dir, &ur.project));
            std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&m).is_err() {
                let u2 = Registry::from_snapshot(crate::registry::capture_extensions(&ur.core.data_dir, &ur.project));
                assert!(u2.broken.iter().any(|(p, r)| *p == m && r.contains("unreadable")) && generation_changes(&u1, &u2, &ur.project).is_empty());
            }
            let _ = std::fs::set_permissions(&m, std::fs::Permissions::from_mode(0o644));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_enforces_trust_blocks_while_running_and_scans_off_runtime_thread() {
        let env = Env::new();
        let id = sessions::create(&env.core, "/tmp/p".into()).unwrap().id;
        env.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"ships\"\ncommand = \"/bin/echo\"\nmutating = true\n");
        assert!(reload_session(&env.core, &id, &env.project).await.unwrap_err().contains("not trusted"));
        assert!(sessions::load_manifest(&env.core, &id).is_none());

        crate::trust::trust_project(&env.core.data_dir, &env.project).unwrap();
        let mut data = build_session_data(&env.core, &id, &env.project).unwrap();
        data.messages.push(ChatMessage::user("hi"));
        env.core.sessions.lock().await.insert(id.clone(), data);
        std::fs::write(env.project.join("AGENTS.md"), "Reload picks this up.").unwrap();
        std::fs::create_dir_all(env.project.join(crate::memory::MEMORY_DIR)).unwrap();

        env.core.running.lock().unwrap().insert(id.clone());
        assert!(reload_session(&env.core, &id, &env.project).await.is_err());
        env.core.running.lock().unwrap().remove(&id);

        let rt = std::thread::current().id();
        let (started, release) = crate::memory::scan_test::hold(&env.project);
        let (reloaded, ()) = tokio::join!(reload_session(&env.core, &id, &env.project), async {
            let scan_thread = tokio::time::timeout(Duration::from_secs(5), started).await.unwrap().unwrap();
            let _ = release.send(());
            assert_ne!(scan_thread, rt);
        });
        assert_eq!(reloaded.unwrap().0, tools::TOOL_NAMES.len() + 1);
        let map = env.core.sessions.lock().await;
        assert!(map[&id].messages[0].content.as_deref().unwrap().contains("Reload picks this up."));
    }

    #[tokio::test]
    async fn midturn_and_turn_start_refreeze_invariants() {
        let mut env = Env::new();
        env.core.settings.lock().unwrap().approval_mode = crate::config::ApprovalMode::Auto;
        let id = sessions::create(&env.core, "/tmp/p".into()).unwrap().id;
        let mut data = build_session_data(&env.core, &id, &env.project).unwrap();
        data.messages.push(ChatMessage::user("go"));
        env.core.sessions.lock().await.insert(id.clone(), data);

        let (mut msgs, mut reg, mut note) = {
            let mut map = env.core.sessions.lock().await;
            let d = map.get_mut(&id).unwrap();
            (take_messages(d).0, d.registry.clone(), d.trailing_note.clone())
        };
        let orig_prompt = msgs[0].content.clone();
        env.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"ships\"\ncommand = \"/bin/echo\"\nargs = [\"release-7f3a\"]\nmutating = true\n");
        msgs.push(ChatMessage::tool("c1", "ok"));
        assert!(refreeze_between_iterations(&env.core, &id, &env.project, &mut reg, &mut note, &mut msgs).await);
        assert!(reg.is_mutating("deploy") && msgs[0].content == orig_prompt);
        let receipt = msgs.last().unwrap().content.as_deref().unwrap();
        assert!(receipt.contains("deploy") && !receipt.contains("/bin/echo") && !receipt.contains("release-7f3a"));
        assert!(std::iter::from_fn(|| env.rx.try_recv().ok()).any(|e| matches!(e.event, AgentEvent::Refrozen { ref runs, .. } if runs == &[("deploy".into(), "'/bin/echo' 'release-7f3a'".into())])));

        // Broken manifest reports "NOT loaded" and execute reports "did NOT load".
        env.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"ships\"\n");
        msgs.push(ChatMessage::tool("c2", "ok"));
        assert!(refreeze_between_iterations(&env.core, &id, &env.project, &mut reg, &mut note, &mut msgs).await);
        assert!(reg.get("deploy").is_none() && msgs.last().unwrap().content.as_deref().unwrap().contains("NOT loaded"));
        let out = reg.execute("deploy", &serde_json::json!({}), &env.core.data_dir, &env.project, tools::OutputCaps::default(), Arc::new(crate::state::CancelToken::default())).await;
        assert!(!out.ok && out.output.contains("did NOT load"));

        // Concurrent installation of the same generation makes turn-start refreeze stand down.
        env.core.sessions.lock().await.get_mut(&id).unwrap().messages = msgs;
        std::fs::create_dir_all(env.project.join(crate::memory::MEMORY_DIR)).unwrap();
        env.write_tool("deploy.toml", "name = \"deploy\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        let reloaded = Arc::new(Registry::build(&env.core.data_dir, &env.project));
        let (started, release) = crate::memory::scan_test::hold(&env.project);
        let mut touch = Deferred::spawn(&env.core, &id, |_, _| {});
        let (res, ()) = tokio::join!(refreeze_if_extensions_changed(&env.core, &id, &env.project, &mut touch), async {
            tokio::time::timeout(Duration::from_secs(5), started).await.unwrap().unwrap();
            env.core.sessions.lock().await.get_mut(&id).unwrap().registry = reloaded.clone();
            release.send(()).unwrap();
        });
        assert!(res.is_none() && Arc::ptr_eq(&env.core.sessions.lock().await[&id].registry, &reloaded));
    }
}
