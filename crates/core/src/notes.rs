//! Harness notes emitted into the transcript and on the wire for state the model did not produce.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ring::digest::{digest, SHA256};

use crate::agent::unapproved_capability;
use crate::config::ApprovalMode;
use crate::hooks::Hooks;
use crate::permissions::TurnPermissions;
use crate::registry::Registry;
use crate::state::Core;
use crate::types::{estimate_tokens, AgentEvent, ChatMessage};

pub(crate) const POLICY_NOTE_PREFIX: &str = "[policy notice: ";
const PERMISSION_NOTE_PREFIX: &str = "\n[permission notice: ";
pub(crate) const PERMISSION_NOTE_PREFIX_CLEAN: &str = "[permission notice: ";
pub(crate) const NOTICE_JOINER: &str = " | ";
pub(crate) const EDIT_FAIL_SKIP_BASH: &str =
    "Skipped: an earlier file edit in this turn failed; fix the edit before running verification.";
pub(crate) const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";
pub(crate) const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
pub(crate) const BUDGET_NOTE_MARK: &str = "[harness: request budget:";
const BUDGET_MARKS: [usize; 4] = [50, 75, 90, 100];
pub(crate) const SPLIT_ADVICE: &str = "Send large content in parts: for a file, write_file the first part, then append the rest with edit_file (old_string is the last few lines you wrote, enough to be unique; new_string is those lines followed by the next part).";

pub(crate) fn report_hook_failures(
    core: &Arc<Core>,
    sid: &str,
    fs: Vec<crate::hooks::HookFailure>,
) {
    for f in fs {
        core.send_agent(
            sid,
            AgentEvent::HookFailed {
                hook: f.hook,
                event: f.event.to_string(),
                detail: f.detail,
            },
        );
    }
}

pub(crate) fn hook_clause(f: &crate::hooks::HookFailure, what: &str) -> String {
    format!(
        "'{}' on {}{what}: {}",
        crate::text::one_line(&f.hook),
        f.event,
        crate::text::one_line(&f.detail)
    )
}

pub(crate) fn insert_startup_note(
    core: &Arc<Core>,
    sid: &str,
    m: &mut Vec<ChatMessage>,
    text: String,
) {
    insert_note(core, sid, m, m.len().saturating_sub(1), text);
}

pub(crate) fn insert_note(
    core: &Arc<Core>,
    sid: &str,
    m: &mut Vec<ChatMessage>,
    at: usize,
    text: String,
) {
    let text = crate::text::one_line(&text);
    m.insert(at, ChatMessage::note(text.clone()));
    core.send_agent(
        sid,
        AgentEvent::HarnessNote {
            call_id: String::new(),
            text,
        },
    );
}

pub(crate) fn append_and_emit_note(
    core: &Arc<Core>,
    sid: &str,
    msgs: &mut [ChatMessage],
    note: &str,
) {
    let text = crate::prompt::defuse_note_header(&crate::text::one_line(note)).into_owned();
    let mut call_id = String::new();
    if let Some(last) = msgs.iter_mut().rev().find(|m| m.role == "tool") {
        call_id = last.tool_call_id.clone().unwrap_or_default();
        let c = last.content.get_or_insert_default();
        if !c.is_empty() {
            c.push('\n');
        }
        c.push_str(&text);
    }
    core.send_agent(sid, AgentEvent::HarnessNote { call_id, text });
}

pub(crate) fn store_note(msgs: &mut Vec<ChatMessage>, note: Option<&str>) {
    let (hdr, note) = (
        crate::prompt::NOTE_HEADER,
        note.unwrap_or(crate::prompt::NOTE_HEADER),
    );
    let ok = |m: &ChatMessage| m.role == "user" || m.role == "tool";
    let stored = msgs
        .iter()
        .rev()
        .filter(|m| ok(m))
        .find_map(|m| m.content.as_deref().filter(|t| t.contains(hdr)));
    if stored.map_or(note == hdr, |t| t.ends_with(note)) {
        return;
    }
    match msgs.last_mut().filter(|m| ok(m)) {
        Some(last) => last
            .content
            .get_or_insert_default()
            .push_str(&format!("{}{note}", crate::prompt::NOTE_SEPARATOR)),
        None => msgs.push(ChatMessage::note(note)),
    }
}

pub(crate) fn settings_drift_note(core: &Arc<Core>) -> Option<String> {
    Some(match core.settings_disk_changed()? {
        Ok(()) => {
            let s = core.settings.lock().unwrap_or_else(|e| e.into_inner());
            let ep = s.provider.as_deref().filter(|p| !p.trim().is_empty()).unwrap_or(&s.base_url);
            format!("[settings.json changed on disk. Settings are read at launch: this session still runs {} via {ep}, and the new values apply from the next openmax launch. Switching this session's model is /model, which the user runs; the TUI rewrites settings.json on /model and settings changes, overwriting manual edits.]", s.model)
        }
        Err(e) => format!("[settings.json is now INVALID: {e}. The next launch of openmax will refuse to start (exit 2) until the file parses; fix it now.]"),
    })
}

pub(crate) fn canonical_notice(s: &str) -> String {
    crate::text::one_line(s).replace(NOTICE_JOINER, " / ")
}

pub(crate) fn policy_notice_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub(crate) fn rehydrate_policy_notices(msgs: &[ChatMessage]) -> HashSet<u64> {
    let mut seen = HashSet::new();
    for m in msgs {
        let Some(c) = m.content.as_deref() else {
            continue;
        };
        let bodies: Vec<&str> = match m.role.as_str() {
            "user" => c
                .strip_prefix(POLICY_NOTE_PREFIX)
                .and_then(|s| s.strip_suffix(']'))
                .into_iter()
                .collect(),
            "tool" => c
                .split(PERMISSION_NOTE_PREFIX)
                .skip(1)
                .filter_map(|t| t.split(']').next())
                .collect(),
            _ => continue,
        };
        seen.extend(
            bodies
                .into_iter()
                .flat_map(|b| b.split(NOTICE_JOINER))
                .map(policy_notice_hash),
        );
    }
    seen
}

pub(crate) async fn novel_policy_notices(
    core: &Arc<Core>,
    sid: &str,
    ns: Vec<String>,
) -> Vec<String> {
    if ns.is_empty() {
        return Vec::new();
    }
    let mut map = core.sessions.lock().await;
    let Some(d) = map.get_mut(sid) else {
        return Vec::new();
    };
    ns.into_iter()
        .map(|n| canonical_notice(&n))
        .filter(|n| d.reported_policy_notices.insert(policy_notice_hash(n)))
        .collect()
}

pub(crate) fn outside_approval_note(fresh: &[String]) -> String {
    format!("[approval activity this session did not perform: {}. Either a human acted at another terminal, or an agent process stepped around the session marker; surface this to the user and confirm it was theirs before relying on it. A capability whose exact bytes were approved now runs without a card; a retired one asks again. Verify what is live with bash: openmax --check.]", fresh.join("; "))
}

pub(crate) async fn narrate_outside_approvals(
    core: &Arc<Core>,
    sid: &str,
    root: &Path,
    msgs: &mut Vec<ChatMessage>,
) {
    if core.approval_mode(root) == ApprovalMode::Auto {
        return;
    }
    let Ok(events) = crate::ledger::approval_events(&core.data_dir, root) else {
        return;
    };
    let mut fresh = Vec::new();
    {
        let mut map = core.sessions.lock().await;
        let Some(d) = map.get_mut(sid) else { return };
        let Some(seen) = d.seen_ledger_events.as_mut() else {
            d.seen_ledger_events = Some(events.iter().map(|e| e.id).collect());
            return;
        };
        for e in events
            .iter()
            .filter(|e| seen.insert(e.id) && e.session_id.as_deref() != Some(sid))
        {
            let verb = if e.granted {
                "approved"
            } else {
                "approval retired for"
            };
            fresh.push(format!(
                "{verb} {}",
                e.path.strip_prefix(root).unwrap_or(&e.path).display()
            ));
        }
    }
    if !fresh.is_empty() {
        insert_startup_note(core, sid, msgs, outside_approval_note(&fresh));
    }
}

pub(crate) async fn report_schemas_over_budget(
    core: &Arc<Core>,
    sid: &str,
    msgs: &mut Vec<ChatMessage>,
    schema_tokens: usize,
    budget_tokens: usize,
) {
    let first = core
        .sessions
        .lock()
        .await
        .get_mut(sid)
        .is_none_or(|d| !std::mem::replace(&mut d.schemas_over_budget_reported, true));
    if !first {
        return;
    }
    core.send_agent(
        sid,
        AgentEvent::SchemasOverBudget {
            schema_tokens,
            budget_tokens,
        },
    );
    let text = format!("[tool schemas cost ~{schema_tokens} tokens of the ~{budget_tokens} this context window can spend on a request. They are resent whole every request, so history compacts early and a long turn may not fit at all. Price each tool with bash: openmax --spec usage, retire one you are not using (delete its .toml; the tools array drops it at /reload or in a new session), or raise context_tokens for this model.]");
    msgs.push(ChatMessage::note(crate::text::one_line(&text)));
}

