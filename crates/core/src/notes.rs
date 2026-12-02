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
pub(crate) const FALSIFICATION_NOTE: &str = "[harness: before finishing, run ONE fresh executable verification command (not a repeat of an earlier happy-path check) inline (e.g. `python3 -c` or a heredoc) or via a temporary script strictly under `/tmp/openmax-scratch/` — never creating or deleting check scripts in the repo or outside `/tmp/openmax-scratch/` — that programmatically asserts every quantitative constraint, output format, edge case, and error condition from the user's request against your actual files on disk, plus regression tests if present. Fix any failing assertion, then finish.]";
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

fn is_outside_meta(p: &Path) -> bool {
    let s = p.to_string_lossy();
    is_scratch(&s)
        || p.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(
                    ".openmax"
                        | ".agents"
                        | ".git"
                        | "__pycache__"
                        | ".pytest_cache"
                        | ".mypy_cache"
                        | ".ruff_cache"
                        | ".coverage"
                )
            )
        })
        || s.ends_with(".pyc")
        || s.ends_with(".pyo")
}

fn is_legitimately_empty_file(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        matches!(
            n,
            "__init__.py" | ".gitkeep" | ".keep" | ".nojekyll" | "py.typed"
        )
    })
}

fn is_missing_or_empty(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) => m.is_file() && m.len() == 0 && !is_legitimately_empty_file(p),
        Err(_) => true,
    }
}

fn no_falsify_from_env() -> bool {
    std::env::var("OPENMAX_NO_FALSIFY").ok().as_deref() == Some("1")
}

mod prompt_deliverables {
    use super::{is_meta, is_outside_meta, is_scratch};
    use std::path::{Path, PathBuf};

    pub(super) const MAX_DELIVERABLES: usize = 8;
    const LOOKBACK_BYTES: usize = 64;

    const STRONG_CUES: &str =
        "write|create|save|output|generate|produce|store|place|put|deliver|export|emit|script at|file at";
    const PASSIVE_REQUEST_MODALS: &str =
        "must be|should be|needs to be|need to be|has to be|have to be";
    const PASSIVE_PARTICIPLES: &str =
        "written|created|saved|generated|produced|stored|placed|delivered|exported|emitted";
    const INTERROGATIVE_DIAGNOSTIC_PREFIXES: &str =
        "why|what|which|how|where|does|do|did|is|are|can|check if|check why|check whether|explain|investigate|tell me";
    const DESCRIPTIVE_VERBS: &str =
        "writes|creates|saves|outputs|generates|produces|stores|places|puts|delivers|exports|emits|logs|prints|dumps|redirects|sends|appends|written|created|saved|generated|produced|stored|placed|delivered|exported|emitted";
    const OUTPUT_NOUN_PREFIXES: &str =
        "the|an|a|this|that|its|my|our|your|their|existing|previous|current|expected|actual|missing";
    const READ_CUES: &str =
        "read|reads|reading|from|parse|parses|parsing|load|loads|loading|inspect|inspects|inspecting|delete|deletes|deleting|remove|removes|removing|input";
    const NEGATION_CUES: &str =
        "do not|don't|dont|never|avoid|without|instead of|rather than|not create|not write|not save|not modify|not generate|not produce";
    const EXAMPLE_CUES: &str = "e.g.|e.g,|for example|such as";
    const ROUTE_CUES: &str = "endpoint|route|url|uri";
    const HTTP_VERBS: &str = "GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS";
    const NON_DEST_TO_PREFIXES: &str =
        "how to|compare to|similar to|equal to|connect to|listen to|refer to|link to|symlink to|due to|prior to|according to|relative to|point to|points to|pointing to";

    fn whitespace_tokens(s: &str) -> impl Iterator<Item = (usize, &str)> {
        let mut i = 0;
        std::iter::from_fn(move || {
            while i < s.len() {
                let ch = s[i..].chars().next()?;
                if ch.is_whitespace() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i >= s.len() {
                return None;
            }
            let start = i;
            while i < s.len() {
                let ch = s[i..].chars().next()?;
                if ch.is_whitespace() {
                    break;
                }
                i += ch.len_utf8();
            }
            Some((start, &s[start..i]))
        })
    }

    fn is_word_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    }

    fn last_phrase_pos(haystack: &str, phrase: &str) -> Option<usize> {
        let mut last = None;
        let mut from = 0;
        while let Some(rel) = haystack[from..].find(phrase) {
            let pos = from + rel;
            let end = pos + phrase.len();
            let left_ok = pos == 0 || !haystack[..pos].chars().next_back().is_some_and(is_word_char);
            let right_ok = end == haystack.len() || !haystack[end..].chars().next().is_some_and(is_word_char);
            if left_ok && right_ok {
                last = Some(pos);
            }
            from = pos + phrase.len();
        }
        last
    }

    fn ends_with_phrase(haystack: &str, phrase: &str) -> bool {
        let Some(prefix) = haystack.strip_suffix(phrase) else {
            return false;
        };
        prefix.is_empty() || !prefix.chars().next_back().is_some_and(is_word_char)
    }

    fn starts_with_phrase(haystack: &str, phrase: &str) -> bool {
        let Some(rest) = haystack.strip_prefix(phrase) else {
            return false;
        };
        rest.is_empty() || !rest.chars().next().is_some_and(is_word_char)
    }

    fn clause_start_before(s: &str, pos: usize) -> usize {
        let prefix = &s[..pos];
        let mut cut = 0;
        for sep in [
            "\n\n", ". ", ".\n", ".\r", "? ", "?\n", "?\r", "! ", "!\n", "!\r", "; ", ";\n", ";\r",
        ] {
            if let Some(p) = prefix.rfind(sep) {
                cut = cut.max(p + sep.len());
            }
        }
        for sep in ["\n- ", "\n* ", "\n• ", "\n#"] {
            if let Some(p) = prefix.rfind(sep) {
                cut = cut.max(p + 1);
            }
        }
        cut
    }

    fn clause_end_after(prompt: &str, raw_tok: &str, tok_end: usize) -> usize {
        let tok_trim = raw_tok.trim_end_matches(['`', '\'', '"', ')', ']', '}']);
        if tok_trim.ends_with(['?', '.', '!', ';']) {
            return tok_end;
        }
        let rest = &prompt[tok_end..];
        let mut limit = rest.len();
        for sep in ["\n\n", "\n- ", "\n* ", "\n• ", "\n#"] {
            if let Some(p) = rest.find(sep) {
                limit = limit.min(p);
            }
        }
        let scan = &rest[..limit];
        for (i, ch) in scan.char_indices() {
            if matches!(ch, '?' | '.' | '!' | ';') {
                let after = scan[i + ch.len_utf8()..]
                    .trim_start_matches(['`', '\'', '"', ')', ']', '}']);
                if after.is_empty() || after.starts_with(char::is_whitespace) {
                    return tok_end + i + ch.len_utf8();
                }
            }
        }
        tok_end + limit
    }

