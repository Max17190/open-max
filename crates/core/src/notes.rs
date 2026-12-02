//! Harness notes emitted into the transcript and on the wire for state the model did not produce.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use crate::agent::unapproved_capability;
use crate::config::ApprovalMode;
use crate::hooks::Hooks;
use crate::permissions::TurnPermissions;
use crate::registry::Registry;
use crate::state::Core;
use crate::types::{estimate_tokens, AgentEvent, ChatMessage, ToolCall};

/// Forward observe-only hook failures to the frontend.
pub(crate) fn report_hook_failures(
    core: &Arc<Core>,
    session_id: &str,
    failures: Vec<crate::hooks::HookFailure>,
) {
    for f in failures {
        core.send_agent(session_id, AgentEvent::HookFailed {
            hook: f.hook,
            event: f.event.to_string(),
            detail: f.detail,
        });
    }
}

/// One flattened clause of a policy note about hook `f`.
pub(crate) fn hook_clause(f: &crate::hooks::HookFailure, what: &str) -> String {
    format!("'{}' on {}{what}: {}", crate::text::one_line(&f.hook), f.event, crate::text::one_line(&f.detail))
}

/// Insert a turn-start harness note ahead of the pending prompt and emit `HarnessNote`.
pub(crate) fn insert_startup_note(
    core: &Arc<Core>,
    session_id: &str,
    msgs: &mut Vec<ChatMessage>,
    text: String,
) {
    let at = msgs.len().saturating_sub(1);
    insert_note(core, session_id, msgs, at, text);
}

/// Insert a flattened harness note as a user message at `at` and emit `HarnessNote`.
pub(crate) fn insert_note(
    core: &Arc<Core>,
    session_id: &str,
    msgs: &mut Vec<ChatMessage>,
    at: usize,
    text: String,
) {
    let text = crate::text::one_line(&text);
    msgs.insert(at, ChatMessage::note(text.clone()));
    core.send_agent(session_id, AgentEvent::HarnessNote { call_id: String::new(), text });
}

/// Append a flattened harness note to the last tool message and emit `HarnessNote`.
pub(crate) fn append_and_emit_note(
    core: &Arc<Core>,
    session_id: &str,
    messages: &mut [ChatMessage],
    note: &str,
) {
    let note = &crate::prompt::defuse_note_header(&crate::text::one_line(note)).into_owned();
    let call_id = messages
        .iter()
        .rev()
        .find(|m| m.role == "tool")
        .and_then(|m| m.tool_call_id.clone())
        .unwrap_or_default();
    if let Some(last) = messages.iter_mut().rev().find(|m| m.role == "tool") {
        let piece = format!("\n{note}");
        match &mut last.content {
            Some(content) => content.push_str(&piece),
            None => last.content = Some(note.to_string()),
        }
    }
    core.send_agent(session_id, AgentEvent::HarnessNote { call_id, text: note.to_string() });
}

/// Store a session-change note once where it changes (append-only for prompt cache).
pub(crate) fn store_note(messages: &mut Vec<ChatMessage>, note: Option<&str>) {
    let (header, note) = (crate::prompt::NOTE_HEADER, note.unwrap_or(crate::prompt::NOTE_HEADER));
    let carries = |m: &ChatMessage| m.role == "user" || m.role == "tool";
    let stored = messages.iter().rev().filter(|m| carries(m)).find_map(|m| m.content.as_deref().filter(|text| text.contains(header)));
    if stored.map_or(note == header, |text| text.ends_with(note)) {
        return;
    }
    match messages.last_mut().filter(|m| carries(m)) {
        Some(last) => last.content.get_or_insert_default().push_str(&format!("{}{note}", crate::prompt::NOTE_SEPARATOR)),
        None => messages.push(ChatMessage::note(note)),
    }
}

/// Drift note when `settings.json` changed outside this process.
pub(crate) fn settings_drift_note(core: &Arc<Core>) -> Option<String> {
    let changed = core.settings_disk_changed()?;
    Some(match changed {
        Ok(()) => {
            let s = core.settings.lock().unwrap_or_else(|e| e.into_inner());
            let ep = s.provider.as_deref().filter(|p| !p.trim().is_empty()).unwrap_or(&s.base_url);
            format!("[settings.json changed on disk. Settings are read at launch: this session still runs {} via {ep}, and the new values apply from the next openmax launch. Switching this session's model is /model, which the user runs; the TUI rewrites settings.json on /model and settings changes, overwriting manual edits.]", s.model)
        }
        Err(e) => format!("[settings.json is now INVALID: {e}. The next launch of openmax will refuse to start (exit 2) until the file parses; fix it now.]"),
    })
}

/// Canonical single-line policy notice text for transcript rehydration dedupe.
pub(crate) fn canonical_notice(notice: &str) -> String {
    crate::text::one_line(notice).replace(NOTICE_JOINER, " / ")
}

pub(crate) fn policy_notice_hash(notice: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    notice.hash(&mut h);
    h.finish()
}

pub(crate) const POLICY_NOTE_PREFIX: &str = "[policy notice: ";
const PERMISSION_NOTE_PREFIX: &str = "\n[permission notice: ";
pub(crate) const PERMISSION_NOTE_PREFIX_CLEAN: &str = "[permission notice: ";
pub(crate) const NOTICE_JOINER: &str = " | ";

/// Rebuild reported-notice hashes from a persisted transcript.
pub(crate) fn rehydrate_policy_notices(messages: &[ChatMessage]) -> HashSet<u64> {
    let mut seen = HashSet::new();
    for message in messages {
        let Some(content) = message.content.as_deref() else { continue };
        let bodies: Vec<&str> = match message.role.as_str() {
            "user" => content
                .strip_prefix(POLICY_NOTE_PREFIX)
                .and_then(|s| s.strip_suffix(']'))
                .into_iter()
                .collect(),
            "tool" => content
                .split(PERMISSION_NOTE_PREFIX)
                .skip(1)
                .filter_map(|tail| tail.split(']').next())
                .collect(),
            _ => Vec::new(),
        };
        for body in bodies {
            for notice in body.split(NOTICE_JOINER) {
                seen.insert(policy_notice_hash(notice));
            }
        }
    }
    seen
}

/// Return policy notices not yet narrated in this session and record their hashes.
pub(crate) async fn novel_policy_notices(
    core: &Arc<Core>,
    session_id: &str,
    notices: Vec<String>,
) -> Vec<String> {
    if notices.is_empty() {
        return Vec::new();
    }
    let mut map = core.sessions.lock().await;
    let Some(data) = map.get_mut(session_id) else {
        return Vec::new();
    };
    notices
        .into_iter()
        .map(|n| canonical_notice(&n))
        .filter(|n| data.reported_policy_notices.insert(policy_notice_hash(n)))
        .collect()
}

/// Turn-start note for approvals recorded outside this session.
pub(crate) fn outside_approval_note(fresh: &[String]) -> String {
    format!(
        "[approval activity this session did not perform: {}. Either a human acted at another terminal, or an agent process stepped around the session marker; surface this to the user and confirm it was theirs before relying on it. A capability whose exact bytes were approved now runs without a card; a retired one asks again. Verify what is live with bash: openmax --check.]",
        fresh.join("; ")
    )
}

/// Narrate ledger approval/retire events recorded outside this session (skipped in auto mode).
pub(crate) async fn narrate_outside_approvals(
    core: &Arc<Core>,
    session_id: &str,
    project_root: &Path,
    messages: &mut Vec<ChatMessage>,
) {
    if core.approval_mode(project_root) == ApprovalMode::Auto {
        return;
    }
    let Ok(events) = crate::ledger::approval_events(&core.data_dir, project_root) else {
        return;
    };
    let mut fresh: Vec<String> = Vec::new();
    {
        let mut map = core.sessions.lock().await;
        let Some(data) = map.get_mut(session_id) else { return };
        let Some(seen) = data.seen_ledger_events.as_mut() else {
            data.seen_ledger_events = Some(events.iter().map(|e| e.id).collect());
            return;
        };
        for e in &events {
            if !seen.insert(e.id) || e.session_id.as_deref() == Some(session_id) { continue; }
            let path = e.path.strip_prefix(project_root).unwrap_or(&e.path);
            let verb = if e.granted { "approved" } else { "approval retired for" };
            fresh.push(format!("{verb} {}", path.display()));
        }
    }
    if !fresh.is_empty() {
        insert_startup_note(core, session_id, messages, outside_approval_note(&fresh));
    }
}

/// Report once per session when installed tool schemas exceed the request budget.
pub(crate) async fn report_schemas_over_budget(
    core: &Arc<Core>,
    session_id: &str,
    msgs: &mut Vec<ChatMessage>,
    schema_tokens: usize,
    budget_tokens: usize,
) {
    let first = {
        let mut map = core.sessions.lock().await;
        match map.get_mut(session_id) {
            Some(data) => !std::mem::replace(&mut data.schemas_over_budget_reported, true),
            None => true,
        }
    };
    if first {
        core.send_agent(session_id, AgentEvent::SchemasOverBudget {
            schema_tokens,
            budget_tokens,
        });
        let note = crate::text::one_line(&format!(
            "[tool schemas cost ~{schema_tokens} tokens of the ~{budget_tokens} this context window can spend on a request. They are resent whole every request, so history compacts early and a long turn may not fit at all. Price each tool with bash: openmax --spec usage, retire one you are not using (delete its .toml; the tools array drops it at /reload or in a new session), or raise context_tokens for this model.]"
        ));
        msgs.push(ChatMessage::note(note));
    }
}

/// Execution policy notice shown to the model on first prompt and mode changes.
pub(crate) fn execution_policy_note(mode: ApprovalMode) -> String {
    let detail = match mode {
        ApprovalMode::Auto => "run authorized work & extensions; deny/validation apply; r/w /tmp/openmax-scratch",
        ApprovalMode::Ask => "mutating calls need approval unless allowed; r/w /tmp/openmax-scratch",
        ApprovalMode::Readonly => "mutating calls and calls needing approval are disabled",
    };
    format!("[execution policy: {}; {detail}.]", mode.as_str())
}

pub(crate) fn rehydrate_approval_mode(messages: &[ChatMessage]) -> Option<ApprovalMode> {
    let notes = [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly]
        .map(|mode| (mode, execution_policy_note(mode)));
    messages.iter().rev()
        .filter(|m| m.role == "user" || m.role == "tool")
        .filter_map(|m| m.content.as_deref())
        .flat_map(|content| content.lines().rev())
        .find_map(|line| notes.iter().find(|(_, text)| line == text).map(|(mode, _)| *mode))
}

/// Narrate `current` approval mode once per unreported change without breaking tool-call adjacency.
pub(crate) async fn narrate_approval_policy(
    core: &Arc<Core>,
    session_id: &str,
    current: ApprovalMode,
    messages: &mut Vec<ChatMessage>,
) {
    let Some(last_role) = messages.last().map(|m| m.role.as_str()) else { return };
    let on_tool = last_role == "tool";
    if !on_tool && last_role != "user" { return; }
    let len = messages.len();
    let mut tail_saved = false;
    let changed = {
        let mut sessions = core.sessions.lock().await;
        sessions.get_mut(session_id).is_some_and(|session| {
            if session.reported_approval_mode == Some(current) { return false; }
            session.reported_approval_mode = Some(current);
            tail_saved = session.persisted_count == len;
            true
        })
    };
    if changed {
        let text = execution_policy_note(current);
        if on_tool {
            append_and_emit_note(core, session_id, messages, &text);
        } else {
            let at = if tail_saved { len } else { len - 1 };
            insert_note(core, session_id, messages, at, text);
        }
    }
}

/// Tracks consecutive byte-identical iterations and appends [`repeated_result_note`] from #3.
#[derive(Default)]
pub(crate) struct RepeatTracker {
    last_calls: Option<u64>,
    last_replies: Vec<u64>,
    streak: usize,
}

pub(crate) const REPEAT_NOTE_AT: usize = 3;
pub(crate) const REPEAT_NOTE_MARK: &str = "[harness: identical call, identical output";

impl RepeatTracker {
    /// Record one finished iteration and return the consecutive identical-iteration streak length.
    pub(crate) fn observe(&mut self, calls: &[ToolCall], messages: &[ChatMessage]) -> usize {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for call in calls {
            call.function.name.hash(&mut h);
            call.function.arguments.hash(&mut h);
        }
        let calls_sig = h.finish();
        let mut replies: Vec<&ChatMessage> =
            messages.iter().rev().take(calls.len()).take_while(|m| m.role == "tool").collect();
        replies.reverse();
        let hashes: Vec<u64> = replies
            .iter()
            .map(|r| {
                let mut rh = std::collections::hash_map::DefaultHasher::new();
                r.content.hash(&mut rh);
                rh.finish()
            })
            .collect();
        let unchanged_read = |call: &ToolCall, msg: &ChatMessage| {
            call.function.name == "read_file"
                && msg.content.as_deref().is_some_and(|c| c.starts_with(crate::tools::UNCHANGED_READ_PREFIX))
        };
        let same = self.last_calls == Some(calls_sig)
            && self.last_replies.len() == hashes.len()
            && hashes
                .iter()
                .enumerate()
                .all(|(i, &rh)| rh == self.last_replies[i] || calls.get(i).is_some_and(|c| unchanged_read(c, replies[i])));
        if same {
            self.streak += 1;
        } else {
            self.streak = 1;
            self.last_calls = Some(calls_sig);
            self.last_replies = hashes;
        }
        self.streak
    }

    pub(crate) fn note_if_repeating(&mut self, core: &Arc<Core>, session_id: &str, calls: &[ToolCall], messages: &mut [ChatMessage]) {
        let streak = self.observe(calls, messages);
        if streak >= REPEAT_NOTE_AT {
            append_and_emit_note(core, session_id, messages, &repeated_result_note(streak));
        }
    }
}

/// Advisory for the n-th identical consecutive call-and-result pair.
pub(crate) fn repeated_result_note(n: usize) -> String {
    format!("{REPEAT_NOTE_MARK}, {n} times in a row. If you are waiting on something, keep waiting. If the task is complete, stop calling tools and reply with a short plain-text summary now.]")
}