pub(crate) fn execution_policy_note(mode: ApprovalMode) -> String {
    let d = match mode {
        ApprovalMode::Auto => {
            "run authorized work & extensions; deny/validation apply; r/w /tmp/openmax-scratch"
        }
        ApprovalMode::Ask => {
            "mutating calls need approval unless allowed; r/w /tmp/openmax-scratch"
        }
        ApprovalMode::Readonly => "mutating calls and calls needing approval are disabled",
    };
    format!("[execution policy: {}; {d}.]", mode.as_str())
}

pub(crate) fn rehydrate_approval_mode(msgs: &[ChatMessage]) -> Option<ApprovalMode> {
    let ns = [
        ApprovalMode::Auto,
        ApprovalMode::Ask,
        ApprovalMode::Readonly,
    ]
    .map(|m| (m, execution_policy_note(m)));
    msgs.iter()
        .rev()
        .filter(|m| m.role == "user" || m.role == "tool")
        .filter_map(|m| m.content.as_deref())
        .flat_map(|c| c.lines().rev())
        .find_map(|l| ns.iter().find(|(_, t)| l == t).map(|(m, _)| *m))
}

pub(crate) async fn narrate_approval_policy(
    core: &Arc<Core>,
    sid: &str,
    cur: ApprovalMode,
    msgs: &mut Vec<ChatMessage>,
) {
    let Some(last) = msgs
        .last()
        .map(|m| m.role.as_str())
        .filter(|&r| r == "tool" || r == "user")
    else {
        return;
    };
    let (len, mut saved) = (msgs.len(), false);
    let changed = core.sessions.lock().await.get_mut(sid).is_some_and(|s| {
        if s.reported_approval_mode == Some(cur) {
            return false;
        }
        (s.reported_approval_mode, saved) = (Some(cur), s.persisted_count == len);
        true
    });
    if !changed {
        return;
    }
    let text = execution_policy_note(cur);
    if last == "tool" {
        append_and_emit_note(core, sid, msgs, &text);
    } else {
        insert_note(core, sid, msgs, if saved { len } else { len - 1 }, text);
    }
}

/// Retained no-op stub for `batch.rs` parallel read-batch execution context.
#[derive(Default)]
pub(crate) struct FailureStreak;
impl FailureStreak {
    pub(crate) fn record(&mut self, _: &str, _: &serde_json::Value, _: bool, _: &str) {}
}

// === Bet 3: OS-Grounded Zero-Token In-Loop Execution Contract ===

type Stamp = Option<[u8; 32]>;
type Daemon = (u32, u64, String);

fn file_stamp(p: &Path, force_hash: bool) -> Stamp {
    let m = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
    let len = m.len();
    let mut out = [0u8; 32];
    if (force_hash && len <= (8 << 20)) || len <= (128 << 10) {
        if let Ok(bytes) = std::fs::read(p) {
            out.copy_from_slice(digest(&SHA256, &bytes).as_ref());
            return Some(out);
        }
    }
    let mt = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64);
    out[..8].copy_from_slice(&mt.to_le_bytes());
    out[8..16].copy_from_slice(&len.to_le_bytes());
    Some(out)
}

fn normalize_rel(root: &Path, path: &str) -> Option<String> {
    use std::path::Component;
    let p = Path::new(path);
    let rel = if p.is_absolute() {
        p.strip_prefix(root).ok()?
    } else {
        p
    };
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(s) => parts.push(s.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn is_meta(rel: &str) -> bool {
    rel.split('/').any(|c| {
        matches!(
            c,
            ".openmax"
                | ".agents"
                | ".git"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".venv"
                | "venv"
                | "target"
                | "node_modules"
                | "build"
                | "dist"
                | ".coverage"
        )
    }) || rel.ends_with(".pyc")
        || rel.ends_with(".pyo")
}
fn is_scratch(p: &str) -> bool {
    p.starts_with("/tmp/openmax-scratch/") || p == "/tmp/openmax-scratch"
}

fn snapshot_ws(
    root: &Path,
    is_git: bool,
    tracked: &HashMap<PathBuf, Stamp>,
) -> BTreeMap<PathBuf, Stamp> {
    let mut snap: BTreeMap<_, _> = tracked
        .keys()
        .map(|p| (p.clone(), file_stamp(p, true)))
        .collect();
    let mut add = |p: PathBuf, n: &mut usize| -> bool {
        snap.entry(p.clone())
            .or_insert_with(|| file_stamp(&p, false));
        *n += 1;
        *n >= 64
    };
    let mut n = 0;
    if is_git {
        let out = crate::compaction::git_cmd(
            root,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
        for line in out.lines() {
            let Some(raw) = line.get(3..).map(str::trim) else {
                continue;
            };
            let s = raw
                .rsplit_once(" -> ")
                .map_or(raw, |(_, d)| d)
                .trim_matches('"');
            if !s.is_empty() && !is_meta(s) && add(root.join(s), &mut n) {
                break;
            }
        }
    } else {
        let mut stack = vec![(root.to_path_buf(), 0u8)];
        while let Some((dir, depth)) = stack.pop() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = e.file_name();
                let name_s = name.to_string_lossy();
                if is_meta(&name_s) {
                    continue;
                }
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_file() && add(e.path(), &mut n) {
                    stack.clear();
                    break;
                } else if ft.is_dir() && depth < 2 {
                    stack.push((e.path(), depth + 1));
                }
            }
        }
    }
    snap
}

#[cfg(target_os = "linux")]
mod proc_watch {
    use super::{Daemon, HashSet, Path};
    pub(super) fn alive_start(pid: u32) -> Option<u64> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut f = s.rsplit_once(')')?.1.split_whitespace();
        (!matches!(f.next()?, "Z" | "X" | "x"))
            .then(|| f.nth(18)?.parse().ok())
            .flatten()
    }
    pub(super) fn pids() -> HashSet<u32> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }
    pub(super) fn new_daemons(before: &HashSet<u32>, root: &Path) -> Vec<Daemon> {
        let tag = format!("OPENMAX_CALL_ID={}-", std::process::id());
        pids()
            .into_iter()
            .filter(|p| !before.contains(p))
            .filter_map(|pid| {
                let st = alive_start(pid)?;
                let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
                let env = cwd
                    .starts_with(root)
                    .then(|| std::fs::read(format!("/proc/{pid}/environ")).ok())
                    .flatten()?;
                env.split(|&b| b == 0)
                    .any(|e| e.starts_with(tag.as_bytes()))
                    .then(|| {
                        let n = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                            .map_or_else(|_| "process".into(), |s| s.trim().into());
                        (pid, st, n)
                    })
            })
            .collect()
    }
}

#[cfg(not(target_os = "linux"))]
mod proc_watch {
    use super::{Daemon, HashSet, Path};
    pub(super) fn alive_start(_: u32) -> Option<u64> {
        None
    }
    pub(super) fn pids() -> HashSet<u32> {
        HashSet::new()
    }
    pub(super) fn new_daemons(_: &HashSet<u32>, _: &Path) -> Vec<Daemon> {
        Vec::new()
    }
}

fn detached_from_output(output: &str) -> Vec<Daemon> {
    let Some((_, rest)) = output.rsplit_once("outside the group are still running: ") else {
        return Vec::new();
    };
    rest.split(']')
        .next()
        .unwrap_or(rest)
        .split(',')
        .filter_map(|item| {
            let (name, ps) = item.trim().rsplit_once(" (")?;
            let pid: u32 = ps.strip_suffix(')')?.parse().ok()?;
            Some((pid, proc_watch::alive_start(pid)?, name.trim().into()))
        })
        .collect()
}

pub(crate) struct BashSnapshot {
    files: BTreeMap<PathBuf, Stamp>,
    before_pids: Option<HashSet<u32>>,
}

#[derive(Default)]
struct ClosingState {
    mutated: HashMap<PathBuf, Stamp>,
    verified: HashMap<PathBuf, Stamp>,
    daemons: Vec<Daemon>,
    executed_rounds: usize,
    round_executed: bool,
    edit_cycle: u32,
    asked_cycle: Option<u32>,
    asked_failure: bool,
    asked_daemon: bool,
    emitted_count: u8,
    edited_after_bash: bool,
    last_bash_failed: bool,
    had_passing_bash: bool,
}

/// OS-grounded closing-check contract: SHA-256 disk mutations, bash exit status, and Linux `/proc` daemon liveness.
pub(crate) struct ClosingCheck<'a> {
    pub(crate) failures: FailureStreak,
    project_root: &'a Path,
    root_canon: PathBuf,
    is_git: bool,
    st: ClosingState,
}

impl<'a> ClosingCheck<'a> {
    pub(crate) fn new(project_root: &'a Path) -> Self {
        let root_canon =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let is_git = root_canon.ancestors().any(|d| d.join(".git").exists());
        Self {
            failures: FailureStreak,
            project_root,
            root_canon,
            is_git,
            st: ClosingState::default(),
        }
    }

    pub(crate) fn before_bash(&self, name: &str, args: &serde_json::Value) -> Option<BashSnapshot> {
        if name != "bash" {
            return None;
        }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        let b = cmd.as_bytes();
        let amp = b.iter().enumerate().any(|(i, &c)| {
            c == b'&'
                && !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<'))
                && !matches!(b.get(i + 1), Some(b'&' | b'>'))
        });
        let may_daemon = amp
            || ["setsid", "nohup", "daemon"]
                .iter()
                .any(|k| cmd.contains(k));
        Some(BashSnapshot {
            files: snapshot_ws(&self.root_canon, self.is_git, &self.st.mutated),
            before_pids: may_daemon.then(proc_watch::pids),
        })
    }