    fn strip_clause_lead(s: &str) -> &str {
        let mut cur = s.trim_start();
        loop {
            let prev = cur;
            cur = cur.trim_start_matches(|c: char| {
                c.is_whitespace()
                    || matches!(c, '-' | '*' | '•' | '>' | '#' | '"' | '\'' | '`' | '(')
            });
            let digits = cur.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 {
                if let Some(rest) = cur[digits..]
                    .strip_prefix(". ")
                    .or_else(|| cur[digits..].strip_prefix(") "))
                {
                    cur = rest.trim_start();
                }
            }
            if cur == prev {
                break;
            }
        }
        cur
    }

    fn is_interrogative_or_diagnostic_clause(full_clause: &str) -> bool {
        let trimmed_end = full_clause
            .trim_end()
            .trim_end_matches(['`', '\'', '"', ')', ']', '}']);
        if trimmed_end.ends_with('?') {
            return true;
        }
        let lead = strip_clause_lead(full_clause).to_ascii_lowercase();
        let matches_prefix = |s: &str| {
            INTERROGATIVE_DIAGNOSTIC_PREFIXES
                .split('|')
                .any(|p| starts_with_phrase(s, p))
        };
        if matches_prefix(&lead) {
            return true;
        }
        lead.strip_prefix("please")
            .filter(|r| r.starts_with(char::is_whitespace) || r.starts_with(','))
            .is_some_and(|rest| {
                matches_prefix(rest.trim_start_matches(|c: char| c.is_whitespace() || c == ','))
            })
    }

    fn last_passive_request_pos(haystack: &str) -> Option<usize> {
        let mut last = None;
        for modal in PASSIVE_REQUEST_MODALS.split('|') {
            let mut from = 0;
            while let Some(rel) = haystack[from..].find(modal) {
                let pos = from + rel;
                let after_modal = pos + modal.len();
                let left_ok =
                    pos == 0 || !haystack[..pos].chars().next_back().is_some_and(is_word_char);
                if left_ok && haystack[after_modal..].starts_with(char::is_whitespace) {
                    let rest = haystack[after_modal..].trim_start();
                    if PASSIVE_PARTICIPLES
                        .split('|')
                        .any(|p| starts_with_phrase(rest, p))
                    {
                        last = Some(last.map_or(pos, |l: usize| l.max(pos)));
                    }
                }
                from = after_modal;
            }
        }
        last
    }

    fn last_strong_cue_pos(haystack: &str, allow_descriptive_output: bool) -> Option<usize> {
        let mut best = last_passive_request_pos(haystack);
        for cue in STRONG_CUES.split('|') {
            if cue == "output" {
                let mut from = 0;
                while let Some(rel) = haystack[from..].find(cue) {
                    let pos = from + rel;
                    let end = pos + cue.len();
                    let left_ok = pos == 0
                        || !haystack[..pos].chars().next_back().is_some_and(is_word_char);
                    let right_ok = end == haystack.len()
                        || !haystack[end..].chars().next().is_some_and(is_word_char);
                    if left_ok && right_ok {
                        let before = haystack[..pos].trim_end();
                        let noun_det = OUTPUT_NOUN_PREFIXES
                            .split('|')
                            .any(|p| ends_with_phrase(before, p));
                        let desc_before = !allow_descriptive_output
                            && DESCRIPTIVE_VERBS
                                .split('|')
                                .any(|v| ends_with_phrase(before, v));
                        if !noun_det && !desc_before {
                            best = Some(best.map_or(pos, |b| b.max(pos)));
                        }
                    }
                    from = end;
                }
            } else if let Some(pos) = last_phrase_pos(haystack, cue) {
                best = Some(best.map_or(pos, |b| b.max(pos)));
            }
        }
        best
    }

    fn slice_back_bytes(s: &str, end: usize, max_bytes: usize) -> &str {
        let mut start = end.saturating_sub(max_bytes);
        while start < end && !s.is_char_boundary(start) {
            start += 1;
        }
        &s[start..end]
    }