fn normalize_project_rel(project_root: &Path, path: &str) -> Option<String> {
    use std::path::Component;
    let p = Path::new(path);
    let rel = if p.is_absolute() { p.strip_prefix(project_root).ok()? } else { p };
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { parts.pop()?; }
            Component::Normal(s) => parts.push(s.to_str()?),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn is_meta_rel(rel: &str) -> bool {
    matches!(rel.split('/').next(), Some(".openmax" | ".agents"))
}

pub(crate) const FAILURE_PIVOT_NOTE: &str = "[note: this exact failure repeated 3 times; step back, verify your assumptions, and try a different approach.]";
pub(crate) const DIAG_REPEAT_NOTE: &str = "[note: the same error repeated across steps; stop patching around it, inspect the underlying contract or environment once, and change approach.]";
pub(crate) const API_DIAG_REPEAT_NOTE: &str = "[note: the same API/import error repeated across steps; stop guessing signatures or imports and inspect the installed library's actual source or signature directly once before editing.]";
pub(crate) const BASH_TIME_NOTE: &str = "[note: foreground bash commands have consumed substantial wall time this turn; use bounded per-case timeouts or minimal targeted checks so long loops do not exhaust wall time.]";
pub(crate) const NON_FAILFAST_NOTE: &str = "[note: non-fail-fast shell checks separated by ';' followed by echo/printf can mask earlier failures with exit 0; use 'set -e', '&&', or '|| exit 1' so mismatches fail loudly.]";
pub(crate) const PIPE_MASK_NOTE: &str = "[note: piping a test or verification command into tail/head/grep without 'set -o pipefail' masks its exit code with 0; use 'set -o pipefail' or run the check unpiped so failures exit non-zero.]";
pub(crate) const MICRO_STEP_NOTE: &str = "[note: consecutive single-call inspections; batch independent reads/queries into parallel tool calls or one combined command, and read whole relevant sections instead of small line slices.]";
pub(crate) const MICRO_EDIT_NOTE: &str = "[note: consecutive single-file edits; combine related hunks in one edit_file call and emit independent file edits together in one response before running checks.]";
pub(crate) const MICRO_BASH_NOTE: &str = "[note: consecutive single bash commands; combine related checks or setup steps into one chained bash command or short script instead of spending one turn per command.]";
pub(crate) const EDIT_BASH_PINGPONG_NOTE: &str = "[note: repeated edit-then-bash ping-pong; batch independent file edits via edit_file.files or parallel calls, and use edit_file's verify parameter or run one check after the batch.]";
pub(crate) const LONG_SLEEP_NOTE: &str = "[note: avoid long fixed sleep polls (sleep >= 30s) that waste wall time and evict KV cache; wait on the process/command directly (e.g. wait, timeout, or parallel -j$(nproc)) instead.]";
pub(crate) const MICRO_SLICE_SPIN_NOTE: &str = "[note: repeated small inspections on the same file without editing; inspect the full relevant function or section in one command, or synthesize and test your implementation now.]";
pub(crate) const MICRO_SLICE_SPIN_ESCALATE_NOTE: &str = "[note: STOP micro-slicing the same file with zero edits; you have already inspected 30+ fragments without writing code. Synthesize what you know now, write your first working implementation to disk, and test it on the next step.]";
pub(crate) const EXPLORATION_CONVERGENCE_NOTE: &str = "[note: 20 consecutive turns without editing files. Commit to the simplest working solution, implement it, and run one end-to-end check.]";
pub(crate) const CLEAN_PASS_CONVERGENCE_NOTE: &str = "[note: checks already passed cleanly with no new edits; if every requirement is verified, stop calling tools and present your final summary.]";
pub(crate) const EDIT_FAIL_SKIP_BASH: &str = "Skipped: an earlier file edit in this turn failed; fix the edit before running verification.";

const EDIT_THRASH_AT: u16 = 8;
const EDIT_THRASH_AGAIN: u16 = 16;
const LONG_BASH_MS: u64 = 120_000;
const TOTAL_BASH_MS_WARN: u64 = 420_000;
const MAX_RISK_NOTES_PER_ROUND: usize = 2;
const MAX_CLEAN_PASS_CONVERGENCE_FIRES: u8 = 3;

const DIAG_MARKERS: &str = "AssertionError|command not found|ModuleNotFoundError|ImportError|TypeError|AttributeError|SyntaxError|Segmentation fault|panicked at";

fn output_has_failure_indicator(output: &str) -> bool {
    const SUB: &str = "Traceback (most recent call last)|test result: FAILED|--- FAIL:| FAILED ";
    const PRE: &str = "FAILED|FAIL |FAIL\t|ERROR:|ERROR |ERROR\t|error:|error[|fatal:";
    output.lines().map(str::trim).any(|l| {
        if l.is_empty() || is_output_wrapper(l) {
            return l.strip_prefix("exit code ").is_some_and(|r| r.split_whitespace().next() != Some("0"));
        }
        if PRE.split('|').any(|p| l.starts_with(p)) || l == "FAIL" || l.ends_with(" FAILED") { return true; }
        let pass = (" ... ok| PASSED".split('|').any(|s| l.ends_with(s)) || "--- PASS:|✓ |✔ ".split('|').any(|p| l.starts_with(p)) || (l.contains(" PASSED ") && l.ends_with(']'))) && !l.starts_with("AssertionError");
        let (lo, mut prev) = (l.to_ascii_lowercase(), "");
        !pass && (DIAG_MARKERS.split('|').any(|m| l.contains(m)) || SUB.split('|').any(|m| l.contains(m)) || lo.split_whitespace().any(|w| {
            let c = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            let hit = matches!(c, "failed" | "error" | "errors") && prev.bytes().all(|b| b.is_ascii_digit()) && prev.bytes().any(|b| b != b'0');
            prev = w.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            hit
        }))
    })
}

fn is_output_wrapper(l: &str) -> bool {
    const PREFIXES: &str = "exit code |killed by signal |[middle of output truncated|[start of output truncated|[output truncated|[… |[openmax:";
    matches!(l, "[stderr]" | "(no output)") || PREFIXES.split('|').any(|p| l.starts_with(p))
}

fn is_api_diag(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    "typeerror|attributeerror|importerror|modulenotfounderror".split('|').any(|k| lower.contains(k))
}

fn hash_norm_diag(tag: u8, line: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut h);
    let mut in_digits = false;
    for c in line.trim().chars().take(160) {
        if c.is_ascii_digit() {
            if !std::mem::replace(&mut in_digits, true) {
                '#'.hash(&mut h);
            }
        } else {
            in_digits = false;
            c.hash(&mut h);
        }
    }
    h.finish()
}

#[derive(Default)]
pub(crate) struct FailureStreak {
    sig: Option<u64>,
    count: u8,
    due: bool,
    round_failed: bool,
    diag_counts: HashMap<u64, u8>,
    diag_due: Option<&'static str>,
}

impl FailureStreak {
    fn record_diagnostics(&mut self, name: &str, args: &serde_json::Value, ok: bool, output: &str) {
        let is_inspect_bash = name == "bash" && {
            let cmds = crate::tools::bash_commands_for_notes(args);
            !cmds.is_empty() && cmds.iter().all(|c| crate::compaction::is_inspect_cmd(c, true))
        };
        let verify_failed = matches!(name, "write_file" | "edit_file")
            && crate::tools::verify_command(args).is_some()
            && output.contains("\n[verify ")
            && !output.contains("\n[verify exit 0]\n")
            && !output.contains("\n[verify skipped:");
        if ok && !verify_failed && (matches!(name, "read_file" | "grep" | "glob" | "list_dir" | "write_file" | "edit_file") || is_inspect_bash) {
            return;
        }
        let (mut seen, mut saw_tb, mut last) = (HashMap::<u64, bool>::new(), false, "");
        for line in output.lines().map(str::trim).filter(|l| !l.is_empty() && !is_output_wrapper(l)) {
            last = line;
            if DIAG_MARKERS.split('|').any(|m| line.contains(m)) {
                let sig = hash_norm_diag(0, line);
                if seen.len() < 8 || seen.contains_key(&sig) {
                    *seen.entry(sig).or_insert(false) |= is_api_diag(line);
                }
            } else if line.contains("Traceback") {
                saw_tb = true;
            }
        }
        if seen.is_empty() && saw_tb && !last.is_empty() {
            seen.insert(hash_norm_diag(1, last), is_api_diag(last));
        }
        for (sig, is_api) in seen {
            if self.diag_counts.len() < 128 || self.diag_counts.contains_key(&sig) {
                let n = self.diag_counts.entry(sig).or_insert(0);
                *n = n.saturating_add(1);
                if *n == 2 && (self.diag_due.is_none() || is_api) {
                    self.diag_due = Some(if is_api { API_DIAG_REPEAT_NOTE } else { DIAG_REPEAT_NOTE });
                }
            }
        }
    }

    pub(crate) fn record(&mut self, name: &str, args: &serde_json::Value, ok: bool, output: &str) {
        self.record_diagnostics(name, args, ok, output);
        if ok {
            (self.sig, self.count, self.due) = (None, 0, false);
            return;
        }
        self.round_failed = true;
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut h);
        if name == "bash" && !args["commands"].is_null() {
            crate::tools::bash_commands_for_notes(args).hash(&mut h);
        } else {
            args["command"].as_str().or_else(|| args["path"].as_str()).or_else(|| args["pattern"].as_str()).unwrap_or("").hash(&mut h);
        }
        let mut lines = output.lines().map(str::trim).filter(|l| !l.is_empty());
        let first = lines.next().unwrap_or("");
        let err_line = if is_output_wrapper(first) {
            lines.find(|&l| !is_output_wrapper(l)).unwrap_or(first)
        } else {
            first
        };
        err_line.hash(&mut h);
        let sig = h.finish();
        if self.sig == Some(sig) {
            self.count = self.count.saturating_add(1);
            self.due |= self.count == 3;
        } else {
            (self.sig, self.count, self.due) = (Some(sig), 1, false);
        }
    }

    pub(crate) fn mark_round_failed(&mut self) {
        self.round_failed = true;
    }

    pub(crate) fn take_round_failed(&mut self) -> bool {
        std::mem::take(&mut self.round_failed)
    }

    pub(crate) fn take_note(&mut self) -> Option<&'static str> {
        std::mem::take(&mut self.due).then_some(FAILURE_PIVOT_NOTE)
    }

    pub(crate) fn take_diag_note(&mut self) -> Option<&'static str> {
        self.diag_due.take()
    }
}

#[derive(Default)]
struct RoundState {
    executed: bool,
    calls: u16,
    non_inspect: bool,
    edit: bool,
    ok_edit: bool,
    edit_single: bool,
    single_bash: bool,
    mutated: bool,
    verify: Option<bool>,
    non_inspect_bash: bool,
    slice_target: Option<String>,
    resets_slice_spin: bool,
}

#[derive(Default)]
struct ClosingState {
    executed_rounds: usize,
    round: RoundState,
    consecutive_non_edit_turns: usize,
    convergence_fires: usize,
    post_edit_clean_streak: u8,
    post_edit_clean_noted: bool,
    post_edit_clean_fires: u8,
    micro: [(u16, bool); 3],
    ping_pong: (bool, u8, u8),
    slice_spin_target: Option<String>,
    slice_spin_streak: u16,
    slice_spin_fires: u8,
    edits_this_turn: usize,
    edited_ever: bool,
    edited_since_bash: bool,
    passed_after_edit: bool,
    last_bash_failed: bool,
    asked: bool,
    path_edits: HashMap<String, u16>,
    bash_edits: u16,
    long_bash_calls: u16,
    total_bash_ms: u64,
    bash_time_noted: bool,
    non_failfast_noted: bool,
    pipe_mask_noted: bool,
    long_sleep_noted: bool,
    pending_notes: Vec<String>,
}

fn is_checker_env(val: Option<&str>) -> bool {
    val.is_some_and(|v| !v.is_empty() && !v.ends_with("-author"))
}

/// Tracks unverified edits, failing bash commands, and cross-step runtime risk tips.
pub(crate) struct ClosingCheck<'a> {
    root: &'a Path,
    st: ClosingState,
    pub(crate) failures: FailureStreak,
}