    fn mark_verified(&mut self) {
        self.st.verified.clear();
        for (p, s) in &mut self.st.mutated {
            *s = file_stamp(p, true);
            self.st.verified.insert(p.clone(), *s);
        }
        let s = &mut self.st;
        (
            s.had_passing_bash,
            s.last_bash_failed,
            s.asked_failure,
            s.edited_after_bash,
        ) = (true, false, false, false);
    }

    fn add_daemons(&mut self, found: Vec<Daemon>) {
        for d in found {
            if !self.st.daemons.iter().any(|x| x.0 == d.0 && x.1 == d.1) {
                self.st.daemons.push(d);
                self.st.asked_daemon = false;
            }
        }
    }

    pub(crate) fn record(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        ran: bool,
        ok: bool,
        output: &str,
        pre: Option<BashSnapshot>,
    ) -> bool {
        if !ran {
            return false;
        }
        self.st.round_executed = true;
        if matches!(name, "edit_file" | "write_file") && ok {
            let targets = crate::tools::edit_target_paths(args);
            let mut mutated = false;
            for raw in targets.iter().filter(|p| !is_scratch(p)) {
                let rel = normalize_rel(self.project_root, raw)
                    .or_else(|| normalize_rel(&self.root_canon, raw));
                if let Some(r) = rel.filter(|r| !is_meta(r)) {
                    let j = self.root_canon.join(r);
                    let p = std::fs::canonicalize(&j).unwrap_or(j);
                    self.st.mutated.insert(p.clone(), file_stamp(&p, true));
                    mutated = true;
                }
            }
            if mutated {
                (self.st.edit_cycle, self.st.edited_after_bash) =
                    (self.st.edit_cycle.saturating_add(1), true);
            }
            if crate::tools::verify_command(args).is_some() {
                if output.contains("\n[verify exit 0]\n") || output.ends_with("\n[verify exit 0]") {
                    self.mark_verified();
                } else if output
                    .split_once("\n[verify ")
                    .is_some_and(|(_, r)| !r.starts_with("skipped:"))
                {
                    (
                        self.st.last_bash_failed,
                        self.st.asked_failure,
                        self.st.edited_after_bash,
                    ) = (true, false, false);
                }
            }
            return mutated || targets.iter().any(|p| !is_scratch(p));
        }
        if name != "bash" {
            return false;
        }
        self.add_daemons(detached_from_output(output));
        if let Some(before) = pre.as_ref().and_then(|s| s.before_pids.as_ref()) {
            self.add_daemons(proc_watch::new_daemons(before, &self.root_canon));
        }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        let mut changed = false;
        if let Some(snap) = pre {
            let after = snapshot_ws(&self.root_canon, self.is_git, &self.st.mutated);
            for (p, st) in &after {
                if snap.files.get(p) != Some(st) {
                    self.st.mutated.insert(p.clone(), file_stamp(p, true));
                    changed = true;
                }
            }
            for p in snap
                .files
                .keys()
                .filter(|p| !after.contains_key(*p) && !p.exists())
            {
                self.st.mutated.insert(p.clone(), None);
                changed = true;
            }
        }
        if changed {
            (self.st.edit_cycle, self.st.edited_after_bash) =
                (self.st.edit_cycle.saturating_add(1), true);
        }
        let trailing_v = cmd.rsplit_once("&&").is_some_and(|(_, t)| {
            let t = t.trim();
            !t.is_empty()
                && !t.contains('>')
                && !t.contains("<<")
                && !crate::compaction::is_trivial_inspect_bash(t)
        });
        let e1 = matches!(
            output.trim(),
            "Error: exit code 1\n(no output)"
                | "Error: exit code 1"
                | "exit code 1\n(no output)"
                | "exit code 1"
        );
        if !ok {
            if !(self.st.had_passing_bash && !changed && e1) {
                (self.st.last_bash_failed, self.st.asked_failure) = (true, false);
                if !changed {
                    self.st.edited_after_bash = false;
                }
            }
        } else if (changed && trailing_v)
            || (!changed && !crate::compaction::is_trivial_inspect_bash(&cmd))
        {
            self.mark_verified();
        }
        changed
    }

    pub(crate) fn end_round(&mut self, batch_executed: bool) -> bool {
        let ran = batch_executed || std::mem::take(&mut self.st.round_executed);
        if ran {
            self.st.executed_rounds += 1;
        }
        ran
    }

    pub(crate) fn note_if_due(
        &mut self,
        iter: usize,
        max: usize,
        readonly: bool,
    ) -> Option<String> {
        let env = std::env::var("OPENMAX_CHECK").ok();
        self.note_if_due_with_env(iter, max, readonly, env.as_deref())
    }

    fn note_if_due_with_env(
        &mut self,
        iter: usize,
        max: usize,
        ro: bool,
        env: Option<&str>,
    ) -> Option<String> {
        let chk = env.is_some_and(|v| !v.is_empty() && !v.ends_with("-author"));
        if ro || chk || self.st.executed_rounds < 3 || iter + 1 >= max || self.st.emitted_count >= 2 {
            return None;
        }
        let s = &mut self.st;
        let dirty = s.mutated.iter().any(|(p, rec)| {
            let cur = file_stamp(p, true);
            s.verified
                .get(p)
                .copied()
                .map_or(cur.is_some() || rec.is_none(), |v| cur != v)
        });
        let unverified = dirty && s.asked_cycle != Some(s.edit_cycle);
        let note = if unverified && s.edited_after_bash {
            Some(UNVERIFIED_EDIT_NOTE.into())
        } else if s.last_bash_failed && !s.asked_failure {
            Some(FAILING_BASH_NOTE.into())
        } else if unverified {
            Some(UNVERIFIED_EDIT_NOTE.into())
        } else if !s.asked_daemon {
            let dead: Vec<String> = s
                .daemons
                .iter()
                .filter(|d| proc_watch::alive_start(d.0) != Some(d.1))
                .map(|d| format!("{} (pid {})", d.2, d.0))
                .collect();
            (!dead.is_empty()).then(|| format!("[harness: background process(es) started in this session are no longer running: {}. Check whether the service crashed or should be restarted before finishing.]", dead.join(", ")))
        } else {
            None
        };
        if note.is_some() {
            (s.asked_cycle, s.asked_failure, s.asked_daemon) = (Some(s.edit_cycle), true, true);
            s.emitted_count = s.emitted_count.saturating_add(1);
        }
        note
    }
}

pub(crate) async fn save_note(core: &Arc<Core>, id: &str, m: &mut Vec<ChatMessage>, note: String) {
    insert_note(core, id, m, m.len(), note);
    crate::transcript::save_messages(core, id, m, false).await;
}

pub(crate) async fn maybe_closing_check(
    c: &mut ClosingCheck<'_>,
    core: &Arc<Core>,
    sid: &str,
    m: &mut Vec<ChatMessage>,
    iter: usize,
    max: usize,
    ro: bool,
) -> bool {
    let Some(note) = c.note_if_due(iter, max, ro) else {
        return false;
    };
    save_note(core, sid, m, note).await;
    true
}

#[inline(never)]
pub(crate) fn request_budget_start_note(budget: usize, used: usize, noted: &mut usize) -> String {
    let pace = if used == 0 {
        ".".into()
    } else {
        let extra = budget_used(budget, used, noted).map_or(String::new(), |m| format!(" {m}"));
        format!(", set from your own pace: {used} to your first file change and command.{extra}")
    };
    format!("{BUDGET_NOTE_MARK} this task has a soft budget of {budget} model requests{pace} It is guidance, not a limit: plan to finish and verify the task within it.]")
}

#[inline(never)]
pub(crate) fn round_budget_note(
    budget: &mut Option<usize>,
    paced: Option<f64>,
    used: usize,
    noted: &mut usize,
) -> Option<String> {
    if let Some(set) = paced
        .filter(|_| budget.is_none())
        .map(|c| ((c * used as f64).ceil() as usize).max(used + 1))
    {
        *budget = Some(set);
        return Some(request_budget_start_note(set, used, noted));
    }
    request_budget_note((*budget)?, used, noted)
}

pub(crate) fn request_budget_note(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    Some(format!(
        "{BUDGET_NOTE_MARK} {} Prioritize finishing and verifying the task.]",
        budget_used(budget, used, noted)?
    ))
}

fn budget_used(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    let mark = BUDGET_MARKS
        .into_iter()
        .rev()
        .find(|&m| used.saturating_mul(100) >= m.saturating_mul(budget))
        .filter(|&m| m > *noted)?;
    *noted = mark;
    Some(format!(
        "{used} of {budget} requests used ({}%), {} left.",
        used.saturating_mul(100) / budget.max(1),
        budget.saturating_sub(used)
    ))
}