    fn trailing_dest_prep_pos(window_lower: &str) -> Option<usize> {
        let tail = window_lower
            .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '\'' | '"' | '`' | '('));
        if NON_DEST_TO_PREFIXES
            .split('|')
            .any(|bad| ends_with_phrase(tail, bad))
        {
            return None;
        }
        for pat in [
            "into the output file",
            "to the output file",
            "into the new file",
            "to the new file",
            "into the file",
            "to the file",
            "into file",
            "to file",
            "into",
            "to",
        ] {
            if ends_with_phrase(tail, pat) {
                return Some(tail.len() - pat.len());
            }
        }
        None
    }

    fn clean_candidate_token(raw: &str) -> Option<&str> {
        if raw.contains("://") || raw.starts_with('-') || raw.contains('@') {
            return None;
        }
        let trimmed_punct = raw.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if (trimmed_punct.starts_with('<') && trimmed_punct.ends_with('>'))
            || (trimmed_punct.starts_with('{') && trimmed_punct.ends_with('}'))
            || (trimmed_punct.starts_with('[') && trimmed_punct.ends_with(']'))
        {
            return None;
        }
        let mut s = raw;
        for _ in 0..2 {
            for wrap in ["**", "__", "`", "\"", "'"] {
                if let Some(inner) = s.strip_prefix(wrap).and_then(|x| x.strip_suffix(wrap)) {
                    s = inner;
                }
            }
            s = s.trim_start_matches(['`', '\'', '"', '(']);
            s = s.trim_end_matches(['`', '\'', '"', ')', '.', ',', ';', ':', '!', '?']);
        }
        (!s.is_empty()).then_some(s)
    }

    fn is_known_extensionless_file(name: &str) -> bool {
        "Makefile|Dockerfile|Containerfile|Justfile|Procfile|Vagrantfile|Gemfile|Rakefile"
            .split('|')
            .any(|k| k == name)
    }

    fn has_plausible_extension(filename: &str) -> bool {
        let Some((stem, ext)) = filename.rsplit_once('.') else {
            return false;
        };
        if stem.is_empty() || stem.ends_with('.') || ext.is_empty() || ext.len() > 8 {
            return false;
        }
        if !ext.bytes().all(|b| b.is_ascii_alphanumeric())
            || !ext.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return false;
        }
        let ext_low = ext.to_ascii_lowercase();
        if "com|org|net|edu|gov|mil|int|io|ai|co|uk|de|fr|jp|cn"
            .split('|')
            .any(|t| t == ext_low)
        {
            return false;
        }
        if stem.len() == 1
            && ext.len() == 1
            && !matches!(ext_low.as_str(), "c" | "h" | "r" | "s" | "m")
        {
            return false;
        }
        if ext.len() >= 2
            && ext.as_bytes()[0].is_ascii_uppercase()
            && ext[1..].bytes().any(|b| b.is_ascii_lowercase())
        {
            return false;
        }
        true
    }

    fn is_common_file_ext(ext: &str) -> bool {
        const EXTS: &str = "py|rs|js|mjs|cjs|ts|tsx|jsx|json|jsonl|ndjson|txt|md|markdown|rst|csv|tsv|yaml|yml|toml|ini|cfg|conf|xml|html|htm|css|scss|sass|less|sh|bash|zsh|fish|vim|sql|c|h|cc|cpp|cxx|hpp|hh|go|java|kt|scala|rb|pl|pm|php|lua|r|swift|ex|exs|erl|hs|ml|mli|zig|nim|dart|jl|awk|sed|tex|bib|pdf|png|jpg|jpeg|gif|svg|webp|bmp|ico|wav|mp3|mp4|tar|gz|tgz|bz2|xz|zip|7z|whl|so|dylib|dll|wasm|bin|dat|db|sqlite|sqlite3|parquet|npy|npz|pt|pth|onnx|h5|hdf5|pkl|pickle|pem|crt|key|pub|lock|diff|patch|out|log|proto|graphql|gql|tf|hcl|nix|cmake|mk|docx|xlsx|pptx";
        let low = ext.to_ascii_lowercase();
        EXTS.split('|').any(|e| e == low)
    }

    fn validate_and_resolve(tok: &str, root_canon: &Path) -> Option<(PathBuf, String, bool)> {
        if tok.is_empty() || tok.len() > 240 || tok.ends_with('/') {
            return None;
        }
        if tok.contains("..")
            || tok.contains("//")
            || tok.chars().any(|c| {
                matches!(
                    c,
                    '*' | '?'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | '$'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '\\'
                        | '"'
                        | '\''
                        | '`'
                        | '='
                        | ':'
                ) || c.is_control()
            })
            || is_scratch(tok)
        {
            return None;
        }
        let is_abs = tok.starts_with('/');
        let norm = if is_abs {
            tok
        } else {
            tok.trim_start_matches("./")
        };
        if norm.is_empty() {
            return None;
        }
        let comps: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        if comps.iter().any(|c| {
            c.is_empty()
                || *c == "."
                || *c == ".."
                || !c
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        }) {
            return None;
        }
        let filename = *comps.last()?;
        if filename.starts_with('-') || filename.ends_with('.') {
            return None;
        }
        if is_abs {
            if comps.len() < 2
                || matches!(comps[0], "proc" | "dev" | "sys")
                || norm.starts_with("/path/to/")
            {
                return None;
            }
            if !has_plausible_extension(filename) && !is_known_extensionless_file(filename) {
                return None;
            }
            let p = PathBuf::from(norm);
            if is_outside_meta(&p) {
                return None;
            }
            let needs_strong_cue = matches!(comps[0], "usr" | "bin" | "sbin" | "lib" | "lib64");
            Some((p, norm.to_string(), needs_strong_cue))
        } else {
            if norm.starts_with("path/to/") || is_meta(norm) {
                return None;
            }
            if comps.len() >= 2 {
                if !has_plausible_extension(filename) && !is_known_extensionless_file(filename) {
                    return None;
                }
            } else if !is_known_extensionless_file(filename) {
                let low = filename.to_ascii_lowercase();
                if matches!(
                    low.as_str(),
                    "console.log" | "sys.out" | "sys.err" | "std.out" | "std.err"
                ) {
                    return None;
                }
                let (stem, ext) = filename.rsplit_once('.')?;
                if stem.is_empty() || !is_common_file_ext(ext) {
                    return None;
                }
            }
            Some((root_canon.join(norm), norm.to_string(), false))
        }
    }

    pub(super) fn extract(prompt: &str, root_canon: &Path) -> Vec<(PathBuf, String)> {
        let prompt = prompt
            .split_once(crate::prompt::NOTE_SEPARATOR)
            .map_or(prompt, |(head, _)| head);
        let mut out = Vec::new();
        for (start, raw_tok) in whitespace_tokens(prompt) {
            let Some(tok) = clean_candidate_token(raw_tok) else {
                continue;
            };
            let Some((resolved, display, needs_strong_cue)) = validate_and_resolve(tok, root_canon)
            else {
                continue;
            };
            // Check unclamped short prefix for examples ("e.g.", "for example") and HTTP method/route markers.
            let near_raw = slice_back_bytes(prompt, start, 28);
            let near_trim = near_raw.trim_end();
            if HTTP_VERBS.split('|').any(|v| ends_with_phrase(near_trim, v)) {
                continue;
            }
            let near_low = near_raw.to_ascii_lowercase();
            if EXAMPLE_CUES.split('|').any(|c| near_low.contains(c))
                || ROUTE_CUES
                    .split('|')
                    .any(|c| last_phrase_pos(&near_low, c).is_some())
            {
                continue;
            }
            let tok_end = start + raw_tok.len();
            let c_start = clause_start_before(prompt, start);
            let c_end = clause_end_after(prompt, raw_tok, tok_end);
            if is_interrogative_or_diagnostic_clause(&prompt[c_start..c_end]) {
                continue;
            }
            let clause_prefix_low = prompt[c_start..start].to_ascii_lowercase();
            let clause_has_imperative = last_strong_cue_pos(&clause_prefix_low, false).is_some();
            let mut win_start = start.saturating_sub(LOOKBACK_BYTES).max(c_start);
            while win_start < start && !prompt.is_char_boundary(win_start) {
                win_start += 1;
            }
            let clause_low = prompt[win_start..start].to_ascii_lowercase();
            if NEGATION_CUES
                .split('|')
                .any(|neg| last_phrase_pos(&clause_low, neg).is_some())
            {
                continue;
            }
            let tail_trim = clause_low
                .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '('));
            if ends_with_phrase(tail_trim, "not") {
                continue;
            }
            let strong_pos = last_strong_cue_pos(&clause_low, clause_has_imperative);
            let prep_pos = if needs_strong_cue {
                None
            } else {
                trailing_dest_prep_pos(&clause_low).filter(|_| {
                    clause_has_imperative
                        || !DESCRIPTIVE_VERBS
                            .split('|')
                            .any(|v| last_phrase_pos(&clause_prefix_low, v).is_some())
                })
            };
            let Some(cue_pos) = strong_pos.into_iter().chain(prep_pos).max() else {
                continue;
            };
            let read_pos = READ_CUES
                .split('|')
                .filter_map(|rc| {
                    let pos = last_phrase_pos(&clause_low, rc)?;
                    if rc == "from" && clause_low[pos..].starts_with("from scratch") {
                        return None;
                    }
                    Some(pos)
                })
                .max();
            if read_pos.is_some_and(|rp| rp > cue_pos) {
                continue;
            }
            out.push((resolved, display));
        }
        out
    }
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
    edit_counts: HashMap<PathBuf, usize>,
    loop_nudged: HashSet<PathBuf>,
    expected_deliverables: Vec<(PathBuf, String)>,
    daemons: Vec<Daemon>,
    executed_rounds: usize,
    round_executed: bool,
    edit_cycle: u32,
    asked_cycle: Option<u32>,
    asked_failure: bool,
    asked_daemon: bool,
    asked_deliverable: bool,
    asked_falsification: bool,
    emitted_count: u8,
    edited_after_bash: bool,
    last_bash_failed: bool,
    had_passing_bash: bool,
    had_bash: bool,
    had_any_failure: bool,
}