impl<'a> ClosingCheck<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self { root, st: ClosingState::default(), failures: FailureStreak::default() }
    }

    pub(crate) fn record(&mut self, name: &str, args: &serde_json::Value, ran: bool, ok: bool, output: &str, elapsed_ms: u64) {
        if !ran {
            return;
        }
        self.failures.record(name, args, ok, output);
        let st = &mut self.st;
        st.round.executed = true;
        st.round.calls = st.round.calls.saturating_add(1);
        let bash_cmds = if name == "bash" { crate::tools::bash_commands_for_notes(args) } else { Vec::new() };
        let is_inspect = (matches!(name, "read_file" | "grep" | "glob" | "list_dir" | "ls")
            && !output.starts_with(crate::tools::UNCHANGED_READ_PREFIX))
            || (name == "bash" && !bash_cmds.is_empty() && bash_cmds.iter().all(|c| crate::compaction::is_inspect_cmd(c, true)));
        st.round.non_inspect |= !is_inspect;
        let raw_edit_paths = if matches!(name, "edit_file" | "write_file") {
            crate::tools::edit_target_paths(args)
        } else {
            Vec::new()
        };
        let non_project_edit = !raw_edit_paths.is_empty()
            && raw_edit_paths.iter().all(|p| {
                crate::compaction::is_scoped_scratch_path(p)
                    || normalize_project_rel(self.root, p).is_some_and(|r| is_meta_rel(&r))
            });
        if matches!(name, "edit_file" | "write_file") && !non_project_edit {
            (st.round.edit, st.round.resets_slice_spin) = (true, true);
            st.round.ok_edit |= ok;
            st.round.edit_single |= ok && raw_edit_paths.len() <= 1 && crate::tools::verify_command(args).is_none();
        }
        st.round.single_bash |= name == "bash" && bash_cmds.len() <= 1;
        st.round.non_inspect_bash |= name == "bash" && !is_inspect;
        let slice_target = match name {
            "read_file" => args["path"].as_str().and_then(crate::compaction::target_basename),
            "bash" if bash_cmds.len() == 1 => crate::compaction::inspect_bash_target(&bash_cmds[0]),
            _ => None,
        };
        if let Some(target) = slice_target {
            st.round.slice_target = (st.round.calls == 1).then_some(target);
        } else if name == "bash" && bash_cmds.iter().any(|c| crate::compaction::is_workspace_edit_cmd(c) || crate::compaction::is_build_or_test_cmd(c) || !crate::compaction::is_inspect_cmd(c, true)) {
            st.round.resets_slice_spin = true;
        }
        let add_bash_ms = |st: &mut ClosingState| {
            st.total_bash_ms = st.total_bash_ms.saturating_add(elapsed_ms);
            st.long_bash_calls = st.long_bash_calls.saturating_add(u16::from(elapsed_ms >= LONG_BASH_MS));
            if !st.bash_time_noted && (st.long_bash_calls >= 2 || st.total_bash_ms >= TOTAL_BASH_MS_WARN) {
                st.bash_time_noted = true;
                st.pending_notes.push(BASH_TIME_NOTE.into());
            }
        };
        let note_verify = |st: &mut ClosingState, clean: bool, out: &str, check_out: bool| {
            if check_out && output_has_failure_indicator(out) { st.round.verify = Some(false); } else if clean { st.round.verify.get_or_insert(true); }
        };
        match name {
            "bash" => {
                add_bash_ms(st);
                if !st.long_sleep_noted && bash_cmds.iter().any(|c| crate::compaction::has_long_sleep_cmd(c)) {
                    st.long_sleep_noted = true;
                    st.pending_notes.push(LONG_SLEEP_NOTE.into());
                }
                if ok {
                    if !st.non_failfast_noted && bash_cmds.iter().any(|c| crate::compaction::is_non_failfast_check(c)) {
                        st.non_failfast_noted = true;
                        st.pending_notes.push(NON_FAILFAST_NOTE.into());
                    }
                    if !st.pipe_mask_noted && bash_cmds.iter().any(|c| crate::compaction::is_pipe_masked_verify(c)) {
                        st.pipe_mask_noted = true;
                        st.pending_notes.push(PIPE_MASK_NOTE.into());
                    }
                    if bash_cmds.iter().any(|c| crate::compaction::is_workspace_edit_cmd(c)) {
                        st.bash_edits = st.bash_edits.saturating_add(1);
                        if matches!(st.bash_edits, EDIT_THRASH_AT | EDIT_THRASH_AGAIN) {
                            let n = st.bash_edits;
                            st.pending_notes.push(format!(
                                "[note: {n} workspace edits have been made via bash this turn; step back, review the full requirement, prefer edit_file over repeated python/sed -i string replacements, and run a targeted end-to-end check.]"
                            ));
                        }
                    }
                    if bash_cmds.is_empty() {
                        (st.edited_since_bash, st.last_bash_failed) = (false, false);
                        st.passed_after_edit |= st.edited_ever;
                    } else {
                        let (mut cmd_v, mut tainted) = (false, false);
                        for cmd in &bash_cmds {
                            let (be, bc, bv) = crate::compaction::classify_bash_for_closing(cmd);
                            if be {
                                st.edits_this_turn = st.edits_this_turn.saturating_add(1);
                                (st.edited_ever, st.edited_since_bash, st.passed_after_edit) = (true, true, false);
                                (st.round.mutated, cmd_v) = (true, false);
                            }
                            if bc { (st.edited_since_bash, st.last_bash_failed) = (false, false); st.passed_after_edit |= st.edited_ever; }
                            cmd_v |= bv;
                            tainted |= crate::compaction::is_non_failfast_check(cmd);
                        }
                        note_verify(st, cmd_v && !tainted, output, !is_inspect);
                    }
                } else {
                    let empty_exit_one = output.strip_prefix("exit code 1\n").is_some_and(|r| matches!(r.trim(), "" | "(no output)"));
                    if !(empty_exit_one && st.passed_after_edit && !st.edited_since_bash) {
                        (st.edited_since_bash, st.last_bash_failed, st.passed_after_edit) = (false, true, false);
                    }
                }
            }
            "edit_file" | "write_file" if ok => {
                if !non_project_edit {
                    st.edits_this_turn = st.edits_this_turn.saturating_add(1);
                    (st.edited_ever, st.edited_since_bash, st.passed_after_edit, st.round.mutated) = (true, true, false, true);
                    for rel in raw_edit_paths.iter().filter_map(|p| normalize_project_rel(self.root, p)).filter(|r| !is_meta_rel(r)) {
                        let edits = st.path_edits.entry(rel.clone()).or_insert(0);
                        *edits = edits.saturating_add(1);
                        if matches!(*edits, EDIT_THRASH_AT | EDIT_THRASH_AGAIN) {
                            st.pending_notes.push(format!(
                                "[note: {rel} has been edited {edits} times this turn without finishing; step back, review the full requirement and architecture, and run a targeted end-to-end check before making more incremental edits.]"
                            ));
                        }
                    }
                }
                if let Some(verify_cmd) = crate::tools::verify_command(args) {
                    add_bash_ms(st);
                    if let Some((_, verify_out)) = output.split_once("\n[verify exit 0]\n") {
                        if !st.pipe_mask_noted && crate::compaction::is_pipe_masked_verify(verify_cmd) {
                            st.pipe_mask_noted = true;
                            st.pending_notes.push(PIPE_MASK_NOTE.into());
                        }
                        let (_, bc, bv) = crate::compaction::classify_bash_for_closing(verify_cmd);
                        if bc { (st.edited_since_bash, st.last_bash_failed) = (false, false); st.passed_after_edit |= st.edited_ever; }
                        note_verify(st, bv, verify_out, true);
                    } else if output.contains("\n[verify ") && !output.contains("\n[verify skipped:") {
                        (st.edited_since_bash, st.last_bash_failed, st.passed_after_edit) = (false, true, false);
                        self.failures.mark_round_failed();
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn drain_risk_notes(&mut self) -> Vec<String> {
        let diag = self.failures.take_diag_note();
        let pivot = self.failures.take_note();
        if let Some(note) = diag.or(pivot) {
            self.st.pending_notes.push(note.into());
        }
        let n = self.st.pending_notes.len().min(MAX_RISK_NOTES_PER_ROUND);
        self.st.pending_notes.drain(..n).collect()
    }

    pub(crate) fn end_round(&mut self, batch_executed: bool, readonly: bool) {
        let round_failed = self.failures.take_round_failed();
        let st = &mut self.st;
        let r = std::mem::take(&mut st.round);
        if r.executed || batch_executed {
            st.executed_rounds += 1;
            let single = !batch_executed && r.calls == 1;
            let specs = [
                (single && !r.non_inspect, 4, MICRO_STEP_NOTE),
                (single && r.edit, 4, MICRO_EDIT_NOTE),
                (single && r.non_inspect_bash, 5, MICRO_BASH_NOTE),
            ];
            for ((count, fired), (hit, at, note)) in st.micro.iter_mut().zip(specs) {
                *count = if hit { count.saturating_add(1) } else { 0 };
                if hit && !*fired && *count == at {
                    *fired = true;
                    st.pending_notes.push(note.into());
                }
            }
            if single && !readonly && !round_failed && r.edit_single {
                if st.ping_pong.0 { st.ping_pong.1 = 0; }
                st.ping_pong.0 = true;
            } else if st.ping_pong.0 && single && !readonly && !round_failed && r.single_bash && r.verify != Some(false) {
                st.ping_pong = (false, st.ping_pong.1.saturating_add(1), st.ping_pong.2);
                if st.ping_pong.1 >= 3 && st.ping_pong.2 < 2 {
                    (st.ping_pong.1, st.ping_pong.2) = (0, st.ping_pong.2 + 1);
                    st.pending_notes.push(EDIT_BASH_PINGPONG_NOTE.into());
                }
            } else {
                (st.ping_pong.0, st.ping_pong.1) = (false, 0);
            }
            if let Some(target) = (single && !r.resets_slice_spin).then_some(r.slice_target).flatten() {
                st.slice_spin_streak = if st.slice_spin_target.as_deref() == Some(target.as_str()) {
                    st.slice_spin_streak.saturating_add(1)
                } else {
                    st.slice_spin_target = Some(target);
                    1
                };
                let s = st.slice_spin_streak;
                if s >= 10 && s.is_multiple_of(10) && st.slice_spin_fires < 4 {
                    let escalate = st.edits_this_turn == 0 && st.slice_spin_fires >= 2;
                    st.slice_spin_fires += 1;
                    st.pending_notes.push(if escalate { MICRO_SLICE_SPIN_ESCALATE_NOTE } else { MICRO_SLICE_SPIN_NOTE }.into());
                }
            } else {
                (st.slice_spin_target, st.slice_spin_streak) = (None, 0);
            }
            if r.mutated || r.ok_edit || readonly {
                st.consecutive_non_edit_turns = 0;
            } else {
                st.consecutive_non_edit_turns += 1;
                if st.consecutive_non_edit_turns >= 20 && st.convergence_fires < 5 {
                    st.consecutive_non_edit_turns = 0;
                    st.convergence_fires += 1;
                    st.pending_notes.push(EXPLORATION_CONVERGENCE_NOTE.into());
                }
            }
            let clean_verify = r.verify == Some(true)
                && !readonly
                && !round_failed
                && st.edits_this_turn > 0
                && st.passed_after_edit
                && !st.edited_since_bash
                && !st.last_bash_failed;
            if r.mutated || r.ok_edit {
                st.post_edit_clean_streak = u8::from(clean_verify);
                st.post_edit_clean_noted = false;
            } else if !clean_verify {
                st.post_edit_clean_streak = 0;
            } else {
                st.post_edit_clean_streak = st.post_edit_clean_streak.saturating_add(1);
                if st.post_edit_clean_streak >= 3
                    && !st.post_edit_clean_noted
                    && st.post_edit_clean_fires < MAX_CLEAN_PASS_CONVERGENCE_FIRES
                {
                    st.post_edit_clean_noted = true;
                    st.post_edit_clean_fires += 1;
                    st.pending_notes.push(CLEAN_PASS_CONVERGENCE_NOTE.into());
                }
            }
        }
    }

    pub(crate) fn note_if_due(&mut self, iter: usize, max: usize, ro: bool) -> Option<String> {
        self.note_if_due_with_env(iter, max, ro, std::env::var("OPENMAX_CHECK").ok().as_deref())
    }

    fn note_if_due_with_env(&mut self, iter: usize, max: usize, ro: bool, check_env: Option<&str>) -> Option<String> {
        let st = &mut self.st;
        if st.asked || ro || is_checker_env(check_env) || st.executed_rounds < 3 || iter + 1 >= max {
            return None;
        }
        let note = if st.edited_ever && st.edited_since_bash {
            "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]"
        } else if st.last_bash_failed {
            "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]"
        } else {
            return None;
        };
        st.asked = true;
        Some(note.into())
    }
}

pub(crate) async fn save_note(core: &Arc<Core>, id: &str, m: &mut Vec<ChatMessage>, note: String) {
    let at = m.len();
    insert_note(core, id, m, at, note);
    crate::transcript::save_messages(core, id, m, false).await;
}

pub(crate) async fn maybe_closing_check(closing: &mut ClosingCheck<'_>, core: &Arc<Core>, session_id: &str, messages: &mut Vec<ChatMessage>, iteration: usize, max_iterations: usize, readonly: bool) -> bool {
    let Some(note) = closing.note_if_due(iteration, max_iterations, readonly) else { return false };
    save_note(core, session_id, messages, note).await;
    true
}

pub(crate) const BUDGET_NOTE_MARK: &str = "[harness: request budget:";
const BUDGET_MARKS: [usize; 4] = [50, 75, 90, 100];

/// Soft request-budget opening note (at turn start or when paced budget activates).
#[inline(never)]
pub(crate) fn request_budget_start_note(budget: usize, used: usize, noted: &mut usize) -> String {
    let pace = if used == 0 { ".".into() } else { format!(", set from your own pace: {used} to your first file change and command.{}", budget_used(budget, used, noted).map_or(String::new(), |mark| format!(" {mark}"))) };
    format!("{BUDGET_NOTE_MARK} this task has a soft budget of {budget} model requests{pace} It is guidance, not a limit: plan to finish and verify the task within it.]")
}

/// Budget note owed after a round of calls (activates paced budget or emits a crossed mark).
#[inline(never)]
pub(crate) fn round_budget_note(budget: &mut Option<usize>, paced: Option<f64>, used: usize, noted: &mut usize) -> Option<String> {
    if let Some(set) = paced.filter(|_| budget.is_none()).map(|cycles| ((cycles * used as f64).ceil() as usize).max(used + 1)) {
        *budget = Some(set);
        return Some(request_budget_start_note(set, used, noted));
    }
    request_budget_note((*budget)?, used, noted)
}

pub(crate) fn request_budget_note(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    Some(format!("{BUDGET_NOTE_MARK} {} Prioritize finishing and verifying the task.]", budget_used(budget, used, noted)?))
}

fn budget_used(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    let mark = BUDGET_MARKS.into_iter().rev().find(|&mark| used.saturating_mul(100) >= mark.saturating_mul(budget)).filter(|&mark| mark > *noted)?;
    *noted = mark;
    Some(format!("{used} of {budget} requests used ({}%), {} left.", used.saturating_mul(100) / budget.max(1), budget.saturating_sub(used)))
}

/// Emit any crossed budget mark owed before request `used + 1` when no tool call carried it.
pub(crate) async fn say_owed_budget_mark(core: &Arc<Core>, session_id: &str, messages: &mut Vec<ChatMessage>, budget: Option<usize>, used: usize, noted: &mut usize, paced: bool) {
    let Some(text) = budget.filter(|_| used > 0).and_then(|budget| request_budget_note(budget, used, noted)) else { return };
    let rewrite = !paced && messages.last().is_some_and(|m| m.role == "tool");
    if rewrite { append_and_emit_note(core, session_id, messages, &text) } else { insert_note(core, session_id, messages, messages.len(), text) }
    crate::transcript::save_messages(core, session_id, messages, rewrite).await;
}

/// Narrate permissions.toml fail-closed errors and inert allow rules on the writing call's result.
pub(crate) async fn narrate_permissions_reload(
    core: &Arc<Core>,
    session_id: &str,
    project_root: &Path,
    permissions: &TurnPermissions,
    fail_closed_now: Option<String>,
    inert: Vec<String>,
    messages: &mut [ChatMessage],
) {
    if let Some(reason) = fail_closed_now {
        let novel = novel_policy_notices(core, session_id, vec![format!("permissions fail-closed: {reason}")]).await;
        if !novel.is_empty() {
            let abs = project_root.join(".openmax/permissions.toml").to_string_lossy().into_owned();
            let repair_denied = |tool: &str| {
                [abs.as_str(), ".openmax/permissions.toml", "./.openmax/permissions.toml"].iter().any(|p| {
                    matches!(
                        permissions.evaluate(tool, &serde_json::json!({ "path": p })),
                        crate::permissions::PermissionDecision::Deny { .. }
                    )
                })
            };
            let allowed: Vec<&str> = ["write_file", "edit_file"].into_iter().filter(|t| !repair_denied(t)).collect();
            let repair_clause = if allowed.is_empty() {
                "a rule earlier this turn denies write_file and edit_file on this file too, so even the repair waits for the START OF THE NEXT TURN; read_file is not allowed".to_string()
            } else {
                format!(
                    "{} on exactly this file is still allowed and takes effect at the START OF THE NEXT TURN, not this one; read_file is NOT, so rewrite it from what you intended",
                    allowed.join("/")
                )
            };
            let note = format!(
                "[permissions.toml is now malformed ({reason}). Every tool call is DENIED for the rest of THIS turn - policy snapshots only narrow within a turn, never widen - and your repair ({repair_clause}). openmax --check cannot run until then (bash is denied too).]"
            );
            append_and_emit_note(core, session_id, messages, &note);
        }
    }
    let novel = novel_policy_notices(core, session_id, inert).await;
    if !novel.is_empty() {
        let note = format!("{PERMISSION_NOTE_PREFIX_CLEAN}{}]", novel.join(NOTICE_JOINER));
        append_and_emit_note(core, session_id, messages, &note);
    }
}

/// Tracks non-refreeze state (providers.json, hooks, script approvals) across mutating calls.
pub(crate) struct ChangeWatch {
    providers: Option<u64>,
    hooks: u64,
    approvals: HashMap<String, Option<String>>,
}

impl ChangeWatch {
    pub(crate) fn new(core: &Core, registry: &Registry, project_root: &Path, canonical_root: &Path) -> Self {
        Self {
            providers: crate::providers::providers_status(&core.data_dir).content_hash,
            hooks: crate::hooks::hooks_fingerprint(&core.data_dir, project_root),
            approvals: approval_state(core, registry, project_root, canonical_root),
        }
    }

    pub(crate) fn resync_approvals(&mut self, core: &Core, registry: &Registry, project_root: &Path, canonical_root: &Path) {
        self.approvals = approval_state(core, registry, project_root, canonical_root);
    }

    pub(crate) fn after_mutation(
        &mut self,
        core: &Arc<Core>,
        session_id: &str,
        project_root: &Path,
        canonical_root: &Path,
        registry: &Registry,
        messages: &mut [ChatMessage],
    ) {
        let status = crate::providers::providers_status(&core.data_dir);
        if status.content_hash != self.providers {
            self.providers = status.content_hash;
            let note = match &status.parse_error {
                Some(err) => format!(
                    "[providers.json changed but is invalid JSON: {err}. The provider catalog is EMPTY until this parses; any turn using settings.provider will fail at its start.]"
                ),
                None => format!(
                    "[providers.json changed: {} provider(s) ({}). Endpoint resolution happens at turn start, so a provider or model switch applies from the next turn; switching this session's model is /model, which the user runs.]",
                    status.count,
                    status.names.join(", ")
                ),
            };
            append_and_emit_note(core, session_id, messages, &note);
        }
        let approval_now = approval_state(core, registry, project_root, canonical_root);
        let mut revoked: Vec<String> = Vec::new();
        for (name, state) in &approval_now {
            if let (Some(path), Some(None)) = (state, self.approvals.get(name)) {
                revoked.push(format!(
                    "{name} (openmax --approve {})",
                    crate::doctor::shell_quote(std::path::Path::new(path))
                ));
            }
        }
        self.approvals = approval_now;
        if !revoked.is_empty() {
            revoked.sort();
            let list = revoked.join(", ");
            append_and_emit_note(core, session_id, messages, &format!("[approval revoked: the code these tools run changed since a human approved it, so the next call of each stops for a card: {list}. Re-approve the exact bytes, or prove them first with openmax --check --run-examples.]"));
        }
        let hooks_now = crate::hooks::hooks_fingerprint(&core.data_dir, project_root);
        if hooks_now != self.hooks {
            self.hooks = hooks_now;
            let mode = core.approval_mode_canonical(canonical_root);
            let discovered = Hooks::discover_for_mode(project_root, &core.data_dir, mode);
            let inert: Vec<String> = discovered.notices().iter().map(|f| hook_clause(f, "")).collect();
            let note = if mode == ApprovalMode::Auto {
                let mut note = match discovered.fail_closed_reason() {
                    Some(r) => format!("[hook files changed. Invalid or unavailable hooks block tools from the next turn until repaired: {r}"),
                    None => "[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt) under auto without content approval; a run started now from bash (openmax -p ...) runs them too.".into(),
                };
                let unstartable = discovered.cannot_start(project_root);
                if !unstartable.is_empty() {
                    let dot = if note.ends_with('.') { "" } else { "." };
                    note.push_str(&format!("{dot} These cannot start as written: {}", unstartable.join(" | ")));
                }
                note + "]"
            } else if let Some(b) = discovered.fail_closed_reason() {
                format!("[hook files changed. A live gate is now failing closed: {b}. From the next turn every tool call is BLOCKED until the file is restored to its approved bytes or a human re-approves it (openmax --approve <path>, at a terminal outside any session).]")
            } else if inert.is_empty() {
                "[hook files changed. Hooks are discovered at turn start; approved hooks apply from the next turn.]".to_string()
            } else {
                let list = inert.join(" | ");
                format!("[hook files changed. Not running: {list}. Hooks activate only after a human runs openmax --approve <path> at a terminal outside any session; until then the guarantee is NOT in force - say so if asked, do not claim it.]")
            };
            append_and_emit_note(core, session_id, messages, &note);
        }
        if let Some(note) = settings_drift_note(core) {
            append_and_emit_note(core, session_id, messages, &note);
        }
    }
}

fn approval_state(
    core: &Core,
    registry: &Registry,
    project_root: &Path,
    canonical_root: &Path,
) -> HashMap<String, Option<String>> {
    if core.approval_mode_canonical(canonical_root) == ApprovalMode::Auto {
        return HashMap::new();
    }
    registry
        .tools
        .iter()
        .filter(|s| matches!(s.kind, crate::registry::ToolKind::External(_)))
        .map(|s| {
            let state = unapproved_capability(registry, &core.data_dir, project_root, &s.name).map(|u| u.path);
            (s.name.clone(), state)
        })
        .collect()
}

pub(crate) const SPLIT_ADVICE: &str = "Send large content in parts: for a file, write_file the first part, then append the rest with edit_file (old_string is the last few lines you wrote, enough to be unique; new_string is those lines followed by the next part).";

/// Error text for a tool call whose arguments were cut off by `max_tokens`.
pub(crate) fn cut_off_call_error(max_tokens: usize, room: Option<usize>) -> String {
    let advice = room.map_or(SPLIT_ADVICE.into(), |room| format!("Your next reply alone may be up to {room} tokens: send this call again now, whole."));
    format!("Not run: your reply reached the output limit (max_tokens = {max_tokens}) while writing this call, so its arguments were cut off. {advice}")
}

/// Preview malformed or cut tool arguments centered on the JSON error offset.
pub(crate) fn malformed_args_snippet(raw: &str, err: Option<&serde_json::Error>) -> String {
    let offset = err.map_or(0, |e| {
        let line_start: usize = raw.split_inclusive('\n').take(e.line().saturating_sub(1)).map(str::len).sum();
        line_start.saturating_add(e.column().saturating_sub(1)).min(raw.len())
    });
    if offset < 80 || raw.len() <= 120 {
        let head = crate::compaction::take_note_bytes(raw, 120);
        return if head.len() < raw.len() { format!("{head}...") } else { head.to_owned() };
    }
    let mut start = offset.saturating_sub(60).min(raw.len().saturating_sub(120));
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    let slice = crate::compaction::take_note_bytes(&raw[start..], 120);
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if start + slice.len() < raw.len() { "..." } else { "" };
    format!("{prefix}{slice}{suffix}")
}

/// Classification of a reply truncated by `max_tokens` before any tool call arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CutKind { Thought, Text, Lost, Unseen }

pub(crate) fn cut_kind(max_tokens: usize, reply: &crate::client::CompletionResult) -> CutKind {
    let thought = [reply.reasoning_content.as_deref(), reply.reasoning.as_deref()].into_iter().flatten().max_by_key(|text| text.len()).unwrap_or_default();
    let no_unread_reasoning = || reply.reasoning_details.as_deref().is_none_or(|raw| crate::client::details_repeat_plaintext(raw, thought, false));
    let margin = (max_tokens as u64 / 8).max(256);
    let text = estimate_tokens(reply.content.len()) as u64;
    let arrived = |reasoning: u64| reasoning.max(estimate_tokens(thought.len()) as u64).saturating_add(2 * text);
    match reply.usage.map(|u| (u.output_tokens, u.reasoning_tokens)) {
        Some((output, Some(reasoning))) if output.saturating_sub(arrived(reasoning)) > margin => CutKind::Lost,
        Some((output, None)) if (!thought.is_empty() || !reply.content.is_empty()) && arrived(0).saturating_mul(4) < output && output.saturating_sub(arrived(0)) > margin && no_unread_reasoning() => CutKind::Lost,
        None | Some((_, None)) if reply.content.is_empty() && thought.is_empty() && reply.reasoning_details.is_none() => CutKind::Unseen,
        _ if text > margin => CutKind::Text,
        _ => CutKind::Thought,
    }
}

/// Recognize intent and return a recovery note, never a tool call.
#[cold]
pub(crate) fn written_call_recovery(text: &str, schemas: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    use std::sync::LazyLock;
    let text = text.trim();
    let mut names = schemas.as_array()?.iter().map(crate::registry::entry_name);
    if let Some(tagged) = text.strip_suffix("</tool_call>") {
        let (prefix, body) = tagged.split_once("<tool_call>")?;
        if !prefix.is_empty() && (!prefix.ends_with('\n') || !prefix.starts_with(char::is_alphanumeric) || !body.starts_with(['\n', '\r']) || prefix.contains("```") || prefix.contains("~~~")
            || prefix.split_whitespace().last().is_some_and(|word| word.eq_ignore_ascii_case("example:"))) {
            return None;
        }
        // The frame identifies the call. Parsing the body only selects the note.
        static CALLEE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"^\{\s*("(?:[^"\\]|\\.)*")\s*:\s*("(?:[^"\\]|\\.)*")"#).unwrap());
        let body = body.trim();
        if let Some(caps) = CALLEE.captures(body) {
            let (_, [key, name]) = caps.extract();
            if serde_json::from_str::<String>(key).ok()? != "name" { return None; }
            let name: String = serde_json::from_str(name).ok()?;
            if names.clone().any(|offered| offered == name) {
                return Some(written_call_note(serde_json::from_str::<Value>(body).is_ok()));
            }
            let available = names.collect::<Vec<_>>().join(", ");
            return Some(format!("[tool call written as text: nothing ran; that tool was not offered, and the available tools are {available}. Use the API if the task requires a tool.]"));
        }
        let head = body.split(|c: char| c.is_whitespace() || c == '<').next().unwrap_or_default();
        return (body.contains(['<', '\n']) && names.any(|offered| offered == head)).then(|| written_call_note(false));
    }
    let json = if let Some(fence) = text.strip_prefix("```") {
        let (info, body) = fence.split_once('\n')?;
        if !matches!(info.trim(), "" | "json") {
            return None;
        }
        body.strip_suffix("\n```")?.trim()
    } else if text.starts_with('{') {
        text
    } else {
        return None;
    };
    let object: Value = serde_json::from_str(json).ok()?;
    let fields = object.as_object()?;
    let args = fields.get("arguments").or_else(|| fields.get("parameters"))?;
    let name = fields.get("name")?.as_str()?;
    (fields.len() == 2 && args.is_object() && names.any(|offered| offered == name)).then(|| written_call_note(true))
}

#[cold]
fn written_call_note(valid: bool) -> String {
    let issue = if valid { "" } else { " The arguments were not valid JSON." };
    format!("[tool call written as text: nothing ran.{issue} Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]")
}

/// Continuation note after a reply cut off by `max_tokens` before any tool call.
pub(crate) fn reply_cut_note(max_tokens: usize, kind: CutKind, room: Option<usize>, kept: bool) -> String {
    let next = |ask: &str| room.map(|room| format!("The next reply alone may be up to {room} tokens: {ask}"));
    match kind {
        CutKind::Lost => match next("send that call again now, whole.") {
            Some(next) => format!("[reply cut: it reached max_tokens ({max_tokens}) while writing something that did not arrive here, most likely one tool call larger than the limit; nothing of it ran. {next}]"),
            None => format!("[reply cut: it reached max_tokens ({max_tokens}) while writing something that did not arrive here, most likely one tool call larger than the limit; nothing of it ran, and written again whole it will be cut the same way. {SPLIT_ADVICE}]"),
        },
        CutKind::Unseen => match next("if it was a call, send it again now, whole.") {
            Some(next) => format!("[reply cut: it reached max_tokens ({max_tokens}) and nothing of the reply arrived here: either thinking that is not shown, or a tool call larger than the limit, which did not run. {next}]"),
            None => format!("[reply cut: it reached max_tokens ({max_tokens}) and nothing of the reply arrived here: either thinking that is not shown, or a tool call larger than the limit, which did not run. If it was a call, written again whole it will be cut the same way. {SPLIT_ADVICE}]"),
        },
        CutKind::Text => format!("[reply cut: it reached max_tokens ({max_tokens}) while writing text. {}]", next("continue the text from exactly where it stopped, without repeating any of it.").unwrap_or_else(|| "Continue the text from exactly where it stopped, without repeating any of it.".into())),
        CutKind::Thought => match (kept, room) {
            (true, Some(room)) => format!("[reply cut: it reached max_tokens ({max_tokens}) before any tool call; the next reply may be up to {room} tokens: continue from where it stopped: think briefly, then act.]"),
            (true, None) => format!("[reply cut: it reached max_tokens ({max_tokens}) before any tool call; continue from where it stopped: think briefly, then act.]"),
            (false, Some(room)) => format!("[reply cut: it reached max_tokens ({max_tokens}) before any tool call and was not retained; the next reply may be up to {room} tokens: skip long deliberation and act now.]"),
            (false, None) => format!("[reply cut: it reached max_tokens ({max_tokens}) before any tool call and was not retained; skip long deliberation and act now.]"),
        },
    }
}

/// Action-forcing note when consecutive kept pure-thought cuts evict circular reasoning.
pub(crate) fn thought_loop_note(max_tokens: usize, room: Option<usize>) -> String {
    let next = room.map_or_else(
        || "Stop deliberating and immediately emit a concrete tool call or final answer now.".into(),
        |room| format!("The next reply may be up to {room} tokens: stop deliberating and immediately emit a concrete tool call or final answer now."),
    );
    format!("[reply cut: it reached max_tokens ({max_tokens}) repeatedly while reasoning with no action, so the circular thought was not retained. {next}]")
}

pub(crate) fn continuation_note(capped: bool, asked: &mut bool, limit: usize, kind: CutKind, ask: Option<usize>, kept: bool, thought_loop: bool) -> String {
    if capped && thought_loop && kind == CutKind::Thought {
        thought_loop_note(limit, ask)
    } else if capped {
        reply_cut_note(limit, kind, ask, kept)
    } else {
        *asked = true;
        "[empty reply: it had no text and no tool call. Continue the task: call a tool, or give the final answer.]".into()
    }
}

/// Remove trailing circular pure-thought assistant messages and their obsolete
/// `[reply cut:` notes once a consecutive pure-thought cut loop fires.
pub(crate) fn drop_trailing_cut_thoughts(messages: &mut Vec<ChatMessage>) -> bool {
    let is_cut_note = |m: &ChatMessage| {
        m.harness_note
            && m.role == "user"
            && m.content.as_deref().is_some_and(|c| c.starts_with("[reply cut:"))
    };
    let is_pure_thought = |m: &ChatMessage| {
        m.role == "assistant"
            && m.content.as_deref().is_none_or(|c| c.trim().is_empty())
            && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
    };
    let (mut i, mut cut_at) = (messages.len(), None);
    while i > 0 {
        let m = &messages[i - 1];
        if is_pure_thought(m) {
            i -= 1;
            cut_at = Some(i);
        } else if is_cut_note(m) || (m.harness_note && m.role == "user") {
            i -= 1;
        } else {
            break;
        }
    }
    let Some(start) = cut_at else { return false };
    let tail = messages.split_off(start);
    messages.extend(tail.into_iter().filter(|m| !is_pure_thought(m) && !is_cut_note(m)));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{NOTE_HEADER, NOTE_SEPARATOR};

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
            (format!("First, inspect the files:\n{open_array}"), Some(false)),
            (format!("First, inspect the files:\n{open_array}\nA final sentence."), None),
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
            (r#"{"name":"other","arguments":{"name":"bash","arguments":{}}}"#.into(), None),
            (r#"{"name":"bash","options":{}}"#.into(), None),
            (r#"{"name":"bash","arguments":"{}"}"#.into(), None),
            (r#"{"name":"bash","arguments":{},"example":true}"#.into(), None),
            (r#"{"name":"bash","arguments":{},}"#.into(), None),
            (r#"<tool_call>{"arguments":{},"name":"bash",}</tool_call>"#.into(), None),
            ("   ".into(), None),
        ] {
            assert_eq!(written_call_recovery(&reply, registry.tool_schemas_json()), expected.map(written_call_note), "{reply:?}");
        }
    }

    #[test]
    fn tagged_calls_do_not_require_well_formed_arguments() {
        let registry = Registry::builtin_only();
        let garbage = r#"{"name":"bash","arguments":{missing quotes <fragment> } " { </fragment>}}"#;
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
        let usage = |output: u64, reasoning: Option<u64>| Some(Usage { output_tokens: output, reasoning_tokens: reasoning, ..Default::default() });
        let encrypted = || Some(serde_json::value::RawValue::from_string(format!(r#"[{{"type":"reasoning.encrypted","data":"{}"}}]"#, "e".repeat(40_000))).unwrap());
        let reply = |content: &str, thought: Option<&str>, usage| CompletionResult {
            content: content.into(), reasoning: thought.map(Into::into), finish_reason: "length".into(), usage, ..Default::default()
        };
        let long_thought = "t".repeat(16_000);
        let cases = [
            // A call dropped whole: the limit spent, one reasoning token, nothing arrived.
            ("a call that never arrived", reply("", None, usage(4_096, Some(1))), "lost"),
            // Text, then a call that never arrived: 1,223 output beyond 2,873 reasoning, 117 bytes shown.
            ("text, then a lost call", reply(&"x".repeat(117), Some(&"t".repeat(12_192)), usage(4_096, Some(2_873))), "lost"),
            // Reasoning that streamed and was counted.
            ("streamed reasoning", reply("", Some(&long_thought), usage(4_096, Some(4_096))), "before"),
            // Reasoning counted but not shown.
            ("hidden counted reasoning", reply("", None, usage(4_096, Some(4_090))), "before"),
            // Reasoning that streamed while the count says less.
            ("reasoning longer than its count", reply("", Some(&long_thought), usage(4_096, Some(10))), "before"),
            // Text that arrived accounts for the output.
            ("text that arrived", reply(&"x".repeat(16_000), None, usage(4_096, Some(0))), "text"),
            // A few unaccounted tokens are not a lost call.
            ("within the margin", reply(&"x".repeat(15_000), None, usage(4_096, Some(0))), "text"),
            // Dense text that did arrive: 4,096 tokens at three bytes a token.
            ("dense text that arrived", reply(&"x".repeat(12_288), None, usage(4_096, Some(0))), "text"),
            // Some text, then a call that never arrived.
            ("short text, then a lost call", reply(&"x".repeat(2_000), None, usage(4_096, Some(0))), "lost"),
            // Encrypted reasoning, its count small: its bytes do not hide the lost call.
            ("encrypted reasoning, then a lost call", CompletionResult { reasoning_details: encrypted(), ..reply("", None, usage(4_096, Some(20))) }, "lost"),
            // Encrypted reasoning counted in full: as before.
            ("encrypted counted reasoning", CompletionResult { reasoning_details: encrypted(), ..reply("", None, usage(4_096, Some(4_096))) }, "before"),
            // Encrypted reasoning arrived with no count: something arrived, as before.
            ("encrypted reasoning, no count", CompletionResult { reasoning_details: encrypted(), ..reply("", None, usage(4_096, None)) }, "before"),
            // No count, nothing arrived: thinking not shown, or a lost call.
            ("nothing arrived, no count", reply("", None, usage(4_096, None)), "unshown"),
            ("nothing arrived, no usage", reply("", None, None), "unshown"),
            // No count, something arrived: as before.
            ("text, no count", reply("so far", None, None), "before"),
            ("short reasoning, no count", reply("", Some("half a thought"), usage(4_096, None)), "lost"),
            ("below a quarter, no count", reply(&"x".repeat(1_536), Some(&"t".repeat(1_020)), usage(4_096, None)), "lost"),
            ("at a quarter, no count", reply(&"x".repeat(1_536), Some(&"t".repeat(1_024)), usage(4_096, None)), "before"),
            ("below a quarter, counted", reply("", Some(&"t".repeat(4_092)), usage(4_096, Some(3_584))), "before"),
            ("at a quarter, counted", reply("", Some(&"t".repeat(4_096)), usage(4_096, Some(3_583))), "lost"),
        ];
        for (case, reply, want) in cases {
            // With no room to offer, a cut thought and a lost call get the notes they got before, and cut text is
            // asked to go on from where it stopped.
            let kind = cut_kind(4_096, &reply);
            let note = reply_cut_note(4_096, kind, None, true);
            let got = if note == before { "before" } else if note == "[reply cut: it reached max_tokens (4096) while writing text. Continue the text from exactly where it stopped, without repeating any of it.]" { "text" } else if note.contains("did not arrive here") { "lost" } else if note.contains("nothing of the reply arrived") { "unshown" } else { "other" };
            assert_eq!(got, want, "{case}: {note}");
            if want != "before" && want != "text" {
                assert!(note.starts_with("[reply cut: it reached max_tokens (4096)") && note.ends_with(&format!("{SPLIT_ADVICE}]")), "{case}: {note}");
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
        let said: Vec<(usize, String)> =
            (1..=25).filter_map(|used| request_budget_note(20, used, &mut noted).map(|note| (used, note))).collect();
        assert_eq!(said.iter().map(|(used, _)| *used).collect::<Vec<_>>(), [10, 15, 18, 20]);
        assert_eq!(said[0].1, format!("{BUDGET_NOTE_MARK} 10 of 20 requests used (50%), 10 left. Prioritize finishing and verifying the task.]"));
        assert_eq!(said[3].1, format!("{BUDGET_NOTE_MARK} 20 of 20 requests used (100%), 0 left. Prioritize finishing and verifying the task.]"));
        let mut noted = 0;
        let small: Vec<String> = (1..=5).filter_map(|used| request_budget_note(2, used, &mut noted)).collect();
        assert_eq!(small.len(), 2, "50% at 1, then 75, 90 and 100 together at 2: {small:?}");
        assert!(small[1].contains("2 of 2 requests used (100%)"), "{small:?}");
    }

    fn call() -> ToolCall {
        ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction { name: "write_file".into(), arguments: "{}".into() },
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
        let (first, second) = (format!("{NOTE_HEADER}\n\n- wordfreq: top"), format!("{NOTE_HEADER}\n\n- lint: lint"));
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
        assert_eq!(messages[3].content.as_deref(), Some(format!("wrote it{NOTE_SEPARATOR}{first}").as_str()));
        let stored = messages.clone();
        store_note(&mut messages, Some(&first));
        assert_eq!(json(&messages), json(&stored), "the same note again stores nothing");

        messages.push(ChatMessage::assistant(Some(format!("quoting {second}")), None));
        messages.push(ChatMessage::user("next"));
        store_note(&mut messages, Some(&second));
        assert_eq!(json(&messages[..4]), json(&stored), "the earlier note stays where it was stored");
        assert_eq!(messages[5].content.as_deref(), Some(format!("next{NOTE_SEPARATOR}{second}").as_str()), "it ends the prompt");
        store_note(&mut messages, None);
        assert!(messages[5].content.as_deref().unwrap().ends_with(&format!("{second}{NOTE_SEPARATOR}{NOTE_HEADER}")), "the header alone");
        let settled = messages.clone();
        store_note(&mut messages, None);
        assert_eq!(json(&messages), json(&settled), "which nothing differing keeps");

        for history in [vec![ChatMessage::system("p")], vec![ChatMessage::user("hi"), ChatMessage::assistant(Some("done".into()), None)]] {
            let mut messages = history.clone();
            store_note(&mut messages, Some(&first));
            assert_eq!(messages.len(), history.len() + 1, "a message of its own after {history:?}");
            assert_eq!(json(&messages[history.len()..]), json(&[ChatMessage::note(first.clone())]));
        }
        let mut empty = round.clone();
        empty[3].content = None;
        store_note(&mut empty, Some(&first));
        assert_eq!(empty[3].content.as_deref(), Some(format!("{NOTE_SEPARATOR}{first}").as_str()), "a result with no text carries it");
    }

    fn is_harness_meta_path(project_root: &Path, path: &str) -> bool {
        normalize_project_rel(project_root, path).is_some_and(|r| is_meta_rel(&r))
    }

    fn rec(check: &mut ClosingCheck<'_>, name: &str, ran: bool, err: bool, path: Option<&str>, empty_exit_one: bool) {
        let args = path.map_or_else(|| serde_json::json!({}), |p| serde_json::json!({ "path": p }));
        let out = if empty_exit_one { "exit code 1\n(no output)" } else if err { "exit code 1\nerr" } else { "ok" };
        check.record(name, &args, ran, !err, out, 0);
    }

    #[test]
    fn closing_check_respects_guards_and_clean_state() {
        let mut check = ClosingCheck::new(Path::new("/repo"));
        assert_eq!(check.note_if_due(3, 10, false), None, "no executed rounds or state");

        // Fewer than 3 executed rounds never triggers, even at high iteration numbers.
        rec(&mut check, "bash", true, false, None, false);
        check.end_round(false, false);
        rec(&mut check, "write_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(5, 10, false), None, "only 2 executed rounds");

        // A third executed round enables checks, subject to readonly and max_iterations.
        rec(&mut check, "read_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(3, 10, true), None, "never in readonly mode");
        assert_eq!(check.note_if_due(9, 10, false), None, "never on the last iteration");
        assert_eq!(check.note_if_due(10, 10, false), None, "never past the last iteration");

        rec(&mut check, "bash", true, false, None, false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(4, 10, false), None, "cleared after bash succeeds");
    }

    #[test]
    fn closing_check_fires_once_on_failed_bash() {
        let mut check = ClosingCheck::new(Path::new("/repo"));
        check.end_round(true, false);
        rec(&mut check, "write_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        rec(&mut check, "bash", true, true, None, false);
        check.end_round(false, false);
        let note = check.note_if_due(3, 10, false).expect("failed bash triggers closing check");
        assert_eq!(
            note,
            "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]"
        );
        assert_eq!(check.note_if_due(4, 10, false), None, "does not fire a second time");
        rec(&mut check, "bash", true, true, None, false);
        check.end_round(false, false);
        rec(&mut check, "edit_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(5, 10, false), None, "asked latches for the turn");
    }

    #[test]
    fn closing_check_catches_unverified_edits_without_prior_bash_and_ignores_meta_paths() {
        let root = Path::new("/repo");
        // Pure edits with >= 3 executed rounds and NO prior bash still trigger the closing check (Bug B).
        let mut no_bash = ClosingCheck::new(root);
        for _ in 0..3 {
            rec(&mut no_bash, "write_file", true, false, Some("notes.md"), false);
            no_bash.end_round(false, false);
        }
        let note = no_bash.note_if_due(3, 10, false).expect("edits without any bash check must trigger closing check");
        assert_eq!(
            note,
            "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]"
        );
        assert_eq!(no_bash.note_if_due(4, 10, false), None, "does not fire a second time");

        // Meta writes and failed edits stay silent, even across >= 3 rounds.
        let mut check = ClosingCheck::new(root);
        rec(&mut check, "bash", true, false, None, false);
        check.end_round(false, false);
        rec(&mut check, "write_file", true, false, Some(".openmax/tools/wordfreq.toml"), false);
        check.end_round(false, false);
        rec(&mut check, "write_file", true, false, Some("./.agents/skills/lint/SKILL.md"), false);
        check.end_round(false, false);
        rec(&mut check, "edit_file", true, true, Some("src/main.rs"), false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(6, 10, false), None, "meta writes and failed edits stay silent");

        rec(&mut check, "edit_file", true, false, Some(".openmax/../src/main.rs"), false);
        check.end_round(false, false);
        let note = check.note_if_due(7, 10, false).expect("normalized project edit after bash triggers closing check");
        assert_eq!(
            note,
            "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]"
        );
        assert_eq!(check.note_if_due(8, 10, false), None, "does not fire a second time");
    }

    #[test]
    fn closing_check_handles_bash_edits_and_compound_edit_then_check() {
        let root = Path::new("/repo");
        // Bug A: pure bash workspace edits (`sed -i`, heredoc `cat > file`, `echo > file`) count as unverified edits.
        for edit_cmd in [
            "sed -i 's/old/new/' a.py",
            "cat > a.py <<'EOF'\nx = 1\nEOF",
            "echo x > a.txt",
            "python3 - <<'EOF'\nopen('a.py', 'w').write('x=1')\nEOF",
            "sed -i 's/old/new/' a.py && cat a.py",
            "sed -i 's/old/new/' a.py || pytest",
            "pytest && sed -i 's/old/new/' a.py",
        ] {
            let mut check = ClosingCheck::new(root);
            check.record("read_file", &serde_json::json!({"path": "a.py"}), true, true, "1 old\n", 0);
            check.end_round(false, false);
            check.record("read_file", &serde_json::json!({"path": "b.py"}), true, true, "1 ok\n", 0);
            check.end_round(false, false);
            check.record("bash", &serde_json::json!({"command": edit_cmd}), true, true, "ok", 0);
            check.end_round(false, false);
            let note = check.note_if_due(3, 10, false).unwrap_or_else(|| panic!("bash edit must trigger closing check: {edit_cmd}"));
            assert!(note.contains("files were edited after the last command check"), "{edit_cmd}: {note}");
        }

        // Compound bash command that edits AND verifies (`edit && test` / heredoc + `pytest` / saved test log) counts as verified.
        for verified_cmd in [
            "sed -i 's/old/new/' a.py && pytest",
            "sed -i 's/old/new/' a.py && cargo test > test.log",
            "cat > a.py <<'EOF'\nx = 1\nEOF\npytest",
            "cat > a.py <<'EOF' && pytest\nx = 1\nEOF",
            "python3 - <<'EOF'\nopen('a.py', 'w').write('x=1')\nEOF\npytest",
        ] {
            let mut check = ClosingCheck::new(root);
            check.record("read_file", &serde_json::json!({"path": "a.py"}), true, true, "1 old\n", 0);
            check.end_round(false, false);
            check.record("read_file", &serde_json::json!({"path": "b.py"}), true, true, "1 ok\n", 0);
            check.end_round(false, false);
            check.record("bash", &serde_json::json!({"command": verified_cmd}), true, true, "ok", 0);
            check.end_round(false, false);
            assert_eq!(check.note_if_due(3, 10, false), None, "compound edit+check must stay silent: {verified_cmd}");
        }

        // Edit followed by a passing test command that redirects output to a log file stays verified.
        let mut log_check = ClosingCheck::new(root);
        log_check.record("read_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "1 ok\n", 0);
        log_check.end_round(false, false);
        log_check.record("edit_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "ok", 0);
        log_check.end_round(false, false);
        log_check.record("bash", &serde_json::json!({"command": "cargo test > test.log"}), true, true, "ok", 0);
        log_check.end_round(false, false);
        assert_eq!(log_check.note_if_due(3, 10, false), None, "saved test log must clear unverified edit");
    }

    #[test]
    fn closing_check_ignores_unexecuted_refusals_and_cut_rounds() {
        let root = Path::new("/repo");
        let mut check = ClosingCheck::new(root);
        rec(&mut check, "bash", false, true, None, false);
        check.end_round(false, false);
        rec(&mut check, "write_file", false, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        rec(&mut check, "bash", true, true, None, false);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(5, 10, false), None, "refused rounds do not count toward executed_rounds");

        let mut check = ClosingCheck::new(root);
        rec(&mut check, "bash", true, false, None, false);
        check.end_round(false, false);
        rec(&mut check, "read_file", true, true, Some("missing.rs"), false);
        check.end_round(false, false);
        rec(&mut check, "write_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        rec(&mut check, "bash", false, true, None, false);
        check.end_round(false, false);
        let note = check.note_if_due(4, 10, false).expect("refused bash keeps edited_since_bash");
        assert!(note.contains("files were edited after the last command check"), "{note}");

        assert!(is_harness_meta_path(root, ".openmax/tools/a.toml"));
        assert!(is_harness_meta_path(root, "/repo/.agents/skills/x/SKILL.md"));
        assert!(!is_harness_meta_path(root, ".openmax/../src/main.rs"));
        assert!(!is_harness_meta_path(Path::new("/tmp/.agents/repo"), "/tmp/.agents/repo/src/main.rs"));
        assert!(!is_harness_meta_path(root, ".openmax_notes.txt"));
        assert!(!is_harness_meta_path(root, "src/main.rs"));
    }

    #[test]
    fn closing_check_ignores_post_pass_empty_exit_one_and_prioritizes_unverified_edits() {
        let root = Path::new("/repo");
        let mut check = ClosingCheck::new(root);
        rec(&mut check, "write_file", true, false, Some("src/lib.rs"), false);
        check.end_round(false, false);
        rec(&mut check, "bash", true, false, None, false);
        check.end_round(false, false);
        rec(&mut check, "bash", true, true, None, true);
        check.end_round(false, false);
        rec(&mut check, "bash", true, true, None, true);
        check.end_round(false, false);
        assert_eq!(check.note_if_due(4, 10, false), None, "empty exit 1 probes after passing bash stay silent");

        // A real failure after passing bash still triggers the failing-bash note.
        rec(&mut check, "bash", true, true, None, false);
        check.end_round(false, false);
        let note = check.note_if_due(5, 10, false).expect("non-empty bash failure still triggers");
        assert!(note.contains("the last bash command failed"), "{note}");

        // An empty exit 1 right after an edit (before any passing bash) still triggers.
        let mut unverified = ClosingCheck::new(root);
        unverified.end_round(true, false);
        rec(&mut unverified, "write_file", true, false, Some("src/lib.rs"), false);
        unverified.end_round(false, false);
        rec(&mut unverified, "bash", true, true, None, true);
        unverified.end_round(false, false);
        let note = unverified.note_if_due(3, 10, false).expect("empty exit 1 without prior passing bash triggers");
        assert!(note.contains("the last bash command failed"), "{note}");

        // Editing after a failed bash prioritizes the unverified-edit note.
        let mut edited_after_fail = ClosingCheck::new(root);
        edited_after_fail.end_round(true, false);
        rec(&mut edited_after_fail, "bash", true, true, None, false);
        edited_after_fail.end_round(false, false);
        rec(&mut edited_after_fail, "edit_file", true, false, Some("src/lib.rs"), false);
        edited_after_fail.end_round(false, false);
        let note = edited_after_fail.note_if_due(3, 10, false).expect("edit after failed bash triggers");
        assert!(note.contains("files were edited after the last command check"), "{note}");
    }

    #[test]
    fn malformed_args_snippet_centers_on_deep_error_column_safely() {
        let short = r#"{"path":"a.txt",}"#;
        let err = serde_json::from_str::<serde_json::Value>(short).unwrap_err();
        assert_eq!(malformed_args_snippet(short, Some(&err)), short);
        assert_eq!(malformed_args_snippet(&"x".repeat(200), None), format!("{}...", "x".repeat(120)));

        let deep = format!(r#"{{"path":"big.txt","content":"{}\q{}"}}"#, "a".repeat(200), "b".repeat(120));
        let err = serde_json::from_str::<serde_json::Value>(&deep).unwrap_err();
        let snippet = malformed_args_snippet(&deep, Some(&err));
        assert!(snippet.starts_with("...") && snippet.ends_with("..."), "{snippet}");
        assert!(snippet.contains(r"\q") && !snippet.contains("big.txt"), "{snippet}");
        assert!(snippet.len() <= 126, "{snippet}");

        let utf8 = format!(r#"{{"content":"{}\q{}"}}"#, "é".repeat(120), "🎉".repeat(40));
        let err = serde_json::from_str::<serde_json::Value>(&utf8).unwrap_err();
        let snippet = malformed_args_snippet(&utf8, Some(&err));
        assert!(snippet.starts_with("...") && snippet.contains(r"\q"), "{snippet}");
        assert!(snippet.len() <= 126, "{snippet}");

        let multi = format!("{{\n  \"a\": \"{}\",\n  \"b\": {}\n}}", "z".repeat(150), "bad_token");
        let err = serde_json::from_str::<serde_json::Value>(&multi).unwrap_err();
        let snippet = malformed_args_snippet(&multi, Some(&err));
        assert!(snippet.starts_with("...") && snippet.contains("bad_token"), "{snippet}");
    }

    #[test]
    fn failure_streak_emits_pivot_once_on_third_identical_failure_and_resets() {
        let mut streak = FailureStreak::default();
        let cmd = serde_json::json!({"command": "pytest"});
        let err1 = "exit code 1\n[stderr]\nAssertionError: expected 2\nrun 1";
        let err1_diff_tail = "exit code 1\n[stderr]\nAssertionError: expected 2\nrun 2";
        let err2 = "exit code 1\n[stderr]\nNameError: x not defined";

        streak.record("bash", &cmd, false, err1);
        assert_eq!(streak.take_note(), None, "no note on strike 1");
        streak.record("bash", &cmd, false, err1_diff_tail);
        assert_eq!(streak.take_note(), None, "no note on strike 2");
        streak.record("bash", &cmd, false, err1);
        assert_eq!(streak.take_note(), Some(FAILURE_PIVOT_NOTE), "fires on strike 3");
        streak.record("bash", &cmd, false, err1);
        assert_eq!(streak.take_note(), None, "fires once per streak (no spam on strike 4)");

        // Different error line under the same exit code resets to 1.
        streak.record("bash", &cmd, false, err2);
        assert_eq!(streak.take_note(), None);
        streak.record("bash", &cmd, false, err2);
        assert_eq!(streak.take_note(), None);
        streak.record("bash", &cmd, false, err2);
        assert_eq!(streak.take_note(), Some(FAILURE_PIVOT_NOTE));

        // Succeeding tool call resets streak cleanly.
        streak.record("bash", &cmd, false, err1);
        streak.record("bash", &cmd, false, err1);
        streak.record("bash", &cmd, true, "ok");
        streak.record("bash", &cmd, false, err1);
        assert_eq!(streak.take_note(), None, "success reset the streak");

        // Verbose truncated failures carrying unique per-run log UUIDs still match on the real error line.
        let mut trunc = FailureStreak::default();
        for (idx, notice) in [
            "[middle of output truncated; bounded output log saved to /tmp/omx/cmd-1111.log; tail or grep it with bash]",
            "[start of output truncated; bounded output log saved to /tmp/omx/cmd-2222.log; tail or grep it with bash]",
            "[output truncated; full log in /tmp/omx/cmd-3333.log]",
        ]
        .into_iter()
        .enumerate()
        {
            let out = format!("exit code 1\n{notice}\n[… 4096 bytes omitted …]\n[stderr]\nerror[E0308]: mismatched types\nrun {idx}");
            trunc.record("bash", &cmd, false, &out);
            assert_eq!(trunc.take_note(), (idx == 2).then_some(FAILURE_PIVOT_NOTE), "run {idx}");
        }

        // Signal-killed failures and wrapper-only outputs stay deterministic.
        let mut sig_streak = FailureStreak::default();
        for idx in 0..3 {
            let out = format!("killed by signal 11 (SIGSEGV)\n[openmax: background processes were terminated]\nsegfault in worker\nrun {idx}");
            sig_streak.record("bash", &cmd, false, &out);
            assert_eq!(sig_streak.take_note(), (idx == 2).then_some(FAILURE_PIVOT_NOTE));
        }
    }

    #[test]
    fn diagnostic_repeats_detect_ok_stdout_normalize_digits_dedupe_and_skip_file_tools() {
        let mut streak = FailureStreak::default();
        let bash = serde_json::json!({"command": "python3 check.py || true"});

        // Builtin file-reading tools and source-inspect bash commands never trigger diagnostic repeats on ok output.
        for _ in 0..3 {
            streak.record("read_file", &serde_json::json!({"path": "test.py"}), true, "AssertionError: example\n");
            streak.record("bash", &serde_json::json!({"command": "cat test.py && git diff"}), true, "panicked at src/lib.rs:10\n");
            streak.record("bash", &serde_json::json!({"command": "rg AssertionError tests/"}), true, "AssertionError: boom\n");
            assert_eq!(streak.take_diag_note(), None);
        }

        // Duplicate errors inside one bash call count once; second step with different line numbers fires once.
        streak.record("bash", &bash, true, "AssertionError: expected 1\nAssertionError: expected 2\n");
        assert_eq!(streak.take_diag_note(), None, "same-call repeats count as one step");
        streak.record("bash", &bash, true, "AssertionError: expected 99\n");
        assert_eq!(streak.take_diag_note(), Some(DIAG_REPEAT_NOTE), "2nd step emits diagnostic repeat tip");
        streak.record("bash", &bash, true, "AssertionError: expected 100\n");
        assert_eq!(streak.take_diag_note(), None, "emits at most once per signature");

        // Traceback without specific marker hashes with the final exception line so distinct errors do not collide.
        streak.record("bash", &bash, false, "Traceback (most recent call last):\n  File \"a.py\", line 10\nNameError: x");
        assert_eq!(streak.take_diag_note(), None);
        streak.record("bash", &bash, false, "Traceback (most recent call last):\n  File \"a.py\", line 20\nValueError: y");
        assert_eq!(streak.take_diag_note(), None, "distinct Traceback exceptions must not collide");
        streak.record("bash", &bash, false, "Traceback (most recent call last):\n  File \"a.py\", line 30\nNameError: x");
        assert_eq!(streak.take_diag_note(), Some(DIAG_REPEAT_NOTE), "matching Traceback exception fires on strike 2");

        // Same-round diagnostic + 3-strike pivot suppresses double-noting.
        let mut check = ClosingCheck::new(Path::new("/repo"));
        let cmd = serde_json::json!({"command": "cargo test"});
        for _ in 0..3 {
            check.record("bash", &cmd, true, false, "exit code 101\nthread 't' panicked at src/lib.rs:10:5", 0);
        }
        assert_eq!(check.drain_risk_notes(), vec![DIAG_REPEAT_NOTE.to_string()], "single note when both fire in one round");
    }

    #[test]
    fn control_plane_edit_thrash_bash_time_shallow_inspect_non_failfast_and_cap() {
        let root = Path::new("/repo");
        let mut check = ClosingCheck::new(root);

        // Meta edits never trigger edit thrash; 8 normalized edits to a project file emit once.
        for _ in 0..10 {
            check.record("edit_file", &serde_json::json!({"path": ".openmax/memo.md"}), true, true, "ok", 0);
        }
        assert!(check.drain_risk_notes().is_empty(), "meta paths stay silent");

        for i in 0..9 {
            let p = match i % 3 {
                0 => "src/lib.rs",
                1 => "./src/lib.rs",
                _ => "/repo/src/lib.rs",
            };
            check.record("edit_file", &serde_json::json!({"path": p}), true, true, "ok", 0);
            let notes = check.drain_risk_notes();
            if i == 7 {
                assert_eq!(notes.len(), 1);
                assert!(notes[0].contains("src/lib.rs has been edited 8 times"), "{notes:?}");
            } else {
                assert!(notes.is_empty(), "edit #{i} should not emit: {notes:?}");
            }
        }

        // Pure read/inspect turns without edits stay silent; edits followed only by shallow inspects trigger closing check.
        let mut inspect_only = ClosingCheck::new(root);
        inspect_only.record("bash", &serde_json::json!({"command": "ls -la"}), true, true, "ok", 0);
        inspect_only.end_round(false, false);
        inspect_only.record("read_file", &serde_json::json!({"path": "README.md"}), true, true, "1 ok\n", 0);
        inspect_only.end_round(false, false);
        inspect_only.record("bash", &serde_json::json!({"command": "cat README.md"}), true, true, "ok", 0);
        inspect_only.end_round(false, false);
        assert!(inspect_only.note_if_due(3, 10, false).is_none(), "pure inspect turn without edits stays silent");

        let mut edit_inspect = ClosingCheck::new(root);
        edit_inspect.record("bash", &serde_json::json!({"command": "ls -la"}), true, true, "ok", 0);
        edit_inspect.end_round(false, false);
        edit_inspect.record("edit_file", &serde_json::json!({"path": "README.md"}), true, true, "ok", 0);
        edit_inspect.end_round(false, false);
        edit_inspect.record("bash", &serde_json::json!({"command": "cat README.md"}), true, true, "ok", 0);
        edit_inspect.end_round(false, false);
        let due_no_check = edit_inspect.note_if_due(3, 10, false).expect("edit + shallow inspect without check must trigger");
        assert!(due_no_check.contains("files were edited after the last command check"), "{due_no_check}");

        let mut shallow = ClosingCheck::new(root);
        shallow.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
        shallow.end_round(false, false);
        shallow.record("edit_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "ok", 0);
        shallow.end_round(false, false);
        shallow.record("bash", &serde_json::json!({"command": "ls -la && git diff --stat"}), true, true, "ok", 0);
        shallow.end_round(false, false);
        let due = shallow.note_if_due(3, 10, false).expect("shallow inspect must not clear edited_since_bash");
        assert!(due.contains("files were edited after the last command check"), "{due}");

        // Bash wall-clock warning fires once on 2x>=120s OR >=420s total.
        let mut slow = ClosingCheck::new(root);
        let cmd = serde_json::json!({"command": "pytest"});
        slow.record("bash", &cmd, true, true, "ok", 120_000);
        assert!(slow.drain_risk_notes().is_empty());
        slow.record("bash", &cmd, true, true, "ok", 120_000);
        assert_eq!(slow.drain_risk_notes(), vec![BASH_TIME_NOTE.to_string()]);
        slow.record("bash", &cmd, true, true, "ok", 300_000);
        assert!(slow.drain_risk_notes().is_empty(), "bash wall-clock note fires once per turn");

        let mut total = ClosingCheck::new(root);
        for _ in 0..4 {
            total.record("bash", &cmd, true, true, "ok", 105_000);
        }
        assert_eq!(total.drain_risk_notes(), vec![BASH_TIME_NOTE.to_string()]);

        // Non-fail-fast note fires once, and per-round drain caps at 2 notes preserving overflow.
        let mut capped = ClosingCheck::new(root);
        capped.record("bash", &serde_json::json!({"command": "diff a b; echo ok"}), true, true, "AssertionError: x", 420_000);
        capped.record("bash", &serde_json::json!({"command": "diff a b; printf done"}), true, true, "AssertionError: x", 10_000);
        let round1 = capped.drain_risk_notes();
        assert_eq!(round1.len(), 2, "capped at max 2 risk notes per round: {round1:?}");
        assert_eq!(round1, vec![BASH_TIME_NOTE.to_string(), NON_FAILFAST_NOTE.to_string()]);
        assert_eq!(capped.drain_risk_notes(), vec![DIAG_REPEAT_NOTE.to_string()], "overflow note drains next round");
    }

    #[test]
    fn drop_trailing_cut_thoughts_evicts_circular_thoughts_and_keeps_unrelated_notes() {
        let thought = |text: &str| {
            let mut m = ChatMessage::assistant(None, None);
            m.reasoning_content = Some(text.into());
            m
        };
        let cut_note = |text: &str| ChatMessage::note(format!("[reply cut: {text}]"));

        let mut msgs = vec![ChatMessage::user("go"), thought("loop-1"), cut_note("thought")];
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
        assert_eq!(with_budget[1].content.as_deref(), Some("[harness: request budget: 50% used.]"));

        let mut after_text = vec![
            ChatMessage::user("go"),
            ChatMessage::assistant(Some("partial text".into()), None),
            cut_note("while writing text"),
            thought("loop-1"),
            cut_note("thought"),
        ];
        assert!(drop_trailing_cut_thoughts(&mut after_text));
        assert_eq!(after_text.len(), 3);
        assert_eq!(after_text[2].content.as_deref(), Some("[reply cut: while writing text]"));

        let mut with_steer = vec![ChatMessage::user("go"), thought("loop-1"), cut_note("thought"), ChatMessage::user("steer")];
        assert!(!drop_trailing_cut_thoughts(&mut with_steer));
        assert_eq!(with_steer.len(), 4);
    }

    #[test]
    fn micro_step_caps_spin_breaker_thrash_api_diag_and_long_sleep_guards() {
        let root = Path::new("/repo");

        // 1. MICRO_STEP_NOTE fires at 4 consecutive single-call inspect rounds,
        //    and is hard-capped at 1 fire total per turn even if streaks reset.
        let mut micro = ClosingCheck::new(root);
        for round in 1..=10 {
            micro.record("read_file", &serde_json::json!({"path": format!("f{round}.rs")}), true, true, "1 x\n", 0);
            micro.end_round(false, false);
            let notes = micro.drain_risk_notes();
            if round == 4 {
                assert_eq!(notes, vec![MICRO_STEP_NOTE.to_string()], "round {round}");
            } else {
                assert!(notes.is_empty(), "round {round}: {notes:?}");
            }
        }
        // Reset streak via edit and run 4+ single reads again: capped at 1 fire per turn, so stays silent!
        micro.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, true, "ok", 0);
        micro.end_round(false, false);
        assert!(micro.drain_risk_notes().is_empty());
        for round in 1..=6 {
            micro.record("read_file", &serde_json::json!({"path": format!("g{round}.rs")}), true, true, "1 x\n", 0);
            micro.end_round(false, false);
            assert!(micro.drain_risk_notes().is_empty(), "MICRO_STEP_NOTE capped at 1 per turn (round {round})");
        }
        // Fresh instance: across multiple streak resets, MICRO_STEP_NOTE fires at most once per turn.
        let mut micro_reset = ClosingCheck::new(root);
        let mut total_micro_reads = 0;
        for cycle in 0..3 {
            for r in 1..=4 {
                micro_reset.record("read_file", &serde_json::json!({"path": format!("c{cycle}_{r}.rs")}), true, true, "1 x\n", 0);
                micro_reset.end_round(false, false);
                total_micro_reads += micro_reset.drain_risk_notes().iter().filter(|n| n.as_str() == MICRO_STEP_NOTE).count();
            }
            micro_reset.end_round(true, false); // parallel batch resets streak
            let batch_notes = micro_reset.drain_risk_notes();
            assert!(!batch_notes.iter().any(|n| n.as_str() == MICRO_STEP_NOTE), "{batch_notes:?}");
        }
        assert_eq!(total_micro_reads, 1, "MICRO_STEP_NOTE fires at most once across streak resets");

        // 1b. MICRO_EDIT_NOTE fires at 4 and is capped at 1 fire per turn.
        let mut micro_edit = ClosingCheck::new(root);
        for round in 1..=10 {
            let tool = if round % 2 == 0 { "write_file" } else { "edit_file" };
            micro_edit.record(tool, &serde_json::json!({"path": format!("e{round}.rs")}), true, true, "ok", 0);
            micro_edit.end_round(false, false);
            let notes = micro_edit.drain_risk_notes();
            if round == 4 {
                assert_eq!(notes, vec![MICRO_EDIT_NOTE.to_string()], "edit round {round}");
            } else {
                assert!(notes.is_empty(), "edit round {round}: {notes:?}");
            }
        }
        micro_edit.record("bash", &serde_json::json!({"command": "true"}), true, true, "ok", 0);
        micro_edit.end_round(false, false);
        for round in 1..=6 {
            micro_edit.record("edit_file", &serde_json::json!({"path": format!("m{round}.rs")}), true, true, "ok", 0);
            micro_edit.end_round(false, false);
            assert!(micro_edit.drain_risk_notes().is_empty(), "MICRO_EDIT_NOTE capped at 1 per turn");
        }

        // 1c. MICRO_BASH_NOTE fires at 5 and is capped at 1 fire per turn.
        let mut micro_bash = ClosingCheck::new(root);
        for round in 1..=20 {
            micro_bash.record("bash", &serde_json::json!({"command": format!("python3 step{round}.py")}), true, true, "ok", 0);
            micro_bash.end_round(false, false);
            let notes = micro_bash.drain_risk_notes();
            if round == 5 {
                assert_eq!(notes, vec![MICRO_BASH_NOTE.to_string()], "bash round {round}");
            } else if round == 20 {
                assert_eq!(notes, vec![EXPLORATION_CONVERGENCE_NOTE.to_string()], "bash round {round}");
            } else {
                assert!(notes.is_empty(), "bash round {round}: {notes:?}");
            }
        }
        micro_bash.record("read_file", &serde_json::json!({"path": "a.rs"}), true, true, "1 x\n", 0);
        micro_bash.end_round(false, false);
        for round in 1..=6 {
            micro_bash.record("bash", &serde_json::json!({"command": format!("python3 extra{round}.py")}), true, true, "ok", 0);
            micro_bash.end_round(false, false);
            assert!(micro_bash.drain_risk_notes().is_empty(), "MICRO_BASH_NOTE capped at 1 per turn");
        }

        // 1c-2. EDIT_BASH_PINGPONG_NOTE fires on 3rd alternating (single edit -> single bash) pair,
        //       caps at 2 fires per turn, and resets on multi-file batch, inline verify, parallel batch, or bash failure.
        let mut pp = ClosingCheck::new(root);
        let mut pp_fires = Vec::new();
        for pair in 1..=9 {
            let tool = if pair % 2 == 0 { "write_file" } else { "edit_file" };
            pp.record(tool, &serde_json::json!({"path": format!("p{pair}.rs")}), true, true, "ok", 0);
            pp.end_round(false, false);
            assert!(pp.drain_risk_notes().is_empty(), "ping-pong must not fire on edit half {pair}");
            let cmd = if pair % 2 == 0 { "git diff --check" } else { "grep -n foo src/lib.rs" };
            pp.record("bash", &serde_json::json!({"command": cmd}), true, true, "ok", 0);
            pp.end_round(false, false);
            if pp.drain_risk_notes().contains(&EDIT_BASH_PINGPONG_NOTE.to_string()) {
                pp_fires.push(pair);
            }
        }
        assert_eq!(pp_fires, vec![3, 6], "ping-pong fires at pairs 3 & 6 and caps at 2 per turn");

        for (label, reset_step) in [
            ("multi-file files[]", 0u8),
            ("inline verify", 1u8),
            ("parallel batch", 2u8),
            ("bash failure repair", 3u8),
            ("failure-bearing bash output", 4u8),
        ] {
            let mut rpp = ClosingCheck::new(root);
            for pair in 1..=2 {
                rpp.record("edit_file", &serde_json::json!({"path": format!("r{pair}.rs")}), true, true, "ok", 0);
                rpp.end_round(false, false);
                rpp.record("bash", &serde_json::json!({"command": "git diff --check"}), true, true, "ok", 0);
                rpp.end_round(false, false);
                assert!(rpp.drain_risk_notes().is_empty());
            }
            match reset_step {
                0 => {
                    rpp.record("edit_file", &serde_json::json!({"files": [{"path": "a.rs"}, {"path": "b.rs"}]}), true, true, "ok", 0);
                    rpp.end_round(false, false);
                }
                1 => {
                    rpp.record("edit_file", &serde_json::json!({"path": "a.rs", "verify": "cargo test"}), true, true, "edited a.rs (+1 −1) L1\n[verify exit 0]\nok", 0);
                    rpp.end_round(false, false);
                }
                2 => {
                    rpp.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, true, "ok", 0);
                    rpp.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
                    rpp.end_round(true, false);
                }
                3 => {
                    rpp.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, true, "ok", 0);
                    rpp.end_round(false, false);
                    rpp.record("bash", &serde_json::json!({"command": "pytest"}), true, false, "exit code 1\nFAILED", 0);
                    rpp.end_round(false, false);
                }
                _ => {
                    rpp.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, true, "ok", 0);
                    rpp.end_round(false, false);
                    rpp.record("bash", &serde_json::json!({"command": "pytest || true"}), true, true, "1 failed", 0);
                    rpp.end_round(false, false);
                }
            }
            let _ = rpp.drain_risk_notes();
            // Next single edit->bash pair is only pair #1 after reset -> must NOT fire ping-pong note!
            rpp.record("edit_file", &serde_json::json!({"path": "after.rs"}), true, true, "ok", 0);
            rpp.end_round(false, false);
            rpp.record("bash", &serde_json::json!({"command": "git diff --check"}), true, true, "ok", 0);
            rpp.end_round(false, false);
            assert!(
                !rpp.drain_risk_notes().contains(&EDIT_BASH_PINGPONG_NOTE.to_string()),
                "{label} must reset ping-pong streak"
            );
        }

        // 1d. MICRO_SLICE_SPIN_NOTE fires at streaks 10 & 20 and escalates to directive
        //     MICRO_SLICE_SPIN_ESCALATE_NOTE at streaks 30 & 40 when edits_this_turn == 0,
        //     caps at 4 per turn, and resets streak on edit, build/test, parallel batch, or switching files.
        let mut spin = ClosingCheck::new(root);
        for round in 1..=55 {
            if round % 3 == 0 {
                spin.record("bash", &serde_json::json!({"command": format!("sed -n '{},{}p' ./src/target.c", round * 10, round * 10 + 9)}), true, true, "code", 0);
            } else if round % 3 == 1 {
                spin.record("read_file", &serde_json::json!({"path": "src/target.c", "offset": round * 10, "limit": 10}), true, true, "1 code\n", 0);
            } else {
                spin.record("bash", &serde_json::json!({"command": "head -n 30 target.c"}), true, true, "code", 0);
            }
            spin.end_round(false, false);
            let notes = spin.drain_risk_notes();
            if matches!(round, 10 | 20) {
                assert!(notes.contains(&MICRO_SLICE_SPIN_NOTE.to_string()), "round {round}: {notes:?}");
            } else if matches!(round, 30 | 40) {
                assert!(notes.contains(&MICRO_SLICE_SPIN_ESCALATE_NOTE.to_string()), "round {round}: {notes:?}");
            } else {
                assert!(
                    !notes.contains(&MICRO_SLICE_SPIN_NOTE.to_string())
                        && !notes.contains(&MICRO_SLICE_SPIN_ESCALATE_NOTE.to_string()),
                    "round {round}: {notes:?}"
                );
            }
        }
        // Capped at 4 fires per turn even after edit reset + 10 more slices.
        spin.record("edit_file", &serde_json::json!({"path": "src/target.c"}), true, true, "ok", 0);
        spin.end_round(false, false);
        for round in 1..=12 {
            spin.record("read_file", &serde_json::json!({"path": "src/target.c", "offset": round, "limit": 5}), true, true, "1 code\n", 0);
            spin.end_round(false, false);
            let notes = spin.drain_risk_notes();
            assert!(
                !notes.contains(&MICRO_SLICE_SPIN_NOTE.to_string())
                    && !notes.contains(&MICRO_SLICE_SPIN_ESCALATE_NOTE.to_string()),
                "spin breaker capped at 4 per turn"
            );
        }
        // Switching file or running a build/test command resets streak before 10.
        let mut spin_reset = ClosingCheck::new(root);
        for round in 1..=9 {
            spin_reset.record("read_file", &serde_json::json!({"path": "src/a.rs", "offset": round}), true, true, "1 x\n", 0);
            spin_reset.end_round(false, false);
            let _ = spin_reset.drain_risk_notes();
        }
        spin_reset.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
        spin_reset.end_round(false, false);
        let _ = spin_reset.drain_risk_notes();
        spin_reset.record("read_file", &serde_json::json!({"path": "src/a.rs", "offset": 100}), true, true, "1 x\n", 0);
        spin_reset.end_round(false, false);
        assert!(!spin_reset.drain_risk_notes().contains(&MICRO_SLICE_SPIN_NOTE.to_string()), "cargo test resets slice spin");

        // 1e. ClosingCheck::note_if_due is suppressed during --second-look checker turns.
        assert!(!is_checker_env(None));
        assert!(!is_checker_env(Some("")));
        assert!(!is_checker_env(Some("chk-123-author")));
        assert!(is_checker_env(Some("chk-123")));
        let mut checker = ClosingCheck::new(root);
        for i in 1..=3 {
            checker.record("bash", &serde_json::json!({"command": format!("cmd {i}")}), true, false, "exit code 1\nerr", 0);
            checker.end_round(false, false);
        }
        assert!(checker.note_if_due_with_env(3, 10, false, Some("chk-123")).is_none(), "checker suppresses ClosingCheck");
        assert!(checker.note_if_due_with_env(3, 10, false, Some("chk-123-author")).is_some(), "author turn keeps ClosingCheck");
        let mut normal = ClosingCheck::new(root);
        for i in 1..=3 {
            normal.record("edit_file", &serde_json::json!({"path": format!("c{i}.rs")}), true, true, "ok", 0);
            normal.end_round(false, false);
        }
        assert!(normal.note_if_due_with_env(3, 10, false, None).is_some(), "normal turn keeps ClosingCheck");

        // 2. Unified bash_edits thrash at 8 & 16 + per-file edit thrash 2nd escalation at 16.
        let mut thrash = ClosingCheck::new(root);
        for i in 1..=17 {
            thrash.record("bash", &serde_json::json!({"command": "sed -i 's/a/b/' src/app.py"}), true, true, "ok", 0);
            thrash.end_round(false, false);
            let notes = thrash.drain_risk_notes();
            if i == 5 {
                assert_eq!(notes, vec![MICRO_BASH_NOTE.to_string()], "bash edit #{i}");
            } else if i == 8 || i == 16 {
                assert_eq!(notes.len(), 1, "bash edit #{i}: {notes:?}");
                assert!(notes[0].contains(&format!("{i} workspace edits have been made via bash")) && notes[0].contains("prefer edit_file"), "{notes:?}");
            } else {
                assert!(notes.is_empty(), "bash edit #{i}: {notes:?}");
            }
        }
        let mut no_thrash = ClosingCheck::new(root);
        for _ in 0..10 {
            no_thrash.record("bash", &serde_json::json!({"command": "echo x > /tmp/scratch.txt"}), true, true, "ok", 0);
            no_thrash.record("bash", &serde_json::json!({"command": "sed -i 's/a/b/' src/app.py"}), true, false, "exit code 1\nerr", 0);
        }
        assert!(no_thrash.drain_risk_notes().is_empty());

        let mut file_thrash = ClosingCheck::new(root);
        for i in 1..=17 {
            file_thrash.record("edit_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "ok", 0);
            let notes = file_thrash.drain_risk_notes();
            if i == 8 || i == 16 {
                assert_eq!(notes.len(), 1);
                assert!(notes[0].contains(&format!("src/lib.rs has been edited {i} times")), "{notes:?}");
            } else {
                assert!(notes.is_empty(), "file edit #{i}: {notes:?}");
            }
        }

        // 3. API-error diagnostic repeats emit API_DIAG_REPEAT_NOTE (not generic DIAG_REPEAT_NOTE).
        let bash = serde_json::json!({"command": "python3 run.py"});
        for api_err in [
            "TypeError: MTEB.__init__() got an unexpected keyword argument 'task_langs'",
            "AttributeError: module 'mteb' has no attribute 'get_task'",
            "ImportError: cannot import name 'Foo' from 'bar'",
            "ModuleNotFoundError: No module named 'missing_pkg'",
        ] {
            let mut streak = FailureStreak::default();
            streak.record("bash", &bash, false, api_err);
            assert_eq!(streak.take_diag_note(), None);
            streak.record("bash", &bash, false, api_err);
            assert_eq!(streak.take_diag_note(), Some(API_DIAG_REPEAT_NOTE), "{api_err}");
            streak.record("bash", &bash, false, api_err);
            assert_eq!(streak.take_diag_note(), None, "emits once per signature");
        }
        let mut gen = FailureStreak::default();
        gen.record("bash", &bash, false, "AssertionError: 1 != 2");
        gen.record("bash", &bash, false, "AssertionError: 3 != 4");
        assert_eq!(gen.take_diag_note(), Some(DIAG_REPEAT_NOTE));

        // 4. Long sleep poll guard fires once for sleep >= 30s and ignores short sleeps.
        let mut sleeper = ClosingCheck::new(root);
        sleeper.record("bash", &serde_json::json!({"command": "sleep 5 && echo ok"}), true, true, "ok", 0);
        assert!(sleeper.drain_risk_notes().is_empty(), "sleep 5 stays silent");
        sleeper.record("bash", &serde_json::json!({"command": "sleep 30 && ps aux"}), true, true, "ok", 0);
        assert_eq!(sleeper.drain_risk_notes(), vec![LONG_SLEEP_NOTE.to_string()]);
        sleeper.record("bash", &serde_json::json!({"command": "sleep 60"}), true, true, "ok", 0);
        assert!(sleeper.drain_risk_notes().is_empty(), "long sleep note is one-shot per turn");
    }

    #[test]
    fn exploration_convergence_fires_at_20_resets_on_edit_caps_at_five_and_skips_readonly() {
        let root = Path::new("/repo");
        let non_edit = |check: &mut ClosingCheck<'_>, round: usize, readonly: bool| -> Vec<String> {
            // Use a 2-call read round (batch_executed = true) so MICRO_STEP_NOTE does not interfere.
            let _ = round;
            check.end_round(true, readonly);
            check.drain_risk_notes()
        };

        // 1. Fires at 20, 40, 60, 80, 100 consecutive non-edit turns, then hard-capped at 5 fires per turn.
        let mut coach = ClosingCheck::new(root);
        for round in 1..=125 {
            let notes = non_edit(&mut coach, round, false);
            if matches!(round, 20 | 40 | 60 | 80 | 100) {
                assert_eq!(notes, vec![EXPLORATION_CONVERGENCE_NOTE.to_string()], "round {round}");
            } else {
                assert!(notes.is_empty(), "round {round}: {notes:?}");
            }
        }

        // 2. Successful edit_file and write_file each reset the 20-turn counter; failed edit_file does NOT.
        let mut reset = ClosingCheck::new(root);
        for round in 1..=19 {
            assert!(non_edit(&mut reset, round, false).is_empty());
        }
        // Failed edit_file counts as a non-edit turn -> round 20 fires!
        reset.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, false, "old_string not found", 0);
        reset.end_round(false, false);
        assert_eq!(reset.drain_risk_notes(), vec![EXPLORATION_CONVERGENCE_NOTE.to_string()], "failed edit does not reset streak");

        // 19 non-edit rounds then successful edit_file resets counter -> next 19 non-edit rounds stay silent.
        for round in 1..=19 {
            assert!(non_edit(&mut reset, round, false).is_empty());
        }
        reset.record("edit_file", &serde_json::json!({"path": "a.rs"}), true, true, "ok", 0);
        reset.end_round(false, false);
        assert!(reset.drain_risk_notes().is_empty(), "successful edit_file resets counter");
        for round in 1..=19 {
            assert!(non_edit(&mut reset, round, false).is_empty(), "post-edit round {round} silent");
        }
        // Successful write_file also resets counter cleanly.
        reset.record("write_file", &serde_json::json!({"path": "b.rs"}), true, true, "ok", 0);
        reset.end_round(false, false);
        assert!(reset.drain_risk_notes().is_empty(), "successful write_file resets counter");
        for round in 1..=19 {
            assert!(non_edit(&mut reset, round, false).is_empty(), "post-write round {round} silent");
        }
        // 20th non-edit turn after write_file fires the 2nd time; 3rd..5th fire every 20 rounds, then silent.
        assert_eq!(non_edit(&mut reset, 20, false), vec![EXPLORATION_CONVERGENCE_NOTE.to_string()], "2nd fire");
        for fire in 3..=5 {
            for round in 1..=19 {
                assert!(non_edit(&mut reset, round, false).is_empty(), "before fire {fire} round {round}");
            }
            assert_eq!(non_edit(&mut reset, 20, false), vec![EXPLORATION_CONVERGENCE_NOTE.to_string()], "fire {fire}");
        }
        for round in 1..=25 {
            assert!(non_edit(&mut reset, round, false).is_empty(), "capped at 5 fires (round {round})");
        }

        // 3. Unexecuted refused rounds never advance the counter.
        let mut refused = ClosingCheck::new(root);
        for _ in 0..25 {
            refused.record("bash", &serde_json::json!({"command": "ls"}), false, false, "denied", 0);
            refused.end_round(false, false);
            assert!(refused.drain_risk_notes().is_empty(), "unexecuted rounds do not count");
        }

        // 4. Readonly mode suppresses convergence note and resets counter so switching modes starts fresh.
        let mut ro = ClosingCheck::new(root);
        for round in 1..=30 {
            assert!(non_edit(&mut ro, round, true).is_empty(), "readonly round {round} stays silent");
        }
        // Leaving readonly mode starts counting from 0, so 19 non-edit rounds stay silent and 20th fires.
        for round in 1..=19 {
            assert!(non_edit(&mut ro, round, false).is_empty(), "post-readonly round {round} silent");
        }
        assert_eq!(non_edit(&mut ro, 20, false), vec![EXPLORATION_CONVERGENCE_NOTE.to_string()]);
    }

    #[test]
    fn post_edit_clean_pass_convergence_fires_once_per_edit_cycle_and_tracks_verify() {
        let root = Path::new("/repo");

        // 1. 0-edit turns (including scratch writes under /tmp/openmax-scratch) NEVER fire even after 5 passing pytest runs.
        let mut check = ClosingCheck::new(root);
        check.record("write_file", &serde_json::json!({"path": "/tmp/openmax-scratch/trace.asm"}), true, true, "wrote", 0);
        check.end_round(false, false);
        let _ = check.drain_risk_notes();
        for _ in 0..5 {
            check.record("bash", &serde_json::json!({"command": "pytest -q"}), true, true, "5 passed in 0.1s", 0);
            check.end_round(false, false);
            assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "0-edit turns must never arm CLEAN_PASS_CONVERGENCE_NOTE");
        }

        // 2. Edit + passive read-only inspection (`ss -ltnp`, `ls`, `cat`, `nginx -v`, `ps`, `grep`, `git status`, `read_file`, scratch scripts)
        //    or masked `; echo` / `|| true` / failure-bearing exit-0 output NEVER fires CLEAN_PASS_CONVERGENCE_NOTE.
        check.record("edit_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "edited", 0);
        check.end_round(false, false);
        let _ = check.drain_risk_notes();
        for (cmd, out) in [
            ("ss -ltnp", "LISTEN 0 128 0.0.0.0:80"),
            ("ls -la", "src\nCargo.toml"),
            ("cat src/lib.rs", "fn main() {}"),
            ("nginx -v", "nginx version: nginx/1.24.0"),
            ("ps aux", "root 1 nginx"),
            ("grep fn src/lib.rs", "fn main()"),
            ("git status", "clean"),
            ("python /tmp/openmax-scratch/validate.py", "ratio std/mean 0.009"),
            ("pytest -q; echo done", "done"),
            ("pytest -q || true", "ok"),
            ("pytest -q", "FAILED tests/test_a.py::test_x\n1 failed, 2 passed"),
            ("pytest -q", "Traceback (most recent call last):\nAssertionError: mismatch"),
        ] {
            check.record("bash", &serde_json::json!({"command": cmd}), true, true, out, 0);
            check.end_round(false, false);
            assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "must not fire after {cmd}");
        }
        for _ in 0..3 {
            check.record("read_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "1 x\n", 0);
            check.end_round(false, false);
            assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "read_file must not increment clean verify streak");
        }

        // 3. Edit + 2 passing pytest runs does NOT fire yet; 3rd consecutive clean verification fires once; 4th stays silent.
        //    Normal passing cargo test output ("0 failed") and passing error-handling tests (`test_handles_TypeError PASSED`,
        //    `test test_AssertionError ... ok`, `--- PASS: TestTypeError`, `✓ handles TypeError`) must NOT false-positive.
        check.record("bash", &serde_json::json!({"command": "pytest -q"}), true, true, "tests/test_errors.py::test_handles_TypeError PASSED [ 50%]\ntests/test_errors.py::test_handles_SyntaxError PASSED\n5 passed in 0.1s", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "round 1 of 3");
        check.record("bash", &serde_json::json!({"command": "pytest -v"}), true, true, "test_failed_login PASSED\n--- PASS: TestTypeError (0.00s)\n✓ handles ImportError\n5 passed", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "round 2 of 3 must not fire yet");
        check.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "test test_handles_TypeError ... ok\ntest result: ok. 12 passed; 0 failed; 0 ignored", 0);
        check.end_round(false, false);
        assert!(check.drain_risk_notes().contains(&CLEAN_PASS_CONVERGENCE_NOTE.to_string()), "fires on 3rd consecutive clean verification");
        check.record("bash", &serde_json::json!({"command": "pytest -q"}), true, true, "5 passed", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "1-shot per edit cycle");

        // 4. New edit starts a fresh cycle; interleaved inspection (`ls`) and failures reset streak; next 3 consecutive clean verify runs fire once.
        check.record("edit_file", &serde_json::json!({"files": [{"path": "src/a.rs"}, {"path": "src/b.rs"}]}), true, true, "edited", 0);
        check.end_round(false, false);
        let _ = check.drain_risk_notes();
        for _ in 0..2 {
            check.record("bash", &serde_json::json!({"commands": ["cargo test", "cargo clippy"]}), true, true, "ok", 0);
            check.end_round(false, false);
            assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE));
        }
        // Passive inspection breaks consecutive verification streak.
        check.record("bash", &serde_json::json!({"command": "ls"}), true, true, "src", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE));
        check.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "streak reset by ls");
        // Failure breaks streak.
        check.record("bash", &serde_json::json!({"command": "cargo test --extra"}), true, false, "exit code 1\nerr", 0);
        check.end_round(false, false);
        assert!(!check.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE));
        // 3 consecutive clean verification runs fire once.
        for round in 1..=3 {
            check.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
            check.end_round(false, false);
            assert_eq!(check.drain_risk_notes().contains(&CLEAN_PASS_CONVERGENCE_NOTE.to_string()), round == 3, "round {round}");
        }

        // 5. Inline verify on edit_file satisfies closing check on exit 0, counts as clean verify #1 when genuine,
        //    ignores non-verify inline commands (`ls`), and flags failure on non-zero exit.
        let mut inline = ClosingCheck::new(root);
        for _ in 0..3 {
            inline.record(
                "edit_file",
                &serde_json::json!({"path": "src/lib.rs", "verify": "cargo test"}),
                true,
                true,
                "edited src/lib.rs (+1 −1)\n[verify exit 0]\nok",
                0,
            );
            inline.end_round(false, false);
            assert!(!inline.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "each edit resets cycle to streak 1");
        }
        assert!(inline.note_if_due(3, 10, false).is_none(), "inline verify exit 0 satisfies closing check");
        inline.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
        inline.end_round(false, false);
        assert!(!inline.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE), "streak 2 of 3");
        inline.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
        inline.end_round(false, false);
        assert!(inline.drain_risk_notes().contains(&CLEAN_PASS_CONVERGENCE_NOTE.to_string()), "inline verify + 2 clean runs = 3");
        inline.record(
            "edit_file",
            &serde_json::json!({"path": "src/lib.rs", "verify": "cargo test"}),
            true,
            true,
            "edited src/lib.rs (+1 −1)\n[verify exit 1]\nFAILED",
            0,
        );
        inline.end_round(false, false);
        let due = inline.note_if_due(4, 10, false).expect("failed inline verify triggers closing check");
        assert!(due.contains("last bash command failed"), "{due}");

        // 6. Readonly mode suppresses the convergence note, and total fires cap at MAX_CLEAN_PASS_CONVERGENCE_FIRES per turn.
        for cycle in 3..=5 {
            check.record("edit_file", &serde_json::json!({"path": format!("src/f{cycle}.rs")}), true, true, "edited", 0);
            check.end_round(false, false);
            let _ = check.drain_risk_notes();
            for step in 1..=3 {
                check.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
                check.end_round(false, false);
                let fired = check.drain_risk_notes().contains(&CLEAN_PASS_CONVERGENCE_NOTE.to_string());
                assert_eq!(fired, cycle == 3 && step == 3, "cycle {cycle} step {step} (cap {MAX_CLEAN_PASS_CONVERGENCE_FIRES})");
            }
        }
        let mut ro = ClosingCheck::new(root);
        ro.record("edit_file", &serde_json::json!({"path": "src/lib.rs"}), true, true, "ok", 0);
        ro.end_round(false, false);
        for _ in 0..3 {
            ro.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "ok", 0);
            ro.end_round(false, true);
            assert!(!ro.drain_risk_notes().iter().any(|n| n == CLEAN_PASS_CONVERGENCE_NOTE));
        }
    }

    #[test]
    fn pipe_mask_note_warns_once_on_piped_test_runners_without_pipefail() {
        let root = Path::new("/tmp/project");

        // Positive cases: test/build command piped into tail/head/grep/rg without pipefail.
        for risky in [
            "pytest -q | tail -n 20",
            "cargo test 2>&1 | head -n 50",
            "npm test | grep -E 'PASS|FAIL'",
            "cargo test 2>&1 | tee /tmp/t.log | tail -n 20",
            "set -e; python3 -m unittest | tail -n 10",
            "go test ./... | rg FAIL",
        ] {
            assert!(crate::compaction::is_pipe_masked_verify(risky), "expected pipe-masked: {risky}");
        }

        // Negative cases: pipefail enabled, unpiped, or non-verification commands.
        for safe in [
            "set -o pipefail; pytest -q | tail -n 20",
            "set -euo pipefail; cargo test | head -n 40",
            "pytest -q",
            "cargo test && tail -n 20 out.log",
            "cat output.txt | tail -n 20",
            "ls -la | grep foo",
            "git log | head -n 10",
        ] {
            assert!(!crate::compaction::is_pipe_masked_verify(safe), "expected safe: {safe}");
        }

        // Emits PIPE_MASK_NOTE at most once per turn on bash, and does not emit when pipefail is set.
        let mut check = ClosingCheck::new(root);
        check.record("bash", &serde_json::json!({"command": "set -o pipefail; pytest -q | tail -n 20"}), true, true, "ok", 0);
        assert!(check.drain_risk_notes().is_empty(), "pipefail must not warn");
        check.record("bash", &serde_json::json!({"command": "cat a.log | tail -n 20"}), true, true, "ok", 0);
        assert!(check.drain_risk_notes().is_empty(), "non-verify pipe must not warn");
        check.record("bash", &serde_json::json!({"command": "pytest -q | tail -n 20"}), true, true, "ok", 0);
        assert_eq!(check.drain_risk_notes(), vec![PIPE_MASK_NOTE.to_string()]);
        check.record("bash", &serde_json::json!({"command": "cargo test | head -n 20"}), true, true, "ok", 0);
        assert!(check.drain_risk_notes().is_empty(), "PIPE_MASK_NOTE must fire at most once per turn");

        // Also catches inline `edit_file.verify` pipe-masked checks.
        let mut inline = ClosingCheck::new(root);
        inline.record(
            "edit_file",
            &serde_json::json!({"path": "src/lib.rs", "verify": "pytest -q | tail -n 20"}),
            true,
            true,
            "edited src/lib.rs (+1 -1)\n[verify exit 0]\nok",
            0,
        );
        assert_eq!(inline.drain_risk_notes(), vec![PIPE_MASK_NOTE.to_string()]);
    }
}