pub(crate) async fn say_owed_budget_mark(
    core: &Arc<Core>,
    sid: &str,
    m: &mut Vec<ChatMessage>,
    budget: Option<usize>,
    used: usize,
    noted: &mut usize,
    paced: bool,
) {
    let Some(text) = budget
        .filter(|_| used > 0)
        .and_then(|b| request_budget_note(b, used, noted))
    else {
        return;
    };
    let rw = !paced && m.last().is_some_and(|msg| msg.role == "tool");
    if rw {
        append_and_emit_note(core, sid, m, &text);
    } else {
        insert_note(core, sid, m, m.len(), text);
    }
    crate::transcript::save_messages(core, sid, m, rw).await;
}

pub(crate) async fn narrate_permissions_reload(
    core: &Arc<Core>,
    sid: &str,
    root: &Path,
    perms: &TurnPermissions,
    fail_closed: Option<String>,
    inert: Vec<String>,
    msgs: &mut [ChatMessage],
) {
    if let Some(reason) = fail_closed {
        if !novel_policy_notices(
            core,
            sid,
            vec![format!("permissions fail-closed: {reason}")],
        )
        .await
        .is_empty()
        {
            let abs = root
                .join(".openmax/permissions.toml")
                .to_string_lossy()
                .into_owned();
            let paths = [
                abs.as_str(),
                ".openmax/permissions.toml",
                "./.openmax/permissions.toml",
            ];
            let ok: Vec<&str> = ["write_file", "edit_file"]
                .into_iter()
                .filter(|t| {
                    !paths.iter().any(|p| {
                        matches!(
                            perms.evaluate(t, &serde_json::json!({"path": p})),
                            crate::permissions::PermissionDecision::Deny { .. }
                        )
                    })
                })
                .collect();
            let clause = if ok.is_empty() {
                "a rule earlier this turn denies write_file and edit_file on this file too, so even the repair waits for the START OF THE NEXT TURN; read_file is not allowed".into()
            } else {
                format!("{} on exactly this file is still allowed and takes effect at the START OF THE NEXT TURN, not this one; read_file is NOT, so rewrite it from what you intended", ok.join("/"))
            };
            append_and_emit_note(core, sid, msgs, &format!("[permissions.toml is now malformed ({reason}). Every tool call is DENIED for the rest of THIS turn - policy snapshots only narrow within a turn, never widen - and your repair ({clause}). openmax --check cannot run until then (bash is denied too).]"));
        }
    }
    let novel = novel_policy_notices(core, sid, inert).await;
    if !novel.is_empty() {
        append_and_emit_note(
            core,
            sid,
            msgs,
            &format!(
                "{PERMISSION_NOTE_PREFIX_CLEAN}{}]",
                novel.join(NOTICE_JOINER)
            ),
        );
    }
}

pub(crate) struct ChangeWatch {
    providers: Option<u64>,
    hooks: u64,
    approvals: HashMap<String, Option<String>>,
}

impl ChangeWatch {
    pub(crate) fn new(core: &Core, reg: &Registry, root: &Path, canon: &Path) -> Self {
        Self {
            providers: crate::providers::providers_status(&core.data_dir).content_hash,
            hooks: crate::hooks::hooks_fingerprint(&core.data_dir, root),
            approvals: approval_state(core, reg, root, canon),
        }
    }
    pub(crate) fn resync_approvals(
        &mut self,
        core: &Core,
        reg: &Registry,
        root: &Path,
        canon: &Path,
    ) {
        self.approvals = approval_state(core, reg, root, canon);
    }
    pub(crate) fn after_mutation(
        &mut self,
        core: &Arc<Core>,
        sid: &str,
        root: &Path,
        canon: &Path,
        reg: &Registry,
        msgs: &mut [ChatMessage],
    ) {
        let st = crate::providers::providers_status(&core.data_dir);
        if st.content_hash != self.providers {
            self.providers = st.content_hash;
            let note = match &st.parse_error {
                Some(e) => format!("[providers.json changed but is invalid JSON: {e}. The provider catalog is EMPTY until this parses; any turn using settings.provider will fail at its start.]"),
                None => format!("[providers.json changed: {} provider(s) ({}). Endpoint resolution happens at turn start, so a provider or model switch applies from the next turn; switching this session's model is /model, which the user runs.]", st.count, st.names.join(", ")),
            };
            append_and_emit_note(core, sid, msgs, &note);
        }
        let now = approval_state(core, reg, root, canon);
        let mut rev: Vec<String> = now
            .iter()
            .filter_map(|(n, s)| match (s, self.approvals.get(n)) {
                (Some(p), Some(None)) => Some(format!(
                    "{n} (openmax --approve {})",
                    crate::doctor::shell_quote(Path::new(p))
                )),
                _ => None,
            })
            .collect();
        self.approvals = now;
        if !rev.is_empty() {
            rev.sort();
            append_and_emit_note(core, sid, msgs, &format!("[approval revoked: the code these tools run changed since a human approved it, so the next call of each stops for a card: {}. Re-approve the exact bytes, or prove them first with openmax --check --run-examples.]", rev.join(", ")));
        }
        let h = crate::hooks::hooks_fingerprint(&core.data_dir, root);
        if h != self.hooks {
            self.hooks = h;
            let mode = core.approval_mode_canonical(canon);
            let d = Hooks::discover_for_mode(root, &core.data_dir, mode);
            let inert: Vec<String> = d.notices().iter().map(|f| hook_clause(f, "")).collect();
            let note = if mode == ApprovalMode::Auto {
                let mut n = match d.fail_closed_reason() {
                    Some(r) => format!("[hook files changed. Invalid or unavailable hooks block tools from the next turn until repaired: {r}"),
                    None => "[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt) under auto without content approval; a run started now from bash (openmax -p ...) runs them too.".into(),
                };
                let bad = d.cannot_start(root);
                if !bad.is_empty() {
                    n.push_str(&format!(
                        "{} These cannot start as written: {}",
                        if n.ends_with('.') { "" } else { "." },
                        bad.join(" | ")
                    ));
                }
                n + "]"
            } else if let Some(b) = d.fail_closed_reason() {
                format!("[hook files changed. A live gate is now failing closed: {b}. From the next turn every tool call is BLOCKED until the file is restored to its approved bytes or a human re-approves it (openmax --approve <path>, at a terminal outside any session).]")
            } else if inert.is_empty() {
                "[hook files changed. Hooks are discovered at turn start; approved hooks apply from the next turn.]".into()
            } else {
                format!("[hook files changed. Not running: {}. Hooks activate only after a human runs openmax --approve <path> at a terminal outside any session; until then the guarantee is NOT in force - say so if asked, do not claim it.]", inert.join(" | "))
            };
            append_and_emit_note(core, sid, msgs, &note);
        }
        if let Some(note) = settings_drift_note(core) {
            append_and_emit_note(core, sid, msgs, &note);
        }
    }
}

fn approval_state(
    core: &Core,
    reg: &Registry,
    root: &Path,
    canon: &Path,
) -> HashMap<String, Option<String>> {
    if core.approval_mode_canonical(canon) == ApprovalMode::Auto {
        return HashMap::new();
    }
    reg.tools
        .iter()
        .filter(|s| matches!(s.kind, crate::registry::ToolKind::External(_)))
        .map(|s| {
            (
                s.name.clone(),
                unapproved_capability(reg, &core.data_dir, root, &s.name).map(|u| u.path),
            )
        })
        .collect()
}

pub(crate) fn cut_off_call_error(max: usize, room: Option<usize>) -> String {
    let adv = room.map_or(SPLIT_ADVICE.into(), |r| {
        format!("Your next reply alone may be up to {r} tokens: send this call again now, whole.")
    });
    format!("Not run: your reply reached the output limit (max_tokens = {max}) while writing this call, so its arguments were cut off. {adv}")
}