enum ClosingNoteKind {
    Core,
    Deliverable,
    Falsification,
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

    pub(crate) fn observe_prompt(&mut self, prompt: &str) {
        let mut seen: HashSet<PathBuf> = self
            .st
            .expected_deliverables
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        let before = self.st.expected_deliverables.len();
        for (resolved, display) in prompt_deliverables::extract(prompt, &self.root_canon) {
            if self.st.expected_deliverables.len() >= prompt_deliverables::MAX_DELIVERABLES {
                break;
            }
            // Only record paths absent on disk at t = 0 to prevent false positives on existing inputs or Q&A.
            if !resolved.exists() && seen.insert(resolved.clone()) {
                self.st.expected_deliverables.push((resolved, display));
            }
        }
        if self.st.expected_deliverables.len() > before {
            self.st.asked_deliverable = false;
        }
    }

    pub(crate) fn take_loop_hint(&mut self) -> Option<String> {
        let (path, count) = self
            .st
            .edit_counts
            .iter()
            .filter(|(p, &count)| count >= 5 && !self.st.loop_nudged.contains(*p))
            .max_by(|(pa, ca), (pb, cb)| ca.cmp(cb).then_with(|| pb.cmp(pa)))
            .map(|(p, &c)| (p.clone(), c))?;
        self.st.loop_nudged.insert(path.clone());
        let display_name = path
            .strip_prefix(&self.root_canon)
            .or_else(|_| path.strip_prefix(self.project_root))
            .unwrap_or(&path)
            .display();
        Some(format!(
            "[harness: {display_name} has been edited {count} times without a passing verification. Step back, re-check your root assumptions, or isolate a minimal reproducer before editing again.]"
        ))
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
        self.st.edit_counts.clear();
        self.st.loop_nudged.clear();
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
                let tracked = match rel {
                    Some(r) if !is_meta(&r) => {
                        let j = self.root_canon.join(r);
                        Some(std::fs::canonicalize(&j).unwrap_or(j))
                    }
                    None if Path::new(raw).is_absolute() => {
                        let raw_path = Path::new(raw);
                        let p = std::fs::canonicalize(raw_path)
                            .unwrap_or_else(|_| raw_path.to_path_buf());
                        (!is_outside_meta(raw_path) && !is_outside_meta(&p)).then_some(p)
                    }
                    _ => None,
                };
                if let Some(p) = tracked {
                    self.st.mutated.insert(p.clone(), file_stamp(&p, true));
                    *self.st.edit_counts.entry(p).or_insert(0) += 1;
                    mutated = true;
                }
            }
            if mutated {
                (self.st.edit_cycle, self.st.edited_after_bash) =
                    (self.st.edit_cycle.saturating_add(1), true);
            }
            if crate::tools::verify_command(args).is_some() {
                if output.contains("\n[verify exit 0]\n") || output.ends_with("\n[verify exit 0]") {
                    self.st.had_bash = true;
                    self.mark_verified();
                } else if output
                    .split_once("\n[verify ")
                    .is_some_and(|(_, r)| !r.starts_with("skipped:"))
                {
                    self.st.had_bash = true;
                    self.st.had_any_failure = true;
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
        self.st.had_bash = true;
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
                    *self.st.edit_counts.entry(p.clone()).or_insert(0) += 1;
                    changed = true;
                }
            }
            for p in snap
                .files
                .keys()
                .filter(|p| !after.contains_key(*p) && !p.exists())
            {
                self.st.mutated.insert(p.clone(), None);
                *self.st.edit_counts.entry(p.clone()).or_insert(0) += 1;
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
                self.st.had_any_failure = true;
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
        self.note_if_due_with_flags(iter, max, ro, env, no_falsify_from_env())
    }

    fn note_if_due_with_flags(
        &mut self,
        iter: usize,
        max: usize,
        ro: bool,
        env: Option<&str>,
        no_falsify: bool,
    ) -> Option<String> {
        let chk = env.is_some_and(|v| !v.is_empty() && !v.ends_with("-author"));
        if ro
            || chk
            || self.st.executed_rounds < 3
            || iter + 1 >= max
            || self.st.emitted_count >= 2
        {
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
        let failed_bash = s.last_bash_failed && !s.asked_failure;
        let acted = !s.mutated.is_empty() || s.had_bash;
        let missing_deliverables: Vec<&str> = if acted && !s.expected_deliverables.is_empty() {
            s.expected_deliverables
                .iter()
                .filter(|(p, _)| is_missing_or_empty(p))
                .map(|(_, disp)| disp.as_str())
                .collect()
        } else {
            Vec::new()
        };
        let dead_daemons: Vec<String> = if !s.daemons.is_empty() {
            s.daemons
                .iter()
                .filter(|d| proc_watch::alive_start(d.0) != Some(d.1))
                .map(|d| format!("{} (pid {})", d.2, d.0))
                .collect()
        } else {
            Vec::new()
        };

        let (note, kind) = if unverified && s.edited_after_bash {
            (
                Some(UNVERIFIED_EDIT_NOTE.into()),
                Some(ClosingNoteKind::Core),
            )
        } else if failed_bash {
            (Some(FAILING_BASH_NOTE.into()), Some(ClosingNoteKind::Core))
        } else if unverified {
            (
                Some(UNVERIFIED_EDIT_NOTE.into()),
                Some(ClosingNoteKind::Core),
            )
        } else if !s.asked_deliverable && !missing_deliverables.is_empty() {
            (
                Some(format!(
                    "[harness: expected output file(s) mentioned in the request are missing or empty on disk: {}. Create and verify them before finishing.]",
                    missing_deliverables.join(", ")
                )),
                Some(ClosingNoteKind::Deliverable),
            )
        } else if !s.asked_daemon && !dead_daemons.is_empty() {
            (
                Some(format!(
                    "[harness: background process(es) started in this session are no longer running: {}. Check whether the service crashed or should be restarted before finishing.]",
                    dead_daemons.join(", ")
                )),
                Some(ClosingNoteKind::Core),
            )
        } else if !no_falsify
            && !s.asked_falsification
            && s.executed_rounds >= 8
            && !s.mutated.is_empty()
            && !dirty
            && !s.last_bash_failed
            && missing_deliverables.is_empty()
            && dead_daemons.is_empty()
            && (s.edit_cycle >= 2 || s.mutated.len() >= 2 || s.had_any_failure)
        {
            (
                Some(FALSIFICATION_NOTE.into()),
                Some(ClosingNoteKind::Falsification),
            )
        } else {
            (None, None)
        };

        if let Some(kind) = kind {
            match kind {
                ClosingNoteKind::Core => {
                    (s.asked_cycle, s.asked_failure, s.asked_daemon) =
                        (Some(s.edit_cycle), true, true);
                }
                ClosingNoteKind::Deliverable => {
                    s.asked_deliverable = true;
                }
                ClosingNoteKind::Falsification => {
                    s.asked_falsification = true;
                }
            }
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
        || {
            "Immediately run a short script or tool call to inspect, compute, or edit instead of deriving in thought, or give your final answer now."
                .into()
        },
        |r| {
            format!(
                "The next reply may be up to {r} tokens: immediately run a short script or tool call to inspect, compute, or edit instead of deriving in thought, or give your final answer now."
            )
        },
    );
    format!("[reply cut: reasoning hit max_tokens ({max}) repeatedly without emitting a tool call, so the circular thought was not retained. {next}]")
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
        let mut asked = false;
        let loop_with_room = continuation_note(
            true,
            &mut asked,
            16_384,
            CutKind::Thought,
            Some(32_768),
            false,
            true,
        );
        assert_eq!(loop_with_room, thought_loop_note(16_384, Some(32_768)));
        assert!(
            loop_with_room.contains("circular thought was not retained")
                && loop_with_room.contains("32768 tokens")
                && loop_with_room.contains("short script or tool call"),
            "{loop_with_room}"
        );
        let loop_no_room = thought_loop_note(16_384, None);
        assert!(
            loop_no_room.contains("circular thought was not retained")
                && loop_no_room.contains("Immediately run a short script or tool call"),
            "{loop_no_room}"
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

    #[test]
    fn closing_check_tracks_outside_root_absolute_edits_and_excludes_meta_and_scratch() {
        let proj = temp_ws("out-proj");
        let outside = temp_ws("out-host");
        let target = outside.join("solution.py");
        std::fs::write(&target, "print('v1')\n").unwrap();

        let mut cc = ClosingCheck::new(&proj);
        bump_rounds(&mut cc, 3);
        let mutated = cc.record(
            "write_file",
            &serde_json::json!({"path": target.to_string_lossy()}),
            true,
            true,
            "wrote",
            None,
        );
        assert!(mutated, "outside-root absolute write must be tracked");
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );

        // Passing non-trivial bash verifies the outside-root file too.
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "python3 /app/test.py"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "python3 /app/test.py"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());

        // Subsequent bash overwrite of the tracked outside-root file is caught by SHA-256 diff.
        let pre2 = cc.before_bash("bash", &serde_json::json!({"command": "echo v2 > out"}));
        std::fs::write(&target, "print('v2')\n").unwrap();
        assert!(cc.record(
            "bash",
            &serde_json::json!({"command": "echo v2 > out"}),
            true,
            true,
            "",
            pre2,
        ));
        assert_eq!(
            cc.note_if_due_with_env(5, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );

        // Outside-root metadata (.git, .openmax) and scratch remain excluded.
        std::fs::create_dir_all(outside.join(".git")).unwrap();
        std::fs::create_dir_all(outside.join(".openmax")).unwrap();
        let git_cfg = outside.join(".git/config");
        let omx_cfg = outside.join(".openmax/settings.json");
        std::fs::write(&git_cfg, "[core]\n").unwrap();
        std::fs::write(&omx_cfg, "{}\n").unwrap();
        let mut cc2 = ClosingCheck::new(&proj);
        bump_rounds(&mut cc2, 3);
        cc2.record(
            "write_file",
            &serde_json::json!({"path": git_cfg.to_string_lossy()}),
            true,
            true,
            "ok",
            None,
        );
        cc2.record(
            "edit_file",
            &serde_json::json!({"path": omx_cfg.to_string_lossy()}),
            true,
            true,
            "ok",
            None,
        );
        cc2.record(
            "write_file",
            &serde_json::json!({"path": "/tmp/openmax-scratch/scratch.py"}),
            true,
            true,
            "ok",
            None,
        );
        assert!(cc2.st.mutated.is_empty());
        assert!(cc2.note_if_due_with_env(3, 20, false, None).is_none());

        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn closing_check_deliverable_gate_catches_missing_and_empty_targets_once() {
        let proj = temp_ws("deliv-proj");
        let outside = temp_ws("deliv-out");
        let abs_out = outside.join("solution.py");
        let abs_str = abs_out.to_string_lossy().into_owned();
        let prompt = format!(
            "Create a script at `{abs_str}` and save the summary to `reports/summary.md`."
        );

        // Read-only round (no bash, no mutation) never triggers deliverable gate.
        let mut cc = ClosingCheck::new(&proj);
        cc.observe_prompt(&prompt);
        assert_eq!(cc.st.expected_deliverables.len(), 2);
        cc.record(
            "read_file",
            &serde_json::json!({"path": "README.md"}),
            true,
            true,
            "readme",
            None,
        );
        cc.end_round(false);
        assert!(
            cc.note_if_due_with_env(1, 20, false, None).is_none(),
            "read-only session must not trigger deliverable gate"
        );

        // After bash ran but still under 3 executed rounds, deliverable gate must NOT fire.
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "echo hi"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "echo hi"}),
            true,
            true,
            "hi",
            pre,
        );
        cc.end_round(false);
        assert!(
            cc.note_if_due_with_env(2, 20, false, None).is_none(),
            "deliverable gate must respect uniform executed_rounds >= 3 threshold"
        );

        // Once executed_rounds >= 3, missing deliverables bounce back ONCE.
        cc.end_round(true);
        let note = cc
            .note_if_due_with_env(3, 20, false, None)
            .expect("missing deliverables must fire once at executed_rounds >= 3");
        assert!(
            note.starts_with(
                "[harness: expected output file(s) mentioned in the request are missing or empty on disk: "
            ),
            "{note}"
        );
        assert!(note.contains(&abs_str), "{note}");
        assert!(note.contains("reports/summary.md"), "{note}");
        assert!(
            cc.note_if_due_with_env(4, 20, false, None).is_none(),
            "deliverable gate must cap at 1 emission"
        );

        // Empty (0-byte) non-sentinel deliverable still triggers once at executed_rounds >= 3.
        let mut cc_empty = ClosingCheck::new(&proj);
        cc_empty.observe_prompt(&format!("Write output to `{abs_str}`."));
        std::fs::write(&abs_out, "").unwrap();
        let pre = cc_empty.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc_empty.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            "",
            pre,
        );
        bump_rounds(&mut cc_empty, 3);
        let empty_note = cc_empty
            .note_if_due_with_env(3, 20, false, None)
            .expect("0-byte deliverable must trigger");
        assert!(empty_note.contains(&abs_str), "{empty_note}");