pub(crate) fn malformed_args_snippet(raw: &str, err: Option<&serde_json::Error>) -> String {
    let off = err.map_or(0, |e| {
        let ls: usize = raw
            .split_inclusive('\n')
            .take(e.line().saturating_sub(1))
            .map(str::len)
            .sum();
        ls.saturating_add(e.column().saturating_sub(1))
            .min(raw.len())
    });
    if off < 80 || raw.len() <= 120 {
        let h = crate::compaction::take_note_bytes(raw, 120);
        return if h.len() < raw.len() {
            format!("{h}...")
        } else {
            h.to_owned()
        };
    }
    let mut start = off.saturating_sub(60).min(raw.len().saturating_sub(120));
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    let sl = crate::compaction::take_note_bytes(&raw[start..], 120);
    format!(
        "{}{sl}{}",
        if start > 0 { "..." } else { "" },
        if start + sl.len() < raw.len() {
            "..."
        } else {
            ""
        }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CutKind {
    Thought,
    Text,
    Lost,
    Unseen,
}

pub(crate) fn cut_kind(max: usize, r: &crate::client::CompletionResult) -> CutKind {
    let th = [r.reasoning_content.as_deref(), r.reasoning.as_deref()]
        .into_iter()
        .flatten()
        .max_by_key(|t| t.len())
        .unwrap_or_default();
    let no_un = || {
        r.reasoning_details
            .as_deref()
            .is_none_or(|raw| crate::client::details_repeat_plaintext(raw, th, false))
    };
    let (margin, txt) = (
        (max as u64 / 8).max(256),
        estimate_tokens(r.content.len()) as u64,
    );
    let arr = |rn: u64| {
        rn.max(estimate_tokens(th.len()) as u64)
            .saturating_add(2 * txt)
    };
    match r.usage.map(|u| (u.output_tokens, u.reasoning_tokens)) {
        Some((out, Some(rn))) if out.saturating_sub(arr(rn)) > margin => CutKind::Lost,
        Some((out, None))
            if (!th.is_empty() || !r.content.is_empty())
                && arr(0) * 4 < out
                && out.saturating_sub(arr(0)) > margin
                && no_un() =>
        {
            CutKind::Lost
        }
        None | Some((_, None))
            if r.content.is_empty() && th.is_empty() && r.reasoning_details.is_none() =>
        {
            CutKind::Unseen
        }
        _ if txt > margin => CutKind::Text,
        _ => CutKind::Thought,
    }
}

#[cold]
pub(crate) fn written_call_recovery(text: &str, schemas: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let text = text.trim();
    let mut names = schemas.as_array()?.iter().map(crate::registry::entry_name);
    if let Some(tagged) = text.strip_suffix("</tool_call>") {
        let (p, body) = tagged.split_once("<tool_call>")?;
        let bad_p = !p.is_empty()
            && (!p.ends_with('\n')
                || !p.starts_with(char::is_alphanumeric)
                || !body.starts_with(['\n', '\r'])
                || p.contains("```")
                || p.contains("~~~")
                || p.split_whitespace()
                    .last()
                    .is_some_and(|w| w.eq_ignore_ascii_case("example:")));
        if bad_p {
            return None;
        }
        static CALLEE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#"^\{\s*("(?:[^"\\]|\\.)*")\s*:\s*("(?:[^"\\]|\\.)*")"#).unwrap()
        });
        let body = body.trim();
        if let Some(caps) = CALLEE.captures(body) {
            let (_, [k, n]) = caps.extract();
            if serde_json::from_str::<String>(k).ok()? != "name" {
                return None;
            }
            let n: String = serde_json::from_str(n).ok()?;
            return Some(if names.clone().any(|o| o == n) {
                written_call_note(serde_json::from_str::<Value>(body).is_ok())
            } else {
                format!("[tool call written as text: nothing ran; that tool was not offered, and the available tools are {}. Use the API if the task requires a tool.]", names.collect::<Vec<_>>().join(", "))
            });
        }
        let head = body
            .split(|c: char| c.is_whitespace() || c == '<')
            .next()
            .unwrap_or_default();
        return (body.contains(['<', '\n']) && names.any(|o| o == head))
            .then(|| written_call_note(false));
    }
    let json = if let Some(f) = text.strip_prefix("```") {
        let (info, b) = f.split_once('\n')?;
        if !matches!(info.trim(), "" | "json") {
            return None;
        }
        b.strip_suffix("\n```")?.trim()
    } else if text.starts_with('{') {
        text
    } else {
        return None;
    };
    let v: Value = serde_json::from_str(json).ok()?;
    let m = v.as_object()?;
    let args = m.get("arguments").or_else(|| m.get("parameters"))?;
    let name = m.get("name")?.as_str()?;
    (m.len() == 2 && args.is_object() && names.any(|o| o == name)).then(|| written_call_note(true))
}

#[cold]
fn written_call_note(valid: bool) -> String {
    let issue = if valid {
        ""
    } else {
        " The arguments were not valid JSON."
    };
    format!("[tool call written as text: nothing ran.{issue} Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]")
}

pub(crate) fn reply_cut_note(max: usize, kind: CutKind, room: Option<usize>, kept: bool) -> String {
    let next =
        |ask: &str| room.map(|r| format!("The next reply alone may be up to {r} tokens: {ask}"));
    match kind {
        CutKind::Lost => format!(
            "[reply cut: it reached max_tokens ({max}) while writing something that did not arrive here, most likely one tool call larger than the limit; nothing of it ran{}]",
            next("send that call again now, whole.").map_or_else(|| format!(", and written again whole it will be cut the same way. {SPLIT_ADVICE}"), |n| format!(". {n}"))
        ),
        CutKind::Unseen => format!(
            "[reply cut: it reached max_tokens ({max}) and nothing of the reply arrived here: either thinking that is not shown, or a tool call larger than the limit, which did not run. {}]",
            next("if it was a call, send it again now, whole.").unwrap_or_else(|| format!("If it was a call, written again whole it will be cut the same way. {SPLIT_ADVICE}"))
        ),
        CutKind::Text => format!(
            "[reply cut: it reached max_tokens ({max}) while writing text. {}]",
            next("continue the text from exactly where it stopped, without repeating any of it.")
                .unwrap_or_else(|| "Continue the text from exactly where it stopped, without repeating any of it.".into())
        ),
        CutKind::Thought => {
            let (mid, end) = if kept { ("", "continue from where it stopped: think briefly, then act.") } else { (" and was not retained", "skip long deliberation and act now.") };
            let nxt = room.map_or(String::new(), |r| format!("the next reply may be up to {r} tokens: "));
            format!("[reply cut: it reached max_tokens ({max}) before any tool call{mid}; {nxt}{end}]")
        }
    }
}

pub(crate) fn thought_loop_note(max: usize, room: Option<usize>) -> String {
    let next = room.map_or_else(
        || "Stop deliberating and immediately emit a concrete tool call or final answer now.".into(),
        |r| format!("The next reply may be up to {r} tokens: stop deliberating and immediately emit a concrete tool call or final answer now."),
    );
    format!("[reply cut: it reached max_tokens ({max}) repeatedly while reasoning with no action, so the circular thought was not retained. {next}]")
}

pub(crate) fn continuation_note(
    capped: bool,
    asked: &mut bool,
    limit: usize,
    kind: CutKind,
    ask: Option<usize>,
    kept: bool,
    thought_loop: bool,
) -> String {
    if capped && thought_loop && kind == CutKind::Thought {
        thought_loop_note(limit, ask)
    } else if capped {
        reply_cut_note(limit, kind, ask, kept)
    } else {
        *asked = true;
        "[empty reply: it had no text and no tool call. Continue the task: call a tool, or give the final answer.]".into()
    }
}