        // Non-empty deliverable passes cleanly.
        let mut cc_ok = ClosingCheck::new(&proj);
        let ok_target = outside.join("nonempty.json");
        let ok_str = ok_target.to_string_lossy().into_owned();
        cc_ok.observe_prompt(&format!("Save the JSON output into `{ok_str}`."));
        std::fs::write(&ok_target, "{\"ok\": true}\n").unwrap();
        cc_ok.record(
            "write_file",
            &serde_json::json!({"path": ok_str}),
            true,
            true,
            "wrote",
            None,
        );
        let pre = cc_ok.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc_ok.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            "",
            pre,
        );
        bump_rounds(&mut cc_ok, 3);
        assert!(cc_ok.note_if_due_with_env(3, 20, false, None).is_none());

        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn closing_check_deliverable_gate_qa_diagnostic_and_empty_sentinel_immunity() {
        let proj = temp_ws("deliv-qa-sentinel");
        let qa_and_diagnostic_prompts = [
            "Which function writes to data/cache.db?",
            "Check why the generated report.json is missing",
            "Check if out/summary.csv exists",
            "Why does the worker save state to state.json?",
            "What writes to out/result.txt?",
            "How does the parser generate reports/summary.md?",
            "Does the build output dist/bundle.js?",
            "Do we create logs/run.log?",
            "Did the job produce out/metrics.json?",
            "Is report.json created by this script?",
            "Are results saved to out/data.csv?",
            "Can the CLI emit artifacts/out.bin?",
            "Explain why the service outputs stats.json",
            "Investigate why the saved checkpoint.dat is empty",
            "Tell me which module writes to data/cache.db",
            "Please check why the created summary.md is stale",
            "The legacy worker writes to data/cache.db. Fix the crash in parser.py.",
            "The generated report.json is missing. Check parser.py.",
            "The script saves output to out/final.json. Fix the crash.",
            "Inspect the output report.json",
        ];
        for prompt in qa_and_diagnostic_prompts {
            let mut cc = ClosingCheck::new(&proj);
            cc.observe_prompt(prompt);
            assert!(
                cc.st.expected_deliverables.is_empty(),
                "Q&A/diagnostic/descriptive prompt must not extract deliverables for {prompt:?}: {:?}",
                cc.st.expected_deliverables
            );
            let pre = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
            cc.record(
                "bash",
                &serde_json::json!({"command": "pytest"}),
                true,
                true,
                "ok",
                pre,
            );
            bump_rounds(&mut cc, 3);
            assert!(
                cc.note_if_due_with_env(3, 20, false, None).is_none(),
                "must never fire on Q&A/diagnostic prompt: {prompt:?}"
            );
        }

        // Explicit modal passive request ("must be written") still extracts.
        let mut cc_modal = ClosingCheck::new(&proj);
        cc_modal.observe_prompt("The final summary must be written to reports/final.md.");
        assert_eq!(
            cc_modal
                .st
                .expected_deliverables
                .iter()
                .map(|(_, d)| d.as_str())
                .collect::<Vec<_>>(),
            vec!["reports/final.md"]
        );

        // Legitimately empty sentinel/package files: flagged when absent, immune when 0 bytes on disk.
        let sentinel_dir = proj.join("pkg");
        std::fs::create_dir_all(&sentinel_dir).unwrap();
        for name in ["__init__.py", ".gitkeep", ".keep", ".nojekyll", "py.typed"] {
            let p = sentinel_dir.join(name);
            assert!(
                is_missing_or_empty(&p),
                "absent sentinel {name} must still be flagged as missing"
            );
            std::fs::write(&p, "").unwrap();
            assert!(
                !is_missing_or_empty(&p),
                "0-byte sentinel {name} must be exempt from empty-file check"
            );
        }

        // End-to-end ClosingCheck with pkg/__init__.py: missing triggers, 0-byte passes cleanly.
        let init_dir = proj.join("mypkg");
        let init_path = init_dir.join("__init__.py");
        let mut cc_init = ClosingCheck::new(&proj);
        cc_init.observe_prompt("Create mypkg/__init__.py for the package.");
        assert_eq!(cc_init.st.expected_deliverables.len(), 1);
        let pre = cc_init.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc_init.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            "",
            pre,
        );
        bump_rounds(&mut cc_init, 3);
        let missing_note = cc_init
            .note_if_due_with_env(3, 20, false, None)
            .expect("absent mypkg/__init__.py must trigger deliverable gate");
        assert!(missing_note.contains("mypkg/__init__.py"), "{missing_note}");

        let mut cc_init_empty = ClosingCheck::new(&proj);
        cc_init_empty.observe_prompt("Create mypkg/__init__.py for the package.");
        std::fs::create_dir_all(&init_dir).unwrap();
        std::fs::write(&init_path, "").unwrap();
        let pre = cc_init_empty.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc_init_empty.record(
            "bash",
            &serde_json::json!({"command": "true"}),
            true,
            true,
            "",
            pre,
        );
        bump_rounds(&mut cc_init_empty, 3);
        assert!(
            cc_init_empty.note_if_due_with_env(3, 20, false, None).is_none(),
            "0-byte mypkg/__init__.py must not trigger deliverable gate"
        );

        let _ = std::fs::remove_dir_all(&proj);
    }

    #[test]
    fn closing_check_deliverable_gate_zero_false_positives_on_existing_qa_urls_globs_routes() {
        let proj = temp_ws("deliv-fp");
        std::fs::write(proj.join("existing.py"), "x = 1\n").unwrap();
        let mut cc = ClosingCheck::new(&proj);

        // Existing file at t=0, Q&A, URLs, globs, flags, HTTP routes, MIME types, code attrs,
        // negations, examples, system paths, read-only input references, and appended notes.
        let noisy = format!(
            "Write tests for existing.py. \
             Explain how /tmp/omx-nonexistent-qa.py works and how to debug /tmp/omx-nonexistent-qa2.py? \
             Write a script to fetch https://example.com/api/data.json, match /tmp/foo_*.py and /tmp/bar_?.json, \
             handle --output=/tmp/flag.json and <placeholder.py>, serve POST /api/v1/items.json returning application/json, \
             create an endpoint at /api/v2/status.json, log via console.log and sys.stdout, \
             do not create /tmp/omx-forbidden.txt, write a file e.g. /tmp/omx-example.txt, \
             redirect output to /dev/null and /proc/self/fd/1, \
             and write a parser that reads /tmp/omx-input-only.csv.{NOTE_SEPARATOR}create /tmp/omx-from-note.txt"
        );
        cc.observe_prompt(&noisy);
        assert!(
            cc.st.expected_deliverables.is_empty(),
            "unexpected deliverables extracted from noise: {:?}",
            cc.st.expected_deliverables
        );

        // Semicolon clause separation + read-vs-write disambiguation.
        let uid = uuid::Uuid::new_v4();
        let skipped_neg = format!("/tmp/omx-neg-{uid}.txt");
        let kept_after_semi = format!("/tmp/omx-kept-{uid}.vim");
        let skipped_input = format!("/tmp/omx-in-{uid}.csv");
        let kept_rel = "out/final_result.json";
        let mixed = format!(
            "Do not create {skipped_neg}; write a Vim script at `{kept_after_semi}` that reads {skipped_input} and saves output to `{kept_rel}`."
        );
        let mut cc2 = ClosingCheck::new(&proj);
        cc2.observe_prompt(&mixed);
        let got: Vec<&str> = cc2
            .st
            .expected_deliverables
            .iter()
            .map(|(_, d)| d.as_str())
            .collect();
        assert_eq!(got, vec![kept_after_semi.as_str(), kept_rel]);

        let _ = std::fs::remove_dir_all(&proj);
    }

    #[test]
    fn closing_check_edit_doom_loop_breaker_triggers_at_five_and_resets_on_verify() {
        let proj = temp_ws("loop-proj");
        let outside = temp_ws("loop-out");
        std::fs::write(proj.join("a.py"), "v0\n").unwrap();
        std::fs::write(proj.join("b.py"), "v0\n").unwrap();
        let ext_file = outside.join("ext.py");
        std::fs::write(&ext_file, "v0\n").unwrap();

        let mut cc = ClosingCheck::new(&proj);
        for i in 1..=4 {
            std::fs::write(proj.join("a.py"), format!("v{i}\n")).unwrap();
            cc.record(
                "edit_file",
                &serde_json::json!({"path": "a.py"}),
                true,
                true,
                "ok",
                None,
            );
            assert!(
                cc.take_loop_hint().is_none(),
                "must not fire before 5 edits (at {i})"
            );
        }
        // 5th edit triggers hint once.
        std::fs::write(proj.join("a.py"), "v5\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        let hint = cc
            .take_loop_hint()
            .expect("5th unverified edit must trigger loop hint");
        assert_eq!(
            hint,
            "[harness: a.py has been edited 5 times without a passing verification. Step back, re-check your root assumptions, or isolate a minimal reproducer before editing again.]"
        );
        // 6th edit without verify does not re-fire for the same file.
        std::fs::write(proj.join("a.py"), "v6\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        assert!(cc.take_loop_hint().is_none());

        // Passing bash verification resets edit_counts and loop_nudged.
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "1 passed",
            pre,
        );
        assert!(cc.st.edit_counts.is_empty());
        assert!(cc.st.loop_nudged.is_empty());

        // New streak of 5 unverified edits triggers again!
        for i in 1..=5 {
            std::fs::write(proj.join("a.py"), format!("r{i}\n")).unwrap();
            cc.record(
                "edit_file",
                &serde_json::json!({"path": "a.py"}),
                true,
                true,
                "ok",
                None,
            );
            if i < 5 {
                assert!(cc.take_loop_hint().is_none());
            }
        }
        let hint2 = cc
            .take_loop_hint()
            .expect("post-verify streak of 5 edits must trigger again");
        assert!(hint2.contains("a.py has been edited 5 times"), "{hint2}");

        // Bash-driven workspace mutations also increment edit_counts.
        for i in 1..=5 {
            let pre = cc.before_bash("bash", &serde_json::json!({"command": "echo x > b.py"}));
            std::fs::write(proj.join("b.py"), format!("b{i}\n")).unwrap();
            cc.record(
                "bash",
                &serde_json::json!({"command": "echo x > b.py"}),
                true,
                true,
                "",
                pre,
            );
        }
        let b_hint = cc
            .take_loop_hint()
            .expect("5 bash workspace mutations must trigger loop hint");
        assert!(b_hint.contains("b.py has been edited 5 times"), "{b_hint}");

        // Outside-root file displays its full path in the loop hint.
        let ext_str = ext_file.to_string_lossy().into_owned();
        for i in 1..=5 {
            std::fs::write(&ext_file, format!("e{i}\n")).unwrap();
            cc.record(
                "edit_file",
                &serde_json::json!({"path": ext_str}),
                true,
                true,
                "ok",
                None,
            );
        }
        let ext_hint = cc
            .take_loop_hint()
            .expect("outside-root 5 edits must trigger loop hint");
        let ext_canon = std::fs::canonicalize(&ext_file).unwrap_or(ext_file);
        assert!(
            ext_hint.contains(&format!(
                "{} has been edited 5 times",
                ext_canon.display()
            )),
            "{ext_hint}"
        );

        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn closing_check_falsification_gate_triggers_once_for_substantive_tasks_and_respects_guards() {
        let dir = temp_ws("falsify");
        std::fs::write(dir.join("a.py"), "v1\n").unwrap();
        std::fs::write(dir.join("b.py"), "v1\n").unwrap();

        // 1. Read-only >= 8 rounds -> NEVER fires.
        let mut cc_ro = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_ro, 10);
        let pre = cc_ro.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_ro.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(cc_ro
            .note_if_due_with_flags(10, 30, false, None, false)
            .is_none());

        // 2. Short task (< 8 rounds) even with 2 edit cycles -> NEVER fires.
        let mut cc_short = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_short, 7);
        for v in ["v2\n", "v3\n"] {
            std::fs::write(dir.join("a.py"), v).unwrap();
            cc_short.record(
                "edit_file",
                &serde_json::json!({"path": "a.py"}),
                true,
                true,
                "ok",
                None,
            );
        }
        let pre = cc_short.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_short.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(cc_short
            .note_if_due_with_flags(7, 30, false, None, false)
            .is_none());

        // 3. Single trivial edit (1 cycle, 1 file, no failure) even at >= 8 rounds -> NEVER fires.
        let mut cc_triv = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_triv, 8);
        cc_triv.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        let pre = cc_triv.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_triv.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(cc_triv
            .note_if_due_with_flags(8, 30, false, None, false)
            .is_none());

        // 4. Substantive via edit_cycle >= 2, verified, >= 8 rounds -> fires ONCE, then never again.
        let mut cc_cyc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_cyc, 8);
        for v in ["c1\n", "c2\n"] {
            std::fs::write(dir.join("a.py"), v).unwrap();
            cc_cyc.record(
                "edit_file",
                &serde_json::json!({"path": "a.py"}),
                true,
                true,
                "ok",
                None,
            );
        }
        let pre = cc_cyc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_cyc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        // Suppressed when OPENMAX_NO_FALSIFY=1.
        assert!(cc_cyc
            .note_if_due_with_flags(8, 30, false, None, true)
            .is_none());
        // Default ON -> fires once!
        assert_eq!(
            cc_cyc
                .note_if_due_with_flags(8, 30, false, None, false)
                .as_deref(),
            Some(FALSIFICATION_NOTE)
        );
        assert!(
            cc_cyc
                .note_if_due_with_flags(9, 30, false, None, false)
                .is_none(),
            "falsification gate must fire at most once"
        );

        // 5. Substantive via mutated.len() >= 2 (in a single multi-file write or 2 files) -> fires once.
        let mut cc_multi = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_multi, 8);
        cc_multi.record(
            "edit_file",
            &serde_json::json!({"files": [{"path": "a.py"}, {"path": "b.py"}]}),
            true,
            true,
            "ok",
            None,
        );
        assert_eq!(cc_multi.st.edit_cycle, 1);
        assert_eq!(cc_multi.st.mutated.len(), 2);
        let pre = cc_multi.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_multi.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert_eq!(
            cc_multi
                .note_if_due_with_flags(8, 30, false, None, false)
                .as_deref(),
            Some(FALSIFICATION_NOTE)
        );

        // 6. Substantive via had_any_failure (1 file, 1 edit_cycle, 1 prior failure then pass) -> fires once.
        let mut cc_fail = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_fail, 8);
        cc_fail.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        let pre_f = cc_fail.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_fail.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            false,
            "Error: exit code 1\n1 failed",
            pre_f,
        );
        let pre_p = cc_fail.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_fail.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "1 passed",
            pre_p,
        );
        assert_eq!(cc_fail.st.edit_cycle, 1);
        assert_eq!(cc_fail.st.mutated.len(), 1);
        assert!(cc_fail.st.had_any_failure);
        assert_eq!(
            cc_fail
                .note_if_due_with_flags(8, 30, false, None, false)
                .as_deref(),
            Some(FALSIFICATION_NOTE)
        );

        // 7. Precedence & budget: 1 UNVERIFIED_EDIT_NOTE at round 3 still leaves budget for 1 falsification at round 8,
        //    and dirty state never falls through to falsification.
        let mut cc_prec = ClosingCheck::new(&dir);
        bump_rounds(&mut cc_prec, 8);
        std::fs::write(dir.join("a.py"), "p1\n").unwrap();
        cc_prec.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        std::fs::write(dir.join("a.py"), "p2\n").unwrap();
        cc_prec.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        // Dirty -> UNVERIFIED_EDIT_NOTE first (emitted_count = 1).
        assert_eq!(
            cc_prec
                .note_if_due_with_flags(8, 30, false, None, false)
                .as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );
        // Still dirty (model ignored unverified note) -> must NOT fall through to falsification!
        assert!(cc_prec
            .note_if_due_with_flags(9, 30, false, None, false)
            .is_none());
        // Once verified cleanly -> falsification fires (emitted_count = 2), then cap blocks further notes.
        let pre = cc_prec.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc_prec.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert_eq!(
            cc_prec
                .note_if_due_with_flags(10, 30, false, None, false)
                .as_deref(),
            Some(FALSIFICATION_NOTE)
        );
        assert!(cc_prec
            .note_if_due_with_flags(11, 30, false, None, false)
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn falsification_note_directs_inline_or_scratch_and_avoids_dirty_delete_loop() {
        assert!(
            FALSIFICATION_NOTE.contains("inline")
                && FALSIFICATION_NOTE.contains("/tmp/openmax-scratch/")
                && !FALSIFICATION_NOTE.contains("remove temporary check scripts"),
            "{FALSIFICATION_NOTE}"
        );

        let dir = temp_ws("falsify-scratch");
        std::fs::write(dir.join("a.py"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 8);
        for v in ["v2\n", "v3\n"] {
            std::fs::write(dir.join("a.py"), v).unwrap();
            cc.record(
                "edit_file",
                &serde_json::json!({"path": "a.py"}),
                true,
                true,
                "ok",
                None,
            );
        }
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        // Falsification note fires once (emitted_count == 1, still under cap of 2).
        assert_eq!(
            cc.note_if_due_with_flags(8, 30, false, None, false)
                .as_deref(),
            Some(FALSIFICATION_NOTE)
        );
        // Following FALSIFICATION_NOTE: write + run + delete a script under /tmp/openmax-scratch/
        // must NOT dirty ClosingCheck or trigger a spurious UNVERIFIED_EDIT_NOTE.
        let scratch_dir = PathBuf::from("/tmp/openmax-scratch");
        let _ = std::fs::create_dir_all(&scratch_dir);
        let script = scratch_dir.join(format!("verify-{}.py", uuid::Uuid::new_v4()));
        let script_str = script.to_string_lossy().into_owned();
        std::fs::write(&script, "assert True\n").unwrap();
        assert!(!cc.record(
            "write_file",
            &serde_json::json!({"path": script_str}),
            true,
            true,
            "ok",
            None,
        ));
        let pre_del = cc.before_bash(
            "bash",
            &serde_json::json!({"command": format!("python3 {script_str} && rm -f {script_str}")}),
        );
        let _ = std::fs::remove_file(&script);
        assert!(!cc.record(
            "bash",
            &serde_json::json!({"command": format!("python3 {script_str} && rm -f {script_str}")}),
            true,
            true,
            "ok",
            pre_del,
        ));
        assert!(
            cc.note_if_due_with_flags(9, 30, false, None, false)
                .is_none(),
            "scratch check script write+delete must not trigger UNVERIFIED_EDIT_NOTE"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