pub(crate) fn drop_trailing_cut_thoughts(msgs: &mut Vec<ChatMessage>) -> bool {
    let is_cut = |m: &ChatMessage| {
        m.harness_note
            && m.role == "user"
            && m.content
                .as_deref()
                .is_some_and(|c| c.starts_with("[reply cut:"))
    };
    let is_th = |m: &ChatMessage| {
        m.role == "assistant"
            && m.content.as_deref().is_none_or(|c| c.trim().is_empty())
            && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
    };
    let (mut i, mut cut) = (msgs.len(), None);
    while i > 0 {
        let m = &msgs[i - 1];
        if is_th(m) {
            i -= 1;
            cut = Some(i);
        } else if is_cut(m) || (m.harness_note && m.role == "user") {
            i -= 1;
        } else {
            break;
        }
    }
    let Some(start) = cut else { return false };
    let tail = msgs.split_off(start);
    msgs.extend(tail.into_iter().filter(|m| !is_th(m) && !is_cut(m)));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{NOTE_HEADER, NOTE_SEPARATOR};
    use crate::types::ToolCall;

    #[test]
    fn recognizes_only_call_shaped_replies() {
        let registry = Registry::builtin_only();
        let call = r#"{"name":"bash","arguments":{"command":"echo hello"}}"#;
        let wrapped = format!("<tool_call>\n{call}\n</tool_call>");
        let broken = "<tool_call>\n{\"name\":\"bash\",\"arguments\":{\"command\":\"echo\nhello\"}}\n</tool_call>";
        let open_array = "<tool_call>\n{\"name\":\"read_file\",\"arguments\":{\"paths\":[\"a.txt\",2\n</tool_call>";
        for (reply, expected) in [
            (format!("  {call} \n"), Some(true)),
            (format!("```json\r\n{call}\r\n```"), Some(true)),
            (format!("```\n{call}\n```"), Some(true)),
            (r#"{"parameters":{},"name":"bash"}"#.into(), Some(true)),
            (format!("  {wrapped}\n"), Some(true)),
            (format!("First, inspect the file:\n{wrapped}"), Some(true)),
            (broken.into(), Some(false)),
            (open_array.into(), Some(false)),
            (
                format!("First, inspect the files:\n{open_array}"),
                Some(false),
            ),
            (
                format!("First, inspect the files:\n{open_array}\nA final sentence."),
                None,
            ),
            (format!("For EXAMPLE:\n{wrapped}"), None),
            (format!("First, inspect the file:\n{broken}"), Some(false)),
            (format!("Example: {wrapped}"), None),
            (format!("Example:\n<tool_call>{call}</tool_call>"), None),
            (format!("Example:\n```xml\n{wrapped}"), None),
            (format!("Example:\n~~~xml\n{wrapped}"), None),
            (format!("Example:\n```json\n{call}\n```"), None),
            (format!("Example:\n{call}"), None),
            (format!("{wrapped} done"), None),
            (format!("{call} done"), None),
            (format!("```JSON\n{call}\n```"), None),
            (format!("```json\n{call}\n````"), None),
            (format!("<tool_call>{call}"), None),
            (format!("<call>{call}</call>"), None),
            (format!("{call}\n{wrapped}"), None),
            (format!("[{call}]"), None),
            (
                r#"{"name":"other","arguments":{"name":"bash","arguments":{}}}"#.into(),
                None,
            ),
            (r#"{"name":"bash","options":{}}"#.into(), None),
            (r#"{"name":"bash","arguments":"{}"}"#.into(), None),
            (
                r#"{"name":"bash","arguments":{},"example":true}"#.into(),
                None,
            ),
            (r#"{"name":"bash","arguments":{},}"#.into(), None),
            (
                r#"<tool_call>{"arguments":{},"name":"bash",}</tool_call>"#.into(),
                None,
            ),
            ("   ".into(), None),
        ] {
            assert_eq!(
                written_call_recovery(&reply, registry.tool_schemas_json()),
                expected.map(written_call_note),
                "{reply:?}"
            );
        }
    }

    #[test]
    fn tagged_calls_do_not_require_well_formed_arguments() {
        let registry = Registry::builtin_only();
        let garbage =
            r#"{"name":"bash","arguments":{missing quotes <fragment> } " { </fragment>}}"#;
        let string_args = r#"{"name":"bash","arguments":"echo hello"}"#;
        let tag = |body: &str| format!("<tool_call>\n{body}\n</tool_call>");
        let valid = tag(r#"{"name":"bash","arguments":{}}"#);
        for (reply, expected) in [
            (tag(garbage), Some(false)),
            (format!("Example:\n{}", tag(garbage)), None),
            (format!("Here is a malformed example.\n{}", tag(garbage)), Some(false)),
            (format!("```json\n{garbage}\n```"), None),
            (garbage.into(), None),
            (tag(string_args), Some(true)),
            (tag(r#"{"name":"b\u0061sh","arguments":{}}"#), Some(true)),
            (tag(r#"{"na\u006de":"bash","arguments":{}}"#), Some(true)),
            (tag(r#"{"na\u006de":"bash" anything goes"#), Some(false)),
            (tag(r#"{"not_name":"bash","name":"bash","arguments":{}}"#), None),
            (tag(r#"{"name":"bash" anything goes"#), Some(false)),
            (format!("```json\n{string_args}\n```"), None),
            (format!("{valid}\n{valid}"), Some(false)),
            ("<tool_call>bash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>".into(), Some(false)),
            ("<tool_call>\nbash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>".into(), Some(false)),
            ("<tool_call>bash<arg_key>command</arg_key><arg_value>ls</arg_value></tool_call>".into(), Some(false)),
            ("First, inspect:\n<tool_call>\nbash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>".into(), Some(false)),
            ("Example:\n<tool_call>\nbash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>".into(), None),
            ("```xml\n<tool_call>\nbash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>".into(), None),
            ("<tool_call>bash</tool_call>".into(), None),
            ("<tool_call>\nbash\n</tool_call>".into(), None),
            ("<tool_call>\nunknown_tool\n<arg_key>x</arg_key><arg_value>1</arg_value>\n</tool_call>".into(), None),
        ] {
            assert_eq!(written_call_recovery(&reply, registry.tool_schemas_json()), expected.map(written_call_note), "{reply:?}");
        }
    }

    /// The note after a reply cut before any call follows what its usage
    /// accounts for, and is the note every cut got before whenever what
    /// arrived accounts for the output.
    #[test]
    fn a_cut_note_says_when_the_output_did_not_arrive() {
        use crate::client::{CompletionResult, Usage};
        let before = "[reply cut: it reached max_tokens (4096) before any tool call; continue from where it stopped: think briefly, then act.]";
        let usage = |output: u64, reasoning: Option<u64>| {
            Some(Usage {
                output_tokens: output,
                reasoning_tokens: reasoning,
                ..Default::default()
            })
        };
        let encrypted = || {
            Some(
                serde_json::value::RawValue::from_string(format!(
                    r#"[{{"type":"reasoning.encrypted","data":"{}"}}]"#,
                    "e".repeat(40_000)
                ))
                .unwrap(),
            )
        };
        let reply = |content: &str, thought: Option<&str>, usage| CompletionResult {
            content: content.into(),
            reasoning: thought.map(Into::into),
            finish_reason: "length".into(),
            usage,
            ..Default::default()
        };
        let long_thought = "t".repeat(16_000);
        let cases = [
            // A call dropped whole: the limit spent, one reasoning token, nothing arrived.
            (
                "a call that never arrived",
                reply("", None, usage(4_096, Some(1))),
                "lost",
            ),
            // Text, then a call that never arrived: 1,223 output beyond 2,873 reasoning, 117 bytes shown.
            (
                "text, then a lost call",
                reply(
                    &"x".repeat(117),
                    Some(&"t".repeat(12_192)),
                    usage(4_096, Some(2_873)),
                ),
                "lost",
            ),
            // Reasoning that streamed and was counted.
            (
                "streamed reasoning",
                reply("", Some(&long_thought), usage(4_096, Some(4_096))),
                "before",
            ),
            // Reasoning counted but not shown.
            (
                "hidden counted reasoning",
                reply("", None, usage(4_096, Some(4_090))),
                "before",
            ),
            // Reasoning that streamed while the count says less.
            (
                "reasoning longer than its count",
                reply("", Some(&long_thought), usage(4_096, Some(10))),
                "before",
            ),
            // Text that arrived accounts for the output.
            (
                "text that arrived",
                reply(&"x".repeat(16_000), None, usage(4_096, Some(0))),
                "text",
            ),
            // A few unaccounted tokens are not a lost call.
            (
                "within the margin",
                reply(&"x".repeat(15_000), None, usage(4_096, Some(0))),
                "text",
            ),
            // Dense text that did arrive: 4,096 tokens at three bytes a token.
            (
                "dense text that arrived",
                reply(&"x".repeat(12_288), None, usage(4_096, Some(0))),
                "text",
            ),
            // Some text, then a call that never arrived.
            (
                "short text, then a lost call",
                reply(&"x".repeat(2_000), None, usage(4_096, Some(0))),
                "lost",
            ),
            // Encrypted reasoning, its count small: its bytes do not hide the lost call.
            (
                "encrypted reasoning, then a lost call",
                CompletionResult {
                    reasoning_details: encrypted(),
                    ..reply("", None, usage(4_096, Some(20)))
                },
                "lost",
            ),
            // Encrypted reasoning counted in full: as before.
            (
                "encrypted counted reasoning",
                CompletionResult {
                    reasoning_details: encrypted(),
                    ..reply("", None, usage(4_096, Some(4_096)))
                },
                "before",
            ),
            // Encrypted reasoning arrived with no count: something arrived, as before.
            (
                "encrypted reasoning, no count",
                CompletionResult {
                    reasoning_details: encrypted(),
                    ..reply("", None, usage(4_096, None))
                },
                "before",
            ),
            // No count, nothing arrived: thinking not shown, or a lost call.
            (
                "nothing arrived, no count",
                reply("", None, usage(4_096, None)),
                "unshown",
            ),
            (
                "nothing arrived, no usage",
                reply("", None, None),
                "unshown",
            ),
            // No count, something arrived: as before.
            ("text, no count", reply("so far", None, None), "before"),
            (
                "short reasoning, no count",
                reply("", Some("half a thought"), usage(4_096, None)),
                "lost",
            ),
            (
                "below a quarter, no count",
                reply(
                    &"x".repeat(1_536),
                    Some(&"t".repeat(1_020)),
                    usage(4_096, None),
                ),
                "lost",
            ),
            (
                "at a quarter, no count",
                reply(
                    &"x".repeat(1_536),
                    Some(&"t".repeat(1_024)),
                    usage(4_096, None),
                ),
                "before",
            ),
            (
                "below a quarter, counted",
                reply("", Some(&"t".repeat(4_092)), usage(4_096, Some(3_584))),
                "before",
            ),
            (
                "at a quarter, counted",
                reply("", Some(&"t".repeat(4_096)), usage(4_096, Some(3_583))),
                "lost",
            ),
        ];
        for (case, reply, want) in cases {
            // With no room to offer, a cut thought and a lost call get the notes they got before, and cut text is
            // asked to go on from where it stopped.
            let kind = cut_kind(4_096, &reply);
            let note = reply_cut_note(4_096, kind, None, true);
            let got = if note == before { "before" } else if note == "[reply cut: it reached max_tokens (4096) while writing text. Continue the text from exactly where it stopped, without repeating any of it.]" { "text" } else if note.contains("did not arrive here") { "lost" } else if note.contains("nothing of the reply arrived") { "unshown" } else { "other" };
            assert_eq!(got, want, "{case}: {note}");
            if want != "before" && want != "text" {
                assert!(
                    note.starts_with("[reply cut: it reached max_tokens (4096)")
                        && note.ends_with(&format!("{SPLIT_ADVICE}]")),
                    "{case}: {note}"
                );
            }
            // With room, a cut thought, raised after cuts in a row, is told the next limit and to act, and anything
            // else is asked for whole, not in parts.
            let roomy = reply_cut_note(4_096, kind, Some(16_384), true);
            match kind {
                CutKind::Thought => assert_eq!(roomy, "[reply cut: it reached max_tokens (4096) before any tool call; the next reply may be up to 16384 tokens: continue from where it stopped: think briefly, then act.]", "{case}"),
                CutKind::Text => assert_eq!(roomy, "[reply cut: it reached max_tokens (4096) while writing text. The next reply alone may be up to 16384 tokens: continue the text from exactly where it stopped, without repeating any of it.]", "{case}"),
                CutKind::Lost | CutKind::Unseen => assert!(roomy.contains("The next reply alone may be up to 16384 tokens") && roomy.ends_with("again now, whole.]") && !roomy.contains("in parts"), "{case}: {roomy}"),
            }
            assert_eq!(kind == CutKind::Text, want == "text", "{case}");
        }
        assert_eq!(
            reply_cut_note(16_384, CutKind::Thought, Some(32_768), false),
            "[reply cut: it reached max_tokens (16384) before any tool call and was not retained; the next reply may be up to 32768 tokens: skip long deliberation and act now.]"
        );
        assert_eq!(
            reply_cut_note(16_384, CutKind::Thought, None, false),
            "[reply cut: it reached max_tokens (16384) before any tool call and was not retained; skip long deliberation and act now.]"
        );
    }

    /// A note at each of 50, 75, 90 and 100 percent, once each, and none
    /// before the first or after the last; marks passed in one step earn one
    /// note, for the highest.
    #[test]
    fn request_budget_notes_fall_on_their_marks_once() {
        let mut noted = 0;
        let said: Vec<(usize, String)> = (1..=25)
            .filter_map(|used| request_budget_note(20, used, &mut noted).map(|note| (used, note)))
            .collect();
        assert_eq!(
            said.iter().map(|(used, _)| *used).collect::<Vec<_>>(),
            [10, 15, 18, 20]
        );
        assert_eq!(said[0].1, format!("{BUDGET_NOTE_MARK} 10 of 20 requests used (50%), 10 left. Prioritize finishing and verifying the task.]"));
        assert_eq!(said[3].1, format!("{BUDGET_NOTE_MARK} 20 of 20 requests used (100%), 0 left. Prioritize finishing and verifying the task.]"));
        let mut noted = 0;
        let small: Vec<String> = (1..=5)
            .filter_map(|used| request_budget_note(2, used, &mut noted))
            .collect();
        assert_eq!(
            small.len(),
            2,
            "50% at 1, then 75, 90 and 100 together at 2: {small:?}"
        );
        assert!(
            small[1].contains("2 of 2 requests used (100%)"),
            "{small:?}"
        );
    }

    fn call() -> ToolCall {
        ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction {
                name: "write_file".into(),
                arguments: "{}".into(),
            },
            extra_content: None,
        }
    }

    /// A note is stored once, where it changes: at the end of the newest
    /// tool result or prompt, adding no message, and as a user message of its
    /// own only after an assistant reply or the system prompt alone. The same
    /// note again stores nothing; a changed one is stored after the earlier,
    /// which stays; once nothing differs, the header alone supersedes it. A
    /// copy of the header in an assistant reply is not a stored note.
    #[test]
    fn a_note_is_stored_once_where_it_changes() {
        let (first, second) = (
            format!("{NOTE_HEADER}\n\n- wordfreq: top"),
            format!("{NOTE_HEADER}\n\n- lint: lint"),
        );
        let round = vec![
            ChatMessage::system("p"),
            ChatMessage::user("hi"),
            ChatMessage::assistant(None, Some(vec![call()])),
            ChatMessage::tool("c1", "wrote it"),
        ];
        let json = |messages: &[ChatMessage]| serde_json::to_string(messages).unwrap();
        let mut messages = round.clone();
        store_note(&mut messages, None);
        assert_eq!(json(&messages), json(&round), "no note, nothing stored");
        store_note(&mut messages, Some(&first));
        assert_eq!(messages.len(), round.len(), "and adds no message");
        assert_eq!(
            messages[3].content.as_deref(),
            Some(format!("wrote it{NOTE_SEPARATOR}{first}").as_str())
        );
        let stored = messages.clone();
        store_note(&mut messages, Some(&first));
        assert_eq!(
            json(&messages),
            json(&stored),
            "the same note again stores nothing"
        );

        messages.push(ChatMessage::assistant(
            Some(format!("quoting {second}")),
            None,
        ));
        messages.push(ChatMessage::user("next"));
        store_note(&mut messages, Some(&second));
        assert_eq!(
            json(&messages[..4]),
            json(&stored),
            "the earlier note stays where it was stored"
        );
        assert_eq!(
            messages[5].content.as_deref(),
            Some(format!("next{NOTE_SEPARATOR}{second}").as_str()),
            "it ends the prompt"
        );
        store_note(&mut messages, None);
        assert!(
            messages[5]
                .content
                .as_deref()
                .unwrap()
                .ends_with(&format!("{second}{NOTE_SEPARATOR}{NOTE_HEADER}")),
            "the header alone"
        );
        let settled = messages.clone();
        store_note(&mut messages, None);
        assert_eq!(
            json(&messages),
            json(&settled),
            "which nothing differing keeps"
        );

        for history in [
            vec![ChatMessage::system("p")],
            vec![
                ChatMessage::user("hi"),
                ChatMessage::assistant(Some("done".into()), None),
            ],
        ] {
            let mut messages = history.clone();
            store_note(&mut messages, Some(&first));
            assert_eq!(
                messages.len(),
                history.len() + 1,
                "a message of its own after {history:?}"
            );
            assert_eq!(
                json(&messages[history.len()..]),
                json(&[ChatMessage::note(first.clone())])
            );
        }
        let mut empty = round.clone();
        empty[3].content = None;
        store_note(&mut empty, Some(&first));
        assert_eq!(
            empty[3].content.as_deref(),
            Some(format!("{NOTE_SEPARATOR}{first}").as_str()),
            "a result with no text carries it"
        );
    }

    #[test]
    fn malformed_args_snippet_centers_on_deep_error_column_safely() {
        let short = r#"{"path":"a.txt",}"#;
        let err = serde_json::from_str::<serde_json::Value>(short).unwrap_err();
        assert_eq!(malformed_args_snippet(short, Some(&err)), short);
        assert_eq!(
            malformed_args_snippet(&"x".repeat(200), None),
            format!("{}...", "x".repeat(120))
        );

        let deep = format!(
            r#"{{"path":"big.txt","content":"{}\q{}"}}"#,
            "a".repeat(200),
            "b".repeat(120)
        );
        let err = serde_json::from_str::<serde_json::Value>(&deep).unwrap_err();
        let snippet = malformed_args_snippet(&deep, Some(&err));
        assert!(
            snippet.starts_with("...") && snippet.ends_with("..."),
            "{snippet}"
        );
        assert!(
            snippet.contains(r"\q") && !snippet.contains("big.txt"),
            "{snippet}"
        );
        assert!(snippet.len() <= 126, "{snippet}");

        let utf8 = format!(
            r#"{{"content":"{}\q{}"}}"#,
            "é".repeat(120),
            "🎉".repeat(40)
        );
        let err = serde_json::from_str::<serde_json::Value>(&utf8).unwrap_err();
        let snippet = malformed_args_snippet(&utf8, Some(&err));
        assert!(
            snippet.starts_with("...") && snippet.contains(r"\q"),
            "{snippet}"
        );
        assert!(snippet.len() <= 126, "{snippet}");

        let multi = format!(
            "{{\n  \"a\": \"{}\",\n  \"b\": {}\n}}",
            "z".repeat(150),
            "bad_token"
        );
        let err = serde_json::from_str::<serde_json::Value>(&multi).unwrap_err();
        let snippet = malformed_args_snippet(&multi, Some(&err));
        assert!(
            snippet.starts_with("...") && snippet.contains("bad_token"),
            "{snippet}"
        );
    }

    #[test]

    fn drop_trailing_cut_thoughts_evicts_circular_thoughts_and_keeps_unrelated_notes() {
        let thought = |text: &str| {
            let mut m = ChatMessage::assistant(None, None);
            m.reasoning_content = Some(text.into());
            m
        };
        let cut_note = |text: &str| ChatMessage::note(format!("[reply cut: {text}]"));

        let mut msgs = vec![
            ChatMessage::user("go"),
            thought("loop-1"),
            cut_note("thought"),
        ];
        assert!(drop_trailing_cut_thoughts(&mut msgs));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content.as_deref(), Some("go"));

        let mut with_budget = vec![
            ChatMessage::user("go"),
            thought("loop-1"),
            cut_note("thought"),
            ChatMessage::note("[harness: request budget: 50% used.]"),
        ];
        assert!(drop_trailing_cut_thoughts(&mut with_budget));
        assert_eq!(with_budget.len(), 2);
        assert_eq!(
            with_budget[1].content.as_deref(),
            Some("[harness: request budget: 50% used.]")
        );

        let mut after_text = vec![
            ChatMessage::user("go"),
            ChatMessage::assistant(Some("partial text".into()), None),
            cut_note("while writing text"),
            thought("loop-1"),
            cut_note("thought"),
        ];
        assert!(drop_trailing_cut_thoughts(&mut after_text));
        assert_eq!(after_text.len(), 3);
        assert_eq!(
            after_text[2].content.as_deref(),
            Some("[reply cut: while writing text]")
        );

        let mut with_steer = vec![
            ChatMessage::user("go"),
            thought("loop-1"),
            cut_note("thought"),
            ChatMessage::user("steer"),
        ];
        assert!(!drop_trailing_cut_thoughts(&mut with_steer));
        assert_eq!(with_steer.len(), 4);
    }

    // === Bet 3: OS-Grounded ClosingCheck unit tests ===

    fn temp_ws(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-cc-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bump_rounds(cc: &mut ClosingCheck<'_>, n: usize) {
        for _ in 0..n {
            cc.end_round(true);
        }
    }

    #[test]
    fn closing_check_respects_guards_and_clean_state() {
        let dir = temp_ws("guards");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        // Under 3 executed rounds -> skipped.
        bump_rounds(&mut cc, 2);
        assert!(cc.note_if_due_with_env(2, 20, false, None).is_none());
        cc.end_round(true);
        // Readonly -> skipped.
        assert!(cc.note_if_due_with_env(3, 20, true, None).is_none());
        // OPENMAX_CHECK=1 -> skipped.
        assert!(cc.note_if_due_with_env(3, 20, false, Some("1")).is_none());
        assert!(cc
            .note_if_due_with_env(3, 20, false, Some("run-123-recovery"))
            .is_none());
        // Last iteration -> skipped.
        assert!(cc.note_if_due_with_env(19, 20, false, None).is_none());
        // Eligible (including `-author` marker) -> fires once, then never loops.
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, Some("run-123-author"))
                .as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_sha256_revert_to_verified_clears_dirty_state() {
        let dir = temp_ws("revert");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "cargo test"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "cargo test"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());

        // Edit to v2, then revert back to v1 -> on-disk SHA-256 matches verified!
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        assert!(
            cc.note_if_due_with_env(4, 20, false, None).is_none(),
            "reverted file matches verified SHA-256"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_trivial_inspect_bash_does_not_verify_edits() {
        let dir = temp_ws("trivial");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        let pre = cc.before_bash(
            "bash",
            &serde_json::json!({"command": "ls -la && cat a.txt"}),
        );
        cc.record(
            "bash",
            &serde_json::json!({"command": "ls -la && cat a.txt"}),
            true,
            true,
            "v1",
            pre,
        );
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_detects_non_git_bash_mutation_including_same_size_overwrite() {
        let dir = temp_ws("nogit-bash");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "echo v2 > a.txt"}));
        // Same byte length (3 bytes), same millisecond! SHA-256 must detect it.
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        let changed = cc.record(
            "bash",
            &serde_json::json!({"command": "echo v2 > a.txt"}),
            true,
            true,
            "",
            pre,
        );
        assert!(changed);
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_detects_git_repo_bash_mutation_and_compound_verify() {
        let dir = temp_ws("git-bash");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());

        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        let pre1 = cc.before_bash("bash", &serde_json::json!({"command": "echo b > f.txt"}));
        std::fs::write(dir.join("f.txt"), "b\n").unwrap();
        assert!(cc.record(
            "bash",
            &serde_json::json!({"command": "echo b > f.txt"}),
            true,
            true,
            "",
            pre1
        ));
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );

        // Compound write + verify clears dirty state!
        let pre2 = cc.before_bash(
            "bash",
            &serde_json::json!({"command": "echo c > f.txt && true"}),
        );
        std::fs::write(dir.join("f.txt"), "c\n").unwrap();
        assert!(cc.record(
            "bash",
            &serde_json::json!({"command": "echo c > f.txt && true"}),
            true,
            true,
            "",
            pre2
        ));
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_ignores_meta_and_scratch_edits() {
        let dir = temp_ws("meta");
        std::fs::create_dir_all(dir.join(".openmax/memory")).unwrap();
        std::fs::write(dir.join(".openmax/memory/m.md"), "hi\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        cc.record(
            "write_file",
            &serde_json::json!({"path": ".openmax/memory/m.md"}),
            true,
            true,
            "ok",
            None,
        );
        cc.record(
            "write_file",
            &serde_json::json!({"path": "/tmp/openmax-scratch/tmp.txt"}),
            true,
            true,
            "ok",
            None,
        );
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_inline_verify_passes_fails_and_skips() {
        let dir = temp_ws("verify");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt", "verify": "true"}),
            true,
            true,
            "wrote\n[verify exit 0]\nok",
            None,
        );
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());

        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt", "verify": "false"}),
            true,
            true,
            "edited\n[verify exit code 1]\nfail",
            None,
        );
        assert_eq!(
            cc.note_if_due_with_env(4, 20, false, None).as_deref(),
            Some(FAILING_BASH_NOTE)
        );

        std::fs::write(dir.join("a.txt"), "v3\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt", "verify": "cargo test"}),
            true,
            true,
            "edited\n[verify skipped: denied]",
            None,
        );
        assert_eq!(
            cc.note_if_due_with_env(5, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_precedence_failing_bash_vs_unverified_edit_and_second_cycle() {
        let dir = temp_ws("prec");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        // Edit then failed bash -> FAILING_BASH_NOTE.
        cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "exit 1"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "exit 1"}),
            true,
            false,
            "Error: exit code 1\n(no output)",
            pre,
        );
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(FAILING_BASH_NOTE)
        );
        // Clean pass clears failure & verifies v1.
        let pre2 = cc.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            "",
            pre2,
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());
        // Post-pass empty exit 1 probe is ignored.
        let pre3 = cc.before_bash("bash", &serde_json::json!({"command": "exit 1"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "exit 1"}),
            true,
            false,
            "Error: exit code 1\n(no output)",
            pre3,
        );
        assert!(cc.note_if_due_with_env(5, 20, false, None).is_none());
        // Second edit cycle fires UNVERIFIED_EDIT_NOTE once.
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        assert_eq!(
            cc.note_if_due_with_env(6, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        assert!(
            cc.note_if_due_with_env(7, 20, false, None).is_none(),
            "never loops within edit cycle"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_ignores_unexecuted_refusals() {
        let dir = temp_ws("unrun");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        assert!(!cc.record(
            "write_file",
            &serde_json::json!({"path": "a.txt"}),
            false,
            true,
            "denied",
            None
        ));
        assert!(!cc.record(
            "bash",
            &serde_json::json!({"command": "exit 1"}),
            false,
            false,
            "denied",
            None
        ));
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn closing_check_tracks_live_and_dead_daemons_and_guards_pid_reuse() {
        let dir = temp_ws("daemon");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let st = proc_watch::alive_start(pid).expect("spawned sleep should be alive in /proc");

        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        // Simulate detached process parsed from tool output.
        let out = format!(
            "ok\n[Processes they started outside the group are still running: sleep ({pid})]"
        );
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            &out,
            pre,
        );
        assert_eq!(cc.st.daemons.len(), 1);
        assert!(
            cc.note_if_due_with_env(3, 20, false, None).is_none(),
            "alive daemon produces no note"
        );

        // Kill & reap child -> dead daemon triggers note ONCE.
        let _ = child.kill();
        let _ = child.wait();
        let note = cc
            .note_if_due_with_env(4, 20, false, None)
            .expect("dead daemon should trigger closing check");
        assert!(note.contains(&format!("sleep (pid {pid})")), "{note}");
        assert!(
            cc.note_if_due_with_env(5, 20, false, None).is_none(),
            "dead daemon note fires at most once"
        );

        // PID reuse protection: live process with mismatched start_time is treated as dead.
        let mut cc2 = ClosingCheck::new(&dir);
        bump_rounds(&mut cc2, 3);
        cc2.st.daemons.push((
            std::process::id(),
            st.wrapping_add(999_999),
            "reused".into(),
        ));
        let reused_note = cc2
            .note_if_due_with_env(3, 20, false, None)
            .expect("mismatched start_time must detect dead original");
        assert!(reused_note.contains("reused"), "{reused_note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_edit_after_failing_bash_prioritizes_unverified_edit_note() {
        let dir = temp_ws("edit-after-fail");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "exit 2"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "exit 2"}),
            true,
            false,
            "Error: exit code 2\nfail",
            pre,
        );
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.txt"}),
            true,
            true,
            "ok",
            None,
        );
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_ignores_test_cache_artifacts_and_caps_per_turn_nudges() {
        let dir = temp_ws("cache-cap");
        std::fs::write(dir.join("app.py"), "print(1)\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::write(dir.join("__pycache__/app.cpython-312.pyc"), b"pyc").unwrap();
        std::fs::create_dir_all(dir.join(".pytest_cache")).unwrap();
        std::fs::write(dir.join(".pytest_cache/README.md"), "cache").unwrap();
        std::fs::write(dir.join(".coverage"), "cov").unwrap();
        let changed = cc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "1 passed",
            pre,
        );
        assert!(!changed, "test-runner cache dirs must not look like workspace edits");
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());

        for i in 1..=3 {
            std::fs::write(dir.join("app.py"), format!("print({i})\n")).unwrap();
            cc.record(
                "write_file",
                &serde_json::json!({"path": "app.py"}),
                true,
                true,
                "wrote app.py",
                None,
            );
            let got = cc.note_if_due_with_env(3 + i, 20, false, None);
            if i <= 2 {
                assert_eq!(got.as_deref(), Some(UNVERIFIED_EDIT_NOTE));
            } else {
                assert!(
                    got.is_none(),
                    "ClosingCheck must cap at 2 nudges per turn: {got:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
