//! Context-window compaction: drops middle history into a lossless archive and context note while keeping history append-only between cuts.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::client::{ChatClient, CompletionResult, TRUNCATED};
use crate::hooks::Hooks;
use crate::notes::report_hook_failures;
use crate::sessions;
use crate::state::{CancelToken, Core};
use crate::transcript::save_messages;
use crate::types::{estimate_tokens, AgentEvent, ChatMessage};

pub(crate) const DIGEST_PREFIX: &str = "[context note:";

/// Digest caps (bytes/4 matches `DIGEST_NOTE_ALLOWANCE_TOKENS`).
const MAX_DIGEST_PATHS_FRESH: usize = 8;
const MAX_DIGEST_PATHS: usize = 12;
const MAX_DIGEST_TOOLS: usize = 16;
const MAX_DIGEST_PATH_BYTES: usize = 256;
const MAX_DIGEST_TOOL_BYTES: usize = 64;
pub(crate) const MAX_DIGEST_SNIPPET_BYTES: usize = 120;
const MAX_DIGEST_PROMPT_BYTES: usize = 1_000;
const MAX_SCRATCH_PATHS: usize = 8;
const MAX_WORKING_SET_BYTES: usize = 600;
const PROMPTS_LABEL: &str = "Later requests from the user, word for word, oldest first: ";

fn omitted_clause(omitted: usize) -> String {
    if omitted == 0 { String::new() } else { format!("(earlier requests not shown: {omitted}; the archive has every one) ") }
}

pub(crate) fn take_note_bytes(s: &str, max_bytes: usize) -> &str {
    &s[..crate::text::floor_char_boundary(s, max_bytes)]
}

#[derive(Default)]
struct WorkingSet {
    pending_bash: HashMap<String, String>,
    scratch_paths: Vec<String>,
    recent_failures: Vec<(String, String)>,
    last_check_cmd: Option<String>,
}

impl WorkingSet {
    fn record_message(&mut self, msg: &ChatMessage) {
        if is_digest_message(msg) {
            return;
        }
        if msg.role == "assistant" {
            for call in msg.tool_calls.iter().flatten() {
                if call.function.name == "bash" {
                    if let Some(cmd) = bash_command(&call.function.arguments) {
                        for p in extract_scratch_writes(&cmd) {
                            if self.scratch_paths.len() < MAX_SCRATCH_PATHS && !self.scratch_paths.contains(&p) {
                                self.scratch_paths.push(p);
                            }
                        }
                        self.pending_bash.insert(call.id.clone(), cmd);
                    }
                }
            }
        } else if msg.role == "tool" {
            let Some(cmd) = msg.tool_call_id.as_deref().and_then(|id| self.pending_bash.remove(id)) else {
                return;
            };
            let content = msg.content.as_deref().unwrap_or("");
            if let Some(err) = bash_failure_tail(content) {
                let cmd_short = clip_one_line(&cmd, 70);
                self.recent_failures.retain(|(c, _)| c != &cmd_short);
                self.recent_failures.push((cmd_short, err));
                if self.recent_failures.len() > 2 {
                    self.recent_failures.remove(0);
                }
            } else if !is_unrun_tool_reply(content) && is_non_inspect_check_cmd(&cmd) {
                self.last_check_cmd = Some(clip_one_line(&cmd, 100));
            }
        }
    }

    fn format(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.scratch_paths.is_empty() {
            parts.push(format!("scratch=[{}]", self.scratch_paths.join(", ")));
        }
        if let Some(cmd) = &self.last_check_cmd {
            parts.push(format!("last_check=`{cmd}`"));
        }
        if !self.recent_failures.is_empty() {
            let fails: Vec<String> = self.recent_failures.iter().map(|(c, e)| format!("`{c}` -> {e}")).collect();
            parts.push(format!("recent_failures=[{}]", fails.join("; ")));
        }
        if parts.is_empty() {
            return None;
        }
        Some(take_note_bytes(&format!("Working set: {}.", parts.join("; ")), MAX_WORKING_SET_BYTES).to_string())
    }
}

#[derive(Default)]
pub(crate) struct CompactionDigest {
    message_count: usize,
    tools: BTreeSet<String>,
    paths: Vec<String>,
    user_snippets: Vec<String>,
    prompts: Vec<String>,
    prompts_omitted: usize,
    working_set: WorkingSet,
    dropped: Vec<ChatMessage>,
}

impl CompactionDigest {
    fn record_message(&mut self, msg: &ChatMessage) {
        self.message_count += 1;
        self.dropped.push(msg.clone());
        self.working_set.record_message(msg);
        if msg.role == "user" {
            // Only a turn's prompt carries an effort stamp: the user's own
            // words, unlike a steer's gate refusal or a harness note.
            if let Some(c) = msg.content.as_deref().filter(|c| msg.effort.is_some() && !c.trim().is_empty() && !c.starts_with(DIGEST_PREFIX)) {
                self.prompts.push(c.to_string());
            }
            if let Some(c) = msg.content.as_deref() {
                let trimmed = c.trim();
                if !trimmed.is_empty()
                    && !trimmed.starts_with(DIGEST_PREFIX)
                    && self.user_snippets.len() < 4
                {
                    let snippet = take_note_bytes(trimmed, MAX_DIGEST_SNIPPET_BYTES);
                    if !self.user_snippets.iter().any(|s| s == snippet) {
                        self.user_snippets.push(snippet.to_owned());
                    }
                }
            }
            return;
        }
        if msg.role != "assistant" {
            return;
        }
        let Some(calls) = &msg.tool_calls else { return };
        for call in calls {
            if !call.function.name.is_empty()
                && call.function.name.len() <= MAX_DIGEST_TOOL_BYTES
            {
                self.tools.insert(call.function.name.clone());
            }
            if let Ok(v) = serde_json::from_str::<Value>(&call.function.arguments) {
                if let Some(path) = v.get("path").and_then(|p| p.as_str()) {
                    if path.len() <= MAX_DIGEST_PATH_BYTES
                        && self.paths.len() < MAX_DIGEST_PATHS_FRESH
                        && !self.paths.iter().any(|p| p == path)
                    {
                        self.paths.push(path.to_string());
                    }
                }
            }
        }
    }

    /// Carry forward structured paths, tools, and prompts from a dropped prior digest.
    fn absorb_prior(&mut self, prior: &sessions::CompactionRecord) {
        self.prompts.splice(0..0, prior.prompts.iter().cloned());
        self.prompts_omitted = prior.prompts_omitted;
        for tool in &prior.tools {
            if self.tools.len() >= MAX_DIGEST_TOOLS {
                break;
            }
            if tool.len() <= MAX_DIGEST_TOOL_BYTES {
                self.tools.insert(tool.clone());
            }
        }
        for path in &prior.paths {
            if self.paths.len() >= MAX_DIGEST_PATHS {
                break;
            }
            if path.len() <= MAX_DIGEST_PATH_BYTES
                && !self.paths.iter().any(|p| p == path)
            {
                self.paths.push(path.to_string());
            }
        }
    }

    /// Return newest prompts fitting `MAX_DIGEST_PROMPT_BYTES` (oldest first) and omitted count.
    fn shown_prompts(&self) -> (Vec<String>, usize) {
        let fits = self.prompts_omitted == 0 && self.prompts.iter().map(|p| p.len() + 3).sum::<usize>() <= MAX_DIGEST_PROMPT_BYTES;
        let cap = MAX_DIGEST_PROMPT_BYTES - if fits { 0 } else { omitted_clause(usize::MAX).len() };
        let mut room = cap;
        let mut shown = Vec::new();
        for prompt in self.prompts.iter().rev() {
            if prompt.len() + 3 <= room {
                room -= prompt.len() + 3;
                shown.push(prompt.clone());
            } else {
                if shown.is_empty() {
                    let mark = " [cut short; the archive has it whole]";
                    shown.push(format!("{}{mark}", take_note_bytes(prompt, cap - 3 - mark.len())));
                }
                break;
            }
        }
        let omitted = self.prompts_omitted + self.prompts.len() - shown.len();
        shown.reverse();
        (shown, omitted)
    }

    fn prompts_room(&self) -> usize {
        let (shown, omitted) = self.shown_prompts();
        if shown.is_empty() { 0 } else { PROMPTS_LABEL.len() + omitted_clause(omitted).len() + shown.iter().map(|p| p.len() + 3).sum::<usize>() }
    }

    fn working_set_room(&self) -> usize {
        self.working_set.format().map_or(0, |s| s.len() + 1)
    }

    /// Format the compaction note (model summary replaces tools/goals; exact paths stay).
    fn format(&self, summary: Option<&str>, archive: Option<&str>) -> String {
        let mut parts = vec![format!(
            "{DIGEST_PREFIX} {} earlier messages were compacted.",
            self.message_count
        )];
        if let Some(summary) = summary {
            parts.push(format!("Summary: {summary}"));
        } else if !self.tools.is_empty() {
            parts.push(format!(
                "Tools used: {}.",
                self.tools.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if !self.paths.is_empty() {
            parts.push(format!("Files touched: {}.", self.paths.join(", ")));
        }
        if !summary.is_some_and(|s| s.contains("Working set:")) {
            if let Some(ws) = self.working_set.format() {
                parts.push(ws);
            }
        }
        let (prompts, omitted) = self.shown_prompts();
        if !prompts.is_empty() {
            parts.push(format!("{PROMPTS_LABEL}{}{}.", omitted_clause(omitted), prompts.join(" | ")));
        }
        if summary.is_none() && !self.user_snippets.is_empty() {
            parts.push(format!(
                "Earlier goals: {}.",
                self.user_snippets.join(" | ")
            ));
        }
        if let Some(path) = archive {
            parts.push(format!("Full dropped messages: {path} (use openmax --recall or targeted bash to inspect)."));
        }
        parts.push("The messages after this note are unchanged and continue from it. The removed messages are out of the conversation, but every edit you made is on disk as you left it: the files are the truth. Before you edit a file, look at its current state (in a project under version control, its status and its diff against where the work began show every change so far; otherwise open the file again), and do not redo work already there.".into());
        parts.join(" ")
    }

    fn to_record(&self, digest: String) -> sessions::CompactionRecord {
        let (prompts, prompts_omitted) = self.shown_prompts();
        sessions::CompactionRecord {
            ts: sessions::unix_now(),
            message_count: self.message_count,
            tools: self.tools.iter().cloned().collect(),
            paths: self.paths.clone(),
            user_snippets: self.user_snippets.clone(),
            prompts,
            prompts_omitted,
            digest,
        }
    }
}

const MAX_SUMMARY_BYTES: usize = 4_000;
const CLIFF_SUMMARY_MAX_TOKENS_LOW: usize = 1_500;
const CLIFF_SUMMARY_MAX_TOKENS: usize = 4_096;

/// The ask that ends the notes request, after the transcript.
pub(crate) const NOTES_ASK: &str = "[context note: everything above this message except the original request and the newest exchanges is about to be removed from the conversation to keep requests small. The newest exchanges stay as they are and every edit you made stays on disk, so write the notes you will continue from with only what neither of them shows. Reply with the notes alone: plain text, no tool call (a call in this reply does not run), under 4,000 bytes in all: anything past 4,000 bytes is cut off and lost, so keep every part short. Use five labeled parts. Changed: each file you changed, with one line on what is already done in it. Decisions: what you decided and why. Failed: what you tried that did not work, and why. Check: the exact command that checks the work, and its last result. Open: what the task still requires that is not done yet, with any instruction the user gave after the original request. Copy paths, file/line anchors, exact numbers, memory addresses, byte offsets, coordinates, formulas, verification commands, and error text verbatim. If a context note appears above, carry forward what still holds.]";

/// Tight fact-preserving ask for priced cliff handoff summaries (`<= 2,500` bytes).
pub(crate) const CLIFF_NOTES_ASK: &str = "[context note: earlier exchanges are being compacted while the original task, newest exchanges, and all on-disk edits remain. Reply with concise plain-text handoff notes only (no tool calls, under 2,500 bytes). Include: Modified files (exact paths and what is done); Key facts (exact constants, addresses, offsets, symbols, formulas, schemas, and failed attempts); Checks (exact verification command and last pass/fail result); Next action (exact concrete step to take next). Carry forward still-valid facts from any earlier context note. Do not deliberate; output concise factual notes directly.]";

/// What ends the ask the second time, after a reply that made a call.
const NOTES_ONLY: &str = "[Your reply made a tool call, which did not run: no tool runs for this reply. Reply with the notes alone, in plain text.]";

/// Append `NOTES_ASK` stamped with current effort so earlier prompt prefix stays cached.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn notes_messages(client: &ChatClient, sent: &[ChatMessage]) -> Vec<ChatMessage> {
    notes_messages_with_ask(client, sent, NOTES_ASK)
}

/// Append a specific compaction ask stamped with current effort so earlier prompt prefix stays cached.
pub(crate) fn notes_messages_with_ask(client: &ChatClient, sent: &[ChatMessage], ask: &str) -> Vec<ChatMessage> {
    let mut messages = sent.to_vec();
    messages.push(ChatMessage { effort: Some(client.effort_stamp()), ..ChatMessage::user(ask) });
    messages
}

/// Request cached-prefix handoff notes before a cut (one retry on tool call or unwritten cut).
async fn summarize_compaction(
    ctx: &CompactionCtx<'_>,
    sent: &[ChatMessage],
    first: &mut bool,
    spend: &mut RequestSpend,
) -> Result<(String, bool), String> {
    let CompactionCtx { core, session_id, client, cancelled, schemas, factor, cliff, .. } = *ctx;
    let ask_text = if cliff { CLIFF_NOTES_ASK } else { NOTES_ASK };
    let (low_client, mut messages) = match if cliff {
        client.low_effort_notes_with_ask(sent, CLIFF_NOTES_ASK)
    } else {
        client.low_effort_notes(sent)
    } {
        Some((low, msgs)) => (Some(low), msgs),
        None => (None, notes_messages_with_ask(client, sent, ask_text)),
    };
    let notes_client = low_client.as_ref().unwrap_or(client);
    let estimated = to_real(messages.iter().map(ctx.estimate).sum::<usize>() + request_overhead(schemas), factor);
    if !spend.admits(estimated) { return Err("the notes request would pass the turn's token ceiling".into()); }
    let base_limit = if cliff {
        use crate::config::ReasoningEffort as E;
        let low = low_client.is_some() || matches!(client.reasoning_effort, Some(E::None | E::Minimal | E::Low));
        let cap = if low { CLIFF_SUMMARY_MAX_TOKENS_LOW } else { CLIFF_SUMMARY_MAX_TOKENS };
        cap.min(notes_client.reply_reserve)
    } else {
        notes_client.reply_reserve
    };
    let (mut limit, mut again) = (spend.cap_reply(base_limit), true);
    let result = loop {
        let mut resent = Vec::new();
        let outcome = notes_client.stream_chat(&messages, limit, schemas, cancelled.clone(), |delta| {
            if let crate::client::StreamDelta::Usage(usage) = delta { resent.push(usage); }
        }).await;
        for usage in resent { spend.charge(core, session_id, usage); }
        let result = match outcome {
            Ok(result) => result,
            Err(error) => { spend.tokens = spend.tokens.saturating_add(estimated.saturating_add(limit)); return Err(format!("the notes request failed: {}", crate::text::one_line(&error))); }
        };
        spend.record(core, session_id, estimated, &result);
        if !result.tool_calls.is_empty() && again && *first && !cancelled.is_cancelled() && spend.admits(estimated) { (limit, again, *first) = (spend.cap_reply(limit), false, false); if let Some(ask) = messages.last_mut() { ask.content = Some(format!("{ask_text}\n\n{NOTES_ONLY}")); } continue; }
        let unwritten = result.finish_reason == "length" && crate::client::strip_leading_think(&result.content).unwrap_or_else(|| result.content.clone()).trim().is_empty();
        let room = spend.cap_reply((limit * 2).min(notes_client.reply_bounds.0).min(notes_client.reply_bounds.1.saturating_sub(1024 + estimated)));
        if !(unwritten && again && room > limit && spend.admits(estimated)) { break result; }
        (limit, again) = (room, false);
    };
    if result.finish_reason == TRUNCATED || result.finish_reason == "cancelled" { return Err(format!("the notes reply ended {}", result.finish_reason)); }
    let cut = result.finish_reason == "length";
    let mut summary = crate::client::strip_leading_think(&result.content).unwrap_or(result.content);
    if summary.trim().is_empty() && !cut && result.tool_calls.is_empty() {
        summary = result.reasoning_content.or(result.reasoning).unwrap_or_default();
    }
    let summary = summary.trim().replace('\r', "");
    if summary.is_empty() || !result.tool_calls.is_empty() {
        return Err(format!("the notes reply {} (finish_reason {})", if result.tool_calls.is_empty() { "had no text" } else { "made a call" }, result.finish_reason));
    }
    Ok((summary, cut))
}

const NOTES_CUT_MARK: &str = "\n[the notes end here: the reply limit cut them off]";

/// Cap notes to `cap` bytes on a line boundary, preserving a short `Open`/`Unresolved` tail and cut mark.
fn cap_notes(summary: &str, cut: bool, cap: usize) -> String {
    let room = if cut { cap.saturating_sub(NOTES_CUT_MARK.len()) } else { cap };
    let mut notes = if summary.len() > room {
        let open = summary.match_indices('\n').map(|(i, _)| i + 1).rfind(|&i| opens_open_part(&summary[i..]));
        let tail = open.map(|i| &summary[i..]).filter(|tail| tail.len() <= room / 4).unwrap_or("");
        let room = room - if tail.is_empty() { 0 } else { tail.len() + "…\n".len() };
        let head = take_note_bytes(summary, room);
        let end = head.rfind('\n').filter(|&i| i >= room / 2).unwrap_or(head.len());
        let notes = head[..end].trim_end().to_string() + "…";
        if tail.is_empty() { notes } else { notes + "\n" + tail }
    } else {
        summary.to_string()
    };
    if cut { notes.push_str(NOTES_CUT_MARK); }
    notes
}

fn opens_open_part(line: &str) -> bool {
    let line = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    ["open", "unresolved"].iter().any(|label| {
        line.get(..label.len()).is_some_and(|word| word.eq_ignore_ascii_case(label))
            && !line[label.len()..].starts_with(|c: char| c.is_alphanumeric())
    })
}

pub(crate) fn is_digest_message(msg: &ChatMessage) -> bool {
    msg.role == "user"
        && msg.content.as_deref().is_some_and(|c| c.starts_with(DIGEST_PREFIX))
}

/// Legacy release-2026.10 truncation-only note wording kept for saved transcripts.
fn is_truncation_only_note(msg: &ChatMessage) -> bool {
    is_digest_message(msg)
        && msg.content.as_deref().and_then(|c| c.strip_prefix(DIGEST_PREFIX)).is_some_and(|rest| {
            rest.trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit())
                .starts_with("older tool outputs were shortened in place")
        })
}

/// One admission counter for every model request made during a turn.
pub(crate) struct RequestSpend {
    tokens: usize,
    limit: Option<usize>,
    output_limit: Option<(usize, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
}

impl RequestSpend {
    pub(crate) fn new(limit: Option<usize>) -> Self {
        Self { tokens: 0, limit, output_limit: None }
    }

    pub(crate) fn for_settings(settings: &crate::config::Settings) -> Self {
        Self { tokens: 0, limit: settings.max_agent_tokens, output_limit: settings.max_agent_output_tokens.clone() }
    }

    pub(crate) fn admits_output(&self) -> bool {
        self.output_limit
            .as_ref()
            .is_none_or(|(cap, spent)| spent.load(std::sync::atomic::Ordering::Relaxed) < *cap)
    }

    pub(crate) fn cap_reply(&self, limit: usize) -> usize {
        match &self.output_limit {
            Some((cap, spent)) => {
                limit.min(cap.saturating_sub(spent.load(std::sync::atomic::Ordering::Relaxed)).max(1))
            }
            None => limit,
        }
    }

    fn add_output(&self, out: usize) {
        if let Some((_, spent)) = &self.output_limit {
            spent.fetch_add(out, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub(crate) fn admits(&self, estimated: usize) -> bool {
        self.limit.is_none_or(|cap| self.tokens.saturating_add(estimated) <= cap) && self.admits_output()
    }

    pub(crate) fn record(&mut self, core: &Core, session_id: &str, estimated: usize, result: &CompletionResult) {
        match result.usage {
            Some(u) => self.charge(core, session_id, u),
            None => {
                let out = estimate_tokens(
                    result.content.len()
                        + result.reasoning_content.as_ref().map_or(0, String::len)
                        + result.reasoning.as_ref().map_or(0, String::len)
                        + result.tool_calls.iter().map(|c| c.function.arguments.len()).sum::<usize>(),
                );
                self.tokens = self.tokens.saturating_add(estimated.saturating_add(out));
                self.add_output(out);
            }
        }
    }

    /// Charge provider-reported usage for one reply.
    pub(crate) fn charge(&mut self, core: &Core, session_id: &str, u: crate::client::Usage) {
        sessions::append_usage(core, session_id, &sessions::TokenUsage {
            ts: sessions::unix_now(),
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
            cache_write_tokens: u.cache_write_tokens,
        });
        core.send_agent(session_id, AgentEvent::Usage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
        });
        self.tokens = self.tokens.saturating_add(u.prompt_tokens.saturating_add(u.output_tokens) as usize);
        self.add_output(u.output_tokens as usize);
    }
}

/// Borrowed settlement context shared by budget compaction and forced `/compact`.
pub(crate) struct CompactionCtx<'a> {
    pub(crate) core: &'a Arc<Core>,
    pub(crate) session_id: &'a str,
    pub(crate) project_root: &'a Path,
    pub(crate) client: &'a ChatClient,
    pub(crate) estimate: &'a (dyn Fn(&ChatMessage) -> usize + Sync),
    pub(crate) hooks: &'a Hooks,
    pub(crate) cancelled: &'a Arc<CancelToken>,
    pub(crate) schemas: &'a str,
    pub(crate) factor: f64,
    pub(crate) keep: usize,
    pub(crate) waited: bool,
    pub(crate) cliff: bool,
}

/// Compact `messages` via a cloned candidate so archive/write failures never discard live history.
pub(crate) async fn compact_messages(
    ctx: &CompactionCtx<'_>,
    messages: &mut Vec<ChatMessage>,
    trigger: usize,
    budget: usize,
    schema_tokens: usize,
    force: bool,
    spend: &mut RequestSpend,
) -> Result<usize, String> {
    let total = schema_tokens + messages.iter().map(ctx.estimate).sum::<usize>();
    if (!force && total <= trigger) || schemas_exceed_budget(trigger, schema_tokens) {
        return Ok(0);
    }
    if ctx.cliff && !force && (ctx.keep & OBS_PRUNE_KEEP_FLAG) != 0 {
        return apply_obs_prune(ctx, messages, total, schema_tokens, ctx.keep & !OBS_PRUNE_KEEP_FLAG).await;
    }
    if let Some(reason) = sessions::index_diagnostic(ctx.core) {
        return Err(format!("compaction refused: {reason}"));
    }
    // The head the prune pins, and so the index its digest note takes.
    let slot = pinned_head(messages);
    // A prune that drops or shortens the stored note stores it again after
    // it, so the prune keeps room for it.
    let note = ctx.core.sessions.lock().await.get(ctx.session_id).and_then(|data| data.trailing_note.clone());
    let room = note.as_deref().map_or(0, |note| estimate_tokens(crate::prompt::NOTE_SEPARATOR.len() + note.len()));
    if !force && schemas_exceed_budget(trigger, schema_tokens + room) {
        return Ok(0);
    }
    // Reserve room for archive path, carried paths/tools/prompts, and summary cap (+100B labels).
    let carried = |fields: &[String], count: usize, cap: usize| {
        fields.iter().filter(|field| field.len() <= cap).map(|field| field.len() + 2).sum::<usize>().min(count * (cap + 2))
    };
    let (paths, tools, prompts) = sessions::last_compaction(ctx.core, ctx.session_id).map_or((0, 0, 0), |prior| {
        let prompts = if prior.prompts.is_empty() { 0 } else { prior.prompts.iter().map(|p| p.len() + 3).sum::<usize>().min(MAX_DIGEST_PROMPT_BYTES) + PROMPTS_LABEL.len() };
        (carried(&prior.paths, MAX_DIGEST_PATHS, MAX_DIGEST_PATH_BYTES), carried(&prior.tools, MAX_DIGEST_TOOLS, MAX_DIGEST_TOOL_BYTES), prompts)
    });
    let address = sessions::archive_display(ctx.core, ctx.session_id).len();
    let growth = estimate_tokens(address + paths + tools.max(MAX_SUMMARY_BYTES) + prompts + 100);
    let mut candidate = messages.clone();
    let strip_tail = ctx.client.allows_cliff_reasoning_strip();
    let est = |m: &ChatMessage| {
        if !strip_tail || m.role != "assistant" {
            return (ctx.estimate)(m);
        }
        let mut tmp = m.clone();
        strip_cliff_reasoning(&mut tmp);
        (ctx.estimate)(&tmp)
    };
    let prune_total = if strip_tail {
        let stripped = schema_tokens + room + candidate.iter().map(&est).sum::<usize>();
        let target = cut_target(trigger, ctx.keep, schema_tokens + room, &candidate, &est);
        if total + room > target { stripped.max(target.saturating_add(1)) } else { stripped }
    } else {
        total + room
    };
    let digest = prune_transcript(&mut candidate, trigger, ctx.keep, schema_tokens + room, prune_total, growth, &est);
    let Some(mut digest) = digest else { return Ok(0) };
    // Flush any pending hydration boundary edits before compaction shifts replay boundaries.
    let pending = || async {
        ctx.core.sessions.lock().await
            .get(ctx.session_id)
            .is_some_and(|data| !data.deferred_resume_edits.is_empty())
    };
    if pending().await
        && (!save_messages(ctx.core, ctx.session_id, messages, true).await || pending().await)
    {
        return Err("compaction refused: the session transcript or its replay boundaries could not be saved".into());
    }
    if ctx.cliff && ctx.cancelled.is_cancelled() {
        return Ok(0);
    }
    let mut first = ctx.cliff || (!ctx.waited && total <= budget); // A cut that can wait for notes waits once a turn, and only within the budget.
    let sent = if total <= budget { &messages[..] } else { &messages[..slot + digest.message_count] }; // Over the budget, up to the cut: the whole may not fit beside the reply.
    let summary = match summarize_compaction(ctx, sent, &mut first, spend).await {
        Ok(notes) => Some(notes),
        Err(reason) => {
            if !ctx.cancelled.is_cancelled() { ctx.core.send_agent(ctx.session_id, AgentEvent::CompactionSkipped { reason }); }
            if ctx.cliff && ctx.cancelled.is_cancelled() { return Ok(0); }
            if !ctx.cliff && !force && (first || (ctx.cancelled.is_cancelled() && total <= budget)) { return Ok(0); }
            None // A priced cliff falls back to its action skeleton; a hard limit, spent second ask or manual cut uses the digest.
        }
    };
    if let Some(prior) = sessions::last_compaction(ctx.core, ctx.session_id) {
        digest.absorb_prior(&prior);
    }
    let cap = MAX_SUMMARY_BYTES.saturating_sub(digest.prompts_room());
    let summary = match summary {
        Some((notes, cut)) if ctx.cliff => {
            let hdr_cap = (cap / 3).min(cap.saturating_sub(NOTES_CUT_MARK.len() + 64));
            let header = build_cliff_header(&digest.dropped, hdr_cap);
            let body_cap = cap.saturating_sub(if header.is_empty() { 0 } else { header.len() + 1 });
            let body = cap_notes(&notes, cut, body_cap);
            Some(if header.is_empty() { body } else { format!("{header}\n{body}") })
        }
        Some((notes, cut)) => Some(cap_notes(&notes, cut, cap.saturating_sub(digest.working_set_room()))),
        None => ctx.cliff.then(|| build_cliff_skeleton(&digest.dropped, cap)).filter(|s| !s.is_empty()),
    };
    let text = digest.format(summary.as_deref(), Some(&sessions::archive_display(ctx.core, ctx.session_id)));
    if candidate.get(slot).is_some_and(is_digest_message) {
        candidate[slot] = ChatMessage::note(text.clone());
    }
    crate::notes::store_note(&mut candidate, note.as_deref());
    if strip_tail {
        candidate.iter_mut().skip(slot + 1).for_each(strip_cliff_reasoning);
    }
    let dropped = digest.message_count;
    let record = digest.to_record(text);
    sessions::commit_compaction(ctx.core, ctx.session_id, &candidate, &digest.dropped, Some(&record), messages.len(), slot)?;
    if let Some(data) = ctx.core.sessions.lock().await.get_mut(ctx.session_id) {
        data.persisted_count = candidate.len();
    }
    *messages = candidate;
    if !force { ctx.core.send_agent(ctx.session_id, AgentEvent::Compacted { tokens_before: to_real(total, ctx.factor), tokens_after: to_real(schema_tokens + messages.iter().map(ctx.estimate).sum::<usize>(), ctx.factor), compacted_messages: dropped }); }
    if let Ok(value) = serde_json::to_value(&record) {
        let failures = ctx.hooks.compaction(ctx.session_id, ctx.project_root, &value, ctx.cancelled).await;
        report_hook_failures(ctx.core, ctx.session_id, failures);
    }
    Ok(dropped)
}

/// Request overhead in estimated tokens: tool schemas re-sent on every request.
pub(crate) fn request_overhead(schemas_wire: &str) -> usize {
    estimate_tokens(schemas_wire.len())
}

const PRUNE_TARGET_PCT: usize = 70;
/// Default newest-exchange retention cap in estimator units (overridden by `compaction_keep_tokens`).
pub(crate) const KEEP_RECENT_TOKENS: usize = 20_000;

/// Leading pinned messages: system prompt through opening user request (min 2),
/// skipping a legacy index-2 truncation-only note when a plain user message follows.
fn pinned_head(messages: &[ChatMessage]) -> usize {
    let plain_user = |m: &ChatMessage| m.role == "user" && !is_digest_message(m);
    let mut head = 1;
    while let Some(m) = messages.get(head) {
        let saved_ahead_of_request =
            is_truncation_only_note(m) && messages.get(head + 1).is_some_and(plain_user);
        if !plain_user(m) && !saved_ahead_of_request {
            break;
        }
        head += 1;
    }
    head.max(2)
}

/// Keep the last three messages, plus the start of a tool exchange if
/// the boundary would otherwise cut through its results.
fn protected_tail_start(messages: &[ChatMessage], head: usize) -> usize {
    let tail = messages.len().saturating_sub(3).max(head);
    if messages.get(tail).is_none_or(|msg| msg.role != "tool") {
        return tail;
    }
    (head..tail).rev().find(|&index| messages[index].role != "tool")
        .filter(|&index| messages[index].role == "assistant" && messages[index].tool_calls.is_some())
        .unwrap_or(tail)
}

/// Target total after a cut: schemas + pinned head + `min(budget / 4, keep)`, capped at `budget`.
pub(crate) fn cut_target(
    budget: usize,
    keep: usize,
    schema_tokens: usize,
    messages: &[ChatMessage],
    estimate: &dyn Fn(&ChatMessage) -> usize,
) -> usize {
    let head = pinned_head(messages).min(messages.len());
    (schema_tokens + messages[..head].iter().map(estimate).sum::<usize>() + (budget / 4).min(keep)).min(budget)
}

/// Kept tail for a 413 size-refusal cut: at most half of post-head history and at most `keep`.
pub(crate) fn size_keep(keep: usize, messages: &[ChatMessage], estimate: &dyn Fn(&ChatMessage) -> usize) -> usize {
    let head = pinned_head(messages).min(messages.len());
    keep.min(messages[head..].iter().map(estimate).sum::<usize>() / 2)
}

/// Progressive retry state for HTTP 413 size refusals: drop older images, then newest images, then cut history (up to 5 resends).
#[derive(Default)]
pub(crate) struct SizeSteps {
    step: u8,
    resends: u32,
    pub(crate) cut: Option<String>,
}

impl SizeSteps {
    pub(crate) fn next(&mut self, messages: &mut [ChatMessage], refusal: &str) -> Option<(AgentEvent, bool)> {
        let (step, done) = if self.step < 1 && drop_images(messages, refusal, true) {
            (1, "each image from before the latest reply is now a line")
        } else if self.step < 2 && drop_images(messages, refusal, false) {
            (2, "each image a tool just returned is now a line")
        } else if self.resends < 5 {
            (3, "the history is cut")
        } else {
            return None;
        };
        (self.step, self.resends) = (step, self.resends + 1);
        if step == 3 {
            self.cut = Some(refusal.to_string());
        }
        let reason = format!("the provider refused the request for its size ({refusal}); {done}");
        Some((AgentEvent::Retry { attempt: self.resends + 1, max_attempts: 6, reason }, step < 3))
    }
}

/// Replace each image tool results added since the last reply (`older`: before it) with the line an image left out carries. Whether there was one.
pub(crate) fn drop_images(messages: &mut [ChatMessage], refusal: &str, older: bool) -> bool {
    let start = messages.iter().rposition(|m| m.role == "assistant").map_or(0, |i| i + 1);
    let reason = crate::client::truncate(refusal.split_once(": ").map_or(refusal, |(_, said)| said), 200);
    let why = if older { "the provider refused a request this large" } else { "the provider refused it" };
    let (before, after) = messages.split_at_mut(start);
    let mut new = if older { before } else { after }.iter_mut().filter(|m| m.role == "tool" && m.images.is_some()).peekable();
    let dropped = new.peek().is_some();
    new.for_each(|m| images_as_lines(m, &format!("{why}: {reason}")));
    dropped
}

/// Turns each image of a tool result into a line saying which it was, its bytes and `why` it is not shown.
fn images_as_lines(m: &mut ChatMessage, why: &str) {
    let line = |(n, image): (usize, crate::types::Image)| format!("\n[image {} of this result ({} bytes) not shown: {why}]", n + 1, image.data.len() / 4 * 3 - image.data.bytes().rev().take_while(|&b| b == b'=').count());
    let lines: String = m.images.take().into_iter().flatten().enumerate().map(line).collect();
    m.content.get_or_insert_with(String::new).push_str(&lines);
}

/// Default cap on base64 image bytes per request before older images become placeholder lines.
pub const IMAGE_BYTES: usize = 16 << 20;

pub(crate) fn image_bytes(messages: &[ChatMessage]) -> usize {
    messages.iter().flat_map(|m| m.images.iter().flatten()).map(|image| image.data.len()).sum()
}

/// Bound request image bytes by setting or learned route limit, dropping oldest pre-reply images to half budget.
pub(crate) async fn bound_session_images(core: &Core, session_id: &str, messages: &mut [ChatMessage], setting: Option<usize>) {
    let mut sessions = core.sessions.lock().await;
    let Some(data) = sessions.get_mut(session_id) else { return };
    let budget = data.image_bytes.unwrap_or(usize::MAX).min(setting.unwrap_or(IMAGE_BYTES));
    let (start, mut left, mut bounded) = (messages.iter().rposition(|m| m.role == "assistant").map_or(0, |i| i + 1), image_bytes(messages), 0);
    let why = format!("a request carries at most {budget} bytes of images, the oldest going first; read the file again to see it");
    for m in messages[..start].iter_mut().filter(|m| m.role == "tool" && m.images.is_some()) {
        if left <= budget / 2 || bounded == 0 && left <= budget {
            break;
        }
        left -= image_bytes(std::slice::from_ref(m));
        bounded += m.images.as_ref().map_or(0, Vec::len);
        images_as_lines(m, &why);
    }
    if bounded > 0 {
        data.persisted_count = sessions::PERSISTED_STALE;
        drop(sessions);
        let text = format!("{bounded} older images are now lines: the images a request carries passed {budget} bytes");
        core.send_agent(session_id, AgentEvent::HarnessNote { call_id: String::new(), text });
    }
}

/// After a request refused for its size, later requests of the session carry at most half the image bytes it did.
pub(crate) async fn learn_image_bytes(core: &Core, session_id: &str, messages: &[ChatMessage]) {
    let carried = image_bytes(messages);
    if let Some(data) = core.sessions.lock().await.get_mut(session_id).filter(|_| carried > 0) {
        data.image_bytes = Some(data.image_bytes.unwrap_or(usize::MAX).min(carried / 2));
    }
}

/// The prompt a cut puts back after its note for the turn in progress: the
/// newest one it removed (only prompts carry an effort stamp), if none is kept.
fn restored_prompt<'a>(kept: &[ChatMessage], dropped: &'a [ChatMessage]) -> Option<&'a ChatMessage> {
    if kept.iter().any(|m| m.effort.is_some()) { None } else { dropped.iter().rev().find(|m| m.effort.is_some()) }
}

/// True when frozen tool schemas alone fill the request budget.
pub(crate) fn schemas_exceed_budget(budget: usize, schema_tokens: usize) -> bool {
    schema_tokens >= budget
}

/// True when frozen tool schemas reach `PRUNE_TARGET_PCT` of the request budget.
pub(crate) fn schemas_outgrow_budget(budget: usize, schema_tokens: usize) -> bool {
    schema_tokens >= budget * PRUNE_TARGET_PCT / 100
}

/// Real-token floor for `compaction_tokens` so each cut buys append-only turns.
const COMPACTION_TOKENS_FLOOR: usize = 20_000;

/// The trigger a `compaction_tokens` setting asks for, in estimator units:
/// floored in the setting's real tokens, then converted, then capped by the
/// budget. The observed ratio can relax this soft trigger within the window.
pub(crate) fn requested_trigger(requested: usize, ratio: Option<f64>, budget: usize) -> usize {
    to_estimate(requested.max(COMPACTION_TOKENS_FLOOR), setting_factor(ratio)).min(budget)
}

/// Turn-scoped compaction ceiling in real tokens: on a fresh turn before any
/// file edit wait up to 2x the configured ceiling so exploration keeps freshly
/// read files, and double after each automatic cut so reset work stays bounded.
pub(crate) fn turn_ceiling(configured: usize, context_tokens: usize, resets: u32, pre_edit: bool) -> usize {
    let default = context_tokens.saturating_mul(4) / 5;
    let base = configured.max(COMPACTION_TOKENS_FLOOR);
    let shift = (resets + u32::from(pre_edit && resets == 0)).min(16);
    base.saturating_mul(1usize << shift).min(default.max(base))
}

/// Default cap on priced cliff compactions per turn when `compaction_max_resets` is unset.
const DEFAULT_MAX_PRICED_RESETS: u32 = 3;
/// Hard cap on pre-tier-cliff compactions per turn when `long_above` is configured.
const MAX_TIER_RESETS: u32 = 4;
/// Default tail keep target (real tokens) for a priced cliff cut when `compaction_keep_tokens` is unset.
const CLIFF_KEEP_TOKENS: usize = 16_000;
/// Bounded tail retention (real tokens) for zero-reasoning collapse compaction.
const COLLAPSE_KEEP_TOKENS: usize = 6_000;
/// Minimum real-token context floor before a priced cliff cut may fire.
const CLIFF_MIN_TOKENS: usize = 80_000;
/// Executed tool rounds required after any cut before another priced cliff may fire.
const CLIFF_COOLDOWN_REQS: u32 = 8;
/// Executed tool rounds after which zero-edit loops activate rent accrual and priced compaction.
const ZERO_EDIT_SAFETY_ROUNDS: u32 = 35;
/// Expected output tokens of the cached-prefix handoff notes request.
const CLIFF_SUMMARY_OUTPUT: f64 = 900.0;
/// Expected re-read fraction of dropped file reads after handoff-noted cliff cut #1.
const CLIFF_REREAD_PRIOR: f64 = 0.40;
/// Maximum number of post-cut turns allowed to pay back a priced cliff reset.
const CLIFF_MAX_BREAKEVEN_TURNS: f64 = 10.0;
/// High-bit flag in `CompactionCtx::keep` encoding a Tier-1 observation prune from `keep & !OBS_PRUNE_KEEP_FLAG`.
const OBS_PRUNE_KEEP_FLAG: usize = 1usize << (usize::BITS - 1);
const OBS_PRUNE_PROTECTED_TURNS: usize = 6;
const OBS_PRUNE_PROTECTED_ERROR_TURNS: usize = 12;
const OBS_PRUNE_MIN_BYTES: usize = 1_200;
const OBS_PRUNE_MIN_DROPPABLE_TOKENS: usize = 15_000;
const OBS_PRUNE_BREAKEVEN_TURNS: f64 = 16.0;
const OBS_PRUNE_COOLDOWN_REQS: u32 = 14;
const OBS_PRUNE_MAX_PER_TURN: u32 = 2;
const ZERO_REASON_NOTE: &str = "[note: 10 tool calls without explicit reasoning or edits — pause, summarize what you know so far, form a concrete hypothesis, and make a targeted edit or test.]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ObsPrunePlan {
    pub first_masked_idx: usize,
    pub droppable_real: usize,
    pub rewrite_real: usize,
    pub count: usize,
}

#[cfg(test)]
pub(crate) fn is_obs_prune_keep(keep: usize) -> bool { (keep & OBS_PRUNE_KEEP_FLAG) != 0 }

fn assistant_tail_start(messages: &[ChatMessage], keep_turns: usize) -> usize {
    if keep_turns == 0 { return messages.len(); }
    messages.iter().enumerate().rev().filter(|(_, m)| m.role == "assistant").nth(keep_turns - 1).map_or(0, |(i, _)| i)
}

fn read_file_elide_hint(args: &str) -> Option<String> {
    use std::fmt::Write as _;
    let v: Value = serde_json::from_str(args).ok()?;
    let raw = crate::text::one_line(v["path"].as_str().or_else(|| v["file"].as_str())?);
    let mut out = take_note_bytes(raw.trim(), 120).to_string();
    if out.is_empty() { return None; }
    if let Ok(Some(rs)) = crate::tools::parse_read_ranges(&v) {
        for (i, &(s, e)) in rs.iter().take(3).enumerate() {
            let _ = write!(out, "{}{s}", if i == 0 { " L" } else { "," });
            if e != s { let _ = write!(out, "-{e}"); }
        }
        if rs.len() > 3 { out.push_str(",..."); }
    } else {
        let off = crate::tools::arg(&v, "offset", Value::as_u64).map(|o| o.max(1));
        let lim = crate::tools::arg(&v, "limit", Value::as_u64).filter(|&l| l > 0);
        let _ = match (off, lim) {
            (Some(o), Some(l)) => write!(out, " L{o}-{}", o.saturating_add(l - 1)),
            (Some(o), None) => write!(out, " L{o}+"),
            (None, Some(l)) => write!(out, " L1-{l}"),
            (None, None) => Ok(()),
        };
    }
    Some(out)
}

fn obs_prune_candidates(messages: &[ChatMessage]) -> Vec<(usize, String)> {
    let head = pinned_head(messages).min(messages.len());
    let tail_start = assistant_tail_start(messages, OBS_PRUNE_PROTECTED_TURNS);
    if tail_start <= head { return Vec::new(); }
    let err_start = assistant_tail_start(messages, OBS_PRUNE_PROTECTED_ERROR_TURNS);
    let calls: HashMap<&str, &crate::types::ToolCallFunction> = messages[..tail_start]
        .iter().filter(|m| m.role == "assistant")
        .flat_map(|m| m.tool_calls.iter().flatten())
        .map(|c| (c.id.as_str(), &c.function)).collect();
    let is_err = |c: &str| bash_failure_tail(c).is_some() || looks_like_read_error(c) || is_unrun_tool_reply(c) || c.trim_start().starts_with("old_string");
    let has_note = |c: &str| c.contains(crate::prompt::NOTE_HEADER) || c.contains(crate::notes::PERMISSION_NOTE_PREFIX_CLEAN) || c.contains("[execution policy:");
    messages.iter().enumerate().take(tail_start).skip(head).filter_map(|(idx, m)| {
        let content = m.content.as_deref().filter(|_| m.role == "tool" && !m.harness_note && m.images.is_none())?;
        if content.len() < OBS_PRUNE_MIN_BYTES || has_note(content) || (idx >= err_start && is_err(content)) { return None; }
        let func = m.tool_call_id.as_deref().and_then(|id| calls.get(id)).copied();
        let name = func.map(|f| f.name.as_str()).filter(|n| !n.is_empty()).unwrap_or("tool");
        let kb = (content.len().saturating_add(512) / 1_024).max(1);
        let hint = func.filter(|_| name == "read_file").and_then(|f| read_file_elide_hint(&f.arguments));
        let stub = hint.map_or_else(
            || format!("[{name} output elided (~{kb} KB) to save context; re-run if needed]"),
            |h| format!("[read_file {h} elided (~{kb} KB); re-read if needed]"),
        );
        (stub.len() < content.len()).then_some((idx, stub))
    }).collect()
}

/// Evaluate whether Tier-1 non-destructive observation pruning saves `>= 15k` real tokens
/// and pays back its KV-cache rewrite within `16` turns (`droppable * 16 > r_cw * rewrite`).
pub(crate) fn plan_obs_prune(
    messages: &[ChatMessage],
    prices: &crate::providers::Prices,
    real_factor: f64,
    estimate: &dyn Fn(&ChatMessage) -> usize,
) -> Option<ObsPrunePlan> {
    let candidates = prices.is_valid().then(|| obs_prune_candidates(messages)).filter(|c| !c.is_empty())?;
    let r_cw = (prices.new_input() / prices.cached_input).max(0.0);
    let (mut pos, mut drop_est, mut suffix_est, mut count) = (candidates.len(), 0usize, 0usize, 0usize);
    let mut best: Option<(ObsPrunePlan, f64)> = None;
    for idx in (candidates[0].0..messages.len()).rev() {
        if pos > 0 && candidates[pos - 1].0 == idx {
            pos -= 1;
            let after_est = estimate(&ChatMessage::tool(messages[idx].tool_call_id.as_deref().unwrap_or(""), candidates[pos].1.as_str()));
            drop_est = drop_est.saturating_add(estimate(&messages[idx]).saturating_sub(after_est));
            suffix_est = suffix_est.saturating_add(after_est);
            count += 1;
            let (droppable_real, rewrite_real) = (to_real(drop_est, real_factor), to_real(suffix_est, real_factor));
            let net = droppable_real as f64 * OBS_PRUNE_BREAKEVEN_TURNS - r_cw * rewrite_real as f64;
            if droppable_real >= OBS_PRUNE_MIN_DROPPABLE_TOKENS && net > 0.0
                && best.is_none_or(|(p, pn)| net > pn || (net == pn && droppable_real > p.droppable_real))
            {
                best = Some((ObsPrunePlan { first_masked_idx: idx, droppable_real, rewrite_real, count }, net));
            }
        } else {
            suffix_est = suffix_est.saturating_add(estimate(&messages[idx]));
        }
    }
    best.map(|(plan, _)| plan)
}

/// Replace eligible old large tool outputs at `>= start_idx` in place with 1-line stubs.
pub(crate) fn prune_old_tool_outputs(messages: &mut [ChatMessage], start_idx: usize) -> usize {
    let mut pruned = 0;
    for (idx, stub) in obs_prune_candidates(messages) {
        if idx >= start_idx {
            messages[idx].content = Some(stub);
            pruned += 1;
        }
    }
    pruned
}

async fn apply_obs_prune(ctx: &CompactionCtx<'_>, messages: &mut [ChatMessage], total: usize, schema_tokens: usize, start_idx: usize) -> Result<usize, String> {
    if ctx.cancelled.is_cancelled() { return Ok(0); }
    let pruned = prune_old_tool_outputs(messages, start_idx);
    if pruned == 0 { return Ok(0); }
    if !save_messages(ctx.core, ctx.session_id, messages, true).await {
        let mut map = ctx.core.sessions.lock().await;
        if let Some(data) = map.get_mut(ctx.session_id) {
            data.persisted_count = sessions::PERSISTED_STALE;
        } else {
            drop(map);
            sessions::save_messages(ctx.core, ctx.session_id, messages, &mut 0, true);
        }
    }
    let after = schema_tokens + messages.iter().map(ctx.estimate).sum::<usize>();
    ctx.core.send_agent(ctx.session_id, AgentEvent::Compacted { tokens_before: to_real(total, ctx.factor), tokens_after: to_real(after, ctx.factor), compacted_messages: pruned });
    Ok(pruned)
}

/// True when `m` is a tool message replaced in place by Tier-1 observation pruning.
pub fn is_obs_prune_stub(m: &ChatMessage) -> bool {
    m.role == "tool"
        && m.content.as_deref().is_some_and(|c| {
            (c.starts_with('[') && c.contains(" output elided (~") && c.ends_with(" to save context; re-run if needed]"))
                || (c.starts_with("[read_file ") && c.contains(" elided (~") && c.ends_with("; re-read if needed]"))
        })
}

/// True when `m` is a destructive compaction digest (`[context note: ...]`).
pub fn is_compaction_digest(m: &ChatMessage) -> bool {
    is_digest_message(m)
}

/// Base price-scaled cliff minimum before tiered `long_above` headroom.
fn cliff_base_tokens(prices: &crate::providers::Prices) -> usize {
    if prices.cached_input <= 0.0 {
        return CLIFF_MIN_TOKENS;
    }
    let r_cw = prices.new_input() / prices.cached_input;
    let r_out = prices.output / prices.cached_input;
    let scaled = 55_000.0 + 2_500.0 * r_cw + 1_200.0 * r_out;
    (scaled.round() as usize).clamp(CLIFF_MIN_TOKENS, 160_000)
}

/// Minimum context tokens before destructive rent-based cliff compaction may fire.
fn cliff_min_tokens(prices: &crate::providers::Prices, ctx: usize) -> usize {
    let base = cliff_base_tokens(prices);
    match prices.long_above {
        Some(t) if t >= 200_000 => base.max(t.saturating_mul(4) / 5),
        None if ctx >= 256_000 => base.max(150_000),
        _ => base,
    }
}

pub(crate) fn strip_cliff_reasoning(m: &mut ChatMessage) {
    let has_body = m.content.as_deref().is_some_and(|s| !s.is_empty())
        || m.tool_calls.as_deref().is_some_and(|c| !c.is_empty());
    if m.role != "assistant" || !has_body {
        return;
    }
    (m.reasoning_content, m.reasoning) = (None, None);
    let ok = |b: &Value| {
        b.get("type").and_then(Value::as_str) == Some("reasoning.text")
            && b.get("signature").is_none_or(Value::is_null)
            && b.get("data").is_none_or(Value::is_null)
    };
    let unsigned = m.reasoning_details.as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok())
        .is_some_and(|bs| !bs.is_empty() && bs.iter().all(ok));
    if unsigned {
        m.reasoning_details = None;
    }
}

fn clip_one_line(s: &str, max_chars: usize) -> String {
    let flat = crate::text::one_line(s);
    let trimmed = flat.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...", &trimmed[..idx]),
        None => trimmed.to_string(),
    }
}

fn clip_bash_output(res: &str) -> String {
    let flat = crate::text::one_line(res);
    let trimmed = flat.trim();
    let total_chars = res.chars().count();
    let flat_chars = trimmed.chars().count();
    if flat_chars <= 200 {
        return trimmed.to_string();
    }
    let head_end = trimmed.char_indices().nth(70).map_or(trimmed.len(), |(i, _)| i);
    let tail_start = trimmed.char_indices().nth(flat_chars.saturating_sub(110)).map_or(0, |(i, _)| i);
    format!("{} ... {} ([{total_chars} chars])", &trimmed[..head_end], &trimmed[tail_start..])
}

fn looks_like_read_error(res: &str) -> bool {
    let first = res.lines().next().unwrap_or("").trim();
    if first.is_empty()
        || first.as_bytes()[0].is_ascii_digit()
        || "offset |[image|(empty".split('|').any(|p| first.starts_with(p))
    {
        return false;
    }
    "cannot |missing |path |error|Error|permission |tool ".split('|').any(|p| first.starts_with(p))
        || "is a directory|not a UTF-8|not a regular file|escapes the project root|No such file"
            .split('|')
            .any(|s| first.contains(s))
}

/// Build the compact working-set header (`Modified files` + `Working set` with
/// scratch paths, last check, and recent failures) paired with cliff LLM notes
/// or the deterministic fallback skeleton.
fn build_cliff_header(dropped: &[ChatMessage], max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let (mut pending_edits, mut modified, mut ws) = (HashMap::<&str, String>::new(), Vec::<String>::new(), WorkingSet::default());
    for msg in dropped {
        ws.record_message(msg);
        if is_digest_message(msg) {
            continue;
        }
        if msg.role == "assistant" {
            for call in msg.tool_calls.iter().flatten() {
                if matches!(call.function.name.as_str(), "edit_file" | "write_file") {
                    if let Ok(v) = serde_json::from_str::<Value>(&call.function.arguments) {
                        if let Some(p) = v.get("path").and_then(Value::as_str) {
                            let path = clip_one_line(p, MAX_DIGEST_PATH_BYTES);
                            if !path.is_empty() {
                                pending_edits.insert(call.id.as_str(), path);
                            }
                        }
                    }
                }
            }
        } else if msg.role == "tool" {
            if let Some(path) = msg.tool_call_id.as_deref().and_then(|id| pending_edits.remove(id)) {
                if !looks_like_edit_error(msg.content.as_deref().unwrap_or("")) && !modified.contains(&path) {
                    modified.push(path);
                }
            }
        }
    }
    let mut hdr_lines = Vec::new();
    if !modified.is_empty() {
        hdr_lines.push(format!("Modified files: {}", modified.join(", ")));
    }
    if let Some(ws_line) = ws.format() {
        hdr_lines.push(ws_line);
    }
    let raw_hdr = hdr_lines.join("\n");
    if raw_hdr.is_empty() { String::new() } else { take_note_bytes(&raw_hdr, max_bytes).to_string() }
}

/// Build a compact deterministic action skeleton from dropped exchanges for
/// cliff fallback compaction. Skips prior context notes (never nests), never
/// reads reasoning fields, and always fits within `max_bytes` UTF-8 bytes.
pub(crate) fn build_cliff_skeleton(dropped: &[ChatMessage], max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let results: HashMap<&str, &str> = dropped
        .iter()
        .filter(|m| m.role == "tool" && !is_digest_message(m))
        .filter_map(|m| m.tool_call_id.as_deref().map(|id| (id, m.content.as_deref().unwrap_or(""))))
        .collect();
    let mut lines = Vec::<String>::new();
    for msg in dropped {
        if is_digest_message(msg) || msg.role != "assistant" {
            continue;
        }
        if let Some(calls) = msg.tool_calls.as_deref().filter(|c| !c.is_empty()) {
            for call in calls {
                let name = call.function.name.as_str();
                let res = results.get(call.id.as_str()).copied().unwrap_or("");
                let parsed = serde_json::from_str::<Value>(&call.function.arguments).ok();
                let arg = |k| parsed.as_ref().and_then(|v| v.get(k)?.as_str()).unwrap_or("");
                let line = match name {
                    "read_file" => {
                        let path = clip_one_line(arg("path"), 120);
                        if looks_like_read_error(res) {
                            format!("read_file({path}) -> {}", clip_one_line(res, 140))
                        } else {
                            let n = res.chars().count();
                            format!("read_file({path}) -> [omitted {n} chars; re-read if needed]")
                        }
                    }
                    "edit_file" | "write_file" => {
                        let path = clip_one_line(arg("path"), MAX_DIGEST_PATH_BYTES);
                        format!("{name}({path}) -> {}", clip_one_line(res, 140))
                    }
                    "grep" | "glob" => {
                        let (pat, p) = (arg("pattern"), arg("path"));
                        let q = if p.is_empty() { pat.to_string() } else { format!("{pat} in {p}") };
                        let (q, r) = (clip_one_line(&q, 60), clip_one_line(res, 120));
                        format!("{name}({q}) -> {r}")
                    }
                    "bash" => {
                        let cmd = match arg("command") { "" => call.function.arguments.as_str(), s => s };
                        format!("bash({}) -> {}", clip_one_line(cmd, 80), clip_bash_output(res))
                    }
                    _ => {
                        let (a, r) = (clip_one_line(&call.function.arguments, 60), clip_one_line(res, 120));
                        format!("{name}({a}) -> {r}")
                    }
                };
                lines.push(line);
            }
        } else if let Some(raw) = msg.content.as_deref() {
            let cleaned = crate::client::strip_leading_think(raw).unwrap_or_else(|| raw.to_string());
            let text = clip_one_line(&cleaned, 160);
            if !text.is_empty() {
                lines.push(format!("assistant: {text}"));
            }
        }
    }
    let header_owned = build_cliff_header(dropped, max_bytes / 2);
    let header = header_owned.as_str();
    let join = |mark: Option<&str>, body: &[String]| -> String {
        let head = (!header.is_empty()).then_some(header).into_iter().chain(mark);
        head.chain(body.iter().map(String::as_str)).collect::<Vec<_>>().join("\n")
    };
    let full = join(None, &lines);
    if full.len() <= max_bytes {
        return full;
    }
    const MARKER: &str = "... (earlier steps in archive)";
    let prefix_len = usize::from(!header.is_empty()) * (header.len() + 1) + MARKER.len() + 1;
    if prefix_len >= max_bytes {
        return take_note_bytes(&full, max_bytes).to_string();
    }
    let mut budget = max_bytes - prefix_len;
    let mut kept: Vec<String> = Vec::new();
    for line in lines.iter().rev() {
        let need = line.len() + usize::from(!kept.is_empty());
        if need <= budget {
            budget -= need;
            kept.push(line.clone());
        } else {
            if kept.is_empty() {
                kept.push(take_note_bytes(line, budget).to_string());
            }
            break;
        }
    }
    kept.reverse();
    join(Some(MARKER), &kept)
}

fn bash_command(args: &str) -> Option<String> {
    serde_json::from_str::<Value>(args).ok()?.get("command")?.as_str().map(str::to_string)
}

/// Shell operator separating two segments in a command line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellOp {
    Start,
    Seq,
    And,
    Or,
    Pipe,
}

/// Split a shell command into `(preceding_op, raw, unquoted)` segments on
/// unquoted separators (`;`, `|`, `||`, `&&`, newline) and return any trailing
/// pending separator. Quoted regions become a single `_` token in `unquoted` so
/// operators inside strings are ignored while quoted destinations (such as
/// `> "out file.txt"`) remain visible as non-empty arguments.
fn split_shell_ops(cmd: &str, mut op: ShellOp) -> (Vec<(ShellOp, String, String)>, ShellOp) {
    let mut out = Vec::new();
    let (mut raw, mut unq) = (String::new(), String::new());
    let chars: Vec<char> = cmd.chars().collect();
    let (mut i, mut quote) = (0, None::<char>);
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            raw.push(c);
            if q == '"' && c == '\\' && i + 1 < chars.len() {
                i += 1;
                raw.push(chars[i]);
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            raw.push(c);
            raw.push(chars[i + 1]);
            unq.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            raw.push(c);
            unq.push('_');
            i += 1;
            continue;
        }
        let sep = match (c, chars.get(i + 1)) {
            ('\n' | ';', _) => Some((1, ShellOp::Seq)),
            ('|', Some('|')) => Some((2, ShellOp::Or)),
            ('&', Some('&')) => Some((2, ShellOp::And)),
            ('|', _) => Some((1, ShellOp::Pipe)),
            _ => None,
        };
        if let Some((len, next_op)) = sep {
            let seg = (std::mem::take(&mut raw), std::mem::take(&mut unq));
            if !seg.0.trim().is_empty() {
                out.push((op, seg.0, seg.1));
                op = next_op;
            } else if next_op != ShellOp::Seq || c == ';' {
                op = next_op;
            }
            i += len;
            continue;
        }
        raw.push(c);
        unq.push(c);
        i += 1;
    }
    if !raw.trim().is_empty() {
        out.push((op, raw, unq));
        op = ShellOp::Seq;
    }
    (out, op)
}

fn split_shell_segments(cmd: &str) -> Vec<(String, String)> {
    split_shell_ops(cmd, ShellOp::Start).0.into_iter().map(|(_, raw, unq)| (raw, unq)).collect()
}

fn scratch_path(target: &str) -> Option<&str> {
    let t = target.trim_matches(|c| matches!(c, '\'' | '"')).trim_end_matches([';', ',', ')']);
    let ok = !t.is_empty()
        && t.len() <= MAX_DIGEST_PATH_BYTES
        && !t.split('/').any(|s| s == "..")
        && (t.starts_with("/tmp/")
            || t.starts_with("/var/tmp/")
            || t.starts_with("$TMPDIR/")
            || t.starts_with("${TMPDIR}/"));
    ok.then_some(t)
}

fn is_non_ws_target(target: &str) -> bool {
    let t = target.trim_matches(|c| matches!(c, '\'' | '"'));
    !t.is_empty()
        && !t.split('/').any(|seg| seg == "..")
        && (matches!(t, "/tmp" | "/var/tmp" | "$TMPDIR" | "${TMPDIR}")
            || t.starts_with("/dev/")
            || scratch_path(t).is_some())
}

fn read_shell_word(chars: &[char], i: &mut usize) -> Option<String> {
    while *i < chars.len() && chars[*i].is_whitespace() { *i += 1; }
    if *i >= chars.len() || matches!(chars[*i], '<' | '>') { return None; }
    let (mut word, mut quote) = (String::new(), None::<char>);
    while *i < chars.len() {
        let c = chars[*i];
        if let Some(q) = quote {
            if q == '"' && c == '\\' && *i + 1 < chars.len() { *i += 1; word.push(chars[*i]); }
            else if c == q { quote = None; }
            else { word.push(c); }
            *i += 1;
            continue;
        }
        if c.is_whitespace() || matches!(c, '<' | '>') { break; }
        if c == '\\' && *i + 1 < chars.len() { *i += 1; word.push(chars[*i]); *i += 1; continue; }
        if c == '\'' || c == '"' { quote = Some(c); *i += 1; continue; }
        word.push(c);
        *i += 1;
    }
    Some(word)
}

/// Parse one shell segment into unquoted argv words (excluding redirections),
/// whether any output redirection targets the workspace, and scratch `/tmp`/`$TMPDIR` output targets.
fn parse_shell_segment_targets(raw: &str) -> (Vec<String>, bool, Vec<String>) {
    let chars: Vec<char> = raw.chars().collect();
    let (mut i, mut words, mut ws_redirect, mut scratch) = (0, Vec::new(), false, Vec::new());
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() { i += 1; }
        if i >= chars.len() { break; }
        let mut p = i;
        if chars[p] == '&' && chars.get(p + 1) == Some(&'>') { p += 1; }
        else { while p < chars.len() && chars[p].is_ascii_digit() { p += 1; } }
        if matches!(chars.get(p), Some('>' | '<')) {
            let op = chars[p];
            i = p + 1;
            let mut is_out = op == '>';
            if op == '>' {
                if chars.get(i) == Some(&'>') || chars.get(i) == Some(&'|') { i += 1; }
                else if chars.get(i) == Some(&'&') { i += 1; is_out = false; }
            } else if chars.get(i) == Some(&'>') {
                i += 1;
                is_out = true;
            } else {
                while matches!(chars.get(i), Some('<' | '&')) { i += 1; }
            }
            if let Some(target) = read_shell_word(&chars, &mut i) {
                if is_out && !target.is_empty() {
                    if let Some(s) = scratch_path(&target) { scratch.push(s.to_string()); }
                    else if !is_non_ws_target(&target) { ws_redirect = true; }
                }
            }
            continue;
        }
        if let Some(word) = read_shell_word(&chars, &mut i) { words.push(word); }
    }
    (words, ws_redirect, scratch)
}

fn parse_shell_segment(raw: &str) -> (Vec<String>, bool) {
    let (words, ws_redirect, _) = parse_shell_segment_targets(raw);
    (words, ws_redirect)
}

fn extract_scratch_writes(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |cand: &str| {
        if let Some(p) = scratch_path(cand) {
            if !out.iter().any(|x| x == p) {
                out.push(p.to_string());
            }
        }
    };
    for (line, _) in split_heredoc_lines(cmd) {
        for (raw, _) in split_shell_segments(&line) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') { continue; }
            let (words, _, redirs) = parse_shell_segment_targets(&raw);
            for r in redirs { push(&r); }
            let Some((prog, args)) = prog_and_args(&words) else { continue };
            match prog {
                "tee" => args.iter().filter(|a| !a.starts_with('-')).for_each(|a| push(a)),
                "dd" => args.iter().filter_map(|a| a.strip_prefix("of=")).for_each(&mut push),
                "cp" | "mv" | "install" => {
                    if let Some(dst) = args.iter().rfind(|a| !a.starts_with('-')) { push(dst); }
                }
                _ => {
                    for (idx, a) in args.iter().enumerate() {
                        if let Some(p) = a.strip_prefix("--output=") { push(p); }
                        else if matches!(a.as_str(), "-o" | "--output") {
                            if let Some(p) = args.get(idx + 1) { push(p); }
                        }
                    }
                }
            }
        }
    }
    out
}

fn is_tool_wrapper_line(l: &str) -> bool {
    const P: &str = "exit code |killed by signal |[middle of output truncated|[start of output truncated|[output truncated|[… |[openmax:|[note:|[harness:";
    matches!(l, "[stderr]" | "(no output)") || P.split('|').any(|p| l.starts_with(p))
}

fn bash_failure_tail(res: &str) -> Option<String> {
    let stripped = res.strip_prefix("Error: ").unwrap_or(res);
    let is_err = res.starts_with("Error: ")
        || (stripped.starts_with("exit code ") && !stripped.starts_with("exit code 0"))
        || stripped.starts_with("killed by signal ")
        || stripped.starts_with("command timed out");
    if !is_err { return None; }
    let tail = stripped
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !is_tool_wrapper_line(l))
        .or_else(|| stripped.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("failed");
    Some(clip_one_line(tail, 90))
}

fn is_unrun_tool_reply(res: &str) -> bool {
    const P: &str = "Not run:|The user cancelled|This session is read-only|blocked|denied";
    let t = res.trim_start();
    P.split('|').any(|p| t.starts_with(p))
}

fn is_non_inspect_check_cmd(cmd: &str) -> bool {
    let t = cmd.trim();
    !t.is_empty()
        && !matches!(t, "true" | ":")
        && !is_inspect_cmd(t, true)
        && !(is_shell_file_read(t) && !is_build_or_test_cmd(t) && !is_workspace_edit_cmd(t))
        && classify_bash_for_closing(t).1
}

fn prog_and_args(words: &[String]) -> Option<(&str, &[String])> {
    let mut i = 0;
    while let Some(tok) = words.get(i).map(String::as_str) {
        let is_env = tok.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if is_env || matches!(tok, "sudo" | "command" | "env") { i += 1; continue; }
        break;
    }
    let prog = words.get(i)?.as_str();
    Some((prog.rsplit('/').next().unwrap_or(prog), &words[i + 1..]))
}

fn first_sub<'a>(args: &'a [String], valued: &str) -> Option<(&'a str, &'a [String])> {
    let mut i = 0;
    while let Some(a) = args.get(i).map(String::as_str) {
        if in_word_list(valued, a) { i += 2; continue; }
        if a.starts_with('-') || a.starts_with('+') { i += 1; continue; }
        return Some((a, &args[i + 1..]));
    }
    None
}

fn git_subcommand(args: &[String]) -> Option<&str> {
    first_sub(args, "-C -c --git-dir --work-tree").map(|(s, _)| s)
}

fn in_word_list(list: &str, word: &str) -> bool {
    list.split_whitespace().any(|w| w == word)
}

fn is_script_write(prog: &str, text: &str, include_cleanup: bool) -> bool {
    const PY_EDIT: &str = ".write_text( .write_bytes( shutil.copy shutil.move";
    const PY_CLEANUP: &str = "shutil. os.remove os.unlink os.rename os.replace os.makedirs .unlink( .mkdir( .rename(";
    const NODE_EDIT: &str = "writeFile appendFile createWriteStream cpSync copyFile";
    const NODE_CLEANUP: &str = "unlink renameSync mkdirSync rmSync";
    if matches!(prog, "python" | "python3") {
        let writes_open = text.contains("open(") && ["'w", "\"w", "'a", "\"a", "'x", "\"x", "'r+", "\"r+", "mode="].iter().any(|m| text.contains(m));
        writes_open || PY_EDIT.split_whitespace().any(|m| text.contains(m)) || (include_cleanup && PY_CLEANUP.split_whitespace().any(|m| text.contains(m)))
    } else if prog == "node" {
        NODE_EDIT.split_whitespace().any(|m| text.contains(m)) || (include_cleanup && NODE_CLEANUP.split_whitespace().any(|m| text.contains(m)))
    } else {
        false
    }
}

/// True when a shell segment's binary is a pure inspection/disassembly/search
/// command whose output redirect (`>`) captures inspection output rather than
/// authoring workspace code (used when `include_cleanup == false`).
fn is_inspect_redirect_prog(prog: &str, args: &[String], unq: &str) -> bool {
    const INSPECT_PROGS: &str = "objdump readelf nm strings hexdump xxd od file ls find rg grep head tail awk diff strace ltrace gdb";
    const READONLY_GIT: &str = "log diff status show branch tag rev-parse describe shortlog blame ls-files grep cat-file";
    let short_i = |a: &String| a.starts_with('-') && !a.starts_with("--") && a[1..].contains('i');
    in_word_list(INSPECT_PROGS, prog)
        || (prog == "cat" && !unq.contains("<<"))
        || (prog == "sed" && !args.iter().any(|a| a == "--in-place" || a.starts_with("--in-place=") || short_i(a)))
        || (prog == "git" && git_subcommand(args).is_some_and(|sub| in_word_list(READONLY_GIT, sub)))
}

/// True when one parsed shell segment mutates files; `count_redirect` controls
/// whether a workspace output redirect alone counts as an edit (disabled for
/// build/test log captures such as `cargo test > test.log`).
fn segment_writes_workspace(raw: &str, unq: &str, body: &str, include_cleanup: bool, count_redirect: bool) -> bool {
    const CLEANUP_PROGS: &str = "rm rmdir mkdir touch chmod chown ln truncate";
    const TARGET_PROGS: &str = "tee mv cp install dd";
    const EDIT_GIT: &str = "apply revert cherry-pick merge rebase am";
    const CLEANUP_GIT: &str = "checkout switch restore reset stash clean rm mv add commit";
    let targets_ws = |prog: &str, args: &[String]| -> bool {
        if prog == "dd" {
            return args.iter().filter_map(|a| a.strip_prefix("of=")).any(|t| !is_non_ws_target(t));
        }
        let (mut target_dir, mut i) = (None, 0);
        while i < args.len() {
            if let Some(d) = args[i].strip_prefix("--target-directory=") { target_dir = Some(d); }
            else if matches!(args[i].as_str(), "-t" | "--target-directory") { i += 1; target_dir = args.get(i).map(String::as_str); }
            i += 1;
        }
        if let Some(d) = target_dir { return !is_non_ws_target(d); }
        let paths: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
        if prog == "tee" { paths.iter().any(|t| !is_non_ws_target(t)) } else { paths.last().is_some_and(|dst| !is_non_ws_target(dst)) }
    };
    let (words, ws_redirect) = parse_shell_segment(raw);
    let prog_args = prog_and_args(&words);
    if count_redirect
        && ws_redirect
        && (include_cleanup || !prog_args.is_some_and(|(p, a)| is_inspect_redirect_prog(p, a, unq)))
    {
        return true;
    }
    let Some((prog, args)) = prog_args else { return false };
    let short_i = |a: &String| a.starts_with('-') && !a.starts_with("--") && a[1..].contains('i');
    let git_match = |sub: &str| in_word_list(EDIT_GIT, sub) || (include_cleanup && in_word_list(CLEANUP_GIT, sub));
    prog == "patch"
        || (include_cleanup && in_word_list(CLEANUP_PROGS, prog))
        || (in_word_list(TARGET_PROGS, prog) && (include_cleanup || targets_ws(prog, args)))
        || (include_cleanup && prog == "cat" && unq.contains("<<"))
        || (prog == "sed" && args.iter().any(|a| a == "--in-place" || a.starts_with("--in-place=") || short_i(a)))
        || (prog == "perl" && args.iter().any(short_i))
        || (prog == "git" && git_subcommand(args).is_some_and(git_match))
        || is_script_write(prog, raw, include_cleanup)
        || (unq.contains("<<") && !body.is_empty() && is_script_write(prog, body, include_cleanup))
}

/// True when a shell command mutates files; when `include_cleanup` is false
/// (used for `has_edit` cliff gating), scratch cleanup (`rm`, `mkdir`, `touch`,
/// `chmod`, `cp`/`mv`/`tee` targeting `/tmp` or `/dev`) and pure inspection
/// redirects (`objdump ... > out.asm`, `strings ... > s.txt`) do not count as authoring code.
fn classify_write_cmd(cmd: &str, include_cleanup: bool) -> bool {
    for (line, body) in split_heredoc_lines(cmd) {
        for (raw, unq) in split_shell_segments(&line) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if segment_writes_workspace(&raw, &unq, &body, include_cleanup, true) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_workspace_write_cmd(cmd: &str) -> bool { classify_write_cmd(cmd, true) }
pub(crate) fn is_workspace_edit_cmd(cmd: &str) -> bool { classify_write_cmd(cmd, false) }

/// Split a shell command into `(command_line, attached_heredoc_bodies)` pairs so
/// heredoc payload lines are never misclassified as standalone shell commands.
fn split_heredoc_lines(cmd: &str) -> Vec<(String, String)> {
    let mut pending: std::collections::VecDeque<(String, bool)> = std::collections::VecDeque::new();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut quote: Option<char> = None;
    for line in cmd.lines() {
        if quote.is_none() {
            if let Some((delim, strip_tabs)) = pending.front() {
                let trimmed = if *strip_tabs { line.trim_start_matches('\t') } else { line };
                if trimmed == delim {
                    pending.pop_front();
                } else if let Some((_, body)) = out.last_mut() {
                    body.push_str(line);
                    body.push('\n');
                }
                continue;
            }
        }
        let continuing = quote.is_some();
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if q == '"' && c == '\\' && i + 1 < chars.len() { i += 2; continue; }
                if c == q { quote = None; }
                i += 1;
                continue;
            }
            if c == '\\' && i + 1 < chars.len() { i += 2; continue; }
            if c == '\'' || c == '"' { quote = Some(c); i += 1; continue; }
            if c == '#' && (i == 0 || chars[i - 1].is_whitespace()) { break; }
            if c == '<' && chars.get(i + 1) == Some(&'<') {
                if chars.get(i + 2) == Some(&'<') { i += 3; continue; }
                i += 2;
                let strip_tabs = chars.get(i) == Some(&'-');
                if strip_tabs { i += 1; }
                while i < chars.len() && matches!(chars[i], ' ' | '\t') { i += 1; }
                let (mut delim, mut dq) = (String::new(), None::<char>);
                while i < chars.len() {
                    let ch = chars[i];
                    if let Some(q) = dq {
                        if ch == q { dq = None; } else { delim.push(ch); }
                        i += 1;
                    } else if ch.is_whitespace() || matches!(ch, '<' | '>' | ';' | '|' | '&' | ')') {
                        break;
                    } else if ch == '\\' && i + 1 < chars.len() {
                        delim.push(chars[i + 1]);
                        i += 2;
                    } else if ch == '\'' || ch == '"' {
                        dq = Some(ch);
                        i += 1;
                    } else {
                        delim.push(ch);
                        i += 1;
                    }
                }
                if !delim.is_empty() {
                    pending.push_back((delim, strip_tabs));
                }
                continue;
            }
            i += 1;
        }
        if continuing {
            if let Some((prev, _)) = out.last_mut() {
                prev.push('\n');
                prev.push_str(line);
            }
        } else {
            out.push((line.to_string(), String::new()));
        }
    }
    out
}

fn set_opt(a: &[String], pre: &str, ch: char, opt: &str) -> bool {
    a.iter().enumerate().any(|(i, x)| {
        x.strip_prefix(pre).is_some_and(|s| {
            !s.starts_with('-') && (s.contains(ch) || (s.ends_with('o') && a.get(i + 1).is_some_and(|v| v == opt)))
        })
    })
}

fn is_verify_seg(p: &str, a: &[String]) -> bool {
    const DIR: &str = "pytest py.test ctest tox nox jest vitest mocha ava tap playwright cypress rspec minitest phpunit mypy pyright flake8 pylint tsc shellcheck hadolint ruff eslint biome make gmake cmake ninja rustc gcc g++ clang clang++ cc javac";
    const SUB: &str = "test t check c clippy build b nextest bench vet lint typecheck compile verify";
    const PY: &str = "pytest unittest mypy pyright ruff flake8 pylint compileall doctest";
    let has = |l| a.iter().any(|x| in_word_list(l, x));
    let s = first_sub(a, "-C --manifest-path --target-dir --color --prefix --cwd --dir --directory --project --python");
    if has("-V --version -h --help") { return false; }
    if in_word_list(DIR, p) { return !has("--fix --write clean install uninstall"); }
    if in_word_list("cargo go dotnet zig swift mix deno npm yarn pnpm bun", p) {
        return s.is_some_and(|(k, r)| in_word_list(SUB, k) || (k == "run" && in_word_list("npm yarn pnpm bun", p) && r.first().is_some_and(|x| !in_word_list("install setup prepare format fmt", x))));
    }
    if in_word_list("npx bunx uv poetry pipenv pdm hatch bundle", p) {
        let i = if matches!(p, "npx" | "bunx") { first_sub(a, "-p --package -c") } else { s.filter(|(k, _)| *k == if p == "bundle" { "exec" } else { "run" }).and_then(|(_, r)| first_sub(r, "--extra --with --python -p")) };
        return i.is_some_and(|(q, r)| is_verify_seg(q.rsplit('/').next().unwrap_or(q), r));
    }
    (matches!(p, "python" | "python3") && a.windows(2).any(|w| w[0] == "-m" && in_word_list(PY, &w[1])))
        || (p == "node" && has("--test"))
        || (in_word_list("mvn mvnw gradle gradlew", p) && a.iter().any(|x| in_word_list(SUB, x.rsplit(':').next().unwrap_or(""))))
}

fn classify_bash_inner(cmd: &str) -> (bool, bool, bool, bool) {
    if is_inspect_cmd(cmd, false) { return (false, false, false, false); }
    let (mut edited, mut checked, mut verify, mut pending_op, mut in_or, mut pipe_bt) = (false, false, false, ShellOp::Start, false, false);
    let (mut errexit, mut pipefail, mut masked, mut unguarded, mut pipe_v, mut pipe_masked) = (false, false, is_non_failfast_check(cmd), false, false, false);
    for (line, body) in split_heredoc_lines(cmd) {
        if line.trim().is_empty() || line.trim_start().starts_with('#') { continue; }
        let (segs, next_op) = split_shell_ops(&line, pending_op);
        pending_op = next_op;
        for (op, raw, unq) in segs {
            match op {
                ShellOp::Start | ShellOp::Seq => (in_or, pipe_bt, pipe_v) = (false, false, false),
                ShellOp::Or => (in_or, pipe_bt, pipe_v) = (true, false, false),
                ShellOp::And => (pipe_bt, pipe_v) = (false, false),
                ShellOp::Pipe => masked |= pipe_v && !pipefail,
            }
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') { continue; }
            masked |= matches!(op, ShellOp::Start | ShellOp::Seq) && unguarded && !errexit;
            let (words, _) = parse_shell_segment(&raw);
            let pa = prog_and_args(&words);
            if op == ShellOp::Pipe && pipe_v && !pipefail && pa.is_some_and(|(p, _)| matches!(p, "tail" | "head" | "grep" | "egrep" | "fgrep" | "rg")) {
                pipe_masked = true;
            }
            if let Some(("set", a)) = pa {
                errexit = (errexit || set_opt(a, "-", 'e', "errexit")) && !set_opt(a, "+", 'e', "errexit");
                pipefail = (pipefail || set_opt(a, "-", '\0', "pipefail")) && !set_opt(a, "+", '\0', "pipefail");
                continue;
            }
            let bt = is_build_or_test_cmd(&raw);
            let seg_edits = !(op == ShellOp::Pipe && pipe_bt && pa.map(|(p, _)| p) == Some("tee")) && segment_writes_workspace(&raw, &unq, &body, false, !bt);
            pipe_bt |= bt;
            if seg_edits {
                (edited, checked, verify, unguarded, pipe_v) = (true, false, false, false, false);
            } else if in_or {
                let ff = pa.is_some_and(|(p, a)| matches!(p, "exit" | "return") && a.first().map(String::as_str) != Some("0"));
                if verify { unguarded &= !ff; masked |= !ff; }
            } else {
                checked |= !is_inspect_cmd(&raw, false);
                if !is_inspect_cmd(&raw, true) && pa.is_some_and(|(p, a)| is_verify_seg(p, a)) {
                    (verify, unguarded, pipe_v) = (true, true, true);
                }
            }
        }
    }
    (edited, checked, verify && !masked, pipe_masked)
}

/// Classify a passing bash command for `ClosingCheck`: returns
/// `(edited_workspace, checked_after_last_edit, clean_verify_after_last_edit)`.
pub(crate) fn classify_bash_for_closing(cmd: &str) -> (bool, bool, bool) {
    let (e, c, v, _) = classify_bash_inner(cmd);
    (e, c, v)
}

/// True when a verification/test command is piped into `tail`/`head`/`grep`/`rg` without `pipefail`.
pub(crate) fn is_pipe_masked_verify(cmd: &str) -> bool { classify_bash_inner(cmd).3 }

/// True when every shell segment is read-only listing/viewing (`include_search` adds `rg`/`grep`/`nl`/`less`/`more`/`sed -n`).
pub(crate) fn is_inspect_cmd(cmd: &str, include_search: bool) -> bool {
    const SHALLOW: &str = "ls stat cat head tail wc pwd echo printf find";
    const SEARCH: &str = "rg grep nl less more";
    if cmd.contains("$(") || cmd.contains('`') { return false; }
    let segs = split_shell_segments(cmd);
    !segs.is_empty() && segs.into_iter().all(|(raw, unq)| {
        let (words, ws_redirect) = parse_shell_segment(&raw);
        !ws_redirect && !unq.contains("<<") && prog_and_args(&words).is_some_and(|(prog, args)| match prog {
            "git" => git_subcommand(args).is_some_and(|s| matches!(s, "status" | "diff" | "log")),
            "find" => !args.iter().any(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete")),
            "sed" if include_search => args.iter().any(|a| matches!(a.as_str(), "-n" | "--quiet" | "--silent")),
            _ => in_word_list(SHALLOW, prog) || (include_search && in_word_list(SEARCH, prog)),
        })
    })
}

fn split_unquoted<'a>(s: &'a str, sep: &str) -> Vec<&'a str> {
    let (mut q, mut esc, mut start, mut i, mut out, b) = (None::<u8>, false, 0, 0, Vec::new(), s.as_bytes());
    while i < b.len() {
        match (esc, q, b[i]) {
            (true, _, _) => esc = false,
            (false, q0, b'\\') if q0 != Some(b'\'') => esc = true,
            (false, Some(q0), c) if c == q0 => q = None,
            (false, None, c @ (b'\'' | b'"')) => q = Some(c),
            (false, None, _) if b[i..].starts_with(sep.as_bytes()) => {
                out.push(&s[start..i]);
                i += sep.len();
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// True when a `;`-chained check lacks fail-fast guards and masks `diff`/`cmp`/`grep -q` with `echo`/`printf`.
pub(crate) fn is_non_failfast_check(cmd: &str) -> bool {
    let clauses = split_unquoted(cmd, ";");
    if clauses.len() < 2 { return false; }
    let mut saw_cmp = false;
    for clause in clauses {
        let (mut clause_cmp, mut clause_guarded) = (false, false);
        for (or_idx, branch) in split_unquoted(clause, "||").into_iter().enumerate() {
            for (raw, _) in split_shell_segments(branch) {
                let (words, _) = parse_shell_segment(&raw);
                let Some((prog, args)) = prog_and_args(&words) else { continue };
                if prog == "set" && set_opt(args, "-", 'e', "errexit") { return false; }
                if saw_cmp && matches!(prog, "echo" | "printf") { return true; }
                clause_guarded |= or_idx > 0 && matches!(prog, "exit" | "return");
                clause_cmp |= matches!(prog, "diff" | "cmp")
                    || (prog == "grep" && (set_opt(args, "-", 'q', "\0") || args.iter().any(|a| a == "--quiet" || a == "--silent")));
            }
        }
        saw_cmp |= clause_cmp && !clause_guarded;
    }
    false
}

/// True when a shell command contains a foreground `sleep` of 30 seconds or longer.
pub(crate) fn has_long_sleep_cmd(cmd: &str) -> bool {
    let parse_secs = |a: &str| -> Option<f64> {
        let (n, m) = match a.as_bytes().last() {
            Some(b's') => (1, 1.0),
            Some(b'm') => (1, 60.0),
            Some(b'h') => (1, 3600.0),
            Some(b'd') => (1, 86400.0),
            _ => (0, 1.0),
        };
        a[..a.len() - n].parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v * m)
    };
    split_heredoc_lines(cmd).into_iter().any(|(line, _)| {
        split_shell_segments(&line).into_iter().any(|(raw, _)| {
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') { return false; }
            let (words, _) = parse_shell_segment(&raw);
            let skip = words.iter().take_while(|w| in_word_list("do then else if while until ! {", w)).count();
            prog_and_args(&words[skip..]).is_some_and(|(p, a)| {
                p == "sleep" && !a.is_empty() && a.last().map(String::as_str) != Some("&")
                    && a.iter().try_fold(0.0, |t, x| parse_secs(x).map(|s| t + s)).is_some_and(|t| t >= 30.0)
            })
        })
    })
}

pub(crate) fn is_build_or_test_cmd(cmd: &str) -> bool {
    const BUILD_PROGS: &str = "cargo rustc make cmake ninja npm yarn pnpm bun pytest go mvn gradle pip pip3 uv poetry docker gcc g++ clang cc ctest tox";
    const PY_MODS: &str = "pytest unittest pip build venv";
    split_shell_segments(cmd).into_iter().any(|(raw, _)| {
        let (words, _) = parse_shell_segment(&raw);
        prog_and_args(&words).is_some_and(|(p, a)| {
            in_word_list(BUILD_PROGS, p)
                || (matches!(p, "python" | "python3") && a.windows(2).any(|w| w[0] == "-m" && in_word_list(PY_MODS, &w[1])))
                || (p == "node" && raw.contains("--test"))
        })
    })
}

fn is_clean_check_cmd(cmd: &str) -> bool {
    is_build_or_test_cmd(cmd)
        || split_heredoc_lines(cmd).into_iter().any(|(line, _)| {
            split_shell_segments(&line).into_iter().any(|(raw, _)| {
                let (words, ws_redirect) = parse_shell_segment(&raw);
                !ws_redirect
                    && prog_and_args(&words).is_some_and(|(prog, args)| {
                        prog == "git" && matches!(git_subcommand(args), Some("diff" | "status"))
                    })
            })
        })
}

/// Extract the target file basename of a read-only file-inspection bash command
/// (used by the micro-slice spin breaker to detect repeated small inspections of
/// the same file without editing or running tests).
/// True when `path` targets the harness-scoped scratch/check temp directories rather than project files.
pub(crate) fn is_scoped_scratch_path(path: &str) -> bool {
    let (p, t) = (Path::new(path.trim()), std::env::temp_dir());
    let hit = |r: &Path| p.starts_with(r.join("openmax-scratch")) || p.starts_with(r.join("openmax-check"));
    hit(Path::new("/tmp")) || hit(Path::new("/var/tmp")) || hit(&t)
}

fn is_scratch_only_edit(args: &Value) -> bool {
    let paths = crate::tools::edit_target_paths(args);
    !paths.is_empty() && paths.iter().all(|p| is_scoped_scratch_path(p))
}

pub(crate) fn target_basename(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches(|c| matches!(c, '\'' | '"')).trim_end_matches('/');
    if cleaned.is_empty() || matches!(cleaned, "-" | "." | "..") {
        return None;
    }
    Path::new(cleaned)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && !matches!(*s, "." | ".."))
        .map(str::to_string)
}

pub(crate) fn inspect_bash_target(cmd: &str) -> Option<String> {
    if is_workspace_write_cmd(cmd) || is_build_or_test_cmd(cmd) {
        return None;
    }
    if !(is_inspect_cmd(cmd, true) || is_shell_file_read(cmd)) {
        return None;
    }
    for (raw, _) in split_shell_segments(cmd) {
        let (words, _) = parse_shell_segment(&raw);
        let Some((prog, args)) = prog_and_args(&words) else { continue };
        let takes_pattern = matches!(prog, "sed" | "awk" | "grep" | "rg");
        let is_file_prog = takes_pattern
            || matches!(
                prog,
                "cat" | "head" | "tail" | "nl" | "less" | "more" | "objdump" | "readelf" | "nm" | "strings" | "hexdump" | "xxd" | "od"
            );
        if !is_file_prog {
            continue;
        }
        let mut has_expr = false;
        let mut seen_positional = 0usize;
        let mut i = 0;
        let mut after_dd = false;
        while i < args.len() {
            let a = args[i].as_str();
            if !after_dd && a == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if !after_dd && a.starts_with('-') && a.len() > 1 {
                if takes_pattern && matches!(a, "-e" | "-f" | "--regexp" | "--file") {
                    has_expr = true;
                    i += 2;
                    continue;
                }
                let takes_val = match a {
                    "-n" | "--lines" | "-c" | "--bytes" => matches!(prog, "head" | "tail"),
                    "-v" | "-F" => prog == "awk",
                    "-b" | "-s" | "-w" | "-j" | "-N" | "-t" | "-A" | "-B" | "-C" | "-m" | "-g"
                    | "--max-count" | "--glob" | "--start-address" | "--stop-address" => true,
                    _ => false,
                };
                if takes_val {
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            seen_positional += 1;
            if takes_pattern && !has_expr && seen_positional == 1 {
                i += 1;
                continue;
            }
            if let Some(base) = target_basename(a) {
                return Some(base);
            }
            i += 1;
        }
    }
    None
}

/// True for read-only exploration tool calls (used for dropped-read counting
/// and post-cliff aftermath tracking).
pub(crate) fn is_readonly_tool_call(name: &str, args: &str) -> bool {
    if matches!(name, "read_file" | "glob" | "grep" | "list_dir" | "ls") {
        return true;
    }
    if name == "bash" {
        return bash_command(args)
            .is_some_and(|cmd| !is_workspace_write_cmd(&cmd) && !is_build_or_test_cmd(&cmd));
    }
    false
}

fn is_shell_file_read(cmd: &str) -> bool {
    split_shell_segments(cmd).into_iter().any(|(raw, _)| {
        let (words, _) = parse_shell_segment(&raw);
        let Some((prog, args)) = prog_and_args(&words) else { return false };
        matches!(
            prog,
            "cat" | "head" | "tail" | "nl" | "less" | "more"
                | "objdump" | "readelf" | "nm" | "strings" | "grep" | "rg" | "awk"
        ) || (prog == "sed" && args.iter().any(|a| a == "-n" || a == "--quiet" || a == "--silent"))
    })
}

/// Estimated tokens of `read_file` results and read-only shell file-viewing
/// commands in `messages[head..protected_tail_start(messages, head)]`.
pub(crate) fn dropped_reads(messages: &[ChatMessage], estimate: &dyn Fn(&ChatMessage) -> usize) -> usize {
    let head = pinned_head(messages).min(messages.len());
    let span = &messages[head..protected_tail_start(messages, head).max(head)];
    let calls: BTreeSet<&str> = span
        .iter()
        .flat_map(|m| m.tool_calls.iter().flatten())
        .filter(|c| {
            c.function.name == "read_file"
                || (c.function.name == "bash"
                    && is_readonly_tool_call("bash", &c.function.arguments)
                    && bash_command(&c.function.arguments).is_some_and(|cmd| is_shell_file_read(&cmd)))
        })
        .map(|c| c.id.as_str())
        .collect();
    span.iter()
        .filter(|m| m.tool_call_id.as_deref().is_some_and(|id| calls.contains(id)))
        .map(estimate)
        .sum()
}

fn can_prune(messages: &[ChatMessage]) -> bool {
    let head = pinned_head(messages).min(messages.len());
    let protected = messages.len().saturating_sub(protected_tail_start(messages, head));
    let has_note = messages.get(head).is_some_and(is_digest_message);
    messages.len() > head + protected + usize::from(has_note)
        && messages.len() > (head + 4).max(head + protected)
}

/// Rent-vs-buy decision for priced cliff compaction in real tokens.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reset_due(
    prices: &crate::providers::Prices,
    rent: f64,
    context: usize,
    rebuilt: usize,
    pinned: usize,
    re_read: usize,
    extra_reqs: f64,
    mean_output: f64,
    summary_output: f64,
) -> bool {
    if !prices.is_valid() {
        return false;
    }
    let post = rebuilt.saturating_add(re_read);
    let (m, m_after) = (prices.tier_mult(context), prices.tier_mult(post));
    let gain = context as f64 * prices.cached_input * m - post as f64 * prices.cached_input * m_after;
    if gain <= 0.0 {
        return false;
    }
    let cached_pinned = if pinned >= 1_024 { pinned } else { 0 };
    let summary = if summary_output > 0.0 {
        context as f64 * prices.cached_input * m
            + 250.0 * prices.new_input() * m
            + summary_output * prices.output
    } else {
        0.0
    };
    let rebuild_cost = rebuilt.saturating_sub(cached_pinned) as f64
        * (prices.new_input() - prices.cached_input).max(0.0)
        * m_after
        + re_read as f64 * prices.new_input() * m_after;
    let extra = extra_reqs
        * ((rebuilt as f64 + re_read as f64 * 0.5) * prices.cached_input * m_after
            + mean_output * prices.output);
    let total_cost = summary + rebuild_cost + extra;
    let r_cw = if prices.cached_input > 0.0 { prices.new_input() / prices.cached_input } else { 1.0 };
    let max_be = CLIFF_MAX_BREAKEVEN_TURNS.max((r_cw * 0.55).min(25.0));
    total_cost / gain <= max_be && rent >= total_cost
}

#[derive(Default)]
struct CliffAftermath {
    pre_mean_growth: usize,
    rounds: u32,
    reqs: u32,
    growth: usize,
    awaiting_first_prompt: bool,
    prev_readonly: bool,
}

/// Turn-scoped compaction state: soft-cut waits, reset counts, pre-edit room,
/// and priced cliff rent and tier-cliff lookahead.
#[derive(Default)]
pub(crate) struct TurnCompaction {
    pub soft_spent: Option<usize>,
    pub resets: u32,
    pub pre_edit_room: Option<bool>,
    pub priced_resets: u32,
    pub tier_resets: u32,
    pub obs_prunes: u32,
    pub has_edit: bool,
    in_cut_retry: bool,
    tier_cut_pending: bool,
    obs_prune_pending: bool,
    spin_cut_pending: bool,
    collapse_cut_pending: bool,
    seen_reasoning: bool,
    consec_zero_reason: u16,
    collapse_compactions: u8,
    pending_note: Option<&'static str>,
    rent: f64,
    pending_rent: f64,
    pending_round: bool,
    round_executed: bool,
    round_failed: bool,
    round_edited: bool,
    round_clean_check: bool,
    round_calls: u16,
    round_slice_target: Option<String>,
    slice_spin_target: Option<String>,
    slice_spin_streak: u16,
    zero_edit_spin_cuts: u8,
    last_round_clean_check: bool,
    consec_fail_rounds: u8,
    cooldown: u32,
    obs_cooldown: u32,
    executed_rounds: u32,
    since_cut: u32,
    edited_since_cut: bool,
    rapid_refills: u8,
    cut_refill_counted: bool,
    last_rebuilt: usize,
    last_a: usize,
    reqs: u32,
    prev_prompt: Option<usize>,
    total_growth: usize,
    growth_steps: u32,
    total_output: usize,
    learned: Option<(usize, f64)>,
    aftermath: Option<CliffAftermath>,
}

impl TurnCompaction {
    fn mean_growth(&self) -> f64 {
        if self.growth_steps > 0 { self.total_growth as f64 / self.growth_steps as f64 } else { 2_000.0 }
    }

    fn mean_output(&self) -> f64 {
        if self.reqs > 0 { self.total_output as f64 / self.reqs as f64 } else { 0.0 }
    }

    pub fn take_note(&mut self) -> Option<String> {
        self.pending_note.take().map(str::to_string)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &mut self,
        endpoint: &crate::providers::ActiveEndpoint,
        settings: &crate::config::Settings,
        budget: usize,
        schema_tokens: usize,
        factor: f64,
        prompt_ratio: Option<f64>,
        edited: bool,
        forced: bool,
        messages: &[ChatMessage],
        estimate: &dyn Fn(&ChatMessage) -> usize,
    ) -> (usize, usize, bool) {
        let keep = requested_keep(settings.compaction_keep_tokens, prompt_ratio);
        self.has_edit |= edited;
        (self.tier_cut_pending, self.obs_prune_pending) = (false, false);
        (self.spin_cut_pending, self.collapse_cut_pending) = (false, false);
        self.in_cut_retry = messages.last().is_some_and(|m| {
            m.harness_note
                && m.content.as_deref().is_some_and(|c| c.starts_with("[reply cut:") || c.starts_with("[empty reply:"))
        });
        let pre_edit = *self.pre_edit_room.get_or_insert_with(|| {
            to_real(schema_tokens + messages.iter().map(estimate).sum::<usize>(), factor) <= endpoint.turn_ceiling(0, false)
        }) && !edited;
        let base = compaction_trigger(budget, schema_tokens, endpoint.turn_ceiling(self.resets, pre_edit), keep, prompt_ratio, messages, estimate);
        let trigger = self.soft_spent.map_or(base, |at| at.saturating_add((base / 4).min(keep)).max(base).min(budget));
        if forced {
            return (trigger, size_keep(keep, messages, estimate), false);
        }
        let before = schema_tokens + messages.iter().map(estimate).sum::<usize>();
        let live_turn = !self.in_cut_retry && self.soft_spent.is_none() && before > 1;
        let cap = settings.compaction_max_resets;
        let used = self.priced_resets + u32::from(self.collapse_compactions);
        let cap_ok = self.collapse_compactions < 2 && cap.is_none_or(|c| used + self.resets < c);
        if live_turn && self.consec_zero_reason >= 15 && cap_ok && can_prune(messages) {
            self.collapse_cut_pending = true;
            let collapse_keep = keep.min(to_estimate(COLLAPSE_KEEP_TOKENS, setting_factor(prompt_ratio))).min(OBS_PRUNE_KEEP_FLAG - 1);
            return (trigger.min(before - 1), collapse_keep, true);
        }
        let max_resets = cap.unwrap_or(DEFAULT_MAX_PRICED_RESETS);
        if let Some(prices) = endpoint.prices.filter(|p| max_resets > 0 && p.is_valid()) {
            let real_factor = setting_factor(prompt_ratio);
            let c = to_real(before, real_factor);
            let cliff_keep = if settings.compaction_keep_tokens.is_some() {
                keep
            } else {
                keep.min(to_estimate(CLIFF_KEEP_TOKENS, real_factor))
            }
            .min(OBS_PRUNE_KEEP_FLAG - 1);
            let head = pinned_head(messages).min(messages.len());
            let pinned_est = schema_tokens + messages[..head].iter().map(estimate).sum::<usize>();
            let pinned = to_real(pinned_est, real_factor);
            let tail = protected_tail_start(messages, head);
            let strip_tail = crate::client::allows_cliff_reasoning_strip(&endpoint.model, &endpoint.base_url);
            let tail_est: usize = messages[tail..]
                .iter()
                .chain(restored_prompt(&messages[tail..], &messages[head..tail]))
                .map(|m| {
                    if !strip_tail || m.role != "assistant" {
                        return estimate(m);
                    }
                    let mut tmp = m.clone();
                    strip_cliff_reasoning(&mut tmp);
                    estimate(&tmp)
                })
                .sum();
            let irreducible = pinned_est + DIGEST_NOTE_ALLOWANCE_TOKENS + tail_est;
            let q = to_real(cut_target(before, cliff_keep, schema_tokens, messages, estimate).max(irreducible), real_factor);
            let d = to_real(dropped_reads(messages, estimate), real_factor);
            let a_prior = (d as f64 * CLIFF_REREAD_PRIOR).round() as usize;
            let e_prior = a_prior as f64 / self.mean_growth().max(500.0);
            let live = self.aftermath.as_ref().map(|af| (af.growth, af.reqs as f64));
            let (a, e) = [self.learned, live].into_iter().flatten().fold((a_prior, e_prior), |(a, e), (la, le)| (a.max(la), e.max(le)));
            (self.last_rebuilt, self.last_a) = (q, a);
            let min_tokens = cliff_min_tokens(&prices, endpoint.context_tokens);
            let tier_headroom = (self.mean_growth().round() as usize).clamp(4_000, 16_000) + 1_024;
            let tier_due = prices.long_above.is_some_and(|tier| {
                tier > min_tokens
                    && prices.tier_mult(tier.saturating_add(1)) > 1.0
                    && self.tier_resets < MAX_TIER_RESETS
                    && c.saturating_add(tier_headroom) >= tier
                    && q.saturating_add(a) < tier
                    && c > q.saturating_add(16_000)
                    && self.cooldown <= CLIFF_COOLDOWN_REQS - 2
            });
            let can_act = self.rapid_refills < 2 && !self.last_round_clean_check && self.cooldown == 0;
            let emergency = cap.is_none()
                && used >= max_resets
                && used < max_resets.saturating_add(3)
                && c >= (min_tokens * 2).max(160_000);
            let under_cap = used < max_resets && c >= min_tokens;
            let rent_due = can_act
                && (under_cap || emergency)
                && (self.has_edit || self.executed_rounds >= ZERO_EDIT_SAFETY_ROUNDS)
                && (self.consec_fail_rounds == 0 || self.consec_fail_rounds >= 3 || c >= min_tokens * 2)
                && reset_due(&prices, self.rent, c, q, pinned, a, e, self.mean_output(), CLIFF_SUMMARY_OUTPUT);
            let spin_due = can_act
                && !self.has_edit
                && self.zero_edit_spin_cuts < 2
                && used < max_resets
                && self.executed_rounds > ZERO_EDIT_SAFETY_ROUNDS
                && self.slice_spin_streak >= ZERO_EDIT_SAFETY_ROUNDS as u16
                && c >= CLIFF_KEEP_TOKENS * 2;
            let obs_min_tokens = cliff_base_tokens(&prices).min(80_000);
            let obs_standalone = can_act
                && c >= obs_min_tokens
                && self.executed_rounds.max(self.reqs) >= OBS_PRUNE_COOLDOWN_REQS;
            let obs_ready = live_turn
                && !spin_due
                && self.obs_prunes < OBS_PRUNE_MAX_PER_TURN
                && self.obs_cooldown == 0
                && (tier_due || rent_due || obs_standalone);
            if let Some(plan) = obs_ready.then(|| plan_obs_prune(messages, &prices, real_factor, estimate)).flatten() {
                let clears_tier = !tier_due
                    || prices.long_above.is_none_or(|tier| {
                        c.saturating_sub(plan.droppable_real).saturating_add(tier_headroom) < tier
                    });
                if clears_tier {
                    self.obs_prune_pending = true;
                    return (trigger.min(before - 1), OBS_PRUNE_KEEP_FLAG | plan.first_masked_idx, true);
                }
            }
            if live_turn && (tier_due || rent_due || spin_due) && can_prune(messages) {
                self.tier_cut_pending = tier_due;
                self.spin_cut_pending = spin_due && !tier_due && !rent_due;
                return (trigger.min(before - 1), cliff_keep, true);
            }
        }
        (trigger, keep, false)
    }

    pub fn on_response(&mut self, ep: &crate::providers::ActiveEndpoint, result: &CompletionResult, edited: bool) {
        use crate::config::ReasoningEffort as E;
        self.has_edit |= edited;
        let calls = &result.tool_calls;
        let active = !self.in_cut_retry && !calls.is_empty();
        (self.pending_rent, self.pending_round, self.round_executed, self.round_failed, self.round_edited, self.round_clean_check) =
            (0.0, active, false, false, false, false);
        let rt = result.usage.and_then(|u| u.reasoning_tokens).unwrap_or(0);
        let long_r = |s: &Option<String>| s.as_deref().is_some_and(|t| t.trim().len() > 16);
        let effort = !matches!(ep.reasoning_effort, None | Some(E::None | E::Minimal));
        if rt > 4 || long_r(&result.reasoning_content) || long_r(&result.reasoning) {
            (self.seen_reasoning, self.consec_zero_reason, self.pending_note) = (true, 0, None);
        } else if effort && self.seen_reasoning && active && result.content.trim().len() <= 24 {
            self.consec_zero_reason = self.consec_zero_reason.saturating_add(1);
            if self.consec_zero_reason == 10 { self.pending_note = Some(ZERO_REASON_NOTE); }
        }
        let mut step_growth = 0usize;
        if let Some(u) = result.usage {
            let pt = u.prompt_tokens as usize;
            if let Some(prev) = self.prev_prompt {
                step_growth = pt.saturating_sub(prev);
                self.total_growth = self.total_growth.saturating_add(step_growth);
                self.growth_steps = self.growth_steps.saturating_add(1);
            }
            self.prev_prompt = Some(pt);
            self.reqs = self.reqs.saturating_add(1);
            self.total_output = self.total_output.saturating_add(u.output_tokens as usize);
            let min_tokens = ep.prices.map_or(80_000, |p| cliff_min_tokens(&p, ep.context_tokens));
            if self.priced_resets > 0 && pt > 0 {
                if pt >= min_tokens
                    && !self.cut_refill_counted
                    && (self.since_cut <= 3 || (self.since_cut <= 12 && !self.edited_since_cut))
                {
                    (self.cut_refill_counted, self.rapid_refills) = (true, self.rapid_refills.saturating_add(1));
                } else if (self.since_cut >= 13 || (self.since_cut >= 4 && self.edited_since_cut))
                    && (pt < min_tokens || !self.cut_refill_counted)
                {
                    self.rapid_refills = 0;
                }
            }
            if let Some(p) = ep.prices.filter(|p| (self.has_edit || self.executed_rounds >= ZERO_EDIT_SAFETY_ROUNDS) && active && p.is_valid()) {
                let post = self.last_rebuilt.saturating_add(self.last_a);
                self.pending_rent = (pt as f64 * p.cached_input * p.tier_mult(pt)
                    - post as f64 * p.cached_input * p.tier_mult(post))
                .max(0.0);
            }
        }
        if let Some(mut af) = active.then(|| self.aftermath.take()).flatten() {
            if af.awaiting_first_prompt {
                af.awaiting_first_prompt = false;
            } else if af.prev_readonly {
                af.growth = af.growth.saturating_add(step_growth.saturating_sub(af.pre_mean_growth));
            }
            let any_readonly = calls.iter().any(|c| is_readonly_tool_call(&c.function.name, &c.function.arguments));
            let all_readonly = calls.iter().all(|c| is_readonly_tool_call(&c.function.name, &c.function.arguments));
            af.prev_readonly = any_readonly;
            af.rounds = af.rounds.saturating_add(1);
            if all_readonly {
                af.reqs = af.reqs.saturating_add(1);
            }
            if af.rounds >= CLIFF_COOLDOWN_REQS {
                self.learned = Some((af.growth, af.reqs as f64));
            } else {
                self.aftermath = Some(af);
            }
        }
    }

    fn settle_pending(&mut self) {
        self.rent += std::mem::take(&mut self.pending_rent);
        if std::mem::take(&mut self.pending_round) {
            self.cooldown = self.cooldown.saturating_sub(1);
            self.obs_cooldown = self.obs_cooldown.saturating_sub(1);
            self.executed_rounds = self.executed_rounds.saturating_add(1);
        }
    }

    /// Record an executed serial tool call. Returns true if a file-editing tool succeeded.
    pub fn note_executed(&mut self, name: &str, args: &Value, ok: bool) -> bool {
        self.round_executed = true;
        self.round_failed |= !ok;
        self.round_calls = self.round_calls.saturating_add(1);
        self.settle_pending();
        let file_edit = ok && matches!(name, "edit_file" | "write_file") && !is_scratch_only_edit(args);
        let cmd = (name == "bash").then(|| args.get("command").and_then(Value::as_str)).flatten();
        let ws_edit = file_edit || (ok && cmd.is_some_and(is_workspace_edit_cmd));
        self.has_edit |= ws_edit;
        self.edited_since_cut |= ws_edit;
        self.round_edited |= ws_edit;
        if ws_edit { (self.consec_zero_reason, self.pending_note) = (0, None); }
        self.round_clean_check |= ok && cmd.is_some_and(is_clean_check_cmd);
        let slice_target = if name == "read_file" {
            let sliced = !args["offset"].is_null() || !args["limit"].is_null() || !args["ranges"].is_null();
            sliced.then(|| args["path"].as_str().and_then(target_basename)).flatten()
        } else if !ws_edit && cmd.is_some_and(|c| !is_build_or_test_cmd(c)) {
            cmd.and_then(inspect_bash_target)
        } else {
            None
        };
        self.round_slice_target = if self.round_calls == 1 { slice_target } else { None };
        file_edit
    }

    /// Settle pending cliff rent, cooldown, and consecutive failure rounds once any call executed.
    pub fn end_round(&mut self, batch_executed: bool, batch_failed: bool) {
        let executed = std::mem::take(&mut self.round_executed) || batch_executed;
        let failed = std::mem::take(&mut self.round_failed) || batch_failed;
        let round_edited = std::mem::take(&mut self.round_edited);
        let round_clean_check = std::mem::take(&mut self.round_clean_check);
        let round_calls = std::mem::take(&mut self.round_calls);
        let round_slice_target = self.round_slice_target.take();
        if !executed {
            return;
        }
        self.settle_pending();
        self.since_cut = self.since_cut.saturating_add(1);
        self.consec_fail_rounds = if failed { self.consec_fail_rounds.saturating_add(1) } else { 0 };
        self.last_round_clean_check = self.has_edit && !failed && !round_edited && round_clean_check;
        if !self.has_edit && !batch_executed && round_calls == 1 {
            if let Some(target) = round_slice_target {
                if self.slice_spin_target.as_deref() == Some(target.as_str()) {
                    self.slice_spin_streak = self.slice_spin_streak.saturating_add(1);
                } else {
                    self.slice_spin_target = Some(target);
                    self.slice_spin_streak = 1;
                }
            } else {
                (self.slice_spin_target, self.slice_spin_streak) = (None, 0);
            }
        } else {
            (self.slice_spin_target, self.slice_spin_streak) = (None, 0);
        }
    }

    pub fn on_cut(&mut self, forced: bool, cliff: bool) {
        (self.soft_spent, self.prev_prompt) = (None, None);
        (self.rent, self.pending_rent, self.pending_round, self.cooldown) = (0.0, 0.0, false, CLIFF_COOLDOWN_REQS);
        let tier_cut = std::mem::take(&mut self.tier_cut_pending);
        let obs_prune = std::mem::take(&mut self.obs_prune_pending);
        let spin_cut = std::mem::take(&mut self.spin_cut_pending);
        let collapse_cut = std::mem::take(&mut self.collapse_cut_pending);
        if cliff && !forced && obs_prune {
            self.obs_prunes = self.obs_prunes.saturating_add(1);
            self.obs_cooldown = OBS_PRUNE_COOLDOWN_REQS;
            self.last_round_clean_check = false;
            return;
        }
        (self.slice_spin_target, self.slice_spin_streak) = (None, 0);
        let is_collapse = collapse_cut || (cliff && self.consec_zero_reason >= 15);
        self.collapse_compactions = self.collapse_compactions.saturating_add(u8::from(is_collapse));
        (self.consec_zero_reason, self.pending_note) = (0, None);
        self.zero_edit_spin_cuts = self.zero_edit_spin_cuts.saturating_add(u8::from(spin_cut));
        (self.since_cut, self.cut_refill_counted, self.edited_since_cut, self.last_round_clean_check) = (0, false, false, false);
        self.obs_cooldown = self.obs_cooldown.max(OBS_PRUNE_COOLDOWN_REQS);
        if cliff && !is_collapse {
            if tier_cut {
                self.tier_resets = self.tier_resets.saturating_add(1);
            } else {
                self.priced_resets = self.priced_resets.saturating_add(1);
            }
            let pre_mean_growth = self.mean_growth().round() as usize;
            self.aftermath = Some(CliffAftermath {
                pre_mean_growth,
                rounds: 0,
                reqs: 0,
                growth: 0,
                awaiting_first_prompt: true,
                prev_readonly: false,
            });
        } else if !cliff && !forced {
            self.resets = self.resets.saturating_add(1);
        }
    }
}

/// Real tokens per estimated token for a compaction setting (capped at `MAX_TOKEN_FACTOR`).
fn setting_factor(ratio: Option<f64>) -> f64 {
    ratio.filter(|r| r.is_finite() && *r > 0.0).map_or(1.0, |r| r.min(MAX_TOKEN_FACTOR))
}

const COMPACTION_KEEP_FLOOR: usize = 4_000;

/// Estimator-unit tail keep target: floored `compaction_keep_tokens` converted via `setting_factor`, or `KEEP_RECENT_TOKENS`.
pub(crate) fn requested_keep(requested: Option<usize>, ratio: Option<f64>) -> usize {
    requested.map_or(KEEP_RECENT_TOKENS, |keep| to_estimate(keep.max(COMPACTION_KEEP_FLOOR), setting_factor(ratio)))
}

const DIGEST_NOTE_ALLOWANCE_TOKENS: usize = 2_000;

/// Effective compaction trigger in estimator units (`ceiling` in real tokens), falling back to `budget` if unreachable.
pub(crate) fn compaction_trigger(
    budget: usize,
    schema_tokens: usize,
    ceiling: usize,
    keep: usize,
    ratio: Option<f64>,
    messages: &[ChatMessage],
    estimate: &dyn Fn(&ChatMessage) -> usize,
) -> usize {
    let trigger = requested_trigger(ceiling, ratio, budget);
    if trigger == budget || schemas_outgrow_budget(trigger, schema_tokens) {
        return budget;
    }
    let head = pinned_head(messages).min(messages.len());
    let tail = protected_tail_start(messages, head);
    let irreducible: usize = schema_tokens
        + DIGEST_NOTE_ALLOWANCE_TOKENS
        + messages[..head]
            .iter()
            .chain(&messages[tail..])
            .chain(restored_prompt(&messages[tail..], &messages[head..tail]))
            .map(estimate)
            .sum::<usize>();
    if cut_target(trigger, keep.max(KEEP_RECENT_TOKENS), schema_tokens, messages, estimate) < irreducible {
        budget
    } else {
        trigger
    }
}

/// Actionable context appended to a provider error when the failed request was already over local budget.
pub(crate) fn over_budget_error_context(
    used_tokens: usize,
    schema_tokens: usize,
    budget: usize,
    context_tokens: usize,
) -> String {
    format!(
        "this request was over budget before it was sent: ~{used_tokens} tokens ({schema_tokens} of them frozen tool schemas, re-sent every request) against a send budget of {budget} (context_tokens {context_tokens} minus response headroom). if the provider refused it for length: uninstall tools (`openmax --spec usage` ranks what each costs) and /reload, or raise context_tokens to what the endpoint really serves"
    )
}

/// Calibrate real/estimated prompt ratio from server usage, preserving prior tightening ratios on unusable replies.
pub(crate) fn updated_prompt_ratio(
    previous: Option<f64>,
    result: &CompletionResult,
    estimated: usize,
) -> Option<f64> {
    let complete = !matches!(result.finish_reason.as_str(), TRUNCATED | "cancelled");
    result.usage
        .filter(|usage| usage.prompt_tokens > 0 && estimated > 0)
        .and_then(|usage| {
            let ratio = usage.prompt_tokens as f64 / estimated as f64;
            let cache_count_fits = usage.cached_tokens.is_none_or(|cached| cached <= usage.prompt_tokens);
            (ratio >= 1.0 || (complete && cache_count_fits)).then_some(ratio)
        })
        .or(previous.filter(|&ratio| ratio >= 1.0))
}

/// Real-to-estimated token ratio floor proved by a length refusal (`fits / estimated`, up to `MAX_TOKEN_FACTOR`).
pub(crate) fn refusal_ratio(message: &str, estimated: usize, fits: usize, factor: f64) -> Option<f64> {
    refused_for_length(message).then(|| counted_prompt_ratio(estimated, fits, factor)).flatten()
}

pub(crate) fn counted_prompt_ratio(estimated: usize, input: usize, factor: f64) -> Option<f64> {
    let ratio = input as f64 / estimated as f64;
    (ratio > factor && ratio <= MAX_TOKEN_FACTOR).then_some(ratio)
}

/// Use only a refusal that explicitly counts the window, input and the ask.
pub(crate) fn counted_reply_room(message: &str, limit: usize, sends_limit: bool) -> Option<(usize, usize)> {
    if !sends_limit { return None; }
    let (_, counts) = message.strip_prefix("backend returned 400 ")?.split_once("maximum context length of ")?;
    let (window, counts) = counts.split_once(" tokens. You requested a total of ")?;
    let (total, counts) = counts.split_once(" tokens: ")?;
    let (input, counts) = counts.split_once(" tokens from the input messages and ")?;
    let (ask, _) = counts.split_once(" tokens for the completion")?;
    let (window, total, input, ask): (usize, usize, usize, usize) = (window.parse().ok()?, total.parse().ok()?, input.parse().ok()?, ask.parse().ok()?);
    let room = window.checked_sub(input)?.checked_sub(256)?;
    (ask == limit && input.checked_add(ask) == Some(total) && total > window && (1024..limit).contains(&room)).then_some((input, room))
}

/// Whether provider error text indicates a context-length refusal.
pub fn refused_for_length(message: &str) -> bool {
    const PHRASES: [&str; 10] = [
        "context length",
        "context_length",
        "context size",
        "context window",
        "context limit",
        "prompt is too long",
        "maximum model length",
        "maximum prompt length",
        "input token count",
        "reduce the length of the messages",
    ];
    let message = message.to_ascii_lowercase();
    PHRASES.iter().any(|phrase| message.contains(phrase))
}

/// Last observed ratio if recorded on `origin`.
pub(crate) fn route_ratio(stored: Option<&(String, f64)>, origin: &str) -> Option<f64> {
    stored.filter(|(taught_by, _)| taught_by == origin).map(|&(_, ratio)| ratio)
}

pub(crate) fn token_factor(ratio: Option<f64>) -> f64 {
    ratio.map_or(1.0, |ratio| ratio.clamp(1.0, MAX_TOKEN_FACTOR))
}

const MAX_TOKEN_FACTOR: f64 = 4.0;

pub(crate) fn to_estimate(tokens: usize, factor: f64) -> usize {
    (tokens as f64 / factor) as usize
}

pub(crate) fn to_real(estimate: usize, factor: f64) -> usize {
    (estimate as f64 * factor).round() as usize
}

#[cfg(test)]
fn enforce_budget(
    messages: &mut Vec<ChatMessage>,
    budget: usize,
    keep: usize,
    schema_tokens: usize,
    growth: usize,
    estimate: &dyn Fn(&ChatMessage) -> usize,
) -> Option<CompactionDigest> {
    let total: usize =
        schema_tokens + messages.iter().map(estimate).sum::<usize>();
    // No transcript fits under overhead this large, so do nothing rather than
    // thrash: keep the transcript (and the prompt cache) intact and let the
    // caller report the condition the user can actually act on. Short of that
    // cutting still works, so it still runs.
    if total <= budget || schemas_exceed_budget(budget, schema_tokens) {
        return None;
    }
    prune_transcript(messages, budget, keep, schema_tokens, total, growth, estimate)
}

/// Drop whole exchanges after `pinned_head` until `cut_target` is met with `growth` room.
fn prune_transcript(
    messages: &mut Vec<ChatMessage>,
    budget: usize,
    keep: usize,
    schema_tokens: usize,
    mut total: usize,
    growth: usize,
    estimate: &dyn Fn(&ChatMessage) -> usize,
) -> Option<CompactionDigest> {
    let target = cut_target(budget, keep, schema_tokens, messages, estimate);
    let head = pinned_head(messages);
    let protected_start = protected_tail_start(messages, head);
    let protected = messages.len().saturating_sub(protected_start);
    let mut digest = CompactionDigest::default();
    let has_note = messages.get(head).is_some_and(is_digest_message);
    let drop_exchange = |messages: &mut Vec<ChatMessage>, digest: &mut CompactionDigest, slot: usize| {
        let calls = messages[slot].role == "assistant" && messages[slot].tool_calls.is_some();
        let results = if calls { messages[slot + 1..].iter().take_while(|m| m.role == "tool").count() } else { 0 };
        let removed: Vec<ChatMessage> = messages.drain(slot..=slot + results).collect();
        removed.iter().map(|m| {
            digest.record_message(m);
            let restored = m.effort.is_some() && !messages[slot..].iter().any(|later| later.effort.is_some());
            if restored { 0 } else { estimate(m) }
        }).sum::<usize>()
    };
    let can_drop = messages.len() > head + protected + usize::from(has_note);
    while can_drop && total > target && messages.len() > (head + 4).max(head + protected) {
        total = total.saturating_sub(drop_exchange(messages, &mut digest, head));
    }
    if digest.message_count == 0 {
        return None;
    }
    let note = ChatMessage::note(digest.format(None, None));
    if messages.len() > head && is_digest_message(&messages[head]) {
        messages[head] = note;
    } else {
        messages.insert(head, note);
    }
    // Keep dropping after the note until total + growth fits `target`.
    let restored = restored_prompt(&messages[head + 1..], &digest.dropped);
    total = schema_tokens + messages.iter().chain(restored).map(estimate).sum::<usize>();
    while total + growth > target && messages.len() > (head + 4).max(head + 1 + protected) {
        total = total.saturating_sub(drop_exchange(messages, &mut digest, head + 1));
        let stale = estimate(&messages[head]);
        messages[head] = ChatMessage::note(digest.format(None, None));
        total = total - stale + estimate(&messages[head]);
    }
    if let Some(prompt) = restored_prompt(&messages[head + 1..], &digest.dropped) {
        messages.insert(head + 1, prompt.clone());
        if digest.prompts.last() == prompt.content.as_ref() {
            digest.prompts.pop();
            messages[head] = ChatMessage::note(digest.format(None, None));
        }
    }
    elide_superseded_tail_outputs(&mut messages[head + 1..]);
    Some(digest)
}

const SUPERSEDED_ELIDE_MIN_BYTES: usize = 256;

fn norm_tail_path(path: &str) -> String {
    let mut s = path.trim();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let s = s.trim_end_matches('/');
    if s.is_empty() { ".".to_string() } else { s.to_string() }
}

fn looks_like_edit_error(res: &str) -> bool {
    let first = res.lines().next().unwrap_or("").trim();
    first.is_empty()
        || is_unrun_tool_reply(res)
        || "invalid JSON|invalid path|cannot |missing |path |error|Error|permission |tool |old_string|edit |edits |matches of edit |in every edit"
            .split('|')
            .any(|p| first.starts_with(p))
        || "is a directory|not a UTF-8|not a regular file|escapes the project root|No such file|overlap in |Nothing was written"
            .split('|')
            .any(|s| first.contains(s))
}

/// Replace earlier superseded read/list/grep tool results in the kept post-cut tail
/// with a 1-line stub. Runs only right after a cut (where KV cache past `pinned_head`
/// is already invalidated), shrinking the rebuilt tail with zero extra cache breaks.
/// Only strictly later assistant turns supersede earlier ones (parallel calls in one batch do not).
fn elide_superseded_tail_outputs(tail: &mut [ChatMessage]) {
    use std::collections::HashSet;
    let mut calls: HashMap<String, (usize, String, Value)> = HashMap::new();
    let mut tool_entries: Vec<(usize, usize, String, Value)> = Vec::new();
    for (idx, msg) in tail.iter().enumerate() {
        if msg.role == "assistant" {
            for call in msg.tool_calls.iter().flatten() {
                if let Ok(args) = serde_json::from_str::<Value>(&call.function.arguments) {
                    calls.insert(call.id.clone(), (idx, call.function.name.clone(), args));
                }
            }
        } else if msg.role == "tool" {
            if let Some((turn_idx, name, args)) = msg.tool_call_id.as_deref().and_then(|id| calls.remove(id)) {
                tool_entries.push((idx, turn_idx, name, args));
            }
        }
    }
    let mut edited_paths: HashSet<String> = HashSet::new();
    let mut read_slices: HashSet<(String, Option<u64>, Option<u64>)> = HashSet::new();
    let mut listed_paths: HashSet<String> = HashSet::new();
    let mut greps: HashSet<(String, String, String, bool, u64)> = HashSet::new();
    let mut end = tool_entries.len();
    while end > 0 {
        let turn_idx = tool_entries[end - 1].1;
        let mut start = end - 1;
        while start > 0 && tool_entries[start - 1].1 == turn_idx {
            start -= 1;
        }
        let mut add_edits = Vec::new();
        let mut add_reads = Vec::new();
        let mut add_lists = Vec::new();
        let mut add_greps = Vec::new();
        for (idx, _, name, args) in &tool_entries[start..end] {
            let msg = &mut tail[*idx];
            let (eligible, edit_err, has_body, has_read_body) = {
                let content = msg.content.as_deref().unwrap_or("");
                let trimmed = content.trim_start();
                let ok_body = !looks_like_read_error(content)
                    && !is_unrun_tool_reply(content)
                    && !trimmed.starts_with("[superseded in kept tail ");
                let read_body = ok_body
                    && !trimmed.is_empty()
                    && !trimmed.starts_with(crate::tools::UNCHANGED_READ_PREFIX);
                (
                    msg.images.is_none() && content.len() > SUPERSEDED_ELIDE_MIN_BYTES,
                    looks_like_edit_error(content),
                    ok_body,
                    read_body,
                )
            };
            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("");
            match name.as_str() {
                "edit_file" | "write_file" => {
                    if !raw_path.is_empty() && !edit_err {
                        add_edits.push(norm_tail_path(raw_path));
                    }
                }
                "read_file" if !raw_path.is_empty() => {
                    let norm = norm_tail_path(raw_path);
                    let key = (
                        norm.clone(),
                        crate::tools::arg(args, "offset", Value::as_u64),
                        crate::tools::arg(args, "limit", Value::as_u64),
                    );
                    if eligible && (edited_paths.contains(&norm) || read_slices.contains(&key)) {
                        msg.content = Some(format!("[superseded in kept tail by later read/edit of {raw_path}]"));
                    }
                    if has_read_body {
                        add_reads.push(key);
                    }
                }
                "list_dir" => {
                    let label = if raw_path.is_empty() { "." } else { raw_path };
                    let norm = norm_tail_path(label);
                    if eligible && (edited_paths.contains(&norm) || listed_paths.contains(&norm)) {
                        msg.content = Some(format!("[superseded in kept tail by later read/edit of {label}]"));
                    }
                    if has_body {
                        add_lists.push(norm);
                    }
                }
                "grep" => {
                    let pat = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                    let glob = args.get("glob").and_then(Value::as_str).unwrap_or("");
                    let files_only = crate::tools::arg(args, "files_only", Value::as_bool).unwrap_or(false);
                    let context = if files_only { 0 } else { crate::tools::arg(args, "context", Value::as_u64).unwrap_or(0).min(5) };
                    let norm = if raw_path.is_empty() { String::new() } else { norm_tail_path(raw_path) };
                    let key = (pat.to_string(), norm.clone(), glob.to_string(), files_only, context);
                    let label = if raw_path.is_empty() { "." } else { raw_path };
                    if eligible && ((!norm.is_empty() && edited_paths.contains(&norm)) || greps.contains(&key)) {
                        msg.content = Some(format!("[superseded in kept tail by later read/edit of {label}]"));
                    }
                    if has_body {
                        add_greps.push(key);
                    }
                }
                _ => {}
            }
        }
        edited_paths.extend(add_edits);
        read_slices.extend(add_reads);
        listed_paths.extend(add_lists);
        greps.extend(add_greps);
        end = start;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;
    use crate::notes::execution_policy_note;
    use crate::config::ApprovalMode;
    use crate::types::{ToolCall, ToolCallFunction};

    pub(crate) fn msg(role: &str, len: usize) -> ChatMessage {
        ChatMessage { role: role.into(), content: Some("x".repeat(len)), tool_calls: None, tool_call_id: None, reasoning_content: None, reasoning: None, reasoning_details: None, reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None }
    }

    /// The tool schemas the fixtures' requests carry.
    const SCHEMAS: &str = r#"[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]"#;

    fn assistant_with_tools(name: &str, args: &str) -> ChatMessage {
        ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: name.into(),
                    arguments: args.into(),
                },
                extra_content: None,
            }]),
        )
    }

    /// A summary the client asks for again after a cut is charged for both
    /// replies: the usage the cut one reported and the finished one's.
    #[tokio::test]
    async fn a_summary_asked_for_again_charges_both_replies() {
        let mut messages = vec![ChatMessage::system("rules"), ChatMessage::user("Find the build result.")];
        messages.extend((0..20).map(|_| msg("assistant", 1_760)));
        let (url, served) = crate::client::tests::spawn_sse_sequence(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Half\"}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":3}}\n\n".into(),
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Done.\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n",
            )
            .into(),
        ]);
        let dir = std::env::temp_dir().join(format!("openmax-summary-{}", uuid::Uuid::new_v4()));
        let (core, _) = Core::new(dir.clone()).unwrap();
        let session_id = sessions::create(&core, dir.display().to_string()).unwrap().id;
        let ctx = CompactionCtx {
            core: &core,
            session_id: &session_id,
            project_root: &dir,
            client: &ChatClient::new(url, None, "fixture".into(), None, 512),
            estimate: &ChatMessage::estimated_tokens,
            hooks: &Hooks::default(),
            cancelled: &Arc::new(CancelToken::default()),
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
            cliff: false,
        };
        assert!(sessions::save_messages(&core, &session_id, &messages, &mut 0, true));
        let mut spend = RequestSpend::new(None);
        assert!(compact_messages(&ctx, &mut messages, 2_000, 2_000, 0, false, &mut spend).await.unwrap() > 0);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(*served.lock().unwrap(), 2);
        assert!(messages.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("Summary: Done."))));
        assert_eq!(spend.tokens, 103 + 105);
    }

    #[test]
    fn budget_preserves_system_and_first_user() {
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..20 {
            messages.push(msg("assistant", 2000));
            messages.push(msg("user", 2000));
        }
        let _ = enforce_budget(&mut messages, 2000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens);
        // Floor is system + first user + digest + a short tail (post-digest
        // drops may trim one more exchange when the digest itself overshoots).
        assert!(messages.len() >= 6 && messages.len() <= 7, "len={}", messages.len());
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].content.as_deref(), Some("x".repeat(400).as_str()));
        assert!(messages[2].content.as_deref().unwrap().starts_with(DIGEST_PREFIX));
    }

    /// Behind a note-first opening, every prune keeps `[system, note,
    /// request]` and replaces the one digest right after it. A head that ran
    /// past the digest would pin the previous digest and stack a new one per
    /// prune.
    #[test]
    fn reprunes_keep_a_note_first_opening_and_one_digest() {
        let note = execution_policy_note(ApprovalMode::Ask);
        let mut messages = vec![msg("system", 400), ChatMessage::user(note.clone()), ChatMessage::user("the task")];
        for _ in 0..2 {
            for _ in 0..20 {
                messages.push(msg("assistant", 2000));
                messages.push(msg("user", 2000));
            }
            let digest = enforce_budget(&mut messages, 2000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens);
            assert!(digest.is_some_and(|d| d.message_count > 0));
            assert_eq!(messages[1].content.as_deref(), Some(note.as_str()));
            assert_eq!(messages[2].content.as_deref(), Some("the task"));
            assert!(is_digest_message(&messages[3]), "{messages:?}");
            assert_eq!(messages.iter().filter(|m| is_digest_message(m)).count(), 1);
        }
    }

    /// Release 2026.10.0 inserted a truncation-only prune's note at a fixed
    /// index 2, so a note-first session it shortened was saved as `[system,
    /// note, truncation note, request, ...]` with the request still
    /// verbatim. Ending the head at that note dropped the request on the
    /// next prune, leaving only a clipped "Earlier goals" snippet.
    #[test]
    fn a_saved_truncation_note_ahead_of_the_request_stays_in_the_head() {
        let note = execution_policy_note(ApprovalMode::Ask);
        // The wording that release saved, which no code writes any more.
        let saved = "[context note: 1 older tool outputs were shortened in place; each ends with \"…[older tool output \
                     truncated]\". Full text: sessions/s.archive.jsonl (bash: grep or tail it). Re-issue the call if you \
                     need the rest.";
        let mut messages = vec![
            msg("system", 400),
            ChatMessage::user(note.clone()),
            ChatMessage::user(saved),
            ChatMessage::user("the task"),
        ];
        for _ in 0..2 {
            for _ in 0..20 {
                messages.push(msg("assistant", 2000));
                messages.push(msg("user", 2000));
            }
            let digest = enforce_budget(&mut messages, 2000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens);
            assert!(digest.is_some_and(|d| d.message_count > 0));
            assert_eq!(messages[1].content.as_deref(), Some(note.as_str()));
            assert_eq!(messages[2].content.as_deref(), Some(saved));
            assert_eq!(messages[3].content.as_deref(), Some("the task"), "request lost: {messages:?}");
            // One real digest, right after the request, replaced in place by
            // the second prune rather than stacked.
            let compacted = |m: &ChatMessage| {
                is_digest_message(m) && m.content.as_deref().is_some_and(|c| c.contains("earlier messages were compacted"))
            };
            assert!(compacted(&messages[4]), "{messages:?}");
            assert_eq!(messages.iter().filter(|m| compacted(m)).count(), 1);
        }
        // A real digest still ends the head when a user message follows it:
        // only the legacy truncation note is looked past.
        let real = [msg("system", 10), ChatMessage::user("task"), messages[4].clone(), ChatMessage::user("next")];
        assert_eq!(pinned_head(&real), 2);
    }

    /// The note is stored in the history, so a prune that shortens or drops
    /// the message holding it stores it again at the end, and keeps room for
    /// it: the transcript it leaves, the note restored, still meets its
    /// target.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prune_keeps_room_for_the_note_it_stores_again() {
        use crate::state::{CancelToken, Core};

        let dir = std::env::temp_dir().join(format!("openmax-note-room-{}", uuid::Uuid::new_v4()));
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let id = sessions::create(&core, project.display().to_string()).unwrap().id;
        let settings = {
            // A refused connection: the summary falls back to the digest.
            let mut s = core.settings.lock().unwrap();
            s.base_url = "http://127.0.0.1:9".into();
            s.model = "m".into();
            s.context_tokens = Some(16384);
            s.clone()
        };
        let note = format!("{}\n\n{}", crate::prompt::NOTE_HEADER, "- wordfreq: top-n words {}\n".repeat(150));
        let mut data = crate::transcript::build_session_data(&core, &id, &project).unwrap();
        data.trailing_note = Some(Arc::from(note.as_str()));
        core.sessions.lock().await.insert(id.clone(), data);
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        for i in 0..30 {
            messages.push(assistant_with_tools("read_file", &format!(r#"{{"path":"src/{i}.rs"}}"#)));
            messages.push(msg("tool", 2500));
        }
        let stored = messages[3].content.take().unwrap();
        messages[3].content = Some(format!("{stored}{}{note}", crate::prompt::NOTE_SEPARATOR));

        let endpoint = crate::providers::resolve(&settings, &core.data_dir).unwrap();
        let client = ChatClient::from_endpoint(&endpoint);
        let hooks = Hooks::discover(&project, &core.data_dir);
        let cancelled = Arc::new(CancelToken::default());
        let ctx = CompactionCtx { core: &core, session_id: &id, project_root: &project, client: &client, estimate: &ChatMessage::estimated_tokens, hooks: &hooks, cancelled: &cancelled, schemas: SCHEMAS, factor: 1.0, keep: KEEP_RECENT_TOKENS, waited: false, cliff: false };
        let budget = 16_000;
        // At the window, so the cut is made without notes.
        compact_messages(&ctx, &mut messages, budget, budget, 0, false, &mut RequestSpend::new(None)).await.unwrap();
        let carried: Vec<&str> = messages.iter().filter_map(|m| m.content.as_deref()).filter(|c| c.contains(crate::prompt::NOTE_HEADER)).collect();
        assert_eq!(carried.len(), 1, "the note is stored again, once");
        assert!(messages.last().unwrap().content.as_deref().unwrap().ends_with(&note), "at the end");
        let total: usize = messages.iter().map(ChatMessage::estimated_tokens).sum();
        let target = cut_target(budget, KEEP_RECENT_TOKENS, 0, &messages, &ChatMessage::estimated_tokens);
        assert!(total <= target, "the transcript is {total} tokens, past the cut's target {target}");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// The note a prune leaves grows once the archive lands: it gains the
    /// address, a summary at its cap, and the fields carried from the
    /// previous record. The prune keeps room for all of it, so the upgraded
    /// transcript still meets its target however long the address is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prune_leaves_room_for_the_note_it_upgrades() {
        const BUDGET: usize = 24_000;
        for depth in [0, 3] {
            let root = std::env::temp_dir().join(format!("openmax-note-growth-{}", uuid::Uuid::new_v4()));
            let dir = (0..depth).fold(root.clone(), |dir, _| dir.join("d".repeat(200)));
            let (core, _) = Core::new(dir.clone()).unwrap();
            let id = sessions::create(&core, dir.display().to_string()).unwrap().id;
            sessions::append_compaction(&core, &id, &sessions::CompactionRecord {
                ts: 0,
                message_count: 9,
                // More tools than carry forward, and a path past its cap.
                tools: (0..4 * MAX_DIGEST_TOOLS).map(|i| format!("{}{i:02}", "t".repeat(MAX_DIGEST_TOOL_BYTES - 2))).collect(),
                paths: std::iter::once("p".repeat(MAX_DIGEST_PATH_BYTES + 1))
                    .chain((0..MAX_DIGEST_PATHS).map(|i| format!("{}{i:02}", "p".repeat(MAX_DIGEST_PATH_BYTES - 2))))
                    .collect(),
                user_snippets: Vec::new(), prompts: Vec::new(), prompts_omitted: 0,
                digest: String::new(),
            });
            let reply = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n", "s".repeat(MAX_SUMMARY_BYTES * 2));
            let (url, _requests) = crate::client::tests::spawn_recording_once(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{reply}data: [DONE]\n\n"
            ));
            let client = ChatClient::new(url, None, "fixture".into(), None, 512);
            let (hooks, cancelled) = (Hooks::default(), Arc::new(CancelToken::default()));
            let ctx = CompactionCtx { core: &core, session_id: &id, project_root: &dir, client: &client, estimate: &ChatMessage::estimated_tokens, hooks: &hooks, cancelled: &cancelled, schemas: SCHEMAS, factor: 1.0, keep: KEEP_RECENT_TOKENS, waited: false, cliff: false };
            // Small messages, so the cut stops just under its target.
            let mut messages = vec![ChatMessage::system("rules"), ChatMessage::user("Find the build result.")];
            messages.extend((0..300).map(|_| msg("assistant", 400)));
            assert!(sessions::save_messages(&core, &id, &messages, &mut 0, true));
            assert!(compact_messages(&ctx, &mut messages, BUDGET, BUDGET * 2, 0, false, &mut RequestSpend::new(None)).await.unwrap() > 0);
            let note = messages[2].content.clone().unwrap();
            assert!(note.contains(&format!("Summary: {}…", "s".repeat(MAX_SUMMARY_BYTES))), "the summary is at its cap");
            assert!(note.contains(&sessions::archive_display(&core, &id)), "the note names the archive");
            let total: usize = messages.iter().map(ChatMessage::estimated_tokens).sum();
            let target = cut_target(BUDGET, KEEP_RECENT_TOKENS, 0, &messages, &ChatMessage::estimated_tokens);
            assert!(total <= target, "with a {}-byte address the transcript is {total} tokens, past its target {target}", sessions::archive_display(&core, &id).len());
            // Each dropped reply is 100 tokens, so a prune that keeps only the
            // room the note can take ends within about one reply of the target.
            assert!(total + 120 > target, "the prune keeps more room than the note can take: {total} of {target}");
            drop(core);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// One prune must buy headroom: after compaction the transcript *plus the
    /// schema overhead* sits at or below the prune target, and re-running
    /// enforce_budget mutates nothing, so the token prefix (and the server's
    /// prompt cache) stays stable while the next iterations append.
    #[test]
    fn budget_prunes_once_with_hysteresis() {
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..16 {
            messages.push(msg("assistant", 100));
            messages.push(msg("tool", 1000));
        }
        let budget = 4000;
        let schema_tokens = 300;
        let target = cut_target(budget, KEEP_RECENT_TOKENS, schema_tokens, &messages, &ChatMessage::estimated_tokens);
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_some());
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(total <= target, "the cut should reach its target {target}, got {total} of {budget}");

        let snapshot: Vec<Option<String>> = messages.iter().map(|m| m.content.clone()).collect();
        assert!(
            enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_none(),
            "second pass must be a no-op"
        );
        let after: Vec<Option<String>> = messages.iter().map(|m| m.content.clone()).collect();
        assert_eq!(snapshot, after, "no message may change between prunes");
    }

    #[test]
    fn budget_digest_replaced_not_stacked() {
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        for i in 0..12 {
            messages.push(assistant_with_tools("read_file", &format!(r#"{{"path":"src/{i}.rs"}}"#)));
            messages.push(msg("tool", 2500));
        }
        let budget = 3000;
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).is_some());
        assert!(messages[2].content.as_deref().unwrap().starts_with(DIGEST_PREFIX));
        let first_digest = messages[2].content.clone();
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).is_none(), "second pass must be a no-op");
        assert_eq!(messages[2].content, first_digest, "digest must not be replaced on no-op");

        for _ in 0..6 {
            messages.push(assistant_with_tools("edit_file", r#"{"path":"src/new.rs"}"#));
            messages.push(msg("tool", 2500));
        }
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).is_some());
        let digest_count = messages
            .iter()
            .filter(|m| m.content.as_deref().is_some_and(|c| c.starts_with(DIGEST_PREFIX)))
            .count();
        assert_eq!(digest_count, 1, "only one digest note may exist");
        assert!(messages[2].content.as_deref().unwrap().starts_with(DIGEST_PREFIX));
    }

    /// A later prune drops the earlier digest note; its paths and tools must
    /// carry into the new digest by code, not through the summarizer's prose,
    /// and the caps must hold when they do.
    #[test]
    fn digest_absorbs_prior_record_within_caps() {
        let mut digest = CompactionDigest::default();
        digest.record_message(&assistant_with_tools("read_file", r#"{"path":"src/new.rs"}"#));
        let prior = sessions::CompactionRecord {
            ts: 1,
            message_count: 4,
            tools: vec!["bash".into(), "grep".into()],
            paths: (0..20).map(|i| format!("src/old_{i}.rs")).collect(),
            user_snippets: vec!["earlier ask".into()], prompts: Vec::new(), prompts_omitted: 0,
            digest: "[context note: 4 earlier messages were compacted.".into(),
        };
        digest.absorb_prior(&prior);
        assert!(digest.tools.contains("bash") && digest.tools.contains("grep"));
        assert_eq!(digest.paths[0], "src/new.rs", "fresh paths keep priority");
        assert!(digest.paths.iter().any(|p| p == "src/old_0.rs"));
        assert!(
            digest.paths.len() <= MAX_DIGEST_PATHS,
            "carry-forward must stay bounded, got {}",
            digest.paths.len()
        );
        let text = digest.format(None, None);
        assert!(text.contains("src/new.rs") && text.contains("src/old_0.rs"), "{text}");
    }

    /// Everything a prune removes must be retrievable: the digest carries the
    /// full dropped messages for the archive, and the note names the address.
    #[test]
    fn digest_collects_dropped_messages_and_note_names_archive() {
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        for _ in 0..10 {
            messages.push(msg("assistant", 2000));
            messages.push(msg("user", 2000));
        }
        let before = messages.len();
        let digest = enforce_budget(&mut messages, 2500, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens);
        let digest = digest.expect("exchange drop should produce a digest");
        assert_eq!(
            digest.dropped.len(),
            digest.message_count,
            "every dropped message must be captured for the archive"
        );
        assert_eq!(before - messages.len() + 1, digest.dropped.len(), "digest note replaces drops");
        let note = digest.format(None, Some("/tmp/data/sessions/s1.archive.jsonl"));
        assert!(note.contains("/tmp/data/sessions/s1.archive.jsonl"), "{note}");
    }

    #[test]
    fn budget_digest_includes_tools_paths_and_goals() {
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        messages.push(ChatMessage::user("implement the auth flow carefully"));
        messages.push(assistant_with_tools("read_file", r#"{"path":"src/auth.rs"}"#));
        messages.push(msg("tool", 3000));
        for _ in 0..10 {
            messages.push(msg("assistant", 2000));
            messages.push(msg("user", 2000));
        }
        let digest = enforce_budget(&mut messages, 2500, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens);
        let digest = digest.expect("exchange drop should produce a digest");
        let text = digest.format(None, None);
        assert!(text.contains("read_file"), "{text}");
        assert!(text.contains("src/auth.rs"), "{text}");
        assert!(text.contains("Earlier goals"), "{text}");
    }

    /// After a prune that inserts a digest, token total must sit at or below
    /// the hysteresis target so the next iteration does not re-mutate history.
    #[test]
    fn budget_post_digest_stays_at_or_below_target() {
        let mut messages = vec![msg("system", 200), msg("user", 200)];
        for i in 0..24 {
            messages.push(assistant_with_tools(
                "read_file",
                &format!(r#"{{"path":"src/module_{i}.rs"}}"#),
            ));
            messages.push(msg("tool", 600));
        }
        let budget = 3500;
        let schema_tokens = 300;
        let target = cut_target(budget, KEEP_RECENT_TOKENS, schema_tokens, &messages, &ChatMessage::estimated_tokens);
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_some());
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(
            total <= target,
            "post-digest total {total} must be <= target {target} (budget {budget})"
        );
        assert!(messages[2].content.as_deref().unwrap().starts_with(DIGEST_PREFIX));
        assert!(
            enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_none(),
            "second pass must be a no-op"
        );
    }

    /// The tools JSON is re-sent whole on every request, so it spends the same
    /// window the transcript does. A transcript that fits on message bytes
    /// alone can still be over once the frozen schemas are counted, and the
    /// used total the Budget event reports is messages + schemas.
    #[test]
    fn budget_counts_frozen_tool_schemas() {
        let mut messages = vec![msg("system", 200), msg("user", 200)];
        for _ in 0..12 {
            messages.push(msg("assistant", 200));
            messages.push(msg("tool", 1000));
        }
        let message_tokens: usize = messages.iter().map(|m| m.estimated_tokens()).sum();
        let schema_tokens = 600;

        // Messages alone exactly fill the window: nothing to do.
        let mut without = messages.clone();
        assert!(
            enforce_budget(&mut without, message_tokens, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).is_none(),
            "message-only total at budget must be a no-op"
        );

        // Same messages, same window, schemas now counted: over, so compaction
        // fires. This is the case the old message-only sum missed entirely.
        let mut with = messages.clone();
        let target = cut_target(message_tokens, KEEP_RECENT_TOKENS, schema_tokens, &messages, &ChatMessage::estimated_tokens);
        assert!(
            enforce_budget(&mut with, message_tokens, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_some(),
            "schema overhead must push an at-budget transcript over"
        );
        let pruned: usize = with.iter().map(|m| m.estimated_tokens()).sum();
        assert!(
            pruned + schema_tokens <= target,
            "used total (messages {pruned} + schemas {schema_tokens}) must reach target {target}"
        );
    }

    /// Schemas are a fixed per-request cost, so when they alone fill the window
    /// no transcript fits and compaction is futile. It must then do nothing at
    /// all: pruning to the floor would drop history, emit a digest, and pay a
    /// summarization request every turn while never fitting.
    #[test]
    fn budget_does_not_thrash_when_schemas_exceed_the_window() {
        // A 8k-window model with a 4k completion reserve, and enough installed
        // tools to cost more than what is left: reachable at MAX_EXTERNAL_TOOLS.
        let budget = 8192usize.saturating_sub(4096 + 1024);
        let schema_tokens = 6800;
        assert!(schemas_exceed_budget(budget, schema_tokens));

        let mut messages = vec![msg("system", 200), msg("user", 200)];
        for turn in 0..4 {
            // Each turn appends an exchange, as a running session does.
            messages.push(assistant_with_tools("read_file", r#"{"path":"src/a.rs"}"#));
            messages.push(msg("tool", 4000));
            let before = messages.clone();
            let digest = enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens);
            assert!(digest.is_none(), "turn {turn}: futile compaction must not run, nor ask for notes");
            let unchanged: Vec<Option<String>> =
                messages.iter().map(|m| m.content.clone()).collect();
            let expected: Vec<Option<String>> = before.iter().map(|m| m.content.clone()).collect();
            assert_eq!(unchanged, expected, "turn {turn}: transcript must survive intact");
        }
        assert!(
            !messages.iter().any(|m| m.content.as_deref().is_some_and(|c| c.starts_with(DIGEST_PREFIX))),
            "no digest may stack up across turns"
        );

        // Just under the target the normal machinery still runs.
        let workable = budget * PRUNE_TARGET_PCT / 100 - 1;
        assert!(!schemas_outgrow_budget(budget, workable));
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, workable, 0, &ChatMessage::estimated_tokens).is_some());
    }

    /// Past PRUNE_TARGET_PCT of the window, schemas crowd the transcript but
    /// do not lock it out: cutting still brings the request under budget, so
    /// it must run. Skipping here would send an oversized request the
    /// provider rejects: a turn that fails for no reason.
    #[test]
    fn budget_still_prunes_when_schemas_crowd_but_fit_the_window() {
        let budget = 10_000;
        // 80% of the window: past the 70% mark, short of the window itself.
        let schema_tokens = 8_000;
        assert!(schemas_outgrow_budget(budget, schema_tokens), "degraded, so it must advise");
        assert!(!schemas_exceed_budget(budget, schema_tokens), "but not hopeless");

        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..12 {
            messages.push(msg("assistant", 200));
            messages.push(msg("tool", 4_000));
        }
        // Recent, cheap exchanges: the tail a prune is not allowed to touch.
        for _ in 0..3 {
            messages.push(msg("assistant", 100));
            messages.push(msg("tool", 200));
        }

        let target = cut_target(budget, KEEP_RECENT_TOKENS, schema_tokens, &messages, &ChatMessage::estimated_tokens);
        let digest = enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens);
        assert!(digest.is_some(), "a cut that would work must not be skipped");
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(total <= budget, "the request must now fit: {total} of {budget}");
        // The schemas, the opening and a quarter of the window would pass the
        // window, so the cut aims at the window itself.
        assert_eq!(target, budget);
        assert!(messages.len() > 6, "history is pruned, not shredded to the floor");

        // And the reduced target still leaves a gap, so the next turns append
        // instead of re-compacting: this is the thrash the skip guarded against.
        assert!(
            enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_none(),
            "second pass must be a no-op"
        );
        let headroom = budget - total;
        assert!(headroom > 0, "a hysteresis gap must survive, got {headroom}");
    }

    /// The setting exists for windows compaction never reaches: a transcript
    /// over the setting but far under the window budget must be cut, through
    /// the same machinery, down to the setting's own cut target.
    #[test]
    fn a_compaction_setting_pulls_the_trigger_below_the_window_budget() {
        let budget = 100_000;
        let schema_tokens = 500;
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        while schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>()
            <= 30_000
        {
            messages.push(msg("assistant", 2_000));
            messages.push(msg("user", 2_000));
        }
        let trigger = compaction_trigger(budget, schema_tokens, 30_000, KEEP_RECENT_TOKENS, None, &messages, &ChatMessage::estimated_tokens);
        assert_eq!(trigger, 30_000);
        let target = cut_target(trigger, KEEP_RECENT_TOKENS, schema_tokens, &messages, &ChatMessage::estimated_tokens);
        let digest = enforce_budget(&mut messages, trigger, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens);
        assert!(digest.is_some(), "over the setting must cut with the window budget still far away");
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(total <= target, "the cut aims at the setting's own target {target}: {total}");
        assert!(
            enforce_budget(&mut messages, trigger, KEEP_RECENT_TOKENS, schema_tokens, 0, &ChatMessage::estimated_tokens).is_none(),
            "and the gap buys append-only turns, same as at the window"
        );
    }

    /// One direction only: a setting above the budget must not delay
    /// compaction past the point where the request stops fitting the
    /// endpoint.
    #[test]
    fn the_compaction_setting_never_raises_the_trigger() {
        assert_eq!(compaction_trigger(50_000, 500, 400_000, KEEP_RECENT_TOKENS, None, &[], &ChatMessage::estimated_tokens), 50_000);
    }

    /// A setting whose prune target the frozen schemas outgrow can never be
    /// reached by pruning. It must fall back to the window budget, not feed
    /// the futility guard: passing it through would disarm compaction
    /// entirely while the transcript grows toward the real window.
    #[test]
    fn an_unachievable_compaction_setting_falls_back_to_the_window_budget() {
        let budget = 150_000;
        let schema_tokens = 18_000;
        assert!(schemas_outgrow_budget(20_000, schema_tokens));
        assert_eq!(compaction_trigger(budget, schema_tokens, 20_000, KEEP_RECENT_TOKENS, None, &[], &ChatMessage::estimated_tokens), budget);
    }

    /// The other unachievable shape: a protected tail the setting's target
    /// cannot contain. Pruning would stop at the drop loop's length floor
    /// still over the target and fire again on every iteration, paying an
    /// archive and a summary request each time, so the setting must fall
    /// back to the window budget instead of arming that loop.
    #[test]
    fn a_setting_the_protected_tail_outgrows_falls_back_to_the_window_budget() {
        let budget = 200_000;
        let schema_tokens = 500;
        // Six tool-heavy messages the drop loop may never remove, together
        // well past the 5,000 tokens the floored setting's cut keeps.
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..3 {
            messages.push(msg("assistant", 200));
            messages.push(msg("tool", 30_000));
        }
        assert_eq!(
            compaction_trigger(budget, schema_tokens, 20_000, KEEP_RECENT_TOKENS, None, &messages, &ChatMessage::estimated_tokens),
            budget,
            "an unreachable target must not arm per-iteration compaction"
        );
        // The same setting over a lean transcript stays in force.
        let lean = vec![msg("system", 400), msg("user", 400)];
        assert_eq!(compaction_trigger(budget, schema_tokens, 20_000, KEEP_RECENT_TOKENS, None, &lean, &ChatMessage::estimated_tokens), 20_000);

        // And the floor counts only what a maximal cut actually leaves:
        // the pinned head, the note, and the newest three. Six mid-sized
        // messages whose newest three fit the target must not trip the
        // fallback just because all six together would not.
        let mut boundary = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..6 {
            boundary.push(msg("assistant", 3_600));
        }
        assert_eq!(
            compaction_trigger(budget, schema_tokens, 20_000, KEEP_RECENT_TOKENS, None, &boundary, &ChatMessage::estimated_tokens),
            20_000,
            "a reachable target must keep the setting in force"
        );

        // A note-first opening pins the request behind the note as well, so
        // a request the target cannot contain makes the setting unreachable
        // however much prunable history follows it: no cut ends under it.
        let note = ChatMessage::user(execution_policy_note(ApprovalMode::Ask));
        let mut note_first = vec![msg("system", 400), note, msg("user", 80_000)];
        for _ in 0..6 {
            note_first.push(msg("assistant", 400));
        }
        assert_eq!(
            compaction_trigger(budget, schema_tokens, 20_000, KEEP_RECENT_TOKENS, None, &note_first, &ChatMessage::estimated_tokens),
            budget,
            "the floor must count the whole pinned head"
        );
    }

    /// The feasibility check reserves DIGEST_NOTE_ALLOWANCE_TOKENS for the
    /// note a prune leaves, so the note must actually be bounded: garbage
    /// path arguments and hallucinated tool names, fresh or carried in from
    /// a pre-cap record, must never enter the digest fields.
    #[test]
    fn pathological_tool_calls_cannot_enter_the_digest_fields() {
        let mut digest = CompactionDigest::default();
        digest.record_message(&assistant_with_tools(
            &"t".repeat(MAX_DIGEST_TOOL_BYTES + 1),
            &format!("{{\"path\":\"{}\"}}", "p".repeat(MAX_DIGEST_PATH_BYTES * 40)),
        ));
        // Multibyte entries under the old char caps but over the byte caps:
        // the allowance is bytes/4, so these must be rejected too.
        digest.record_message(&assistant_with_tools(
            &"Ā".repeat(40),
            &format!("{{\"path\":\"{}\"}}", "€".repeat(100)),
        ));
        digest.record_message(&ChatMessage::user("€".repeat(400)));
        digest.record_message(&assistant_with_tools(
            "read_file",
            "{\"path\":\"src/lib.rs\"}",
        ));
        digest.absorb_prior(&sessions::CompactionRecord {
            ts: 0,
            message_count: 9,
            tools: vec!["x".repeat(50_000), "€".repeat(100)],
            paths: vec!["y".repeat(50_000), "Ā".repeat(200)],
            user_snippets: Vec::new(), prompts: Vec::new(), prompts_omitted: 0,
            digest: String::new(),
        });
        assert_eq!(digest.tools.iter().cloned().collect::<Vec<_>>(), vec!["read_file"]);
        assert_eq!(digest.paths, vec!["src/lib.rs"]);
        assert!(
            digest.user_snippets.iter().all(|s| s.len() <= MAX_DIGEST_SNIPPET_BYTES),
            "snippets are byte-capped like every other note field"
        );
    }

    /// Many short prompts count their separators too, so the shown prompts
    /// never take more than their share of the summary's bytes.
    #[test]
    fn many_short_prompts_stay_within_their_share() {
        let mut digest =
            CompactionDigest { prompts: (0..MAX_DIGEST_PROMPT_BYTES).map(|_| "q".to_string()).collect(), ..Default::default() };
        let room = digest.prompts_room();
        assert!(room <= PROMPTS_LABEL.len() + MAX_DIGEST_PROMPT_BYTES, "{room}");
        digest.prompts = vec!["q".repeat(MAX_DIGEST_PROMPT_BYTES * 3)];
        assert!(digest.prompts_room() <= PROMPTS_LABEL.len() + MAX_DIGEST_PROMPT_BYTES);
    }

    /// The other half of the same contract: a digest at every cap must format
    /// to a note within the allowance, or the trigger check would arm a
    /// target enforce_budget can never reach and compact on every iteration.
    /// This is the lockstep gate between the constant and the format.
    #[test]
    fn the_digest_note_at_its_caps_stays_within_the_allowance() {
        let mut digest = CompactionDigest { message_count: 999, ..Default::default() };
        for i in 0..MAX_DIGEST_TOOLS {
            digest.tools.insert(format!("{}{i:02}", "t".repeat(MAX_DIGEST_TOOL_BYTES - 2)));
        }
        for i in 0..MAX_DIGEST_PATHS {
            digest.paths.push(format!("{}{i:02}", "p".repeat(MAX_DIGEST_PATH_BYTES - 2)));
        }
        for _ in 0..4 {
            digest.user_snippets.push("s".repeat(120));
        }
        digest.prompts.push("q".repeat(MAX_DIGEST_PROMPT_BYTES * 3));
        let notes_room = MAX_SUMMARY_BYTES - digest.prompts_room();
        let archive = "a".repeat(200);
        // The notes as `summarize_compaction` caps them, ellipsis included.
        let summary = format!("{}…", take_note_bytes(&"m".repeat(MAX_SUMMARY_BYTES + 1), notes_room));
        let costs = [digest.format(None, Some(&archive)), digest.format(Some(&summary), Some(&archive))]
            .map(|note| ChatMessage::user(note).estimated_tokens());
        for cost in costs {
            assert!(
                cost <= DIGEST_NOTE_ALLOWANCE_TOKENS,
                "a note at every cap costs {cost}, over the {DIGEST_NOTE_ALLOWANCE_TOKENS} allowance"
            );
        }
        // The smallest hundred that holds it, so the floor reserves no more.
        assert!(costs.iter().any(|&cost| cost + 100 > DIGEST_NOTE_ALLOWANCE_TOKENS), "{costs:?}");
    }

    /// Typos do not configure thrash: a tiny setting rides the floor, where
    /// the gap a cut leaves is still worth whole turns.
    #[test]
    fn a_tiny_compaction_setting_is_floored() {
        assert_eq!(
            compaction_trigger(100_000, 500, 1_000, KEEP_RECENT_TOKENS, None, &[], &ChatMessage::estimated_tokens),
            COMPACTION_TOKENS_FLOOR
        );
    }

    /// The floor bounds the user's setting, which counts real tokens, so it
    /// applies before the conversion. Under a learned 4x factor a 60k setting
    /// compacts at 60k real tokens (15,000 estimated), not at the floor taken
    /// in estimator units (20,000 estimated, 80k real), and a tiny setting
    /// rides the floor in real tokens too. `/compact` aims at the same mark.
    #[test]
    fn a_calibrated_setting_is_floored_in_real_tokens() {
        let ratio = Some(4.0);
        let mut transcript = vec![msg("system", 200), msg("user", 200)];
        // ~18k estimated, ~72k real: past the 60k the setting asks for.
        while transcript.iter().map(ChatMessage::estimated_tokens).sum::<usize>() < 18_000 {
            transcript.push(msg("assistant", 2_000));
            transcript.push(msg("user", 2_000));
        }
        let trigger = compaction_trigger(100_000, 500, 60_000, KEEP_RECENT_TOKENS, ratio, &transcript, &ChatMessage::estimated_tokens);
        assert_eq!(trigger, 15_000);
        assert_eq!(requested_trigger(60_000, ratio, 100_000), trigger);
        assert!(enforce_budget(&mut transcript, trigger, KEEP_RECENT_TOKENS, 500, 0, &ChatMessage::estimated_tokens).is_some(), "compaction fires at 60k real");
        assert_eq!(requested_trigger(1_000, ratio, 100_000), to_estimate(COMPACTION_TOKENS_FLOOR, token_factor(ratio)));
        assert_eq!(requested_trigger(1_000, Some(0.5), 100_000), 40_000);
        for invalid in [0.0, -0.5, f64::NAN, f64::INFINITY] {
            assert_eq!(requested_trigger(1_000, Some(invalid), 100_000), 20_000);
        }
    }

    /// What the server reports can only tighten the budget: no observation
    /// is today's estimate, an under-count scales it, an over-count is
    /// ignored, and a nonsense report is held to what a tokenizer can emit.
    #[test]
    fn the_token_factor_only_tightens_and_is_bounded() {
        assert_eq!(token_factor(None), 1.0);
        assert_eq!(token_factor(Some(1.25)), 1.25);
        assert_eq!(token_factor(Some(0.6)), 1.0);
        assert_eq!(token_factor(Some(1_000.0)), 4.0);
        // The window converts into estimator units and usage back out of
        // them, so a 1.25x under-count compacts at 80% of the old estimate.
        assert_eq!(to_estimate(100_000, token_factor(Some(1.25))), 80_000);
        assert_eq!(to_real(80_000, token_factor(Some(1.25))), 100_000);
        assert_eq!(to_estimate(100_000, token_factor(None)), 100_000);

        let completion = |usage| CompletionResult {
            content: String::new(),
            tool_calls: Vec::new(),
            reasoning_content: None,
            reasoning: None,
            reasoning_details: None,
            finish_reason: "stop".into(),
            usage,
            calls_complete: false,
        };
        let reported = |prompt_tokens| {
            completion(Some(crate::client::Usage { prompt_tokens, ..Default::default() }))
        };
        assert_eq!(updated_prompt_ratio(None, &reported(1_200), 1_000), Some(1.2));
        assert_eq!(updated_prompt_ratio(Some(0.6), &reported(0), 1_000), None);
        assert_eq!(updated_prompt_ratio(Some(1.2), &completion(None), 1_000), Some(1.2));
        let mut limited = reported(600);
        limited.finish_reason = "length".into();
        assert_eq!(updated_prompt_ratio(None, &limited, 1_000), Some(0.6));
        for reason in [TRUNCATED, "cancelled"] {
            limited.finish_reason = reason.into();
            assert_eq!(updated_prompt_ratio(Some(0.6), &limited, 1_000), None);
            assert_eq!(updated_prompt_ratio(Some(1.2), &limited, 1_000), Some(1.2));
        }
        let inconsistent = |prompt_tokens| completion(Some(crate::client::Usage {
            prompt_tokens, cached_tokens: Some(prompt_tokens + 1), ..Default::default()
        }));
        assert_eq!(updated_prompt_ratio(Some(0.6), &inconsistent(600), 1_000), None);
        assert_eq!(updated_prompt_ratio(None, &inconsistent(1_200), 1_000), Some(1.2));
    }

    /// A refusal for length is a floor on the ratio: what the window leaves
    /// for the prompt over the estimate of the refused request. It teaches
    /// only what the budget did not already assume, only what a tokenizer
    /// can explain, and only when the provider's error reads as one.
    #[test]
    fn a_refusal_for_length_proves_a_floor_on_the_ratio() {
        let length = "backend returned 400 Bad Request: This model's maximum context length is 32768 tokens. However, you requested 43793 tokens";
        assert_eq!(refusal_ratio(length, 20_000, 28_672, 1.0), Some(1.4336));
        assert_eq!(refusal_ratio(length, 20_000, 28_672, 1.4), Some(1.4336));
        assert_eq!(refusal_ratio(length, 20_000, 28_672, 1.4336), None, "the budget already assumed it");
        assert_eq!(refusal_ratio(length, 30_000, 28_672, 1.0), None, "a request known to be over");
        assert_eq!(refusal_ratio(length, 7_168, 28_672, 1.0), Some(4.0), "the most a tokenizer explains");
        assert_eq!(refusal_ratio(length, 7_167, 28_672, 1.0), None, "past it the estimate is not what failed");
        assert_eq!(refusal_ratio(length, 0, 28_672, 1.0), None);
        let other = "backend returned 400 Bad Request: Unsupported value: 'temperature'";
        assert_eq!(refusal_ratio(other, 20_000, 28_672, 1.0), None, "not a refusal for length");

        for refusal in [
            "This model's maximum context length is 8192 tokens",
            "backend reported an error (context_length_exceeded): input too large",
            "the request exceeds the available context size, try increasing it",
            "Your input exceeds the context window of this model.",
            "input length and `max_tokens` exceed context limit: 190000 + 20000 > 200000",
            "prompt is too long: 213000 tokens > 200000 maximum",
            "The decoder prompt (length 40000) is longer than the maximum model length of 32768.",
            "This model's maximum prompt length is 131072 but the request contains 140000 tokens.",
            "The input token count (1100000) exceeds the maximum number of tokens allowed (1048576).",
            "backend returned 400 Bad Request: Please reduce the length of the messages or completion.",
        ] {
            assert!(refused_for_length(refusal), "{refusal}");
        }
        for other in [
            "backend returned 401 Unauthorized: invalid api key",
            "backend returned 429 Too Many Requests: Rate limit reached for requests",
            "backend returned 400 Bad Request: Unsupported value: 'temperature'",
            "request failed: connection refused",
            "backend reported an error (insufficient_quota): You exceeded your current quota",
        ] {
            assert!(!refused_for_length(other), "{other}");
        }
    }

    /// `/compact` exists to fire inside the hysteresis gap, where the budget
    /// path correctly holds still: between the prune target and the budget,
    /// enforce_budget must do nothing and the forced prune must still land
    /// on the same target.
    #[test]
    fn a_forced_prune_fires_where_the_budget_path_holds() {
        let budget = 10_000;
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        while messages.iter().map(|m| m.estimated_tokens()).sum::<usize>() <= 8_000 {
            messages.push(msg("assistant", 800));
            messages.push(msg("user", 800));
        }
        let total: usize = messages.iter().map(|m| m.estimated_tokens()).sum();
        let target = cut_target(budget, KEEP_RECENT_TOKENS, 0, &messages, &ChatMessage::estimated_tokens);
        assert!(total > target && total <= budget, "the fixture must sit inside the gap: {total}");
        assert!(enforce_budget(&mut messages, budget, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).is_none(), "the budget path holds here");
        let digest = prune_transcript(&mut messages, budget, KEEP_RECENT_TOKENS, 0, total, 0, &ChatMessage::estimated_tokens);
        assert!(digest.is_some_and(|d| d.message_count > 0), "the forced cut fires where the budget path held");
        let after: usize = messages.iter().map(|m| m.estimated_tokens()).sum();
        assert!(after <= target, "and lands on the same target: {after}");
    }

    /// A turn's prompt, stamped with the effort it ran at, as the agent loop
    /// stamps every prompt.
    fn prompt(text: &str) -> ChatMessage {
        ChatMessage { effort: Some("default fixture".into()), ..ChatMessage::user(text) }
    }

    /// Exchange `i`: one call and its result, `len` bytes unique to `i`.
    fn exchange(i: usize, len: usize) -> [ChatMessage; 2] {
        let mut call = assistant_with_tools("read_file", &format!(r#"{{"path":"src/lib.rs","offset":{}}}"#, i + 1));
        call.tool_calls.as_mut().unwrap()[0].id = format!("call_{i}");
        [call, ChatMessage::tool(format!("call_{i}"), format!("{i:06}{}", "r".repeat(len.saturating_sub(6))))]
    }

    /// The system prompt, the original request, and `n` exchanges of `len`.
    fn session(n: usize, len: usize) -> Vec<ChatMessage> {
        let mut messages = vec![ChatMessage::system("rules"), prompt("the task")];
        messages.extend((0..n).flat_map(|i| exchange(i, len)));
        messages
    }

    fn wire(message: &ChatMessage) -> String {
        serde_json::to_string(message).unwrap()
    }

    fn tokens(messages: &[ChatMessage]) -> usize {
        messages.iter().map(ChatMessage::estimated_tokens).sum()
    }

    /// One streamed reply holding `text`, and a call of `read_file` when
    /// `call` is set.
    fn reply(text: &str, call: bool) -> String {
        let mut delta = serde_json::json!({ "content": text });
        if call {
            delta["tool_calls"] = serde_json::json!([{ "index": 0, "id": "notes_call", "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" } }]);
        }
        let chunk = serde_json::json!({ "choices": [{ "delta": delta, "finish_reason": if call { "tool_calls" } else { "stop" } }] });
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n")
    }

    /// The JSON body of the next request `requests` recorded.
    fn body(requests: &std::sync::mpsc::Receiver<String>) -> Value {
        let request = requests.recv_timeout(Duration::from_secs(5)).expect("a request");
        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    /// A session to cut in, against `url`, with one compaction hook that
    /// writes each record it observes to `hooked.json`.
    struct Fixture {
        dir: std::path::PathBuf,
        core: Arc<Core>,
        id: String,
        client: ChatClient,
        hooks: Hooks,
        cancelled: Arc<CancelToken>,
        events: std::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<crate::types::AgentEventEnvelope>>,
    }

    impl Fixture {
        fn new(url: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = std::env::temp_dir().join(format!("openmax-cut-{}", uuid::Uuid::new_v4()));
            let (core, events) = Core::new(dir.join("data")).unwrap();
            let id = sessions::create(&core, dir.display().to_string()).unwrap().id;
            std::fs::create_dir_all(dir.join(".openmax/hooks")).unwrap();
            let script = dir.join("hook.sh");
            std::fs::write(&script, format!("#!/bin/sh\ncat > '{}'\n", dir.join("hooked.json").display())).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let hook = format!("event = \"compaction\"\ncommand = \"{}\"\n", script.display());
            std::fs::write(dir.join(".openmax/hooks/cut.toml"), hook).unwrap();
            let hooks = crate::hooks::tests::discover_for_test(&dir);
            assert!(!hooks.is_empty(), "the fixture's hook is live");
            let client = ChatClient::new(url.into(), None, "fixture".into(), None, 512);
            Self { dir, core, id, client, hooks, cancelled: Arc::new(CancelToken::default()), events: std::sync::Mutex::new(events) }
        }

        fn ctx(&self) -> CompactionCtx<'_> {
            CompactionCtx {
                core: &self.core,
                session_id: &self.id,
                project_root: &self.dir,
                client: &self.client,
                estimate: &ChatMessage::estimated_tokens,
                hooks: &self.hooks,
                cancelled: &self.cancelled,
                schemas: SCHEMAS,
                factor: 1.0,
                keep: KEEP_RECENT_TOKENS,
                waited: false,
                cliff: false,
            }
        }

        /// Cut the saved `messages` at `trigger` in a window of `budget`.
        async fn cut(&self, messages: &mut Vec<ChatMessage>, trigger: usize, budget: usize, spend: &mut RequestSpend) -> usize {
            assert!(sessions::save_messages(&self.core, &self.id, messages, &mut 0, true));
            compact_messages(&self.ctx(), messages, trigger, budget, 0, false, spend).await.unwrap()
        }

        /// The reasons of the notes not written reported so far.
        fn skipped(&self) -> Vec<String> {
            self.reported().into_iter()
                .filter_map(|event| match event { AgentEvent::CompactionSkipped { reason } => Some(reason), _ => None })
                .collect()
        }

        /// The events about the cut reported so far, usage aside.
        fn reported(&self) -> Vec<AgentEvent> {
            let mut events = self.events.lock().unwrap();
            std::iter::from_fn(|| events.try_recv().ok()).map(|env| env.event).filter(|e| !matches!(e, AgentEvent::Usage { .. })).collect()
        }

        /// Whether a cut committed anything: an archive line, a record, or a
        /// hook run.
        fn committed(&self) -> bool {
            !sessions::load_archive(&self.core, &self.id).is_empty()
                || sessions::last_compaction(&self.core, &self.id).is_some()
                || self.dir.join("hooked.json").exists()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A cut keeps the opening and the newest exchanges byte for byte, and
    /// the first message it keeps is never a tool result cut off from its
    /// call, even where a call has more than one result.
    #[test]
    fn a_cut_keeps_the_opening_and_the_newest_exchanges_byte_for_byte() {
        let mut messages = session(0, 0);
        for i in 0..40 {
            let [mut call, result] = exchange(i, 1_500);
            if i % 2 == 1 {
                let mut second = call.tool_calls.as_ref().unwrap()[0].clone();
                second.id = format!("call_{i}_b");
                call.tool_calls.as_mut().unwrap().push(second);
                messages.extend([call, result, ChatMessage::tool(format!("call_{i}_b"), "y".repeat(1_500))]);
            } else {
                messages.extend([call, result]);
            }
        }
        let original = messages.clone();
        let digest = enforce_budget(&mut messages, 20_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        let head = pinned_head(&original);
        assert_eq!(messages[..head].iter().map(wire).collect::<Vec<_>>(), original[..head].iter().map(wire).collect::<Vec<_>>());
        assert!(is_digest_message(&messages[head]));
        let kept = &messages[head + 1..];
        let tail = &original[original.len() - kept.len()..];
        assert_eq!(kept.iter().map(wire).collect::<Vec<_>>(), tail.iter().map(wire).collect::<Vec<_>>(), "the newest exchanges, unchanged");
        assert_eq!(digest.message_count, original.len() - head - kept.len(), "everything between is cut");
        assert_eq!(kept[0].role, "assistant", "the first kept message is a call, not a result: {:?}", kept[0]);
    }

    /// No kept message is rewritten: a large tool result in the tail stays
    /// whole, and no result anywhere is shortened in place.
    #[test]
    fn a_cut_shortens_no_kept_message() {
        let mut messages = session(20, 4_000);
        let original = messages.clone();
        enforce_budget(&mut messages, 12_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        let last = messages.last().unwrap();
        assert_eq!(last.content, original.last().unwrap().content, "the newest 4,000-byte result is whole");
        assert_eq!(last.content.as_deref().map(str::len), Some(4_000));
        assert!(!messages.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("older tool output truncated"))));
        for kept in messages.iter().filter(|m| m.role == "tool") {
            assert!(original.iter().any(|m| wire(m) == wire(kept)), "a kept result was rewritten: {kept:?}");
        }
    }

    /// A cut at a trigger of 40,000 keeps at most a quarter of it, 10,000
    /// tokens, after the opening: the note and the newest exchanges.
    #[test]
    fn a_cut_keeps_a_quarter_of_its_trigger() {
        let mut messages = session(90, 2_000);
        assert!(tokens(&messages) > 40_000);
        let head = pinned_head(&messages);
        enforce_budget(&mut messages, 40_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        let kept = tokens(&messages[head..]);
        assert!(kept <= 10_000, "{kept} tokens kept after the opening");
        assert!(kept > 9_000, "and close to all of it: {kept}");
    }

    /// At a trigger of 400,000 the cut keeps at most 20,000 tokens, and as
    /// many of the newest exchanges as fit: one more would not.
    #[test]
    fn a_cut_keeps_at_most_twenty_thousand_tokens_and_no_fewer_than_fit() {
        let mut messages = session(200, 8_000);
        assert!(tokens(&messages) > 400_000);
        let head = pinned_head(&messages);
        let digest = enforce_budget(&mut messages, 400_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        let kept = tokens(&messages[head..]);
        assert!(kept <= KEEP_RECENT_TOKENS, "{kept} tokens kept after the opening");
        let next = digest.dropped.iter().rposition(|m| m.role == "assistant").unwrap();
        let one_more = tokens(&digest.dropped[next..]);
        assert!(kept + one_more > KEEP_RECENT_TOKENS, "{kept} kept, and the next exchange of {one_more} would fit");
    }

    /// The prompt of the turn in progress stays verbatim, stamp included,
    /// right after the note when the cut reaches past it, and is still cut
    /// with everything else, so the archive and the notes have it in place.
    #[test]
    fn a_cut_keeps_the_prompt_of_the_turn_in_progress() {
        let mut messages = session(4, 2_000);
        let turn = prompt("now rename the parser types");
        messages.push(turn.clone());
        messages.extend((4..60).flat_map(|i| exchange(i, 2_000)));
        let head = pinned_head(&messages);
        let digest = enforce_budget(&mut messages, 20_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        assert!(is_digest_message(&messages[head]));
        assert_eq!(wire(&messages[head + 1]), wire(&turn), "the prompt follows the note verbatim");
        assert_eq!(messages[head + 1].effort, turn.effort, "with its stamp");
        assert!(digest.dropped.iter().any(|m| wire(m) == wire(&turn)), "and the cut still records it");
        assert_eq!(messages.iter().filter(|m| m.content == turn.content).count(), 1);
    }

    /// The prompt stays in place across a second cut too: the first cut put
    /// it after its note, and the second cuts it again and puts it back.
    #[test]
    fn a_second_cut_keeps_the_prompt_of_the_turn_in_progress() {
        let mut messages = session(4, 2_000);
        let turn = prompt("now rename the parser types");
        messages.push(turn.clone());
        messages.extend((4..60).flat_map(|i| exchange(i, 2_000)));
        let head = pinned_head(&messages);
        enforce_budget(&mut messages, 20_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("the first cut");
        messages.extend((60..100).flat_map(|i| exchange(i, 2_000)));
        let digest = enforce_budget(&mut messages, 20_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("the second cut");
        assert!(digest.dropped.iter().any(|m| wire(m) == wire(&turn)), "the second cut reached the prompt");
        assert!(is_digest_message(&messages[head]));
        assert_eq!(wire(&messages[head + 1]), wire(&turn));
        assert_eq!(messages.iter().filter(|m| m.content == turn.content).count(), 1);
        assert_eq!(messages.iter().filter(|m| is_digest_message(m)).count(), 1);
    }

    /// The prompt the cut puts back is counted before the cut chooses what
    /// else to keep: with a turn's prompt of 33,000 tokens in a window of
    /// 40,000, the request after a cut the window forces still fits it, and a
    /// setting the prompt alone outgrows falls back to the window.
    #[tokio::test]
    async fn a_large_prompt_put_back_after_a_cut_still_fits_the_window() {
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(4, 2_000);
        let turn = prompt(&"p".repeat(132_000));
        messages.push(turn.clone());
        messages.extend((4..30).flat_map(|i| exchange(i, 2_000)));
        assert!(tokens(&messages) > 40_000, "the window forces the cut");
        let trigger = compaction_trigger(40_000, 0, 20_000, KEEP_RECENT_TOKENS, None, &messages, &ChatMessage::estimated_tokens);
        assert_eq!(trigger, 40_000, "no cut reaches a target of 20,000 with the prompt in it");
        assert!(fixture.cut(&mut messages, trigger, 40_000, &mut RequestSpend::new(None)).await > 0);
        assert!(tokens(&messages) <= 40_000, "the request after the cut is {} tokens", tokens(&messages));
        assert_eq!(wire(&messages[pinned_head(&messages) + 1]), wire(&turn), "the prompt follows the note");
    }

    /// Unset, a cut keeps what it always kept. Set, the setting is floored
    /// in its real tokens and converted by the learned ratio like the
    /// trigger, and a cut keeps at most a quarter of its trigger either way.
    #[test]
    fn the_keep_setting_defaults_to_the_fixed_tail_and_is_floored_and_calibrated() {
        assert_eq!(requested_keep(None, None), KEEP_RECENT_TOKENS);
        assert_eq!(requested_keep(None, Some(2.0)), KEEP_RECENT_TOKENS, "the default does not move with the ratio");
        assert_eq!(requested_keep(Some(5_000), None), 5_000);
        assert_eq!(requested_keep(Some(1), None), COMPACTION_KEEP_FLOOR);
        assert_eq!(requested_keep(Some(5_000), Some(2.0)), 2_500);
        let messages = session(4, 100);
        let head: usize = messages[..pinned_head(&messages)].iter().map(ChatMessage::estimated_tokens).sum();
        assert_eq!(cut_target(60_000, 5_000, 0, &messages, &ChatMessage::estimated_tokens), head + 5_000);
        assert_eq!(cut_target(60_000, 40_000, 0, &messages, &ChatMessage::estimated_tokens), head + 15_000);
    }

    /// A small keep whose target the protected tail outgrows still cuts, to
    /// the floor, where the default target holds that tail: falling back to
    /// the window there left a session uncut until the window forced it.
    #[test]
    fn a_small_keep_cuts_to_the_floor_where_the_newest_exchanges_outgrow_it() {
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..30 {
            messages.push(msg("user", 9_000));
            messages.push(msg("assistant", 9_000));
        }
        let estimate = &ChatMessage::estimated_tokens;
        let (budget, newest) = (190_000, 3 * 2_250);
        assert!(cut_target(60_000, 5_000, 0, &messages, estimate) < newest + DIGEST_NOTE_ALLOWANCE_TOKENS, "fixture: the tail outgrows the small target");
        assert_eq!(compaction_trigger(budget, 0, 60_000, 5_000, None, &messages, estimate), 60_000);
        // At the largest learned ratio the converted keep (1,250) is below the
        // note's own allowance; where the default tail fits, the cut still
        // fires at the converted trigger.
        let ratio = Some(MAX_TOKEN_FACTOR);
        let keep = requested_keep(Some(5_000), ratio);
        assert!(keep < DIGEST_NOTE_ALLOWANCE_TOKENS, "fixture: {keep}");
        let mut lean = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..60 {
            lean.push(msg("user", 1_600));
            lean.push(msg("assistant", 1_600));
        }
        let trigger = requested_trigger(60_000, ratio, budget);
        assert_eq!(compaction_trigger(budget, 0, 60_000, KEEP_RECENT_TOKENS, ratio, &lean, estimate), trigger, "fixture: the default cuts");
        assert_eq!(compaction_trigger(budget, 0, 60_000, keep, ratio, &lean, estimate), trigger);
        enforce_budget(&mut lean, trigger, keep, 0, 0, estimate).expect("a cut");
        assert!(tokens(&lean) <= 200 + 4 * 400 + DIGEST_NOTE_ALLOWANCE_TOKENS, "{}", tokens(&lean));
        let mut kept_small = messages.clone();
        enforce_budget(&mut kept_small, 60_000, 5_000, 0, 0, estimate).expect("a cut");
        let mut kept_default = messages.clone();
        enforce_budget(&mut kept_default, 60_000, KEEP_RECENT_TOKENS, 0, 0, estimate).expect("a cut");
        let (small, default) = (tokens(&kept_small), tokens(&kept_default));
        // The drop loop's floor keeps four messages past the head.
        assert!(small <= 200 + 4 * 2_250 + DIGEST_NOTE_ALLOWANCE_TOKENS && small < default, "{small} against {default}");
    }

    /// A session of one prompt keeps it in the opening, so the cut adds
    /// nothing beside its note.
    #[test]
    fn a_cut_of_a_single_prompt_session_adds_only_its_note() {
        let mut messages = session(60, 2_000);
        let before = messages.len();
        let digest = enforce_budget(&mut messages, 20_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("a cut");
        assert_eq!(messages.len(), before - digest.message_count + 1);
        assert_eq!(messages.iter().filter(|m| m.effort.is_some()).count(), 1, "the one prompt, in the opening");
    }

    /// Within the budget the notes request is the whole transcript, each
    /// message as the turn's next request would send it, then the ask, with
    /// the turn's tools: it extends the request before it, as an ordinary
    /// request does. Over the budget, where the whole transcript may not fit
    /// beside the reply, it is the transcript up to the cut, then the ask.
    #[tokio::test]
    async fn the_notes_request_is_the_whole_transcript_then_the_ask_within_the_budget() {
        for (budget, whole) in [(100_000, true), (20_000, false)] {
            let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            let original = messages.clone();
            let (earlier, sent_before) = crate::client::tests::spawn_recording_once(reply("ok", false));
            let client = ChatClient::new(earlier, None, "fixture".into(), None, 512);
            client.stream_chat(&original, client.reply_reserve, SCHEMAS, Arc::new(CancelToken::default()), |_| {}).await.unwrap();
            assert!(fixture.cut(&mut messages, 20_000, budget, &mut RequestSpend::new(None)).await > 0);
            let (notes, before) = (body(&requests), body(&sent_before));
            let cut = if whole { original.len() } else { original.len() - (messages.len() - pinned_head(&messages) - 1) };
            let sent = notes["messages"].as_array().unwrap();
            assert!(cut < original.len() || whole, "over the budget the cut removes the oldest only");
            assert_eq!(sent.len(), cut + 1, "{budget}: the transcript up to {cut} of {}, then the ask", original.len());
            assert_eq!(sent[..cut], before["messages"].as_array().unwrap()[..cut]);
            assert_eq!((&sent[cut]["role"], &sent[cut]["content"]), (&"user".into(), &NOTES_ASK.into()));
            assert_eq!(notes["tools"], before["tools"]);
            assert_eq!(notes["tools"], serde_json::from_str::<Value>(SCHEMAS).unwrap(), "the turn's tools");
            assert_eq!((&notes["tool_choice"], &before["tool_choice"]), (&"auto".into(), &"auto".into()), "the turn's tool choice: a server that renders the prompt from it renders the cached one");
            assert!(messages[pinned_head(&messages)].content.as_deref().unwrap().contains("Summary: State: halfway."));
        }
        // A cut that already waited this turn still sends the whole transcript within the budget, and one the
        // user cancels leaves the history whole: only a failure that is not a cancel cuts without notes.
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let (mut messages, waited) = (session(60, 2_000), CompactionCtx { waited: true, ..fixture.ctx() });
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let whole = messages.len();
        assert!(compact_messages(&waited, &mut messages, 20_000, 100_000, 0, false, &mut RequestSpend::new(None)).await.unwrap() > 0);
        assert_eq!(body(&requests)["messages"].as_array().unwrap().len(), whole + 1, "the whole transcript, then the ask");
        let fixture = Fixture::new("http://127.0.0.1:9");
        let (mut messages, waited) = (session(60, 2_000), CompactionCtx { waited: true, ..fixture.ctx() });
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let before = serde_json::to_value(&messages).unwrap();
        fixture.cancelled.cancel();
        assert_eq!(compact_messages(&waited, &mut messages, 20_000, 100_000, 0, false, &mut RequestSpend::new(None)).await.unwrap(), 0);
        assert!(serde_json::to_value(&messages).unwrap() == before && !fixture.committed(), "a cancel cuts nothing");
    }

    /// A reply that makes a call gives no notes, whatever text is beside it:
    /// a sentence written before a call is not the notes. A cut that could
    /// wait asks once more, and when that reply makes a call too, the reset
    /// has spent its two asks and cuts on the digest, saying why.
    #[tokio::test]
    async fn text_beside_a_call_is_not_the_notes() {
        let preamble = reply("Let me re-read the file first.", true);
        let (url, requests) = serve_in_order(vec![preamble.clone(), preamble]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0, "the second ask is spent: the cut lands");
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(!note.contains("Summary:") && !note.contains("re-read"), "{note}");
        assert_eq!(fixture.skipped(), ["the notes reply made a call (finish_reason tool_calls)"]);
        assert_eq!(requests.try_iter().count(), 2, "asked twice, not more");
        // The ask for notes alone and the ask at a higher limit share one request: after either, no third.
        let think = stream(&[serde_json::json!({ "choices": [{ "delta": { "content": "<think>half a thought" }, "finish_reason": "length" }] })]);
        for (first, second, cut) in [(reply("Let me look.", true), think.clone(), true), (think, reply("Let me look.", true), false)] {
            let (url, requests) = serve_in_order(vec![first, second, reply("State: halfway.", false)]);
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            assert_eq!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0, cut, "a spent ask for notes alone cuts; a spent limit retry waits");
            assert!(!messages[pinned_head(&messages)].content.as_deref().unwrap_or_default().contains("Summary:"));
            assert_eq!(requests.try_iter().count(), 2, "two requests, not three");
        }
    }

    /// A reply that makes a call is asked once more, with the same request
    /// but for its last message: the ask, then `NOTES_ONLY`. Notes that then
    /// arrive are the cut's, and nothing of either exchange is kept: not the
    /// call, not the asks.
    #[tokio::test]
    async fn a_reply_with_a_call_is_asked_once_more_for_the_notes_alone() {
        let (url, requests) = serve_in_order(vec![reply("Let me re-read the file first.", true), reply("State: wired the parser.", false)]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let dropped = fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await;
        assert!(dropped > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains("Summary: State: wired the parser.") && !note.contains("re-read"), "{note}");
        let (asked, mut again) = (requests.try_recv().unwrap(), requests.try_recv().unwrap());
        let last = again["messages"].as_array().unwrap().len() - 1;
        assert_eq!(again["messages"][last]["content"], format!("{NOTES_ASK}\n\n{NOTES_ONLY}"));
        again["messages"][last]["content"] = NOTES_ASK.into();
        assert_eq!(again, asked, "the request is the same but for the ask's text");
        assert!(requests.try_recv().is_err() && fixture.skipped().is_empty(), "two asks, and notes");
        let archive = sessions::load_archive(&fixture.core, &fixture.id);
        assert_eq!(archive.len(), dropped, "the archive holds what the cut removed and nothing else");
        let leaked = |m: &ChatMessage| {
            m.content.as_deref().is_some_and(|c| c.starts_with(NOTES_ASK))
                || m.tool_call_id.as_deref() == Some("notes_call")
                || m.tool_calls.iter().flatten().any(|call| call.id == "notes_call")
        };
        assert!(!messages.iter().chain(&archive).any(leaked), "the notes exchange was stored");
    }

    /// A hard cut lands on its deterministic digest even without notes, and
    /// says why it had none, then what it cut.
    async fn assert_digest_cut_without_notes(url: &str, spend: &mut RequestSpend) {
        let fixture = Fixture::new(url);
        let mut messages = session(60, 2_000);
        let before = tokens(&messages);
        let dropped = fixture.cut(&mut messages, 20_000, 20_000, spend).await;
        assert!(dropped > 0, "the hard limit forces the cut");
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains("Tools used: read_file.") && !note.contains("Summary:"), "{note}");
        assert!(fixture.committed(), "the archive, the record and the hook");
        let reported = fixture.reported();
        assert!(matches!(&reported[..], [AgentEvent::CompactionSkipped { .. }, AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages }]
            if (*tokens_before, *tokens_after, *compacted_messages) == (before, tokens(&messages), dropped)), "{reported:?}");
    }

    /// An endpoint that answers successive connections with the given whole
    /// responses and records each request's body.
    fn serve_in_order(responses: Vec<String>) -> (String, std::sync::mpsc::Receiver<Value>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (url, (sent, bodies)) = (format!("http://{}/v1", listener.local_addr().unwrap()), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) { head.push(byte[0]); }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                let length = head.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
                let mut body = vec![0u8; length];
                stream.read_exact(&mut body).unwrap();
                let _ = sent.send(serde_json::from_slice(&body).unwrap());
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (url, bodies)
    }

    /// Each way a notes request can end without notes still cuts: a call
    /// with no text, an empty reply, a failed request, and a request the
    /// spend ceiling refuses, which is never sent.
    #[tokio::test]
    async fn a_reply_of_only_a_call_cuts_on_the_digest() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("", true));
        assert_digest_cut_without_notes(&url, &mut RequestSpend::new(None)).await;
        let sent = body(&requests);
        assert_eq!((sent["messages"].as_array().unwrap().last().unwrap()["content"].as_str(), sent["tool_choice"].as_str()), (Some(NOTES_ASK), Some("auto")));
    }

    #[tokio::test]
    async fn an_empty_reply_cuts_on_the_digest_without_asking_again() {
        let (url, requests) = serve_in_order(vec![reply("", false), reply("State: halfway.", false)]);
        assert_digest_cut_without_notes(&url, &mut RequestSpend::new(None)).await;
        assert!(requests.recv_timeout(Duration::from_secs(5)).is_ok() && requests.recv_timeout(Duration::from_millis(300)).is_err(), "asked once");
    }

    #[tokio::test]
    async fn an_endpoint_error_cuts_on_the_digest() {
        assert_digest_cut_without_notes("http://127.0.0.1:9", &mut RequestSpend::new(None)).await;
    }

    #[tokio::test]
    async fn notes_the_spend_ceiling_refuses_cut_on_the_digest() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let mut spend = RequestSpend::new(Some(1_000));
        assert_digest_cut_without_notes(&url, &mut spend).await;
        assert!(requests.recv_timeout(Duration::from_millis(300)).is_err(), "the refused request is never sent");
        assert_eq!(spend.tokens, 0);
    }

    /// A turn cancelled while its notes were asked for makes no cut it was
    /// not forced to; the cancel is the human's, so no skip is reported.
    #[tokio::test]
    async fn a_cancelled_turn_without_notes_leaves_the_history_whole() {
        let fixture = Fixture::new("http://127.0.0.1:9");
        fixture.cancelled.cancel();
        let mut messages = session(60, 2_000);
        let original: Vec<String> = messages.iter().map(wire).collect();
        assert_eq!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await, 0);
        assert_eq!(messages.iter().map(wire).collect::<Vec<_>>(), original, "the history is whole");
        assert!(!fixture.committed() && fixture.skipped().is_empty());
    }

    /// A reply the limit cut before any text is asked for once more at twice
    /// the limit: notes that then arrive are the cut's, and a second such
    /// reply leaves the digest.
    #[tokio::test]
    async fn a_reply_the_limit_cut_before_any_text_is_asked_again_at_twice_the_limit() {
        let thought = stream(&[serde_json::json!({ "choices": [{ "delta": { "reasoning_content": "State: half a thought" }, "finish_reason": "length" }] })]);
        let (url, requests) = serve_in_order(vec![thought.clone(), reply("State: halfway.", false)]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        assert!(messages[pinned_head(&messages)].content.as_deref().unwrap().contains("Summary: State: halfway."));
        let limits: Vec<Value> = requests.try_iter().map(|b| b["max_tokens"].clone()).collect();
        assert_eq!(limits, [512, 1024]);

        let (url, requests) = serve_in_order(vec![thought.clone(), thought.clone(), reply("State: halfway.", false)]);
        assert_digest_cut_without_notes(&url, &mut RequestSpend::new(None)).await;
        assert_eq!(requests.try_iter().count(), 2, "asked again once, not twice");

        // A thought in a leading think tag is no text either, and the second ask stays within the longest reply
        // and the window the prompt leaves; where neither has room above the first limit it is not sent.
        let think = stream(&[serde_json::json!({ "choices": [{ "delta": { "content": "<think>half a thought" }, "finish_reason": "length" }] })]);
        // Within the budget the prompt is the whole transcript and the ask, the window it leaves is what bounds
        // the second ask, and a cut with no notes waits.
        let whole = notes_messages(&Fixture::new("http://127.0.0.1:9").client, &session(60, 2_000)).iter().map(ChatMessage::estimated_tokens).sum::<usize>() + request_overhead(SCHEMAS);
        for (budget, bounds, sent, notes) in [
            (20_000, (768, usize::MAX), vec![512, 768], true),
            (20_000, (usize::MAX, 1_024), vec![512], false),
            (20_000, (512, usize::MAX), vec![512], false),
            (100_000, (usize::MAX, whole + 1_024 + 768), vec![512, 768], true),
            (100_000, (usize::MAX, whole + 1_024 + 512), vec![512], false),
        ] {
            let (url, requests) = serve_in_order(vec![think.clone(), reply("State: halfway.", false)]);
            let mut fixture = Fixture::new(&url);
            fixture.client.reply_bounds = bounds;
            let mut messages = session(60, 2_000);
            assert_eq!(fixture.cut(&mut messages, 20_000, budget, &mut RequestSpend::new(None)).await > 0, notes || budget == 20_000, "{bounds:?}");
            assert_eq!(messages[pinned_head(&messages)].content.as_deref().is_some_and(|c| c.contains("Summary: State: halfway.")), notes, "{bounds:?}");
            assert_eq!(requests.try_iter().map(|b| b["max_tokens"].as_u64().unwrap()).collect::<Vec<_>>(), sent, "{bounds:?}");
        }
    }

    /// The notes request is sent once with the turn's own tool choice: a
    /// route that refuses it is not asked again with another, and the soft
    /// cut waits, history whole.
    #[tokio::test]
    async fn a_refused_notes_request_is_sent_once_with_the_turns_tool_choice() {
        let refusal = r#"{"error":{"message":"tool_choice is not supported"}}"#;
        let refused = format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}", refusal.len());
        let (url, requests) = serve_in_order(vec![refused, reply("State: halfway.", false)]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let before = messages.clone();
        assert_eq!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await, 0);
        assert_eq!(messages.len(), before.len(), "the history stays whole");
        let choices: Vec<Value> = requests.try_iter().map(|b| b["tool_choice"].clone()).collect();
        assert_eq!(choices, ["auto"]);
    }

    /// The notes request is admitted in real tokens by the session's learned
    /// factor, as every request is: a ceiling with room for its estimate but
    /// not for twice it refuses the request when the provider counts double.
    #[tokio::test]
    async fn the_spend_ceiling_admits_notes_by_the_learned_factor() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let mut spend = RequestSpend::new(None);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut spend).await > 0);
        let sent = body(&requests)["messages"].as_array().unwrap().len();
        assert!(sent > 2 && spend.tokens > 0, "the notes request went and was charged");
        // What that request was admitted at, less the reply it was charged for.
        let estimated = spend.tokens - estimate_tokens("State: halfway.".len());

        let (url, _requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let mut spend = RequestSpend::new(Some(estimated * 3 / 2));
        let ctx = CompactionCtx { factor: 2.0, ..fixture.ctx() };
        assert!(compact_messages(&ctx, &mut messages, 20_000, 20_000, 0, false, &mut spend).await.unwrap() > 0, "the hard limit forces the cut");
        assert!(!messages[pinned_head(&messages)].content.as_deref().unwrap().contains("Summary:"));
        assert_eq!(spend.tokens, 0, "the refused request is never sent, so nothing is charged");
    }

    /// The notes request is admitted by the route's estimator, as the turn
    /// loop admits every request: reasoning the route does not send is not
    /// charged against the spend ceiling.
    #[tokio::test]
    async fn the_spend_ceiling_admits_notes_by_what_the_route_sends() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        for message in messages.iter_mut().filter(|message| message.role == "assistant") {
            message.reasoning_content = Some("t".repeat(4_000));
        }
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let sent = |message: &ChatMessage| message.estimated_tokens_with_replay(false, false);
        let (routed, full) = (messages.iter().map(sent).sum::<usize>(), tokens(&messages));
        let mut spend = RequestSpend::new(Some(routed + (full - routed) / 4));
        let ctx = CompactionCtx { estimate: &sent, ..fixture.ctx() };
        assert!(compact_messages(&ctx, &mut messages, 20_000, 1_000_000, 0, false, &mut spend).await.unwrap() > 0);
        assert!(requests.try_recv().is_ok() && spend.tokens > 0, "the notes request went and was charged");
    }

    /// When the window forces the cut it is made without notes, and leaves
    /// the deterministic digest: the tools, the paths and the archive.
    #[tokio::test]
    async fn a_cut_the_window_forces_leaves_the_digest_without_notes() {
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains("Tools used: read_file.") && note.contains("Files touched: src/lib.rs."), "{note}");
        assert!(!note.contains("Summary:"), "{note}");
        assert!(note.contains(&sessions::archive_display(&fixture.core, &fixture.id)), "{note}");
        assert!(note.contains("every edit you made is on disk as you left it: the files are the truth."), "{note}");
        assert!(note.ends_with("otherwise open the file again), and do not redo work already there."), "{note}");
        assert!(fixture.committed() && fixture.dir.join("hooked.json").exists(), "the archive, the record and the hook");
    }

    /// A transcript under its trigger is left alone and costs no request.
    #[tokio::test]
    async fn a_transcript_under_its_trigger_is_untouched() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(30, 2_000);
        let original: Vec<String> = messages.iter().map(wire).collect();
        assert!(tokens(&messages) < 20_000);
        assert_eq!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await, 0);
        assert_eq!(messages.iter().map(wire).collect::<Vec<_>>(), original);
        assert!(requests.recv_timeout(Duration::from_millis(300)).is_err(), "no request");
        assert!(!fixture.committed());
    }

    #[tokio::test]
    async fn schemas_and_reserved_note_room_can_prevent_a_cut() {
        let (url, requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let original: Vec<_> = messages.iter().map(wire).collect();
        crate::transcript::ensure_session_hydrated(&fixture.core, &fixture.id, &fixture.dir).await.unwrap();
        let mut sessions = fixture.core.sessions.lock().await;
        sessions.get_mut(&fixture.id).unwrap().trailing_note = Some("a ".repeat(100).into());
        drop(sessions);
        for schema_tokens in [2_000, 1_999] {
            assert_eq!(compact_messages(&fixture.ctx(), &mut messages, 2_000, 100_000, schema_tokens, false, &mut RequestSpend::new(None)).await.unwrap(), 0);
            assert_eq!(messages.iter().map(wire).collect::<Vec<_>>(), original);
        }
        assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(!fixture.committed());
    }

    /// Notes past 4,000 bytes are cut there, on a char boundary, with an
    /// ellipsis to say so.
    #[tokio::test]
    async fn long_notes_are_cut_on_a_char_boundary() {
        let (url, _requests) = crate::client::tests::spawn_recording_once(reply(&"€".repeat(1_500), false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        // 1,333 three-byte chars are 3,999 bytes; the next would pass 4,000.
        assert!(note.contains(&format!("Summary: {}… ", "€".repeat(1_333))), "{note}");
        assert!(!note.contains(&"€".repeat(1_334)));
    }

    /// Notes over the cap keep their line breaks and end at their last whole
    /// line, so a part they reach is never cut mid-sentence.
    #[tokio::test]
    async fn long_notes_end_at_their_last_whole_line() {
        // 97-byte lines: the cap falls 23 bytes into the 42nd.
        let line = format!("{}\n", "w".repeat(96));
        let (url, _requests) = crate::client::tests::spawn_recording_once(reply(&line.repeat(60), false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        let kept = line.repeat(40) + &"w".repeat(96);
        assert!(note.contains(&format!("Summary: {kept}… ")), "{note}");
        assert!(!note.contains(&format!("{kept}\nw")), "the part of the line past the cap is dropped: {note}");
    }

    /// The bug this guards: models write their notes past the cap whatever
    /// budget the request states (all 12 of one model's, offline), and the
    /// part a cut from the end lost was the last, what is still open. A short
    /// open part is kept after the ellipsis; a long one, or a word that only
    /// starts with the label, is not a part to keep.
    #[tokio::test]
    async fn long_notes_keep_their_open_part() {
        let line = format!("{}\n", "w".repeat(96));
        let open = "**OPEN / unverified:** whether `make check` passes on the new parser.\n- the flag's help text";
        for (notes, kept) in [
            (format!("STATE: halfway.\n{}{open}", line.repeat(60)), Some(open)),
            (format!("State: halfway.\n{}Opened: a.rs", line.repeat(60)), None),
            (format!("State: halfway.\n{}Open: {}", line.repeat(60), "o".repeat(1_100)), None),
        ] {
            let (url, _requests) = crate::client::tests::spawn_recording_once(reply(&notes, false));
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
            let note = messages[pinned_head(&messages)].content.clone().unwrap();
            let summary = note.split_once("Summary: ").unwrap().1.split_once(" Files touched").unwrap().0;
            assert!(summary.starts_with("STATE: halfway.") || summary.starts_with("State: halfway."), "{summary}");
            assert!(summary.len() <= MAX_SUMMARY_BYTES + "…".len(), "{} bytes", summary.len());
            match kept {
                Some(open) => assert!(summary.ends_with(&format!("w…\n{open}")), "{summary}"),
                None => assert!(summary.ends_with("w…"), "{summary}"),
            }
        }
    }

    fn stream(chunks: &[Value]) -> String {
        let events: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}data: [DONE]\n\n")
    }

    /// A reply that writes the notes in its reasoning and ends with no text
    /// still gives the cut its notes.
    #[tokio::test]
    async fn notes_written_as_reasoning_are_kept() {
        let (url, _requests) = crate::client::tests::spawn_recording_once(stream(&[
            serde_json::json!({ "choices": [{ "delta": { "reasoning_content": "State: wired the parser.\nOpen: the CLI flag." } }] }),
            serde_json::json!({ "choices": [{ "delta": { "content": "" }, "finish_reason": "stop" }] }),
        ]));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains("Summary: State: wired the parser.\nOpen: the CLI flag. "), "{note}");
    }

    /// Notes the reply limit cut are kept and say they were cut.
    #[tokio::test]
    async fn notes_the_reply_limit_cut_say_so() {
        let (url, _requests) = crate::client::tests::spawn_recording_once(stream(&[
            serde_json::json!({ "choices": [{ "delta": { "content": "State: wired the par" }, "finish_reason": "length" }] }),
        ]));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains(&format!("Summary: State: wired the par{NOTES_CUT_MARK} ")), "{note}");

    }
    /// The bug this guards: an instruction the user gave in a later turn
    /// lived only in the conversation, and a cut kept it only as far as the
    /// notes paraphrased it, or as a 120-byte snippet when there were none.
    /// Every prompt a cut removes is kept word for word in its note, the
    /// turn in progress keeps its own prompt after the note, not in it, and
    /// a later cut carries the earlier prompts forward.
    #[tokio::test]
    async fn a_later_prompt_survives_a_cut_word_for_word() {
        const LATER: &str = "From now on, indent with tabs, never spaces, and keep \"quotes\" | pipes as written.";
        const CURRENT: &str = "Now run the tests.";
        let (url, _requests) = crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(30, 2_000);
        messages.push(prompt(LATER));
        messages.extend((30..60).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt(CURRENT));
        messages.extend((60..64).flat_map(|i| exchange(i, 2_000)));
        assert!(fixture.cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None)).await > 0);
        let head = pinned_head(&messages);
        let note = messages[head].content.clone().unwrap();
        assert!(note.contains("Summary: State: halfway."), "{note}");
        assert!(note.contains(&format!("Later requests from the user, word for word, oldest first: {LATER}.")), "{note}");
        assert!(!note.contains(CURRENT), "the turn in progress keeps its prompt in the transcript: {note}");
        assert_eq!(messages.iter().filter(|m| m.content.as_deref() == Some(CURRENT)).count(), 1, "the current prompt stays once");
        assert_eq!(sessions::last_compaction(&fixture.core, &fixture.id).unwrap().prompts, vec![LATER.to_string()]);

        // A second cut, whose notes fail and which the window forces, still
        // carries the first cut's prompt and adds the one it removes.
        drop(fixture);
        let fixture = Fixture::new("http://127.0.0.1:9");
        sessions::append_compaction(&fixture.core, &fixture.id, &sessions::CompactionRecord {
            ts: 0, message_count: 1, tools: Vec::new(), paths: Vec::new(), user_snippets: Vec::new(),
            prompts: vec![LATER.to_string()], prompts_omitted: 0, digest: String::new(),
        });
        let mut messages = session(30, 2_000);
        messages.push(prompt(CURRENT));
        messages.extend((30..60).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt("Ship it."));
        messages.extend((60..64).flat_map(|i| exchange(i, 2_000)));
        assert!(fixture.cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains(&format!("oldest first: {LATER} | {CURRENT}.")), "{note}");
    }

    /// The scripted multi-turn check: turns that each add a constraint, then
    /// cuts the window forces. Every constraint stays in context: in the note
    /// word for word, or counted there as not shown with the archive that
    /// holds it, so the list never reads as complete when it is not, and the
    /// count carries across cuts though the record keeps only what it shows.
    #[tokio::test]
    async fn constraints_from_later_turns_stay_in_context_across_cuts() {
        let constraint = |i: usize| format!("Constraint {i}: {}", format!("never touch module_{i} ").repeat(18));
        assert!((0..8).all(|i| (390..410).contains(&constraint(i).len())));
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(10, 2_000);
        for i in 0..6 {
            messages.push(prompt(&constraint(i)));
            messages.extend((10 * (i + 1)..10 * (i + 2)).flat_map(|j| exchange(j, 2_000)));
        }
        messages.push(prompt("Now run the tests."));
        messages.extend((70..74).flat_map(|i| exchange(i, 2_000)));
        assert!(fixture.cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains(&format!("oldest first: (earlier requests not shown: 4; the archive has every one) {} | {}.", constraint(4), constraint(5))), "{note}");
        let archive = sessions::load_archive(&fixture.core, &fixture.id);
        for i in 0..4 {
            assert!(!note.contains(&constraint(i)));
            assert!(archive.iter().any(|m| m.content.as_deref() == Some(constraint(i).as_str())), "the archive holds constraint {i}");
        }
        let record = sessions::last_compaction(&fixture.core, &fixture.id).unwrap();
        assert_eq!((record.prompts.len(), record.prompts_omitted), (2, 4));

        // One more request, then another cut: the count grows by the one the
        // new request pushes out, though the record held only two.
        messages.push(prompt(&constraint(6)));
        messages.extend((80..110).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt("Ship it."));
        messages.extend((110..114).flat_map(|i| exchange(i, 2_000)));
        assert!(fixture.cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None)).await > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        let shown = format!("(earlier requests not shown: 5; the archive has every one) {} | Now run the tests. | {}.", constraint(5), constraint(6));
        assert!(note.contains(&shown), "{note}");
        assert!(messages.iter().any(|m| m.content.as_deref() == Some("Ship it.")), "the turn in progress keeps its prompt");

        // With room for every request, the label adds nothing.
        let digest = CompactionDigest { prompts: vec!["a".into(), "b".into()], ..Default::default() };
        assert!(digest.format(None, None).contains("oldest first: a | b."));
    }

    /// The notes request states the byte cap the notes are cut at, says the
    /// newest exchanges it shows stay and the edits stay on disk, and asks
    /// for what neither shows, what is still to do last, where a cut over the
    /// cap keeps it. It fits in the 1,024 tokens the input budget leaves past
    /// the reply reserve, so within the budget the whole transcript, the ask
    /// and the reply fit the window.
    #[test]
    fn the_notes_ask_states_the_byte_cap() {
        assert_eq!(MAX_SUMMARY_BYTES, 4_000);
        assert!(NOTES_ASK.contains("under 4,000 bytes in all: anything past 4,000 bytes is cut off"), "{NOTES_ASK}");
        assert!(NOTES_ASK.contains("except the original request and the newest exchanges is about to be removed"), "{NOTES_ASK}");
        assert!(NOTES_ASK.contains("The newest exchanges stay as they are and every edit you made stays on disk, so write the notes you will continue from with only what neither of them shows."), "{NOTES_ASK}");
        let parts = ["Changed: each file you changed, with one line on what is already done in it.", "Decisions:", "Failed:", "Check: the exact command that checks the work, and its last result.", "Open: what the task still requires that is not done yet"];
        let at: Vec<usize> = parts.iter().map(|part| NOTES_ASK.find(part).unwrap_or_else(|| panic!("{part}"))).collect();
        assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "the parts in order, Open last: {at:?}");
        assert!(opens_open_part("Open: the docs"), "the part a cut over the cap keeps");
        assert!(ChatMessage::user(NOTES_ASK).estimated_tokens() < 1_024, "the ask fits the budget's margin");
    }

    #[test]
    fn turn_ceiling_waits_before_first_edit_and_doubles_each_cut() {
        assert_eq!(turn_ceiling(45_000, 1_000_000, 0, true), 90_000);
        assert_eq!(turn_ceiling(45_000, 1_000_000, 0, false), 45_000);
        assert_eq!(turn_ceiling(45_000, 1_000_000, 1, false), 90_000);
        assert_eq!(turn_ceiling(45_000, 1_000_000, 2, false), 180_000);
        assert_eq!(turn_ceiling(45_000, 1_000_000, 8, false), 800_000);
        assert_eq!(turn_ceiling(800_000, 1_000_000, 0, true), 800_000);
        assert_eq!(turn_ceiling(0, 1_000_000, 0, true), 40_000);
        assert_eq!(turn_ceiling(0, 1_000_000, 1, false), 40_000);
        assert_eq!(turn_ceiling(10_000, 1_000_000, 0, true), 40_000);
        assert_eq!(turn_ceiling(10_000, 1_000_000, 1, false), 40_000);
    }

    #[test]
    fn reset_due_handles_pricing_tiers_and_invalid_prices() {
        use crate::providers::Prices;
        // 0.15 / 0.03 / 0.50 with summary_output = 900.0:
        // context 80,000, rebuilt 16,000, pinned 2,000 (cached), re_read 2,000, e = 1.0, o = 400.
        // summary = 80,000 * 0.03 + 250 * 0.15 + 900 * 0.50 = 2,400 + 37.5 + 450 = 2,887.5;
        // rebuild = (16,000 - 2,000) * 0.12 + 2,000 * 0.15 = 1,980.0;
        // extra = 1.0 * ((16,000 + 1,000) * 0.03 + 400 * 0.50) = 710.0; total = 5,577.5.
        let low = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        assert!(!reset_due(&low, 5_577.0, 80_000, 16_000, 2_000, 2_000, 1.0, 400.0, CLIFF_SUMMARY_OUTPUT));
        assert!(reset_due(&low, 5_578.0, 80_000, 16_000, 2_000, 2_000, 1.0, 400.0, CLIFF_SUMMARY_OUTPUT));
        // Zero summary_output omits summary cost: total = 1,980 + 710 = 2,690.
        assert!(!reset_due(&low, 2_689.0, 80_000, 16_000, 2_000, 2_000, 1.0, 400.0, 0.0));
        assert!(reset_due(&low, 2_690.0, 80_000, 16_000, 2_000, 2_000, 1.0, 400.0, 0.0));
        // Below 1,024 cache threshold, pinned prefix is not discounted (+240 rebuild -> total 5,817.5).
        assert!(!reset_due(&low, 5_817.0, 80_000, 16_000, 900, 2_000, 1.0, 400.0, CLIFF_SUMMARY_OUTPUT));
        assert!(reset_due(&low, 5_818.0, 80_000, 16_000, 900, 2_000, 1.0, 400.0, CLIFF_SUMMARY_OUTPUT));
        // High input/cached ratio (0.28 / 0.028 / 0.42): context 80,000, rebuilt 16,000, pinned 0 ->
        // summary = 2,240 + 70 + 378 = 2,688; rebuild = 16,000 * 0.252 = 4,032; total = 6,720.
        let high_ratio = Prices { input: 0.28, cached_input: 0.028, output: 0.42, cache_write: None, long_above: None, long_multiplier: None };
        assert!(!reset_due(&high_ratio, 6_719.0, 80_000, 16_000, 0, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        assert!(reset_due(&high_ratio, 6_721.0, 80_000, 16_000, 0, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        // Scale-invariant cliff floor: clamp(round(55_000 + 2_500 * r_cw + 1_200 * r_out), 80_000, 160_000),
        // raised to 150_000 for flat-priced large-window (>= 256k) models and 4/5 * tier for >= 200k tiers.
        let floor_only = Prices { input: 0.05, cached_input: 0.03, output: 0.0, cache_write: None, long_above: None, long_multiplier: None };
        assert_eq!(cliff_min_tokens(&floor_only, 200_000), 80_000);
        assert_eq!(cliff_min_tokens(&floor_only, 256_000), 150_000);
        assert_eq!(cliff_min_tokens(&low, 200_000), 87_500); // GLM ($0.15/$0.03/$0.50) <256k: r_cw=5, r_out=50/3
        assert_eq!(cliff_min_tokens(&low, 1_000_000), 150_000); // GLM 1M flat-priced floor: 150,000
        let deepseek_modal = Prices { input: 0.30, cached_input: 0.03, output: 1.20, cache_write: None, long_above: None, long_multiplier: None };
        assert_eq!(cliff_min_tokens(&deepseek_modal, 131_072), 128_000); // DeepSeek Modal: r_cw=10, r_out=40
        let deepseek = Prices { input: 0.30, cached_input: 0.007, output: 1.20, cache_write: None, long_above: None, long_multiplier: None };
        assert_eq!(cliff_min_tokens(&deepseek, 131_072), 160_000); // DeepSeek Board: clamped to 160,000
        assert_eq!(cliff_min_tokens(&deepseek, 1_000_000), 160_000); // base > 150k stays 160,000
        let luna_untiered = Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: None, long_multiplier: None };
        assert_eq!(cliff_min_tokens(&luna_untiered, 200_000), 146_250); // non-tiered Luna <256k: r_cw=12.5, r_out=50
        assert_eq!(cliff_min_tokens(&luna_untiered, 400_000), 150_000); // non-tiered Luna >=256k: raised to 150,000
        let luna_low_tier = Prices { long_above: Some(150_000), long_multiplier: Some(2.0), ..luna_untiered };
        assert_eq!(cliff_min_tokens(&luna_low_tier, 400_000), 146_250); // tier < 200k uses base formula even on >=256k window
        let luna_200k = Prices { long_above: Some(200_000), long_multiplier: Some(2.0), ..luna_untiered };
        assert_eq!(cliff_min_tokens(&luna_200k, 400_000), 160_000); // tier >= 200k raises floor to max(base, 4/5 * tier)
        let luna = Prices { long_above: Some(272_000), long_multiplier: Some(2.0), ..luna_untiered };
        assert_eq!(cliff_base_tokens(&luna), 146_250);
        assert_eq!(cliff_min_tokens(&luna, 400_000), 217_600); // tiered Luna: max(146_250, 272_000 * 4 / 5)
        let scaled_luna = Prices { input: luna.input * 100.0, cached_input: luna.cached_input * 100.0, output: luna.output * 100.0, cache_write: luna.cache_write.map(|c| c * 100.0), ..luna };
        assert_eq!(cliff_min_tokens(&scaled_luna, 400_000), cliff_min_tokens(&luna, 400_000));
        // Break-even horizon cap: 10.0 on GLM/Luna/Claude, scaling up to min(25.0, r_cw * 0.55) on DeepSeek.
        assert!(!reset_due(&low, 1_000_000.0, 50_000, 40_000, 0, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        let edge = Prices { input: 0.11, cached_input: 0.01, output: 0.0, cache_write: None, long_above: None, long_multiplier: None };
        assert!(reset_due(&edge, 3_000.0, 60_000, 30_000, 0, 0, 0.0, 0.0, 0.0));
        assert!(!reset_due(&edge, 999_999.0, 59_999, 30_000, 0, 0, 0.0, 0.0, 0.0));
        assert!(reset_due(&deepseek, 12_000.0, 125_000, 20_000, 3_000, 5_000, 2.0, 1_000.0, CLIFF_SUMMARY_OUTPUT));
        assert!(!reset_due(&deepseek, 999_999.0, 80_000, 30_000, 0, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        // Long-context tier multiplier above `long_above` (2.0 / 0.5 / 12.0, cache_write 2.5, long_above 200k, 2x).
        let tiered = Prices { input: 2.0, cached_input: 0.5, output: 12.0, cache_write: Some(2.5), long_above: Some(200_000), long_multiplier: Some(2.0) };
        // At 150k (m=1, m_after=1): summary = 75k + 625 + 10,800 = 86,425; rebuild = (10k - 2k) * 2.0 = 16k; total = 102,425.
        // At 250k (m=2, m_after=1): summary = 250k + 1,250 + 10,800 = 262,050; rebuild = 16k; total = 278,050.
        assert!(reset_due(&tiered, 102_426.0, 150_000, 10_000, 2_000, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        assert!(!reset_due(&tiered, 278_049.0, 250_000, 10_000, 2_000, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        assert!(reset_due(&tiered, 278_051.0, 250_000, 10_000, 2_000, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        // No gain when rebuilt + re_read covers context, and invalid prices never fire.
        assert!(!reset_due(&low, 999_999.0, 10_000, 8_000, 0, 2_000, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        let free_cache = Prices { cached_input: 0.0, ..low };
        assert!(!reset_due(&free_cache, 999_999.0, 80_000, 16_000, 0, 0, 0.0, 0.0, CLIFF_SUMMARY_OUTPUT));
        assert_eq!(cliff_min_tokens(&free_cache, 200_000), 80_000);
    }

    #[test]
    fn is_workspace_write_cmd_and_readonly_classify_shell_commands() {
        for write_cmd in [
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "printf x | tee out.txt",
            "sed -i 's/a/b/' a.txt",
            "sed -i '' 's/a/b/' a.txt",
            "perl -pi -e 's/a/b/' a.txt",
            "patch -p1 < fix.patch",
            "git apply fix.patch",
            "git -C sub restore a.txt",
            "mv a.txt b.txt",
            "cp a.txt b.txt",
            "rm a.txt",
            "mkdir -p dir",
            "touch f.txt",
            "chmod +x run.sh",
            "cat <<EOF\nhello\nEOF",
            "printf x > \"out file.txt\"",
            "printf x >> 'out file.txt'",
            "echo hi > /tmp/../a.txt",
            "python3 -c \"open('a.txt', 'w').write('x')\"",
            "python3 -c \"from pathlib import Path; Path('a.txt').write_text('x')\"",
            "node -e \"require('fs').writeFileSync('a.txt', 'x')\"",
        ] {
            assert!(is_workspace_write_cmd(write_cmd), "expected write: {write_cmd}");
            let args = serde_json::json!({ "command": write_cmd }).to_string();
            assert!(!is_readonly_tool_call("bash", &args), "write cmd must not be readonly: {write_cmd}");
        }
        for ro_cmd in [
            "ls -la",
            "ls 2>/dev/null",
            "cat < /dev/null > /dev/tcp/deb.debian.org/80",
            "echo probe > /dev/stderr",
            "echo scratch > /tmp/check.log",
            "echo scratch > /var/tmp/check.log",
            "echo scratch > $TMPDIR/check.log",
            "echo scratch > ${TMPDIR}/check.log",
            "cat src/lib.rs",
            "head -n 40 src/lib.rs",
            "tail -n 20 src/lib.rs",
            "nl -ba src/lib.rs",
            "sed -n '1,50p' src/lib.rs",
            "grep -n 'a > b' src/lib.rs 2>/dev/null",
            "rg \"x => y\" src/",
            "find . -name '*.rs' 2>&1",
            "wc -l src/lib.rs",
            "pwd",
            "git status",
            "git diff HEAD 2>&1",
            "git log -n 5",
            "stat src/lib.rs",
            "file src/lib.rs",
            "which rg",
            "env",
        ] {
            assert!(!is_workspace_write_cmd(ro_cmd), "expected non-write: {ro_cmd}");
            let args = serde_json::json!({ "command": ro_cmd }).to_string();
            assert!(is_readonly_tool_call("bash", &args), "expected readonly: {ro_cmd}");
        }
        assert!(!is_readonly_tool_call("bash", r#"{"command":"cargo test"}"#));
        assert!(!is_readonly_tool_call("bash", r#"{"command":"python3 -m pytest"}"#));
        assert!(is_readonly_tool_call("read_file", r#"{"path":"a.rs"}"#));
        assert!(is_readonly_tool_call("glob", r#"{"pattern":"*.rs"}"#));
        assert!(is_readonly_tool_call("grep", r#"{"pattern":"fn"}"#));
        assert!(is_readonly_tool_call("list_dir", r#"{"path":"."}"#));
        assert!(!is_readonly_tool_call("edit_file", r#"{"path":"a.rs"}"#));
        for non_edit_cleanup in [
            "rm -f image.ppm",
            "rmdir empty_dir",
            "mkdir -p build",
            "touch stamp",
            "chmod +x run.sh",
            "cp image.ppm /tmp",
            "cp image.ppm /tmp/ref.ppm",
            "cp image.ppm \"/tmp/ref.ppm\"",
            "cp image.ppm '/tmp/ref.ppm'",
            "cp image.ppm \"/tmp/ref.ppm\" 2>/dev/null",
            "cp -t /tmp a.ppm b.ppm",
            "cp -t \"/tmp\" a.ppm b.ppm",
            "cp --target-directory=/tmp a.ppm",
            "cp --target-directory=\"/tmp\" a.ppm",
            "mv out.ppm /var/tmp/old.ppm",
            "printf x | tee /tmp/run.log",
            "printf x | tee \"/tmp/run.log\"",
            "echo hi > \"/tmp/out.txt\"",
            "dd if=in.bin of=/dev/null bs=1 count=4",
            "dd if=in.bin \"of=/tmp/out.bin\" bs=1 count=4",
            "cat <<EOF\nhello\nEOF",
            "cat > /tmp/probe.py <<'EOF'\nprint(1)\nEOF",
            "cat > /tmp/sim.c <<'EOF'\nint x = a > b;\nEOF",
            "cat > /var/tmp/sim.c <<'EOF'\nif (a > b) { x = 1; }\nEOF",
            "python3 - <<'EOF'\nprint(a > b)\nEOF",
            "exec 3<>/tmp/state.txt",
            "git checkout -- a.txt",
            "git commit -m 'save work'",
            "git add -A && git commit -m 'save work'",
            // Pure inspection/disassembly/search redirects must NOT falsely arm has_edit.
            "objdump -d bin > main.asm",
            "strings bin > s.txt",
            "readelf -s bin > syms.txt",
            "nm bin > nm.txt",
            "hexdump -C bin > hex.txt",
            "xxd bin > hex.txt",
            "od -tx1 bin > od.txt",
            "file bin > f.txt",
            "ls -la > files.txt",
            "find . -name '*.c' > list.txt",
            "rg foo src/ > hits.txt",
            "grep bar src/a.c > hits.txt",
            "cat a.txt > copy.txt",
            "head -n 50 a.txt > h.txt",
            "tail -n 50 a.txt > t.txt",
            "awk '{print $1}' a.txt > cols.txt",
            "diff a.txt b.txt > d.diff",
            "strace ./bin > trace.txt",
            "ltrace ./bin > ltrace.txt",
            "gdb -batch -ex disas ./bin > disas.txt",
            "sed -n '1,50p' a.c > slice.c",
            "git log -n 10 > log.txt",
            "git diff > patch.diff",
            "git status > st.txt",
            "git show HEAD > show.txt",
        ] {
            assert!(!is_workspace_edit_cmd(non_edit_cleanup), "cleanup/inspect redirect must not set has_edit: {non_edit_cleanup}");
        }
        assert!(is_workspace_write_cmd("git commit -m 'save work'"));
        assert!(!is_readonly_tool_call("bash", r#"{"command":"git commit -m 'save work'"}"#));
        assert!(!classify_bash_for_closing("git commit -m 'save work'").0);
        assert!(!classify_bash_for_closing("git add -A && git commit -m 'save work'").0);
        assert_eq!(classify_bash_for_closing("cargo test && git commit -m 'save work'"), (false, true, true));
        assert_eq!(classify_bash_for_closing("git apply fix.patch"), (true, false, false));
        for real_edit in [
            "echo hi > out.txt",
            "echo 'x=1' > app.py",
            "echo hi > \"out file.txt\"",
            "printf 'fn main() {}' > foo.rs",
            "python3 gen.py > out.json",
            "cat <<'EOF' > app.py\nx = 1\nEOF",
            "exec 3<>state.txt",
            "cp /tmp/ref.ppm out.ppm",
            "cp /tmp/ref.ppm \"out file.ppm\"",
            "cp /tmp/ref.ppm out.ppm > /dev/null",
            "cp -t src /tmp/ref.ppm",
            "cp --target-directory=src /tmp/ref.ppm",
            "mv /tmp/new.rs src/lib.rs",
            "printf x | tee out.txt",
            "printf x | tee \"out file.txt\"",
            "cat > solver.py <<'EOF'\nprint(1)\nEOF",
            "sed -i 's/a/b/' a.txt",
            "patch -p1 < fix.patch",
            "git apply fix.patch",
            "python3 -c \"open('a.txt', 'w').write('x')\"",
            "python3 -c \"\nopen('a.txt', 'w').write('x')\n\"",
            "python3 - <<'EOF'\nopen('a.txt', 'w').write('x')\nEOF",
            "node -e \"require('fs').cpSync('/tmp/new.rs', 'src/lib.rs')\"",
            "node - <<'EOF'\nrequire('fs').writeFileSync('a.txt', 'x')\nEOF",
        ] {
            assert!(is_workspace_edit_cmd(real_edit), "real edit must set has_edit: {real_edit}");
        }
        let mut tc = TurnCompaction::default();
        assert!(!tc.note_executed("bash", &serde_json::json!({"command": "rm -f image.ppm"}), true));
        assert!(!tc.has_edit, "cleanup bash command must not arm has_edit");
        assert!(!tc.note_executed("bash", &serde_json::json!({"command": "echo hi > out.txt"}), false));
        assert!(!tc.has_edit, "failed bash edit must not arm has_edit");
        assert!(!tc.note_executed("bash", &serde_json::json!({"command": "echo hi > out.txt"}), true));
        assert!(tc.has_edit, "successful workspace bash edit must arm has_edit");
    }

    #[test]
    fn classify_bash_for_closing_handles_test_logs_and_or_short_circuit() {
        // Saved build/test logs count as checks rather than unverified workspace edits;
        // unpiped logs are clean verifications while `| tee` requires `pipefail`.
        for (log_check, clean_verify) in [
            ("cargo test > test.log", true),
            ("pytest 2>&1 > out.log", true),
            ("python3 -m pytest > pytest.log 2>&1", true),
            ("cargo test 2>&1 | tee test.log", false),
            ("set -o pipefail; cargo test 2>&1 | tee test.log", true),
            ("cargo test > test.log && cat test.log", true),
        ] {
            assert_eq!(classify_bash_for_closing(log_check), (false, true, clean_verify), "saved test log: {log_check}");
        }
        assert_eq!(classify_bash_for_closing("sed -i 's/old/new/' a.py && cargo test > test.log"), (true, true, true));
        assert_eq!(classify_bash_for_closing("cargo test > test.log && sed -i 's/old/new/' a.py"), (true, false, false));

        // Non-build/test redirects still count as workspace edits.
        for edit_redirect in [
            "echo foo > app.py",
            "cat <<'EOF' > a.py\nx = 1\nEOF",
            "echo foo | tee app.py",
        ] {
            assert_eq!(classify_bash_for_closing(edit_redirect), (true, false, false), "redirect write must stay edit: {edit_redirect}");
        }

        // Segments after `||` may be skipped when the preceding command succeeds, so they do not verify edits.
        for skipped_check in [
            "sed -i 's/old/new/' a.py || pytest",
            "sed -i 's/old/new/' a.py || cargo test > test.log",
            "sed -i 's/old/new/' a.py || (echo fail && pytest)",
            "sed -i 's/old/new/' a.py ||\npytest",
            "pytest || sed -i 's/old/new/' a.py",
        ] {
            assert_eq!(classify_bash_for_closing(skipped_check), (true, false, false), "|| branch must not mark verified: {skipped_check}");
        }
        assert_eq!(classify_bash_for_closing("cat a.py || pytest"), (false, false, false));

        // Sequential or `&&` checks after an edit still mark verified.
        for verified in [
            "sed -i 's/old/new/' a.py && pytest",
            "sed -i 's/old/new/' a.py || true; pytest",
            "sed -i 's/old/new/' a.py || true\npytest",
        ] {
            assert_eq!(classify_bash_for_closing(verified), (true, true, true), "unconditional check must verify: {verified}");
        }

        // Passive inspection, version probes, scratch scripts, and masked verification commands
        // must never set clean_verify (3rd tuple element).
        for not_clean_verify in [
            "ls -la",
            "cat src/lib.rs",
            "ss -ltnp",
            "ps aux",
            "nginx -v",
            "pytest --version",
            "cargo --version",
            "grep foo src/lib.rs",
            "python /tmp/openmax-scratch/validate.py",
            "uv run echo pytest",
            "uv add pytest",
            "pytest; echo done",
            "pytest\necho done",
            "pytest || true",
            "pytest || echo fail",
            "pytest | tail -n 10",
            "diff a b; echo ok; pytest",
        ] {
            assert!(!classify_bash_for_closing(not_clean_verify).2, "must not be clean_verify: {not_clean_verify}");
        }
        for clean_verify in [
            "pytest -v",
            "python3 -m unittest discover",
            "cargo +1.97.0 test --workspace",
            "uv run pytest -q",
            "set -e; pytest; echo done",
            "set -o pipefail; pytest | tail -n 10",
            "pytest || exit 1",
            "pytest && echo ok",
            "npm test",
            "npx vitest run",
        ] {
            assert_eq!(classify_bash_for_closing(clean_verify), (false, true, true), "expected clean_verify: {clean_verify}");
        }
    }

    #[test]
    fn dropped_reads_counts_read_file_and_readonly_shell_views_in_dropped_span() {
        let make = |name: &str, args: &str, id: &str, len: usize| {
            let mut call = assistant_with_tools(name, args);
            call.tool_calls.as_mut().unwrap()[0].id = id.into();
            [call, ChatMessage::tool(id, "x".repeat(len))]
        };
        let mut messages = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        messages.extend(make("read_file", r#"{"path":"a.rs"}"#, "c1", 400));
        messages.extend(make("bash", r#"{"command":"sed -n '1,30p' b.rs"}"#, "c2", 800));
        messages.extend(make("bash", r#"{"command":"objdump -d app > /tmp/dis.txt"}"#, "c_obj", 600));
        messages.extend(make("bash", r#"{"command":"rg needle src/"}"#, "c_rg", 500));
        messages.extend(make("bash", r#"{"command":"readelf -s app && nm app && strings app && grep x a && awk '{print $1}' a"}"#, "c_bin", 700));
        messages.extend(make("bash", r#"{"command":"cat c.rs > out.rs"}"#, "c3", 1_200));
        messages.extend(make("grep", r#"{"pattern":"foo"}"#, "c4", 1_600));
        messages.extend(make("bash", r#"{"command":"cargo test | tail -n 10"}"#, "c5", 2_000));
        // Tail exchange: protected, must not be counted.
        messages.extend(make("read_file", r#"{"path":"tail.rs"}"#, "c6", 4_000));
        messages.push(ChatMessage::assistant(Some("done".into()), None));
        let est = &ChatMessage::estimated_tokens;
        let expected = est(&messages[3]) + est(&messages[5]) + est(&messages[7]) + est(&messages[9]) + est(&messages[11]);
        assert_eq!(dropped_reads(&messages, est), expected);
    }

    #[test]
    fn build_cliff_skeleton_summarizes_actions_evicts_reasoning_and_never_nests() {
        let prior_note = ChatMessage::note("[context note: 5 earlier messages were compacted. Summary: OLD_NESTED_NOTE]");

        let mut c_read = assistant_with_tools("read_file", r#"{"path":"src/lib.rs"}"#);
        c_read.tool_calls.as_mut().unwrap()[0].id = "r1".into();
        c_read.reasoning_content = Some("SECRET_REASONING_CONTENT".into());
        c_read.reasoning = Some("SECRET_REASONING_PLAIN".into());
        c_read.reasoning_details = Some(serde_json::value::RawValue::from_string(r#"[{"text":"SECRET_DETAILS"}]"#.into()).unwrap());

        let mut c_read_err = assistant_with_tools("read_file", r#"{"path":"missing.rs"}"#);
        c_read_err.tool_calls.as_mut().unwrap()[0].id = "r2".into();

        let mut c_edit = assistant_with_tools("edit_file", r#"{"path":"src/lib.rs"}"#);
        c_edit.tool_calls.as_mut().unwrap()[0].id = "e1".into();

        let mut c_bash_short = assistant_with_tools("bash", r#"{"command":"echo ok-42"}"#);
        c_bash_short.tool_calls.as_mut().unwrap()[0].id = "b1".into();

        let mut c_bash_long = assistant_with_tools("bash", r#"{"command":"seq 1 500"}"#);
        c_bash_long.tool_calls.as_mut().unwrap()[0].id = "b2".into();

        let long_out = format!("HEAD_MARKER_{}_TAIL_MARKER", "m".repeat(300));
        let dropped = vec![
            prior_note,
            c_read,
            ChatMessage::tool("r1", "1 fn main() {}\n2 // body\n"),
            c_read_err,
            ChatMessage::tool("r2", "cannot read missing.rs: No such file or directory"),
            c_edit.clone(),
            ChatMessage::tool("e1", "edited src/lib.rs (+2 −1)"),
            c_bash_short,
            ChatMessage::tool("b1", "ok-42\n"),
            c_bash_long,
            ChatMessage::tool("b2", long_out.clone()),
            ChatMessage::assistant(Some("<think>HIDDEN_THINK</think>Verified the parser.".into()), None),
        ];
        let skel = build_cliff_skeleton(&dropped, 4_000);
        assert!(skel.starts_with("Modified files: src/lib.rs\n"), "{skel}");
        assert!(skel.contains("read_file(src/lib.rs) -> [omitted 25 chars; re-read if needed]"), "{skel}");
        assert!(skel.contains("read_file(missing.rs) -> cannot read missing.rs"), "{skel}");
        assert!(skel.contains("edit_file(src/lib.rs) -> edited src/lib.rs (+2 −1)"), "{skel}");
        assert!(skel.contains("bash(echo ok-42) -> ok-42"), "{skel}");
        assert!(skel.contains("HEAD_MARKER_") && skel.contains(" ... ") && skel.contains("_TAIL_MARKER") && skel.contains(&format!("([{} chars])", long_out.chars().count())), "{skel}");
        assert!(skel.contains("assistant: Verified the parser."), "{skel}");
        for forbidden in ["OLD_NESTED_NOTE", "SECRET_REASONING_CONTENT", "SECRET_REASONING_PLAIN", "SECRET_DETAILS", "HIDDEN_THINK"] {
            assert!(!skel.contains(forbidden), "skeleton leaked {forbidden}: {skel}");
        }

        // Byte cap retains Modified files header, archive marker, and newest lines cleanly on UTF-8 boundary.
        let mut many = Vec::new();
        for i in 0..40 {
            let mut c = assistant_with_tools("bash", &format!(r#"{{"command":"echo step-{i} €€€"}}"#));
            c.tool_calls.as_mut().unwrap()[0].id = format!("s{i}");
            many.push(c);
            many.push(ChatMessage::tool(format!("s{i}"), format!("done-{i} €€€")));
        }
        many.push(c_edit);
        many.push(ChatMessage::tool("e1", "edited src/lib.rs (+1 −1)"));
        let capped = build_cliff_skeleton(&many, 320);
        assert!(capped.len() <= 320, "len={}: {capped}", capped.len());
        assert!(capped.contains("Modified files: src/lib.rs"), "{capped}");
        assert!(capped.contains("... (earlier steps in archive)"), "{capped}");
        assert!(capped.contains("edit_file(src/lib.rs)"), "newest step survives: {capped}");

        // Full digest with a max-size skeleton fits inside DIGEST_NOTE_ALLOWANCE_TOKENS.
        let mut digest = CompactionDigest { message_count: 99, ..Default::default() };
        for i in 0..MAX_DIGEST_PATHS {
            digest.paths.push(format!("{}{i:02}", "p".repeat(MAX_DIGEST_PATH_BYTES - 2)));
        }
        digest.prompts.push("q".repeat(MAX_DIGEST_PROMPT_BYTES * 2));
        let cap = MAX_SUMMARY_BYTES.saturating_sub(digest.prompts_room());
        let big = build_cliff_skeleton(&many, cap);
        assert!(big.len() <= cap);
        let note = digest.format(Some(&big), Some(&"a".repeat(200)));
        assert!(ChatMessage::user(note).estimated_tokens() <= DIGEST_NOTE_ALLOWANCE_TOKENS);
    }

    fn mock_resp(usage: Option<crate::client::Usage>, tool_calls: &[ToolCall]) -> CompletionResult {
        CompletionResult { usage, tool_calls: tool_calls.to_vec(), ..Default::default() }
    }

    #[test]
    fn turn_compaction_tracks_aftermath_and_respects_pre_edit_and_max_resets() {
        use crate::providers::Prices;
        let prices = Prices { input: 0.10, cached_input: 0.04, output: 0.0, cache_write: Some(0.05), long_above: None, long_multiplier: None };
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        ep.prices = Some(prices);

        let mut small = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..8 {
            small.push(msg("user", 4_000));
            small.push(msg("assistant", 4_000));
        }
        let mut messages = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..44 {
            messages.push(msg("user", 4_000));
            messages.push(msg("assistant", 4_000));
        }
        let est = &ChatMessage::estimated_tokens;
        let mut tc = TurnCompaction::default();
        let usage = |pt: u64, out: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: out, output_tokens: out, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];
        let bash_write = vec![ToolCall { id: "w1".into(), kind: "function".into(), function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"echo x > a.rs"}"#.into() }, extra_content: None }];

        // Pre-edit: even after large rent (or a /dev/tcp probe), cliff does not fire.
        let (_, _, cliff) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff);
        tc.on_response(&ep, &mock_resp(usage(84_000, 100), &ro_call), false);
        tc.note_executed("bash", &serde_json::json!({"command": "cat < /dev/null > /dev/tcp/example.com/80"}), true);
        assert!(!tc.has_edit, "/dev/tcp redirect must not flip has_edit");
        let (_, _, cliff) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff, "must not fire before any edit");

        // An executed workspace-writing bash call unlocks cliff, but edit #1
        // itself does not trigger immediately because pre-edit turns accrued 0 rent.
        tc.on_response(&ep, &mock_resp(usage(86_000, 100), &bash_write), false);
        tc.note_executed("bash", &serde_json::json!({"command": "echo x > a.rs"}), true);
        assert!(tc.has_edit);
        let (_, _, cliff_immediate) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff_immediate, "pre-edit turns must not pre-load rent for edit #1");

        // Blocked post-edit calls (no note_executed) do not accrue rent.
        tc.on_response(&ep, &mock_resp(usage(88_000, 100), &ro_call), true);
        let (_, _, cliff_blocked) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff_blocked, "fully blocked batch must not add rent");

        // Post-edit executed rounds accrue rent, but below CLIFF_MIN_TOKENS never cuts.
        for pt in [90_000, 92_000] {
            tc.on_response(&ep, &mock_resp(usage(pt, 100), &ro_call), true);
            tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        }
        let (_, _, cliff_small) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &small, est);
        assert!(!cliff_small, "context below CLIFF_MIN_TOKENS must not cliff");

        let disabled = crate::config::Settings { compaction_max_resets: Some(0), ..settings.clone() };
        let (_, _, cliff_off) = tc.plan(&ep, &disabled, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff_off, "compaction_max_resets=0 disables cliff");

        let (_, cliff_keep, cliff) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(cliff && cliff_keep == CLIFF_KEEP_TOKENS);
        tc.on_cut(false, true);
        assert_eq!((tc.priced_resets, tc.resets, tc.cooldown), (1, 0, CLIFF_COOLDOWN_REQS));

        // Aftermath: tracks across all CLIFF_COOLDOWN_REQS (8) tool rounds without terminating
        // on the first non-readonly call (edit/bash). Here round 1 is a write, rounds 2-3 are
        // readonly reads adding +5,000 then +3,000 above pre-cliff mean growth (2,000), and
        // rounds 4-8 are non-readonly work; learned finalizes at round 8 with (4_000, 2.0).
        tc.on_response(&ep, &mock_resp(usage(8_000, 50), &bash_write), true);
        tc.note_executed("bash", &serde_json::json!({"command": "echo x > a.rs"}), true);
        tc.note_executed("bash", &serde_json::json!({"command": "echo y > b.rs"}), true); // Same batch: cooldown ticks once.
        assert_eq!(tc.cooldown, CLIFF_COOLDOWN_REQS - 1);
        assert!(tc.learned.is_none() && tc.aftermath.is_some(), "non-readonly round 1 must not terminate aftermath with (0, 0)");
        tc.on_response(&ep, &mock_resp(usage(10_000, 50), &ro_call), true);
        tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        tc.on_response(&ep, &mock_resp(usage(15_000, 50), &ro_call), true);
        tc.note_executed("read_file", &serde_json::json!({"path": "b.rs"}), true);
        tc.on_response(&ep, &mock_resp(usage(18_000, 50), &bash_write), true);
        tc.note_executed("bash", &serde_json::json!({"command": "echo z > a.rs"}), true);
        assert!(tc.learned.is_none() && tc.aftermath.is_some(), "aftermath keeps measuring until round {CLIFF_COOLDOWN_REQS}");

        // Huge rent before cooldown expires must not trigger cut #2; once round 8 finishes, learned commits and cut #2 fires.
        for i in 0..CLIFF_COOLDOWN_REQS - 4 {
            tc.on_response(&ep, &mock_resp(usage(120_000, 50), &bash_write), true);
            tc.note_executed("bash", &serde_json::json!({"command": "echo z > a.rs"}), true);
            if i + 1 < CLIFF_COOLDOWN_REQS - 4 {
                let (_, _, early) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
                assert!(!early, "cooldown must block second cliff before {CLIFF_COOLDOWN_REQS} executed rounds");
            }
        }
        assert_eq!(tc.learned, Some((4_000, 2.0)));
        assert!(tc.aftermath.is_none());
        assert_eq!(tc.cooldown, 0);
        let (_, _, second) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(second, "second cliff fires once cooldown expires");
    }

    #[test]
    fn turn_compaction_skips_pre_edit_and_cut_reply_rent_and_keeps_aftermath() {
        use crate::providers::Prices;
        let prices = Prices { input: 0.10, cached_input: 0.04, output: 0.0, cache_write: Some(0.05), long_above: None, long_multiplier: None };
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        ep.prices = Some(prices);

        let mut messages = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..44 {
            messages.push(msg("user", 4_000));
            messages.push(msg("assistant", 4_000));
        }
        let est = &ChatMessage::estimated_tokens;
        let mut tc = TurnCompaction::default();
        let usage = |pt: u64, out: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: out, output_tokens: out, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];
        let write_call = vec![ToolCall { id: "w1".into(), kind: "function".into(), function: ToolCallFunction { name: "write_file".into(), arguments: r#"{"path":"a.rs","content":"x"}"#.into() }, extra_content: None }];

        // Pre-edit cut-reply retries accrue zero rent and do not trigger on edit #1.
        let _ = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        tc.on_response(&ep, &mock_resp(usage(88_000, 200), &[]), false);
        messages.push(ChatMessage::note("[reply cut: reached output cap]"));
        let (_, _, cliff) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff && tc.in_cut_retry);
        tc.on_response(&ep, &mock_resp(usage(88_000, 200), &write_call), false);
        tc.note_executed("write_file", &serde_json::json!({"path": "a.rs"}), true);
        messages.pop();
        assert_eq!(tc.rent, 0.0, "pre-edit turns and cut retries must accrue zero rent");
        let (_, _, cliff_after_edit1) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff_after_edit1, "edit #1 must not immediately fire a cliff");

        // Post-edit executed response accrues rent, but a cut-reply continuation blocks cliff and rent.
        tc.on_response(&ep, &mock_resp(usage(120_000, 100), &ro_call), true);
        assert_eq!(tc.rent, 0.0, "rent stays pending until a tool actually executes");
        tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        assert!(tc.rent > 0.0);
        let rent_before_retry = tc.rent;
        messages.push(ChatMessage::note("[empty reply: try again]"));
        let (_, _, cliff_during_retry) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(!cliff_during_retry, "cliff must not fire during a cut or empty reply retry");
        tc.on_response(&ep, &mock_resp(usage(120_000, 100), &ro_call), true);
        tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        assert_eq!(tc.rent, rent_before_retry, "cut retry response accrues no rent");
        messages.pop();
        let (_, _, cliff_ready) = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        assert!(cliff_ready);
        tc.on_cut(false, true);

        // During aftermath, an empty-tool cut reply and its retry keep aftermath intact,
        // and non-readonly calls stay inside the 8-round window until round 8 commits learned.
        tc.on_response(&ep, &mock_resp(usage(8_000, 50), &ro_call), true);
        tc.on_response(&ep, &mock_resp(usage(12_000, 50), &[]), true);
        assert!(tc.learned.is_none() && tc.aftermath.is_some(), "cut reply must not terminate aftermath");
        messages.push(ChatMessage::note("[reply cut: reached output cap]"));
        let _ = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        tc.on_response(&ep, &mock_resp(usage(13_000, 50), &write_call), true);
        assert!(tc.learned.is_none() && tc.aftermath.is_some(), "cut retry must keep aftermath intact");
        messages.pop();
        let _ = tc.plan(&ep, &settings, 200_000, 500, 1.0, None, false, false, &messages, est);
        tc.on_response(&ep, &mock_resp(usage(15_000, 50), &write_call), true);
        assert!(tc.learned.is_none() && tc.aftermath.is_some(), "early write call keeps aftermath measuring");
        for i in 0..CLIFF_COOLDOWN_REQS - 2 {
            tc.on_response(&ep, &mock_resp(usage(16_000 + u64::from(i) * 500, 50), &write_call), true);
        }
        assert!(tc.learned.is_some() && tc.aftermath.is_none(), "aftermath commits once {CLIFF_COOLDOWN_REQS} active rounds finish");
    }

    #[test]
    fn strip_cliff_reasoning_preserves_signatures_extra_content_and_cut_thoughts() {
        let raw = |s: &str| Some(serde_json::value::RawValue::from_string(s.into()).unwrap());

        // Completed tool-calling assistant: strips plain reasoning and unsigned reasoning.text
        // (including signature: null), preserving reasoning_origin and tool extra_content.
        let mut signed_call = assistant_with_tools("read_file", r#"{"path":"a.rs"}"#);
        signed_call.tool_calls.as_mut().unwrap()[0].extra_content = raw(r#"{"google":{"thought_signature":"sig-1"}}"#);
        signed_call.reasoning_origin = Some("ep-origin".into());
        signed_call.reasoning_content = Some("long chain of thought".into());
        signed_call.reasoning = Some("plain reasoning".into());
        signed_call.reasoning_details = raw(r#"[{"type":"reasoning.text","text":"abc","signature":null}]"#);
        strip_cliff_reasoning(&mut signed_call);
        assert!(signed_call.reasoning_content.is_none());
        assert!(signed_call.reasoning.is_none());
        assert!(signed_call.reasoning_details.is_none());
        assert_eq!(signed_call.reasoning_origin.as_deref(), Some("ep-origin"));
        assert!(signed_call.tool_calls.as_ref().unwrap()[0].extra_content.is_some());

        // Signed, data-bearing, encrypted, mixed, and non-array details stay intact.
        for kept in [
            r#"[{"type":"reasoning.text","text":"abc","signature":"sig-abc"}]"#,
            r#"[{"type":"reasoning.text","text":"abc","data":"opaque"}]"#,
            r#"[{"type":"reasoning.encrypted","data":"ciphertext"}]"#,
            r#"[{"type":"reasoning.text","text":"ok"},{"type":"reasoning.encrypted","data":"c"}]"#,
            r#"{"prefix":"deadbeef","blocks":[{"type":"thinking","thinking":"x"}]}"#,
        ] {
            let mut m = ChatMessage::assistant(Some("answer".into()), None);
            m.reasoning_content = Some("plain".into());
            m.reasoning_details = raw(kept);
            strip_cliff_reasoning(&mut m);
            assert!(m.reasoning_content.is_none());
            assert!(m.reasoning_details.is_some(), "must preserve reasoning_details: {kept}");
        }

        // Reasoning-only cut thought (no text, no calls) is never stripped.
        let mut cut_thought = ChatMessage::assistant(None, None);
        cut_thought.reasoning_content = Some("partial thought".into());
        cut_thought.reasoning_details = raw(r#"[{"type":"reasoning.text","text":"partial"}]"#);
        strip_cliff_reasoning(&mut cut_thought);
        assert_eq!(cut_thought.reasoning_content.as_deref(), Some("partial thought"));
        assert!(cut_thought.reasoning_details.is_some());

        // Preserved-thinking plaintext-reasoning families are exempt from cliff tail stripping.
        for (url, model) in [
            ("http://127.0.0.1:9/v1", "deepseek-ai/DeepSeek-V4.1-Flash"),
            ("https://api.deepseek.com/v1", "custom-alias"),
            ("http://127.0.0.1:9/v1", "glm-5.3-flash"),
            ("http://127.0.0.1:9/v1", "Ripple-65B-Preview"),
            ("http://127.0.0.1:9/v1", "flint-preview"),
            ("http://127.0.0.1:9/v1", "Inkling-8B"),
            ("http://127.0.0.1:9/v1", "moonshotai/kimi-k2.5"),
            ("http://127.0.0.1:9/v1", "qwen3-coder"),
            ("https://openrouter.ai/api/v1", "amazon/ergo-1.0"),
            ("http://127.0.0.1:9/v1", "us.amazon.ergo-1.0"),
        ] {
            let c = ChatClient::new(url.into(), None, model.into(), None, 512);
            assert!(!c.allows_cliff_reasoning_strip(), "{model} @ {url}");
            assert!(!crate::client::allows_cliff_reasoning_strip(model, url), "{model} @ {url}");
        }
        for model in ["gpt-6-luna", "gpt-5.4", "claude-opus-5-5", "claude-sonnet-4-latest", "gemini-2.5-pro", "grok-4.5"] {
            let c = ChatClient::new("http://127.0.0.1:9/v1".into(), None, model.into(), None, 512);
            assert!(c.allows_cliff_reasoning_strip(), "{model}");
            assert!(crate::client::allows_cliff_reasoning_strip(model, "http://127.0.0.1:9/v1"), "{model}");
        }
    }

    #[tokio::test]
    async fn cliff_compaction_strips_tail_reasoning_keeps_recent_reads_and_respects_deepseek() {
        let raw = |s: &str| Some(serde_json::value::RawValue::from_string(s.into()).unwrap());
        let build_transcript = || {
            let mut messages = session(10, 2_000);
            messages[2].reasoning_content = Some("ARCHIVED_DROPPED_REASONING".into());
            // Recent read_file exchange right before the protected tail (~1,000 tokens).
            let mut read_call = assistant_with_tools("read_file", r#"{"path":"src/active.rs"}"#);
            read_call.tool_calls.as_mut().unwrap()[0].id = "recent_read".into();
            messages.push(read_call);
            messages.push(ChatMessage::tool("recent_read", format!("RECENT_READ_BODY {}", "x".repeat(3_600))));
            // Protected tail assistant with 16,000 tokens of dead reasoning + signed extra_content.
            let mut tail_call = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
            tail_call.tool_calls.as_mut().unwrap()[0].id = "tail_1".into();
            tail_call.tool_calls.as_mut().unwrap()[0].extra_content = raw(r#"{"google":{"thought_signature":"sig-tail"}}"#);
            tail_call.reasoning_origin = Some("ep-1".into());
            tail_call.reasoning_content = Some("r".repeat(64_000));
            tail_call.reasoning_details = raw(r#"[{"type":"reasoning.text","text":"redundant"}]"#);
            messages.push(tail_call);
            messages.push(ChatMessage::tool("tail_1", "ok\n"));
            messages
        };

        // Non-DeepSeek route strips kept-tail reasoning, keeps recent read_file inside CLIFF_KEEP_TOKENS,
        // preserves origin + extra_content, and archives dropped reasoning verbatim.
        // Zero spend limit exercises the deterministic skeleton fallback without a live HTTP server.
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = build_transcript();
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let ctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..fixture.ctx() };
        let mut spend = RequestSpend::new(Some(0));
        let dropped = compact_messages(&ctx, &mut messages, 20_000, 100_000, 0, false, &mut spend).await.unwrap();
        assert!(dropped > 0);
        let tail_assistant = messages.iter().rev().find(|m| m.role == "assistant").unwrap();
        assert!(tail_assistant.reasoning_content.is_none(), "kept-tail reasoning_content must be stripped");
        assert!(tail_assistant.reasoning_details.is_none(), "unsigned reasoning_details must be stripped");
        assert_eq!(tail_assistant.reasoning_origin.as_deref(), Some("ep-1"));
        assert!(tail_assistant.tool_calls.as_ref().unwrap()[0].extra_content.is_some());
        assert!(tokens(&messages) < CLIFF_KEEP_TOKENS, "tokens_after={}", tokens(&messages));
        assert!(
            messages.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("RECENT_READ_BODY"))),
            "recent read_file must survive inside CLIFF_KEEP_TOKENS once dead tail reasoning is stripped"
        );
        let archive = std::fs::read_to_string(sessions::archive_display(&fixture.core, &fixture.id)).unwrap();
        assert!(archive.contains("ARCHIVED_DROPPED_REASONING"), "archive must keep dropped reasoning verbatim");

        // Preserved-thinking families (DeepSeek, GLM, Ripple, Flint, Inkling, Kimi, Qwen) never strip kept-tail reasoning,
        // while GPT and Claude still strip unsigned reasoning text.
        for preserved in [
            "deepseek-ai/DeepSeek-V4.1-Flash",
            "glm-5.3-flash",
            "Ripple-65B-Preview",
            "flint-preview",
            "Inkling-8B",
            "moonshotai/kimi-k2.5",
            "qwen3-coder",
        ] {
            let mut pf = Fixture::new("http://127.0.0.1:9");
            pf.client = ChatClient::new("http://127.0.0.1:9".into(), None, preserved.into(), None, 512);
            let mut p_messages = build_transcript();
            assert!(sessions::save_messages(&pf.core, &pf.id, &p_messages, &mut 0, true));
            let p_ctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..pf.ctx() };
            let mut p_spend = RequestSpend::new(Some(0));
            let p_dropped = compact_messages(&p_ctx, &mut p_messages, 20_000, 100_000, 0, false, &mut p_spend).await.unwrap();
            assert!(p_dropped > 0, "{preserved}");
            let p_tail = p_messages.iter().rev().find(|m| m.role == "assistant").unwrap();
            assert!(p_tail.reasoning_content.is_some(), "{preserved} kept-tail reasoning_content must stay intact");
        }
        for stripped in ["gpt-6-luna", "claude-sonnet-4-latest"] {
            let mut sf = Fixture::new("http://127.0.0.1:9");
            sf.client = ChatClient::new("http://127.0.0.1:9".into(), None, stripped.into(), None, 512);
            let mut s_messages = build_transcript();
            assert!(sessions::save_messages(&sf.core, &sf.id, &s_messages, &mut 0, true));
            let s_ctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..sf.ctx() };
            let mut s_spend = RequestSpend::new(Some(0));
            let s_dropped = compact_messages(&s_ctx, &mut s_messages, 20_000, 100_000, 0, false, &mut s_spend).await.unwrap();
            assert!(s_dropped > 0, "{stripped}");
            let s_tail = s_messages.iter().rev().find(|m| m.role == "assistant").unwrap();
            assert!(s_tail.reasoning_content.is_none(), "{stripped} unsigned tail reasoning_content must be stripped");
            assert!(s_tail.reasoning_details.is_none(), "{stripped} unsigned reasoning.text must be stripped");
        }
    }

    #[tokio::test]
    async fn cliff_compaction_falls_back_to_action_skeleton_when_notes_cannot_run() {
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(30, 2_000);
        let mut edit = assistant_with_tools("edit_file", r#"{"path":"src/main.rs"}"#);
        edit.tool_calls.as_mut().unwrap()[0].id = "edit_1".into();
        messages.insert(4, edit);
        messages.insert(5, ChatMessage::tool("edit_1", "edited src/main.rs (+1 −1)"));
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let ctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..fixture.ctx() };
        let mut spend = RequestSpend::new(Some(0));
        let dropped = compact_messages(&ctx, &mut messages, 10_000, 100_000, 0, false, &mut spend).await.unwrap();
        assert!(dropped > 0);
        assert_eq!(spend.tokens, 0, "blocked notes request spends no tokens");
        assert_eq!(fixture.skipped().len(), 1, "fallback reports why notes were unavailable");
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(note.contains("Modified files: src/main.rs"), "{note}");
        assert!(note.contains("edit_file(src/main.rs) -> edited src/main.rs (+1 −1)"), "{note}");
        assert!(fixture.committed());
    }

    #[test]
    fn turn_compaction_reread_prior_prompt_ratio_tail_floor_and_tier_lookahead() {
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64, out: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: out, output_tokens: out, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];

        // 1. Read-heavy dropped_reads uses 40% re-read prior and triggers cut #1 above 80k floor once rent pays for it.
        let prices = Prices { input: 0.10, cached_input: 0.03, output: 0.0, cache_write: Some(0.10), long_above: None, long_multiplier: None };
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        ep.prices = Some(prices);
        let mut read_heavy = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for i in 0..16 {
            let mut call = assistant_with_tools("read_file", &format!(r#"{{"path":"src/f{i}.rs"}}"#));
            call.tool_calls.as_mut().unwrap()[0].id = format!("rf_{i}");
            read_heavy.push(call);
            read_heavy.push(ChatMessage::tool(format!("rf_{i}"), "x".repeat(10_000)));
        }
        for _ in 0..24 {
            read_heavy.push(msg("user", 4_000));
            read_heavy.push(msg("assistant", 4_000));
        }
        let mut tc = TurnCompaction { has_edit: true, ..Default::default() };
        let _ = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &read_heavy, est);
        assert!(tc.last_a > 15_000 && tc.last_a < 17_000, "40% prior on ~40k dropped reads: last_a={}", tc.last_a);
        for pt in [88_000, 90_000, 92_000, 94_000] {
            tc.on_response(&ep, &mock_resp(usage(pt, 20), &ro_call), true);
            tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        }
        let (_, _, early_cliff) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &read_heavy, est);
        assert!(!early_cliff, "4 rounds of rent must not trigger cliff under 40% re-read prior");
        for pt in [96_000, 98_000, 100_000, 102_000] {
            tc.on_response(&ep, &mock_resp(usage(pt, 20), &ro_call), true);
            tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        }
        let (_, _, cliff) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &read_heavy, est);
        assert!(cliff, "read-heavy transcript above 80k floor must cliff once 40% prior cost is paid");

        // 1b. Non-readonly post-cut turn (`learned = Some((0, 0.0))`) must never poison/zero out prior.
        let mut poisoned = TurnCompaction { has_edit: true, rent: 2_000.0, learned: Some((0, 0.0)), ..Default::default() };
        let (_, _, poisoned_cliff) = poisoned.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &read_heavy, est);
        assert!(poisoned.last_a > 15_000, "learned=(0, 0.0) must not zero out a_prior: last_a={}", poisoned.last_a);
        assert!(!poisoned_cliff, "2,000 rent cannot bypass summary + rebuild cost");

        // 2. prompt_ratio < 1.0 aligns real token units with server prompt_tokens against 80k floor.
        let (_, _, cliff_low_ratio) = tc.plan(&ep, &settings, 380_000, 500, 1.0, Some(0.8), true, false, &read_heavy, est);
        assert!(!cliff_low_ratio, "real c ~72k under prompt_ratio=0.8 is below 80k floor");
        let (_, _, cliff_high_ratio) = tc.plan(&ep, &settings, 380_000, 500, 1.0, Some(0.95), true, false, &read_heavy, est);
        assert!(cliff_high_ratio, "real c ~85k under prompt_ratio=0.95 clears 80k floor");

        // 3. Irreducible protected tail floor accounts for unstripped DeepSeek reasoning vs stripped non-DeepSeek.
        let mut with_tail_thought = read_heavy.clone();
        let mut big_tail = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
        big_tail.reasoning_content = Some("r".repeat(120_000));
        with_tail_thought.push(big_tail);
        with_tail_thought.push(ChatMessage::tool("call_1", "ok"));
        let mut ds_ep = ep.clone();
        ds_ep.model = "deepseek-ai/DeepSeek-V4.1-Flash".into();
        let mut tc_non_ds = TurnCompaction::default();
        let _ = tc_non_ds.plan(&ep, &settings, 380_000, 500, 1.0, None, false, false, &with_tail_thought, est);
        let mut tc_ds = TurnCompaction::default();
        let _ = tc_ds.plan(&ds_ep, &settings, 380_000, 500, 1.0, None, false, false, &with_tail_thought, est);
        assert!(tc_ds.last_rebuilt >= 30_000, "DeepSeek irreducible tail floor must include unstripped reasoning: {}", tc_ds.last_rebuilt);
        assert!(tc_non_ds.last_rebuilt < 20_000, "non-DeepSeek strips dead tail reasoning: {}", tc_non_ds.last_rebuilt);

        // 4. Pre-long_above tier lookahead fires before 272k without edit or rent, respects MAX_TIER_RESETS & max_resets=0.
        let tiered = Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) };
        let mut tier_ep = ep.clone();
        tier_ep.context_tokens = 400_000;
        tier_ep.prices = Some(tiered);
        let mut near_tier = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..134 {
            near_tier.push(msg("user", 4_000));
            near_tier.push(msg("assistant", 4_000));
        }
        let mut tc_tier = TurnCompaction::default();
        let disabled = crate::config::Settings { compaction_max_resets: Some(0), ..settings.clone() };
        let (_, _, off) = tc_tier.plan(&tier_ep, &disabled, 380_000, 500, 1.0, None, false, false, &near_tier, est);
        assert!(!off, "compaction_max_resets=0 disables tier lookahead");
        for expected in 1..=MAX_TIER_RESETS {
            let (_, _, due) = tc_tier.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier, est);
            assert!(due && tc_tier.tier_cut_pending, "tier lookahead cut #{expected} must trigger before 272k");
            tc_tier.on_cut(false, true);
            assert_eq!((tc_tier.tier_resets, tc_tier.priced_resets), (expected, 0));
            let (_, _, immediate) = tc_tier.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier, est);
            assert!(!immediate, "cooldown > 6 blocks immediate repeat tier cut");
            for _ in 0..2 {
                tc_tier.on_response(&tier_ep, &mock_resp(usage(20_000, 20), &ro_call), false);
                tc_tier.end_round(true, false);
            }
        }
        let (_, _, capped) = tc_tier.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier, est);
        assert!(!capped, "tier lookahead must stop after MAX_TIER_RESETS={MAX_TIER_RESETS}");

        // 5. Tier lookahead does not fire when irreducible post-cut size (q + a) cannot drop below tier.
        let mut huge_pinned = vec![ChatMessage::system("s".repeat(1_120_000)), ChatMessage::user("task")];
        for _ in 0..20 {
            huge_pinned.push(msg("user", 4_000));
            huge_pinned.push(msg("assistant", 4_000));
        }
        let mut tc_pinned = TurnCompaction::default();
        let (_, _, pinned_due) = tc_pinned.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, false, false, &huge_pinned, est);
        assert!(!pinned_due, "tier lookahead must not fire when post-cut size stays >= tier (q={})", tc_pinned.last_rebuilt);
    }

    #[test]
    fn turn_compaction_defers_rent_during_failure_rounds_and_defaults_to_three_resets() {
        use crate::providers::Prices;
        let prices = Prices { input: 0.05, cached_input: 0.03, output: 0.0, cache_write: Some(0.05), long_above: None, long_multiplier: None };
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        ep.prices = Some(prices);
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64, out: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: out, output_tokens: out, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"test"}"#.into() }, extra_content: None }];
        let mut mid = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..44 {
            mid.push(msg("user", 4_000));
            mid.push(msg("assistant", 4_000));
        }
        let mut big = mid.clone();
        for _ in 0..40 {
            big.push(msg("user", 4_000));
            big.push(msg("assistant", 4_000));
        }

        // Default max priced resets is 3 at ~88k.
        assert_eq!(DEFAULT_MAX_PRICED_RESETS, 3);
        let mut tc = TurnCompaction { has_edit: true, rent: 50_000.0, ..Default::default() };
        for expected in 1..=3 {
            let (_, _, cliff) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
            assert!(cliff, "default cap allows priced reset #{expected}");
            tc.on_cut(false, true);
            tc.cooldown = 0;
            tc.rent = 50_000.0;
        }
        let (_, _, fourth) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(!fourth, "default cap stops after 3 priced resets below 160k");

        // Failing rounds 1 and 2 defer rent_due below 2 * CLIFF_MIN_TOKENS (160k), while >= 160k still allows it.
        let mut guard_tc = TurnCompaction { has_edit: true, rent: 50_000.0, ..Default::default() };
        for fail_round in 1..=2 {
            guard_tc.on_response(&ep, &mock_resp(usage(88_000, 50), &ro_call), true);
            guard_tc.note_executed("bash", &serde_json::json!({"command": "test"}), false);
            guard_tc.end_round(false, false);
            assert_eq!(guard_tc.consec_fail_rounds, fail_round);
            let (_, _, deferred) = guard_tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
            assert!(!deferred, "failing round #{fail_round} defers rent_due at ~88k");
            let (_, _, large_ok) = guard_tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est);
            assert!(large_ok, "context >= 160k still allows rent_due during failing round #{fail_round}");
        }

        // Third consecutive failing round unlocks rent_due to recover stuck turns.
        guard_tc.on_response(&ep, &mock_resp(usage(88_000, 50), &ro_call), true);
        guard_tc.note_executed("bash", &serde_json::json!({"command": "test"}), false);
        guard_tc.end_round(false, false);
        assert_eq!(guard_tc.consec_fail_rounds, 3);
        let (_, _, stuck_ok) = guard_tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(stuck_ok, "3 consecutive failing rounds unlock rent_due");

        // A clean round resets consec_fail_rounds to 0 and unlocks rent_due.
        let mut clean_tc = TurnCompaction { has_edit: true, rent: 50_000.0, ..Default::default() };
        clean_tc.on_response(&ep, &mock_resp(usage(88_000, 50), &ro_call), true);
        clean_tc.note_executed("bash", &serde_json::json!({"command": "test"}), false);
        clean_tc.end_round(false, false);
        let (_, _, deferred) = clean_tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(!deferred);
        clean_tc.on_response(&ep, &mock_resp(usage(88_000, 50), &ro_call), true);
        clean_tc.note_executed("bash", &serde_json::json!({"command": "test"}), true);
        clean_tc.end_round(false, false);
        assert_eq!(clean_tc.consec_fail_rounds, 0);
        let (_, _, resumed) = clean_tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(resumed, "clean round resets failure guard and allows rent_due");

        // Pre-long_above tier lookahead stays unblocked during failing rounds.
        let mut tier_ep = ep.clone();
        tier_ep.context_tokens = 400_000;
        tier_ep.prices = Some(Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) });
        let mut near_tier = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..134 {
            near_tier.push(msg("user", 4_000));
            near_tier.push(msg("assistant", 4_000));
        }
        let mut tier_tc = TurnCompaction { consec_fail_rounds: 1, ..Default::default() };
        let (_, _, tier_due) = tier_tc.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier, est);
        assert!(tier_due && tier_tc.tier_cut_pending, "tier lookahead is never blocked by failing rounds");
    }

    #[tokio::test]
    async fn non_cliff_compaction_strips_dead_tail_reasoning_except_on_deepseek() {
        let build = || {
            let mut messages = session(20, 2_000);
            let mut tail = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
            tail.tool_calls.as_mut().unwrap()[0].id = "t1".into();
            tail.reasoning_content = Some("r".repeat(24_000));
            messages.push(tail);
            messages.push(ChatMessage::tool("t1", "ok\n"));
            messages
        };
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = build();
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let ctx = CompactionCtx { cliff: false, ..fixture.ctx() };
        let mut spend = RequestSpend::new(Some(0));
        assert!(compact_messages(&ctx, &mut messages, 10_000, 10_000, 0, false, &mut spend).await.unwrap() > 0);
        let kept_tail = messages.iter().rev().find(|m| m.role == "assistant").unwrap();
        assert!(kept_tail.reasoning_content.is_none(), "non-cliff cut must strip dead tail reasoning on non-DeepSeek");

        let mut ds = Fixture::new("http://127.0.0.1:9");
        ds.client = ChatClient::new("http://127.0.0.1:9".into(), None, "deepseek-ai/DeepSeek-V4.1-Flash".into(), None, 512);
        let mut ds_msgs = build();
        assert!(sessions::save_messages(&ds.core, &ds.id, &ds_msgs, &mut 0, true));
        let ds_ctx = CompactionCtx { cliff: false, ..ds.ctx() };
        let mut ds_spend = RequestSpend::new(Some(0));
        assert!(compact_messages(&ds_ctx, &mut ds_msgs, 10_000, 10_000, 0, false, &mut ds_spend).await.unwrap() > 0);
        let ds_tail = ds_msgs.iter().rev().find(|m| m.role == "assistant").unwrap();
        assert!(ds_tail.reasoning_content.is_some(), "DeepSeek must preserve tail reasoning on non-cliff cuts");
    }

    #[test]
    fn turn_compaction_rapid_refill_breaker_and_emergency_safety_ceiling() {
        use crate::providers::Prices;
        let prices = Prices { input: 0.05, cached_input: 0.03, output: 0.0, cache_write: Some(0.05), long_above: None, long_multiplier: None };
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        ep.prices = Some(prices);
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: 20, output_tokens: 20, ..Default::default() });
        let call = vec![ToolCall { id: "c1".into(), kind: "function".into(), function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"true"}"#.into() }, extra_content: None }];
        let mut mid = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..44 {
            mid.push(msg("user", 4_000));
            mid.push(msg("assistant", 4_000));
        }
        let mut big = mid.clone();
        for _ in 0..40 {
            big.push(msg("user", 4_000));
            big.push(msg("assistant", 4_000));
        }

        // Two consecutive rapid refills (pt >= 80k within 3 rounds of a cut) open the breaker.
        let mut tc = TurnCompaction { has_edit: true, ..Default::default() };
        tc.on_cut(false, true);
        assert_eq!(tc.priced_resets, 1);
        tc.on_response(&ep, &mock_resp(usage(82_000), &call), true);
        tc.on_response(&ep, &mock_resp(usage(84_000), &call), true);
        assert_eq!(tc.rapid_refills, 1, "at most one rapid-refill strike per cut");
        tc.cooldown = 0;
        tc.rent = 50_000.0;
        let (_, _, cut2) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(cut2, "single rapid refill keeps breaker closed");
        tc.on_cut(false, true);
        tc.on_response(&ep, &mock_resp(usage(82_000), &call), true);
        assert_eq!(tc.rapid_refills, 2);
        tc.cooldown = 0;
        tc.rent = 50_000.0;
        let (_, _, blocked) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est);
        assert!(!blocked, "rapid-refill breaker blocks rent_due even above 160k");

        // Pre-long_above tier lookahead stays active even while the rapid-refill breaker is open.
        let mut tier_ep = ep.clone();
        tier_ep.context_tokens = 400_000;
        tier_ep.prices = Some(Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) });
        let mut near_tier = vec![ChatMessage::system("rules"), ChatMessage::user("task")];
        for _ in 0..134 {
            near_tier.push(msg("user", 4_000));
            near_tier.push(msg("assistant", 4_000));
        }
        let (_, _, tier_ok) = tc.plan(&tier_ep, &settings, 380_000, 500, 1.0, None, true, false, &near_tier, est);
        assert!(tier_ok && tc.tier_cut_pending, "tier lookahead is never blocked by rapid-refill breaker");
        tc.tier_cut_pending = false;

        // Staying below CLIFF_MIN_TOKENS at since_cut >= 4 after an edit resets rapid_refills and closes the breaker.
        tc.note_executed("edit_file", &serde_json::json!({"path": "a.rs"}), true);
        for _ in 0..4 {
            tc.end_round(true, false);
        }
        tc.on_response(&ep, &mock_resp(usage(30_000), &call), true);
        assert_eq!(tc.rapid_refills, 0, "stable low context after edit closes rapid-refill breaker");
        tc.cooldown = 0;
        tc.rent = 50_000.0;
        let (_, _, cut3) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est);
        assert!(cut3, "breaker closed allows cut #3");
        tc.on_cut(false, true);
        assert_eq!(tc.priced_resets, DEFAULT_MAX_PRICED_RESETS);

        // Zero-edit amnesia refills taking 7-11 rounds still trip rapid_refills and open the breaker.
        let mut amnesia = TurnCompaction { has_edit: true, ..Default::default() };
        amnesia.on_cut(false, true);
        for _ in 0..8 {
            amnesia.end_round(true, false);
        }
        amnesia.on_response(&ep, &mock_resp(usage(84_000), &call), true);
        assert_eq!(amnesia.rapid_refills, 1, "8-round zero-edit refill counts as amnesia strike #1");
        amnesia.on_cut(false, true);
        for _ in 0..10 {
            amnesia.end_round(true, false);
        }
        amnesia.on_response(&ep, &mock_resp(usage(84_000), &call), true);
        assert_eq!(amnesia.rapid_refills, 2, "10-round zero-edit refill opens rapid_refills breaker");
        amnesia.cooldown = 0;
        amnesia.rent = 50_000.0;
        assert!(!amnesia.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est).2, "amnesia breaker blocks cut #3");

        // Emergency safety ceiling past DEFAULT_MAX_PRICED_RESETS (3):
        // blocked below 160k, allowed for resets 4..=6 at >= 160k (respecting cooldown & breaker), capped at max_resets + 3.
        tc.cooldown = 0;
        tc.rent = 50_000.0;
        assert!(!tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est).2, "below 160k stays blocked past 3 resets");
        tc.cooldown = 1;
        assert!(!tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est).2, "emergency ceiling respects cooldown");
        tc.cooldown = 0;
        for expected in (DEFAULT_MAX_PRICED_RESETS + 1)..=(DEFAULT_MAX_PRICED_RESETS + 3) {
            assert!(tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est).2, "emergency reset #{expected} fires at >= 160k");
            tc.on_cut(false, true);
            assert_eq!(tc.priced_resets, expected);
            tc.cooldown = 0;
            tc.rent = 50_000.0;
        }
        assert!(!tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est).2, "hard safety ceiling stops at max_resets + 3");
        let off = crate::config::Settings { compaction_max_resets: Some(0), ..settings.clone() };
        assert!(!tc.plan(&ep, &off, 380_000, 500, 1.0, None, true, false, &big, est).2, "max_resets=0 disables emergency ceiling too");

        // Explicit positive compaction_max_resets stays a hard cap even at >= 160k.
        let cap_one = crate::config::Settings { compaction_max_resets: Some(1), ..settings.clone() };
        let mut capped = TurnCompaction { has_edit: true, rent: 50_000.0, ..Default::default() };
        assert!(capped.plan(&ep, &cap_one, 380_000, 500, 1.0, None, true, false, &big, est).2, "explicit cap=1 allows first reset");
        capped.on_cut(false, true);
        capped.cooldown = 0;
        capped.rent = 50_000.0;
        assert!(!capped.plan(&ep, &cap_one, 380_000, 500, 1.0, None, true, false, &big, est).2, "explicit cap=1 never triggers emergency relief past 1");
    }

    #[test]
    fn shell_inspect_and_non_failfast_classifiers() {
        let is_shallow_inspect_cmd = |c| is_inspect_cmd(c, false);
        let is_source_inspect_cmd = |c| is_inspect_cmd(c, true);
        for shallow in [
            "ls -la",
            "stat src/main.rs && wc -l src/main.rs",
            "cat a.txt | head -n 20 | tail -n 5",
            "pwd && echo done && printf 'ok\\n'",
            "git status && git diff --stat && git log -n 3",
            "find src -name '*.rs'",
        ] {
            assert!(is_shallow_inspect_cmd(shallow), "expected shallow: {shallow}");
        }
        for not_shallow in [
            "cargo test",
            "true",
            "ls -la && pytest",
            "echo hi > out.txt",
            "cat <<EOF > a.txt\nhi\nEOF",
            "echo $(cargo test)",
            "echo `uname`",
            "git status && git commit -m x",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} +",
            "printf '%100s' '' | tr ' ' x",
        ] {
            assert!(!is_shallow_inspect_cmd(not_shallow), "expected non-shallow: {not_shallow}");
        }
        for risky in [
            "diff a.txt b.txt; echo ok",
            "cmp a.bin b.bin; printf 'done\\n'",
            "grep -q needle haystack; echo matched",
            "grep -rq needle src/; printf done",
            "cd /repo; diff a b; echo ok",
            "diff a b && echo same; echo end",
            "diff a b; printf 'use || exit on failure\\n'",
            "echo 'set -o errexit'; diff a b; echo ok",
            "diff a b || echo 'exit 1'; echo 'héllo'",
        ] {
            assert!(is_non_failfast_check(risky), "expected non-failfast: {risky}");
        }
        assert!(is_source_inspect_cmd("rg AssertionError tests/ && cat src/lib.rs"));
        assert!(is_source_inspect_cmd("sed -n '1,20p' src/lib.rs | head -n 5"));
        assert!(!is_source_inspect_cmd("python3 debug.py"));
        for safe in [
            "diff a.txt b.txt && echo ok",
            "set -e; diff a.txt b.txt; echo ok",
            "set -euo pipefail; cmp a b; echo ok",
            "set -o errexit; diff a b; echo ok",
            "diff a b || exit 1; echo ok",
            "diff a b || return 1; echo ok",
            "cd /repo; diff a b && echo ok",
            "echo 'diff a b; echo ok'",
            "grep -rn needle src/; echo ok",
            "ls -la; echo done",
        ] {
            assert!(!is_non_failfast_check(safe), "expected safe: {safe}");
        }
    }

    #[test]
    fn cut_time_elision_replaces_superseded_tail_outputs_and_preserves_images_and_short_results() {
        let call = |id: &str, name: &str, args: &str| {
            ChatMessage::assistant(
                None,
                Some(vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: ToolCallFunction { name: name.into(), arguments: args.into() },
                    extra_content: None,
                }]),
            )
        };
        let big = "line content\n".repeat(40);
        let short = "1 short\n";
        let mut img_tool = ChatMessage::tool("img1", big.clone());
        img_tool.images = Some(vec![crate::types::Image { mime: "image/png".into(), data: "AAAA".into(), width: 1, height: 1 }]);

        let mut tail = vec![
            call("r1", "read_file", r#"{"path":"src/a.rs"}"#),
            ChatMessage::tool("r1", big.clone()),
            call("r_short", "read_file", r#"{"path":"src/a.rs","offset":1,"limit":5}"#),
            ChatMessage::tool("r_short", short),
            call("img1", "read_file", r#"{"path":"src/a.rs"}"#),
            img_tool,
            call("b1", "read_file", r#"{"path":"./b.rs","offset":1,"limit":50}"#),
            ChatMessage::tool("b1", big.clone()),
            call("b2", "read_file", r#"{"path":"b.rs","offset":51,"limit":50}"#),
            ChatMessage::tool("b2", big.clone()),
            call("b3", "read_file", r#"{"path":"b.rs","offset":1,"limit":50}"#),
            ChatMessage::tool("b3", big.clone()),
            call("ld1", "list_dir", r#"{"path":"src"}"#),
            ChatMessage::tool("ld1", big.clone()),
            call("ld2", "list_dir", r#"{"path":"./src/"}"#),
            ChatMessage::tool("ld2", big.clone()),
            call("g1", "grep", r#"{"pattern":"foo","path":"src/a.rs"}"#),
            ChatMessage::tool("g1", big.clone()),
            call("c1", "read_file", r#"{"path":"c.rs"}"#),
            ChatMessage::tool("c1", big.clone()),
            call("ce", "edit_file", r#"{"path":"c.rs","edits":[]}"#),
            ChatMessage::tool("ce", "old_string not found"),
            call("ae", "edit_file", r#"{"path":"./src/a.rs","edits":[]}"#),
            ChatMessage::tool("ae", "edited src/a.rs (+2 −1)"),
        ];
        elide_superseded_tail_outputs(&mut tail);
        let content_of = |id: &str| {
            tail.iter()
                .find(|m| m.tool_call_id.as_deref() == Some(id))
                .and_then(|m| m.content.as_deref())
                .unwrap()
        };
        assert_eq!(content_of("r1"), "[superseded in kept tail by later read/edit of src/a.rs]");
        assert_eq!(content_of("r_short"), short, "short outputs <= 256 bytes stay untouched");
        assert_eq!(content_of("img1"), big.as_str(), "image tool results stay untouched");
        assert_eq!(content_of("b1"), "[superseded in kept tail by later read/edit of ./b.rs]");
        assert_eq!(content_of("b2"), big.as_str(), "different read slice stays untouched");
        assert_eq!(content_of("b3"), big.as_str(), "latest read slice stays untouched");
        assert_eq!(content_of("ld1"), "[superseded in kept tail by later read/edit of src]");
        assert_eq!(content_of("ld2"), big.as_str(), "latest list_dir stays untouched");
        assert_eq!(content_of("g1"), "[superseded in kept tail by later read/edit of src/a.rs]");
        assert_eq!(content_of("c1"), big.as_str(), "failed edit must not supersede earlier read");

        let mut msgs = session(30, 2_000);
        msgs.push(call("tail_r1", "read_file", r#"{"path":"src/main.rs"}"#));
        msgs.push(ChatMessage::tool("tail_r1", big.clone()));
        msgs.push(call("tail_e1", "edit_file", r#"{"path":"src/main.rs","edits":[]}"#));
        msgs.push(ChatMessage::tool("tail_e1", "edited src/main.rs (+1 −1)"));
        let digest = enforce_budget(&mut msgs, 12_000, KEEP_RECENT_TOKENS, 0, 0, &ChatMessage::estimated_tokens).expect("cut");
        assert!(digest.message_count > 0);
        let elided = msgs.iter().find(|m| m.tool_call_id.as_deref() == Some("tail_r1")).and_then(|m| m.content.as_deref());
        assert_eq!(elided, Some("[superseded in kept tail by later read/edit of src/main.rs]"));
    }

    #[test]
    fn tail_elision_preserves_cached_reads_distinct_greps_and_header_skips_failed_edits() {
        let call = |id: &str, name: &str, args: &str| {
            let mut m = assistant_with_tools(name, args);
            m.tool_calls.as_mut().unwrap()[0].id = id.into();
            m
        };
        let big = format!("1 {}\n", "z".repeat(320));
        let cached = "[unchanged: src/cached.rs (lines 1-50) is already in context above; edit directly or pass a different offset/limit]";

        let mut tail = vec![
            // Cached [unchanged: ...] follow-up must NOT erase the earlier full read_file result.
            call("cr1", "read_file", r#"{"path":"src/cached.rs"}"#),
            ChatMessage::tool("cr1", big.clone()),
            call("cr2", "read_file", r#"{"path":"src/cached.rs"}"#),
            ChatMessage::tool("cr2", cached),
            // A real newer full read_file still supersedes an earlier one even when followed by [unchanged:].
            call("mr1", "read_file", r#"{"path":"src/multi.rs"}"#),
            ChatMessage::tool("mr1", big.clone()),
            call("mr2", "read_file", r#"{"path":"src/multi.rs"}"#),
            ChatMessage::tool("mr2", big.clone()),
            call("mr3", "read_file", r#"{"path":"src/multi.rs"}"#),
            ChatMessage::tool("mr3", cached),
            // Distinct grep options (files_only / context) must NOT supersede each other.
            call("gf1", "grep", r#"{"pattern":"needle","path":"src","context":2}"#),
            ChatMessage::tool("gf1", big.clone()),
            call("gf2", "grep", r#"{"pattern":"needle","path":"src","files_only":true}"#),
            ChatMessage::tool("gf2", big.clone()),
            call("gc1", "grep", r#"{"pattern":"needle","path":"src","context":0}"#),
            ChatMessage::tool("gc1", big.clone()),
            // Identical grep options DO supersede the earlier identical call.
            call("gs1", "grep", r#"{"pattern":"same","path":"src","context":1}"#),
            ChatMessage::tool("gs1", big.clone()),
            call("gs2", "grep", r#"{"pattern":"same","path":"src","context":1}"#),
            ChatMessage::tool("gs2", big.clone()),
        ];
        elide_superseded_tail_outputs(&mut tail);
        let content_of = |id: &str| {
            tail.iter()
                .find(|m| m.tool_call_id.as_deref() == Some(id))
                .and_then(|m| m.content.as_deref())
                .unwrap()
        };
        assert_eq!(content_of("cr1"), big.as_str(), "cached read placeholder must not erase earlier file contents");
        assert_eq!(content_of("cr2"), cached);
        assert_eq!(content_of("mr1"), "[superseded in kept tail by later read/edit of src/multi.rs]");
        assert_eq!(content_of("mr2"), big.as_str(), "latest full read survives trailing cached placeholder");
        assert_eq!(content_of("gf1"), big.as_str(), "files_only=true or context=0 must not elide context=2 grep");
        assert_eq!(content_of("gf2"), big.as_str(), "context=0 must not elide files_only=true grep");
        assert_eq!(content_of("gc1"), big.as_str());
        assert_eq!(content_of("gs1"), "[superseded in kept tail by later read/edit of src]");
        assert_eq!(content_of("gs2"), big.as_str());

        // Failed or unrun edits must NOT appear in build_cliff_header's Modified files list.
        let dropped = vec![
            call("e_miss", "edit_file", r#"{"path":"src/untouched.rs","edits":[]}"#),
            ChatMessage::tool("e_miss", "old_string not found in src/untouched.rs"),
            call("e_multi", "edit_file", r#"{"path":"src/overlap.rs","edits":[]}"#),
            ChatMessage::tool("e_multi", "edit 2 of 2: old_string matches 3 times; nothing was written"),
            call("e_unrun", "write_file", r#"{"path":"src/skipped.rs","content":"x"}"#),
            ChatMessage::tool("e_unrun", "Not run: earlier edit failed"),
            call("e_nores", "edit_file", r#"{"path":"src/orphan.rs","edits":[]}"#),
            call("e_ok", "edit_file", r#"{"path":"src/changed.rs","edits":[]}"#),
            ChatMessage::tool("e_ok", "edited src/changed.rs (+1 −1)"),
            call("w_ok", "write_file", r#"{"path":"src/new.rs","content":"fn f() {}"}"#),
            ChatMessage::tool("w_ok", "wrote src/new.rs (+1 −0)"),
        ];
        let hdr = build_cliff_header(&dropped, 1_000);
        assert_eq!(hdr, "Modified files: src/changed.rs, src/new.rs", "{hdr}");
        let skel = build_cliff_skeleton(&dropped, 4_000);
        assert!(skel.starts_with("Modified files: src/changed.rs, src/new.rs\n"), "{skel}");
    }

    #[test]
    fn archive_pointer_and_notes_ask_preserve_exact_facts_and_recall() {
        let digest = CompactionDigest { message_count: 4, ..Default::default() };
        let formatted = digest.format(Some("Done."), Some("sessions/s.archive.jsonl"));
        assert!(formatted.contains("openmax --recall"), "{formatted}");
        assert!(!formatted.contains("grep or tail it"), "{formatted}");
        for kw in ["exact numbers", "memory addresses", "byte offsets", "coordinates", "formulas", "file/line anchors", "verification commands"] {
            assert!(NOTES_ASK.contains(kw), "NOTES_ASK missing {kw}: {NOTES_ASK}");
        }
        for kw in ["Modified files", "Key facts", "Checks", "Next action", "2,500 bytes", "Do not deliberate; output concise factual notes directly."] {
            assert!(CLIFF_NOTES_ASK.contains(kw), "CLIFF_NOTES_ASK missing {kw}: {CLIFF_NOTES_ASK}");
        }
        assert_eq!(CLIFF_REREAD_PRIOR, 0.40);
        assert_eq!(CLIFF_SUMMARY_MAX_TOKENS_LOW, 1_500);
        assert_eq!(CLIFF_SUMMARY_MAX_TOKENS, 4_096);
    }

    #[test]
    fn low_effort_notes_downgrades_only_effort_updates_routes_without_prefix_change() {
        use crate::config::ReasoningEffort::{High, Low};
        use crate::providers::WireApi;
        for (wire, model, expect_downgrade) in [
            (WireApi::Responses, "gpt-6.1-sol", true),
            (WireApi::Anthropic, "claude-opus-5-5", true),
            (WireApi::Responses, "gpt-5.6", false),
            (WireApi::Anthropic, "claude-sonnet-4-5", false),
            (WireApi::ChatCompletions, "gpt-6.1-sol", false),
        ] {
            let mut ep = crate::providers::resolve(
                &crate::config::Settings { base_url: "https://api.example/v1".into(), model: model.into(), context_tokens: Some(128_000), reasoning_effort: Some(High), ..Default::default() },
                Path::new("/nonexistent"),
            ).unwrap();
            ep.wire_api = wire;
            let client = ChatClient::from_endpoint(&ep);
            let sent = vec![
                ChatMessage::system("rules"),
                ChatMessage { effort: Some(client.effort_stamp()), ..ChatMessage::user("task 1") },
                ChatMessage::assistant(Some("working".into()), None),
            ];
            let res = client.low_effort_notes(&sent);
            assert_eq!(res.is_some(), expect_downgrade, "{wire:?} {model}");
            if let Some((low, msgs)) = res {
                assert_eq!(low.reasoning_effort, Some(Low));
                let orig_plan = client.effort_plan(&sent);
                let low_plan = low.effort_plan(&msgs);
                assert_eq!(low_plan.0, orig_plan.0, "top-level effort stays identical for prefix cache");
                assert_eq!(low_plan.1, vec![(sent.len(), Low)], "only trailing ask switches to Low");
            }
        }
    }

    #[tokio::test]
    async fn hybrid_cliff_compaction_pairs_working_set_header_with_cached_prefix_llm_notes() {
        use crate::config::ReasoningEffort::High;
        use crate::providers::WireApi;
        // 1. Chat Completions route (DeepSeek/GLM): sends CLIFF_NOTES_ASK with max_tokens=4096
        //    and pairs build_cliff_header (Modified files + Working set) with LLM handoff notes.
        let (chat_url, chat_reqs) = crate::client::tests::spawn_recording_once(
            reply("Key facts: magic=0xdeadbeef. Next action: run pytest.", false),
        );
        let mut chat_fixture = Fixture::new(&chat_url);
        chat_fixture.client = ChatClient::new(chat_url.clone(), None, "glm-5.3-flash".into(), None, 4_096);
        let mut msgs = session(30, 2_000);
        let mut edit = assistant_with_tools("edit_file", r#"{"path":"src/main.rs"}"#);
        edit.tool_calls.as_mut().unwrap()[0].id = "e1".into();
        msgs.insert(4, edit.clone());
        msgs.insert(5, ChatMessage::tool("e1", "edited src/main.rs (+1 −1)"));
        let mut dis = assistant_with_tools("bash", r#"{"command":"objdump -d app > /tmp/dis.txt"}"#);
        dis.tool_calls.as_mut().unwrap()[0].id = "d1".into();
        msgs.insert(6, dis);
        msgs.insert(7, ChatMessage::tool("d1", "(no output)"));
        assert!(sessions::save_messages(&chat_fixture.core, &chat_fixture.id, &msgs, &mut 0, true));
        let ctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..chat_fixture.ctx() };
        let mut spend = RequestSpend::new(None);
        let dropped = compact_messages(&ctx, &mut msgs, 10_000, 100_000, 0, false, &mut spend).await.unwrap();
        assert!(dropped > 0);
        let req = chat_reqs.recv().unwrap();
        let sent_body: Value = serde_json::from_str(req.split_once("\r\n\r\n").map_or(req.as_str(), |(_, b)| b)).unwrap();
        assert_eq!(sent_body["max_tokens"], CLIFF_SUMMARY_MAX_TOKENS);
        assert!(sent_body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().contains("2,500 bytes"));
        let note = msgs[pinned_head(&msgs)].content.clone().unwrap();
        assert!(note.contains("Modified files: src/main.rs"), "{note}");
        assert!(note.contains("Working set: scratch=[/tmp/dis.txt]."), "{note}");
        assert_eq!(note.matches("Working set:").count(), 1, "no duplicate Working set: {note}");
        assert!(note.contains("magic=0xdeadbeef"), "LLM handoff notes preserved: {note}");

        // 2. EFFORT_UPDATES route (Responses gpt-6-luna at High effort): downgrades trailing ask to Low
        //    with max_output_tokens=1500 while keeping top-level reasoning effort High (100% cache hit).
        let resp_body = format!(
            "event: response.completed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Key facts: offset=0x401080. Next action: verify."}]}],
                    "usage": {"input_tokens": 200, "output_tokens": 40}
                }
            })
        );
        let resp_sse = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        let (resp_url, resp_reqs) = crate::client::tests::spawn_recording_once(resp_sse);
        let mut resp_fixture = Fixture::new(&resp_url);
        let mut ep = crate::providers::resolve(
            &crate::config::Settings { base_url: resp_url.clone(), model: "gpt-6-luna".into(), context_tokens: Some(400_000), reasoning_effort: Some(High), ..Default::default() },
            Path::new("/nonexistent"),
        ).unwrap();
        ep.wire_api = WireApi::Responses;
        resp_fixture.client = ChatClient::from_endpoint(&ep);
        let mut rmsgs = session(30, 2_000);
        rmsgs[1].effort = Some(resp_fixture.client.effort_stamp());
        rmsgs.insert(4, edit);
        rmsgs.insert(5, ChatMessage::tool("e1", "edited src/main.rs (+1 −1)"));
        assert!(sessions::save_messages(&resp_fixture.core, &resp_fixture.id, &rmsgs, &mut 0, true));
        let rctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..resp_fixture.ctx() };
        let mut rspend = RequestSpend::new(None);
        let rdropped = compact_messages(&rctx, &mut rmsgs, 10_000, 100_000, 0, false, &mut rspend).await.unwrap();
        assert!(rdropped > 0);
        let rreq = resp_reqs.recv().unwrap();
        let rbody: Value = serde_json::from_str(rreq.split_once("\r\n\r\n").map_or(rreq.as_str(), |(_, b)| b)).unwrap();
        assert_eq!(rbody["max_output_tokens"], CLIFF_SUMMARY_MAX_TOKENS_LOW);
        assert_eq!(rbody["reasoning"]["effort"], "high", "top-level effort stays High for cache hit");
        assert!(rbody["input"].as_array().unwrap().iter().any(|item| item["type"] == "configuration_update" && item["reasoning"]["effort"] == "low"));
        let rnote = rmsgs[pinned_head(&rmsgs)].content.clone().unwrap();
        assert!(rnote.contains("Modified files: src/main.rs") && rnote.contains("offset=0x401080"), "{rnote}");

        // 3. Chat Completions already running at None/Minimal/Low effort caps cliff summary at CLIFF_SUMMARY_MAX_TOKENS_LOW (1,500).
        for effort in [
            crate::config::ReasoningEffort::None,
            crate::config::ReasoningEffort::Minimal,
            crate::config::ReasoningEffort::Low,
        ] {
            let (low_url, low_reqs) = crate::client::tests::spawn_recording_once(
                reply("Key facts: low-effort summary.", false),
            );
            let mut low_fixture = Fixture::new(&low_url);
            low_fixture.client = ChatClient::new(low_url.clone(), None, "glm-5.3-flash".into(), None, 4_096);
            low_fixture.client.reasoning_effort = Some(effort);
            let mut lmsgs = session(30, 2_000);
            assert!(sessions::save_messages(&low_fixture.core, &low_fixture.id, &lmsgs, &mut 0, true));
            let lctx = CompactionCtx { keep: CLIFF_KEEP_TOKENS, cliff: true, ..low_fixture.ctx() };
            let mut lspend = RequestSpend::new(None);
            let ldropped = compact_messages(&lctx, &mut lmsgs, 10_000, 100_000, 0, false, &mut lspend).await.unwrap();
            assert!(ldropped > 0, "{effort:?}");
            let lreq = low_reqs.recv().unwrap();
            let lbody: Value = serde_json::from_str(lreq.split_once("\r\n\r\n").map_or(lreq.as_str(), |(_, b)| b)).unwrap();
            assert_eq!(lbody["max_tokens"], CLIFF_SUMMARY_MAX_TOKENS_LOW, "{effort:?}");
        }
    }

    #[test]
    fn working_set_manifest_long_sleep_inspect_target_and_end_of_task_deferral() {
        assert_eq!(IMAGE_BYTES, 16 << 20, "default IMAGE_BYTES is 16 MiB for KV-cache safety");
        let bash = |id: &str, cmd: &str, out: &str| {
            let mut c = assistant_with_tools("bash", &serde_json::json!({"command": cmd}).to_string());
            c.tool_calls.as_mut().unwrap()[0].id = id.into();
            [c, ChatMessage::tool(id, out)]
        };
        let mut msgs = Vec::new();
        msgs.extend(bash("s1", "objdump -d app > /tmp/dis.txt && echo ok > /dev/null && echo bad > /tmp/../nope", "(no output)"));
        msgs.extend(bash("s2", "python3 run.py | tee /tmp/out.log", "Error: exit code 1\n[stderr]\nValueError: bad param"));
        msgs.extend(bash("s3", "cat > $TMPDIR/probe.py <<'EOF'\nprint(1)\nEOF", "(no output)"));
        msgs.extend(bash("s4", "cargo test --test a", "Error: exit code 101\n[stderr]\nFAILED test_one"));
        msgs.extend(bash("s5", "cargo test --test b", "Error: exit code 101\n[stderr]\nFAILED test_two"));
        msgs.extend(bash("s6", "pytest -q tests/smoke.py", "5 passed in 0.2s"));
        msgs.extend(bash("s7", "ls -la && rg foo src/", "src/lib.rs"));

        let mut digest = CompactionDigest::default();
        for m in &msgs {
            digest.record_message(m);
        }
        let formatted = digest.format(None, None);
        assert!(formatted.contains("Working set: "), "{formatted}");
        assert!(formatted.contains("scratch=[/tmp/dis.txt, /tmp/out.log, $TMPDIR/probe.py]"), "{formatted}");
        assert!(!formatted.contains("/dev/null") && !formatted.contains("nope"), "{formatted}");
        assert!(formatted.contains("last_check=`pytest -q tests/smoke.py`"), "{formatted}");
        assert!(formatted.contains("FAILED test_one") && formatted.contains("FAILED test_two"), "{formatted}");
        assert!(!formatted.contains("ValueError: bad param"), "{formatted}");

        let skel = build_cliff_skeleton(&msgs, 4_000);
        assert!(skel.contains("Working set: scratch=[/tmp/dis.txt, /tmp/out.log, $TMPDIR/probe.py]"), "{skel}");
        assert_eq!(digest.format(Some(&skel), None).matches("Working set:").count(), 1);
        assert_eq!(digest.format(Some("Changed: a.rs."), None).matches("Working set:").count(), 1);

        // inspect_bash_target extracts file basename for inspect commands and skips non-inspect/writes.
        assert_eq!(inspect_bash_target("sed -n '10,40p' src/main.c").as_deref(), Some("main.c"));
        assert_eq!(inspect_bash_target("sed -n -e '10,40p' ./src/main.c").as_deref(), Some("main.c"));
        assert_eq!(inspect_bash_target("head -n 50 /tmp/dis.asm").as_deref(), Some("dis.asm"));
        assert_eq!(inspect_bash_target("tail -n +100 main.c | head -n 40").as_deref(), Some("main.c"));
        assert_eq!(inspect_bash_target("rg -n needle src/app.rs").as_deref(), Some("app.rs"));
        assert_eq!(inspect_bash_target("objdump -d --start-address=0x401000 ./bin/target | head -n 30").as_deref(), Some("target"));
        assert_eq!(inspect_bash_target("awk -v s=100 -F: 'NR>=s' /tmp/openmax-scratch/main.asm").as_deref(), Some("main.asm"));
        assert_eq!(inspect_bash_target("ls -la"), None);
        assert_eq!(inspect_bash_target("cargo test"), None);
        assert_eq!(inspect_bash_target("echo x > app.rs"), None);

        // Long sleep poll detector: flags foreground sleep >= 30s, ignores short/background/quoted/heredoc sleeps.
        for long_cmd in ["sleep 30", "sleep 60 && ps aux", "sleep 1m", "sleep 0.5h", "sleep 15 20", "while true; do sleep 30; ps; done", "if true; then sleep 45; fi"] {
            assert!(has_long_sleep_cmd(long_cmd), "expected long sleep: {long_cmd}");
        }
        for short_or_safe in ["sleep 1", "sleep 5 && echo ok", "sleep 29", "sleep 29.9", "sleep 60 &", "echo 'sleep 60'", "grep 'sleep 60' script.sh", "# sleep 60", "cat > /tmp/s.sh <<'EOF'\nsleep 60\nEOF"] {
            assert!(!has_long_sleep_cmd(short_or_safe), "unexpected long sleep: {short_or_safe}");
        }

        // End-of-task deferral skips rent_due right after passing test or git diff/status,
        // unlocks again on a new edit or failed test, and never blocks tier_due.
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64, out: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: out, output_tokens: out, ..Default::default() });
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "gpt-6-luna".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut easy_ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        easy_ep.prices = Some(Prices { input: 0.05, cached_input: 0.03, output: 0.0, cache_write: Some(0.05), long_above: None, long_multiplier: None });
        let call_of = |name: &str, args: &str| vec![ToolCall { id: "c1".into(), kind: "function".into(), function: ToolCallFunction { name: name.into(), arguments: args.into() }, extra_content: None }];
        let build_tx = |pairs: usize| {
            let mut m = vec![ChatMessage::system("s".repeat(12_000)), ChatMessage::user("task")];
            for _ in 0..pairs {
                m.push(msg("user", 4_000));
                m.push(msg("assistant", 4_000));
            }
            m
        };
        let mid = build_tx(44);
        let big = build_tx(84);
        let mut defer_tc = TurnCompaction { has_edit: true, rent: 50_000.0, ..Default::default() };
        for check_cmd in ["cargo test", "pytest -q", "git diff --stat", "git status"] {
            let args = serde_json::json!({"command": check_cmd});
            defer_tc.on_response(&easy_ep, &mock_resp(usage(88_000, 50), &call_of("bash", &args.to_string())), true);
            defer_tc.note_executed("bash", &args, true);
            defer_tc.end_round(false, false);
            assert!(defer_tc.last_round_clean_check);
            assert!(!defer_tc.plan(&easy_ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est).2, "deferred after `{check_cmd}`");
        }
        let fail_args = serde_json::json!({"command": "cargo test"});
        defer_tc.on_response(&easy_ep, &mock_resp(usage(168_000, 50), &call_of("bash", &fail_args.to_string())), true);
        defer_tc.note_executed("bash", &fail_args, false);
        defer_tc.end_round(false, false);
        assert!(!defer_tc.last_round_clean_check);
        assert!(defer_tc.plan(&easy_ep, &settings, 380_000, 500, 1.0, None, true, false, &big, est).2);
        let ok_args = serde_json::json!({"command": "pytest"});
        defer_tc.on_response(&easy_ep, &mock_resp(usage(88_000, 50), &call_of("bash", &ok_args.to_string())), true);
        defer_tc.note_executed("bash", &ok_args, true);
        defer_tc.end_round(false, false);
        assert!(!defer_tc.plan(&easy_ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est).2);
        let edit_args = serde_json::json!({"path": "a.rs"});
        defer_tc.on_response(&easy_ep, &mock_resp(usage(88_000, 50), &call_of("edit_file", &edit_args.to_string())), true);
        defer_tc.note_executed("edit_file", &edit_args, true);
        defer_tc.end_round(false, false);
        assert!(!defer_tc.last_round_clean_check);
        assert!(defer_tc.plan(&easy_ep, &settings, 380_000, 500, 1.0, None, true, false, &mid, est).2);
        let compound = serde_json::json!({"command": "sed -i 's/a/b/' a.py && pytest"});
        defer_tc.on_response(&easy_ep, &mock_resp(usage(88_000, 50), &call_of("bash", &compound.to_string())), true);
        defer_tc.note_executed("bash", &compound, true);
        defer_tc.end_round(false, false);
        assert!(!defer_tc.last_round_clean_check);
        // Pre-long_above tier_due is never blocked by end-of-task deferral.
        defer_tc.on_response(&easy_ep, &mock_resp(usage(88_000, 50), &call_of("bash", &ok_args.to_string())), true);
        defer_tc.note_executed("bash", &ok_args, true);
        defer_tc.end_round(false, false);
        let mut luna_ep = easy_ep.clone();
        luna_ep.context_tokens = 400_000;
        luna_ep.prices = Some(Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) });
        let near_tier = build_tx(134);
        assert!(defer_tc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, true, false, &near_tier, est).2 && defer_tc.tier_cut_pending);
    }

    #[test]
    fn obs_prune_kv_cache_payback_and_size_thresholds() {
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let call_pair = |id: &str, name: &str, body_bytes: usize, thought_bytes: usize| {
            let mut a = assistant_with_tools(name, r#"{"path":"src/mod.rs"}"#);
            a.tool_calls.as_mut().unwrap()[0].id = id.into();
            if thought_bytes > 0 {
                a.reasoning_content = Some("t".repeat(thought_bytes));
            }
            [a, ChatMessage::tool(id, "x".repeat(body_bytes))]
        };
        let build = |old_turns: usize, old_bytes: usize, tail_bytes: usize| {
            let mut msgs = vec![ChatMessage::system("Rules."), ChatMessage::user("Solve the bug.")];
            for i in 0..old_turns {
                msgs.extend(call_pair(&format!("old_{i}"), "read_file", old_bytes, 200));
            }
            for i in 0..OBS_PRUNE_PROTECTED_TURNS {
                msgs.extend(call_pair(&format!("tail_{i}"), "bash", tail_bytes, 200));
            }
            msgs
        };

        let glm = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        let ds_modal = Prices { input: 0.30, cached_input: 0.03, output: 1.20, cache_write: None, long_above: None, long_multiplier: None };
        let luna = Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) };
        let ds_board = Prices { input: 0.30, cached_input: 0.007, output: 1.20, cache_write: None, long_above: None, long_multiplier: None };

        // 1. Below 15k droppable tokens (~12k): never fires even on low r_cw (GLM = 5).
        let too_small = build(4, 12_000, 1_000);
        assert!(plan_obs_prune(&too_small, &glm, 1.0, est).is_none(), "droppable < 15k must not fire");

        // 2. ~30k droppable vs ~15k rewrite:
        //    - GLM (r_cw=5): 30k*12=360k > 5*15k=75k -> fires
        //    - DeepSeek Modal (r_cw=10): 30k*12=360k > 10*15k=150k -> fires
        //    - Luna (r_cw=12.5): 30k*12=360k > 12.5*15k=187.5k -> fires
        //    - DeepSeek Board (r_cw=42.86): 30k*12=360k < 42.86*15k=643k -> blocked!
        let medium = build(10, 12_000, 8_000);
        for (label, prices) in [("glm", glm), ("ds_modal", ds_modal), ("luna", luna)] {
            let plan = plan_obs_prune(&medium, &prices, 1.0, est).unwrap_or_else(|| panic!("{label} should fire"));
            let r_cw = prices.new_input() / prices.cached_input;
            assert!(plan.droppable_real >= OBS_PRUNE_MIN_DROPPABLE_TOKENS);
            assert!(plan.droppable_real as f64 * 12.0 > r_cw * plan.rewrite_real as f64);
            assert_eq!(plan.first_masked_idx, 3, "{label} starts at earliest old tool output");
            assert_eq!(plan.count, 10);
        }
        assert!(plan_obs_prune(&medium, &ds_board, 1.0, est).is_none(), "DeepSeek Board 42.9x r_cw must block non-profitable rewrite");

        // 3. Heavy recent tail (~60k) vs ~30k droppable: fails payback on Luna (12.5x) & DS Modal (10x), passes on GLM (5x).
        let heavy_tail = build(10, 12_000, 38_000);
        assert!(plan_obs_prune(&heavy_tail, &luna, 1.0, est).is_none(), "Luna payback fails when rewrite > droppable");
        assert!(plan_obs_prune(&heavy_tail, &ds_modal, 1.0, est).is_none(), "DS Modal payback fails on heavy tail");
        assert!(plan_obs_prune(&heavy_tail, &glm, 1.0, est).is_some(), "GLM 5x r_cw still pays back within 16 turns");

        // 3b. 16-turn breakeven window: ~30k droppable vs ~33k rewrite on Luna (r_cw=12.5) needs >13.7 turns -> fires under 16.0!
        let breakeven_16 = build(10, 12_000, 20_000);
        let b16 = plan_obs_prune(&breakeven_16, &luna, 1.0, est).expect("16-turn breakeven fires on Luna");
        assert!(b16.droppable_real as f64 * OBS_PRUNE_BREAKEVEN_TURNS > (luna.new_input() / luna.cached_input) * b16.rewrite_real as f64);

        // 4. DeepSeek Board (r_cw=42.86) DOES fire when stale tool outputs overwhelmingly dominate (~160k vs ~20k rewrite).
        let huge_bloated = build(16, 40_000, 1_000);
        let board_plan = plan_obs_prune(&huge_bloated, &ds_board, 1.0, est).expect("DeepSeek Board fires when truly profitable");
        assert!(board_plan.droppable_real as f64 * OBS_PRUNE_BREAKEVEN_TURNS > (ds_board.new_input() / ds_board.cached_input) * board_plan.rewrite_real as f64);

        // 5. Optimal first_masked_idx skips a tiny early 1.5KB tool output sitting before a 40k non-tool gap on Luna.
        let mut gapped = vec![ChatMessage::system("Rules."), ChatMessage::user("Solve.")];
        gapped.extend(call_pair("early_tiny", "read_file", 1_500, 0));
        for _ in 0..10 {
            gapped.push(msg("user", 8_000));
            gapped.push(msg("assistant", 8_000));
        }
        let late_start_tool_idx = gapped.len() + 1;
        for i in 0..8 {
            gapped.extend(call_pair(&format!("late_{i}"), "grep", 20_000, 100));
        }
        for i in 0..OBS_PRUNE_PROTECTED_TURNS {
            gapped.extend(call_pair(&format!("tail_{i}"), "bash", 1_000, 100));
        }
        let gapped_plan = plan_obs_prune(&gapped, &luna, 1.0, est).expect("skips early tiny output to keep 40k gap cached");
        assert_eq!(gapped_plan.first_masked_idx, late_start_tool_idx);
        assert_eq!(gapped_plan.count, 8);
    }

    #[tokio::test]
    async fn obs_prune_preserves_invariants_tail_images_notes_and_recent_errors() {
        use crate::providers::Prices;
        let raw = |s: &str| Some(serde_json::value::RawValue::from_string(s.into()).unwrap());
        let call = |id: &str, name: &str, thought: &str, sig: Option<&str>| {
            let mut a = assistant_with_tools(name, r#"{"path":"src/lib.rs"}"#);
            a.content = Some(format!("step {id}"));
            a.tool_calls.as_mut().unwrap()[0].id = id.into();
            a.tool_calls.as_mut().unwrap()[0].extra_content = sig.and_then(raw);
            a.reasoning_content = Some(thought.into());
            a.reasoning = Some(format!("plain-{thought}"));
            a.reasoning_details = raw(r#"[{"type":"reasoning.text","text":"sig-kept","signature":"s1"}]"#);
            a.reasoning_origin = Some("ep-test".into());
            a
        };

        let mut messages = vec![ChatMessage::system("SYSTEM_RULES_INTACT"), ChatMessage::user("ORIGINAL_USER_PROMPT")];
        // Very old (> 12 assistant turns old): large read_file, grep, bash, and >12-turn old error -> all elided.
        for (i, (tool, body)) in [
            ("read_file", format!("1 fn f0() {{}}\n{}", "a".repeat(12_000))),
            ("grep", format!("src/a.rs:1:match\n{}", "b".repeat(12_000))),
            ("bash", format!("ok output\n{}", "c".repeat(12_000))),
            ("bash", format!("Error: exit code 1\nancient failure {}", "e".repeat(12_000))),
            ("read_file", format!("1 fn f4() {{}}\n{}", "d".repeat(12_000))),
        ].into_iter().enumerate() {
            let id = format!("ancient_{i}");
            messages.push(call(&id, tool, &format!("ancient_thought_{i}"), Some(r#"{"google":{"thought_signature":"sig"}}"#)));
            messages.push(ChatMessage::tool(&id, body));
        }
        // Old (between 7 and 12 turns old): special protected outputs must NEVER be elided, plus 1 normal large output that IS elided.
        // Turn -12: small (< 1,200 B)
        messages.push(call("small_old", "read_file", "thought_small", None));
        messages.push(ChatMessage::tool("small_old", "1 small body\n".repeat(40)));
        // Turn -11: image-bearing tool output
        messages.push(call("img_old", "read_file", "thought_img", None));
        let mut img_msg = ChatMessage::tool("img_old", format!("IMAGE_CAPTION_{}", "i".repeat(3_000)));
        img_msg.images = Some(vec![crate::types::Image { mime: "image/png".into(), data: "AAAA".into(), width: 100, height: 100 }]);
        messages.push(img_msg);
        // Turn -10: harness_note tool message
        messages.push(call("note_flag", "bash", "thought_flag", None));
        let mut hn = ChatMessage::tool("note_flag", format!("HARNESS_NOTE_BODY_{}", "h".repeat(3_000)));
        hn.harness_note = true;
        messages.push(hn);
        // Turn -9: tool message carrying trailing NOTE_HEADER
        messages.push(call("trailing_note", "bash", "thought_trail", None));
        messages.push(ChatMessage::tool("trailing_note", format!("out {}\n{}", "n".repeat(3_000), crate::prompt::NOTE_HEADER)));
        // Turn -8: failed tool error within last 12 turns -> protected!
        messages.push(call("recent_err", "bash", "thought_err", None));
        messages.push(ChatMessage::tool("recent_err", format!("Error: exit code 1\nRECENT_ERR_DETAIL {}", "f".repeat(4_000))));
        // Turn -7: normal large output -> elided!
        messages.push(call("mid_large", "read_file", "thought_mid", None));
        messages.push(ChatMessage::tool("mid_large", format!("1 mid body\n{}", "m".repeat(16_000))));
        // Last 6 assistant turns (protected tail): huge tool outputs must stay 100% intact.
        for i in 0..OBS_PRUNE_PROTECTED_TURNS {
            let id = format!("tail_{i}");
            messages.push(call(&id, "read_file", &format!("tail_thought_{i}"), None));
            messages.push(ChatMessage::tool(&id, format!("TAIL_INTACT_{i} {}", "z".repeat(12_000))));
        }

        let before_snapshot = messages.clone();
        let prices = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        let plan = plan_obs_prune(&messages, &prices, 1.0, &ChatMessage::estimated_tokens).expect("plan must trigger");
        assert_eq!(plan.count, 6, "5 ancient + 1 mid_large = 6 eligible tool outputs");

        let fixture = Fixture::new("http://127.0.0.1:9");
        assert!(sessions::save_messages(&fixture.core, &fixture.id, &messages, &mut 0, true));
        let ctx = CompactionCtx { keep: OBS_PRUNE_KEEP_FLAG | plan.first_masked_idx, cliff: true, ..fixture.ctx() };
        let mut spend = RequestSpend::new(Some(0));
        let pruned = compact_messages(&ctx, &mut messages, 1_000, 200_000, 0, false, &mut spend).await.unwrap();
        assert_eq!(pruned, 6);
        assert_eq!(spend.tokens, 0, "Tier-1 observation pruning spends 0 LLM summary tokens");
        assert_eq!(messages.len(), before_snapshot.len(), "message count and adjacency stay identical");

        // System, user, ALL assistant messages, reasoning, tool_calls, and tool_call_id pairing stay 100% untouched.
        for (orig, now) in before_snapshot.iter().zip(messages.iter()) {
            assert_eq!(orig.role, now.role);
            assert_eq!(orig.tool_call_id, now.tool_call_id);
            assert_eq!(orig.images, now.images);
            assert_eq!(orig.harness_note, now.harness_note);
            if orig.role != "tool" {
                assert_eq!(orig.content, now.content);
                assert_eq!(orig.reasoning_content, now.reasoning_content);
                assert_eq!(orig.reasoning, now.reasoning);
                assert_eq!(orig.reasoning_origin, now.reasoning_origin);
                assert_eq!(orig.tool_calls.as_ref().map(Vec::len), now.tool_calls.as_ref().map(Vec::len));
                assert_eq!(
                    orig.reasoning_details.as_deref().map(serde_json::value::RawValue::get),
                    now.reasoning_details.as_deref().map(serde_json::value::RawValue::get),
                );
            }
        }
        let body_of = |id: &str| messages.iter().find(|m| m.tool_call_id.as_deref() == Some(id)).and_then(|m| m.content.as_deref()).unwrap();
        assert_eq!(body_of("ancient_0"), "[read_file src/lib.rs elided (~12 KB); re-read if needed]");
        assert_eq!(body_of("ancient_1"), "[grep output elided (~12 KB) to save context; re-run if needed]");
        assert_eq!(body_of("ancient_2"), "[bash output elided (~12 KB) to save context; re-run if needed]");
        assert!(body_of("ancient_3").starts_with("[bash output elided (~"), ">12-turn old error can be elided");
        assert_eq!(body_of("mid_large"), "[read_file src/lib.rs elided (~16 KB); re-read if needed]");
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","offset":10,"limit":50}"#).as_deref(), Some("src/a.rs L10-59"));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","offset":"100","limit":"50"}"#).as_deref(), Some("src/a.rs L100-149"));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","offset":0,"limit":20}"#).as_deref(), Some("src/a.rs L1-20"));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","offset":100}"#).as_deref(), Some("src/a.rs L100+"));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","limit":40}"#).as_deref(), Some("src/a.rs L1-40"));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","ranges":[[1,10],[20,20],[30,40],[50,60]]}"#).as_deref(), Some("src/a.rs L1-10,20,30-40,..."));
        assert_eq!(read_file_elide_hint(r#"{"path":"src/a.rs","ranges":"[[0,5],{\"start\":10,\"end\":20}]"}"#).as_deref(), Some("src/a.rs L1-5,10-20"));
        assert_eq!(read_file_elide_hint(r#"{"file":"src/alias.rs"}"#).as_deref(), Some("src/alias.rs"));
        assert_eq!(read_file_elide_hint(r#"{}"#), None);
        // Protected non-elided tool outputs:
        assert!(body_of("small_old").contains("1 small body"));
        assert!(body_of("img_old").contains("IMAGE_CAPTION_"));
        assert!(body_of("note_flag").contains("HARNESS_NOTE_BODY_"));
        assert!(body_of("trailing_note").contains(crate::prompt::NOTE_HEADER));
        assert!(body_of("recent_err").contains("RECENT_ERR_DETAIL"));
        for i in 0..OBS_PRUNE_PROTECTED_TURNS {
            assert!(body_of(&format!("tail_{i}")).contains(&format!("TAIL_INTACT_{i}")));
        }

        // Emitted Compacted event reports real reduction and saved transcript matches disk.
        let compacted = fixture.reported().into_iter().find_map(|e| match e {
            AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages } => Some((tokens_before, tokens_after, compacted_messages)),
            _ => None,
        }).expect("Compacted event emitted");
        assert_eq!(compacted.2, 6);
        assert!(compacted.1 + 15_000 <= compacted.0, "before={} after={}", compacted.0, compacted.1);
        let on_disk = sessions::load_messages(&fixture.core, &fixture.id).unwrap().unwrap();
        assert_eq!(on_disk.len(), messages.len());
        assert_eq!(on_disk[3].content, messages[3].content);
    }

    #[test]
    fn turn_compaction_obs_prune_cooldown_cap_and_destructive_fallback() {
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: 20, output_tokens: 20, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(200_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        let glm = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        ep.prices = Some(glm);

        let build_bloated = |tool: &str, old_turns: usize, old_bytes: usize| {
            let mut m = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
            for i in 0..old_turns {
                let args = if tool == "read_file" { format!(r#"{{"path":"f{i}.rs"}}"#) } else { format!(r#"{{"command":"run-{i}"}}"#) };
                let mut a = assistant_with_tools(tool, &args);
                a.tool_calls.as_mut().unwrap()[0].id = format!("r_{i}");
                m.push(a);
                m.push(ChatMessage::tool(format!("r_{i}"), "x".repeat(old_bytes)));
            }
            for i in 0..OBS_PRUNE_PROTECTED_TURNS {
                let mut a = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
                a.tool_calls.as_mut().unwrap()[0].id = format!("t_{i}");
                m.push(a);
                m.push(ChatMessage::tool(format!("t_{i}"), "ok\n"));
            }
            m
        };
        let bloated = build_bloated("bash", 12, 32_000); // ~96k tokens (> 87.5k GLM <256k min_tokens), rent_due=true

        // 1. compaction_max_resets=0 disables Tier-1 obs pruning too.
        let mut tc = TurnCompaction { has_edit: true, rent: 100_000.0, ..Default::default() };
        let disabled = crate::config::Settings { compaction_max_resets: Some(0), ..settings.clone() };
        assert!(!tc.plan(&ep, &disabled, 380_000, 500, 1.0, None, true, false, &bloated, est).2);

        // 2. When rent_due is true with large old tool outputs, Tier-1 obs prune intercepts first without consuming priced_resets.
        let (_, keep1, cliff1) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &bloated, est);
        assert!(cliff1 && is_obs_prune_keep(keep1), "Tier-1 obs prune must intercept destructive cliff");
        tc.on_cut(false, true);
        assert_eq!((tc.obs_prunes, tc.priced_resets, tc.obs_cooldown, tc.cooldown), (1, 0, OBS_PRUNE_COOLDOWN_REQS, CLIFF_COOLDOWN_REQS));

        // 3. After 8 rounds (cooldown==0, obs_cooldown==10 > 0), destructive cliff fires seamlessly if context grows back!
        for _ in 0..CLIFF_COOLDOWN_REQS {
            tc.on_response(&ep, &mock_resp(usage(96_000), &ro_call), true);
            tc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            tc.end_round(false, false);
        }
        assert_eq!((tc.cooldown, tc.obs_cooldown), (0, OBS_PRUNE_COOLDOWN_REQS - CLIFF_COOLDOWN_REQS));
        tc.rent = 100_000.0;
        let (_, keep_destr, cliff_destr) = tc.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &bloated, est);
        assert!(cliff_destr && !is_obs_prune_keep(keep_destr), "destructive cliff fires during obs_cooldown");
        tc.on_cut(false, true);
        assert_eq!((tc.obs_prunes, tc.priced_resets), (1, 1));

        // 4. Long-horizon standalone Tier-1 on Luna (r_cw=12.5) with read-heavy history: enforces 18-req cooldown and cap of 2.
        let mut luna_ep = ep.clone();
        luna_ep.context_tokens = 400_000;
        let luna = Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) };
        luna_ep.prices = Some(luna);
        let luna_bloated = build_bloated("read_file", 20, 32_000); // ~160k (> 146.25k Luna min_tokens)
        let mut ltc = TurnCompaction::default();
        for _ in 0..(OBS_PRUNE_COOLDOWN_REQS - 1) {
            ltc.on_response(&luna_ep, &mock_resp(usage(160_000), &ro_call), false);
            ltc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            ltc.end_round(false, false);
        }
        assert!(!ltc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_bloated, est).2, "waits for 18 reqs standalone");
        ltc.on_response(&luna_ep, &mock_resp(usage(160_000), &ro_call), false);
        ltc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        ltc.end_round(false, false);
        let (_, lk1, lc1) = ltc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_bloated, est);
        assert!(lc1 && is_obs_prune_keep(lk1), "standalone Tier-1 obs prune #1 fires on Luna past 146k");
        ltc.on_cut(false, true);
        assert_eq!((ltc.obs_prunes, ltc.priced_resets), (1, 0));

        // Cooldown of 18 requests blocks prune #2 through round 17 and unlocks at round 18.
        for r in 1..=OBS_PRUNE_COOLDOWN_REQS {
            ltc.on_response(&luna_ep, &mock_resp(usage(160_000), &ro_call), false);
            ltc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            ltc.end_round(false, false);
            let (_, lk, lc) = ltc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_bloated, est);
            if r < OBS_PRUNE_COOLDOWN_REQS {
                assert!(!lc, "obs_cooldown must block prune #2 at round {r}");
            } else {
                assert!(lc && is_obs_prune_keep(lk), "obs prune #2 unlocks at round 18");
            }
        }
        ltc.on_cut(false, true);
        assert_eq!(ltc.obs_prunes, OBS_PRUNE_MAX_PER_TURN);

        // Cap of 2 per turn blocks a 3rd obs prune even after 18+ more requests.
        for _ in 0..OBS_PRUNE_COOLDOWN_REQS {
            ltc.on_response(&luna_ep, &mock_resp(usage(160_000), &ro_call), false);
            ltc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            ltc.end_round(false, false);
        }
        assert!(!ltc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_bloated, est).2, "cap of 2 per turn blocks 3rd obs prune");

        // 5. Pre-long_above tier_due: Tier-1 intercepts when pruning clears 272k, falls back to destructive tier cut when it cannot.
        let mut tier_tc = TurnCompaction::default();
        let near_tier_prunable = build_bloated("bash", 34, 32_000); // ~272k, ~260k droppable -> drops well under 272k
        let (_, tk1, tc1) = tier_tc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier_prunable, est);
        assert!(tc1 && is_obs_prune_keep(tk1), "Tier-1 intercepts tier_due when pruning clears 272k");
        let mut near_tier_unprunable = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for i in 0..8 {
            let mut a = assistant_with_tools("read_file", &format!(r#"{{"path":"f{i}.rs"}}"#));
            a.tool_calls.as_mut().unwrap()[0].id = format!("r_{i}");
            near_tier_unprunable.push(a);
            near_tier_unprunable.push(ChatMessage::tool(format!("r_{i}"), "x".repeat(10_000)));
        }
        for _ in 0..124 {
            near_tier_unprunable.push(msg("user", 4_000));
            near_tier_unprunable.push(msg("assistant", 4_000));
        }
        let (_, tk2, tc2) = tier_tc.plan(&luna_ep, &settings, 380_000, 500, 1.0, None, false, false, &near_tier_unprunable, est);
        assert!(tc2 && !is_obs_prune_keep(tk2) && tier_tc.tier_cut_pending, "falls back to destructive tier_due when obs prune cannot clear 272k");
    }

    #[test]
    fn tiered_cliff_floor_obs_standalone_at_120k_zero_edit_valve_and_stub_helpers() {
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let usage = |pt: u64| Some(crate::client::Usage { prompt_tokens: pt, completion_tokens: 20, output_tokens: 20, ..Default::default() });
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];
        let settings = crate::config::Settings { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), context_tokens: Some(400_000), ..Default::default() };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();

        // (a) Tiered Luna (long_above=272k): cliff_min_tokens is 217,600 so destructive rent_due stays silent
        //     at 160k, while non-destructive obs_standalone activates from 80k (and stays silent below 80k).
        let luna = Prices { input: 0.10, cached_input: 0.01, output: 0.50, cache_write: Some(0.125), long_above: Some(272_000), long_multiplier: Some(2.0) };
        let luna_untiered = Prices { long_above: None, long_multiplier: None, ..luna };
        assert_eq!((cliff_base_tokens(&luna), cliff_min_tokens(&luna, 400_000), cliff_min_tokens(&luna_untiered, 200_000), cliff_min_tokens(&luna_untiered, 400_000)), (146_250, 217_600, 146_250, 150_000));
        ep.prices = Some(luna);

        let build_reads = |old_turns: usize, bytes: usize| {
            let mut m = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
            for i in 0..old_turns {
                let mut a = assistant_with_tools("read_file", &format!(r#"{{"path":"f{i}.rs"}}"#));
                a.tool_calls.as_mut().unwrap()[0].id = format!("r_{i}");
                m.push(a);
                m.push(ChatMessage::tool(format!("r_{i}"), "x".repeat(bytes)));
            }
            for i in 0..OBS_PRUNE_PROTECTED_TURNS {
                let mut a = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
                a.tool_calls.as_mut().unwrap()[0].id = format!("t_{i}");
                m.push(a);
                m.push(ChatMessage::tool(format!("t_{i}"), "ok\n"));
            }
            m
        };
        let luna_72k = build_reads(9, 32_000); // ~72k (< 80k obs_min_tokens)
        let luna_88k = build_reads(11, 32_000); // ~88k (>= 80k obs_min_tokens, < 217.6k cliff_min_tokens)
        let mut ltc = TurnCompaction { executed_rounds: OBS_PRUNE_COOLDOWN_REQS, ..Default::default() };
        assert!(!ltc.plan(&ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_72k, est).2, "obs_standalone stays silent below 80k on Luna");
        let (_, lk, lc) = ltc.plan(&ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_88k, est);
        assert!(lc && is_obs_prune_keep(lk), "obs_standalone fires at >=80k on Luna");
        let mut glm_80k_ep = ep.clone();
        glm_80k_ep.prices = Some(Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None });
        let (_, gk, gc) = ltc.plan(&glm_80k_ep, &settings, 380_000, 500, 1.0, None, false, false, &luna_88k, est);
        assert!(gc && is_obs_prune_keep(gk), "obs_standalone fires at >=80k on GLM");

        // Destructive rent_due on Luna stays silent at ~160k (< 217,600) even with high rent and obs_prunes exhausted,
        // and activates once context reaches >= 217,600 (and on untiered Luna at 160k).
        let mut luna_160k_plain = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for _ in 0..80 {
            luna_160k_plain.push(msg("user", 4_000));
            luna_160k_plain.push(msg("assistant", 4_000));
        }
        let mut ltc_destr = TurnCompaction { has_edit: true, rent: 500_000.0, obs_prunes: OBS_PRUNE_MAX_PER_TURN, ..Default::default() };
        assert!(!ltc_destr.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &luna_160k_plain, est).2, "tiered Luna blocks destructive cliff below 217.6k");
        let mut untiered_ep = ep.clone();
        untiered_ep.prices = Some(luna_untiered);
        let (_, uk, uc) = ltc_destr.plan(&untiered_ep, &settings, 380_000, 500, 1.0, None, true, false, &luna_160k_plain, est);
        assert!(uc && !is_obs_prune_keep(uk), "untiered Luna still allows destructive cliff at 160k (> 150k)");
        let mut luna_225k_plain = luna_160k_plain.clone();
        for _ in 0..33 {
            luna_225k_plain.push(msg("user", 4_000));
            luna_225k_plain.push(msg("assistant", 4_000));
        }
        let (_, tk, tc) = ltc_destr.plan(&ep, &settings, 380_000, 500, 1.0, None, true, false, &luna_225k_plain, est);
        assert!(tc && !is_obs_prune_keep(tk) && !ltc_destr.tier_cut_pending, "tiered Luna allows destructive rent_due once >= 217.6k");

        // (b) Zero-edit high-water safety valve: silent for executed_rounds < 35 (no rent accrual, no rent_due),
        //     active for executed_rounds >= 35 (accrues rent and fires destructive cliff on non-prunable history).
        let glm = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        let mut glm_ep = ep.clone();
        glm_ep.context_tokens = 200_000;
        glm_ep.prices = Some(glm);
        let mut plain_95k = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for _ in 0..48 {
            plain_95k.push(msg("user", 4_000));
            plain_95k.push(msg("assistant", 4_000));
        }
        let mut ztc = TurnCompaction::default();
        for r in 1..ZERO_EDIT_SAFETY_ROUNDS {
            let (_, _, due) = ztc.plan(&glm_ep, &settings, 380_000, 500, 1.0, None, false, false, &plain_95k, est);
            assert!(!due, "zero-edit round {r} (< {ZERO_EDIT_SAFETY_ROUNDS}) must not trigger rent_due");
            ztc.on_response(&glm_ep, &mock_resp(usage(96_000), &ro_call), false);
            ztc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            ztc.end_round(false, false);
            assert_eq!(ztc.rent, 0.0, "zero-edit round {r} must not accrue rent before {ZERO_EDIT_SAFETY_ROUNDS}");
        }
        assert_eq!(ztc.executed_rounds, ZERO_EDIT_SAFETY_ROUNDS - 1);
        // Round 35 finishes -> executed_rounds hits 35; subsequent responses accrue rent and fire rent_due.
        ztc.on_response(&glm_ep, &mock_resp(usage(96_000), &ro_call), false);
        ztc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
        ztc.end_round(false, false);
        assert_eq!(ztc.executed_rounds, ZERO_EDIT_SAFETY_ROUNDS);
        let mut fired = false;
        for _ in 0..10 {
            let (_, keep, due) = ztc.plan(&glm_ep, &settings, 380_000, 500, 1.0, None, false, false, &plain_95k, est);
            if due {
                assert!(!is_obs_prune_keep(keep));
                fired = true;
                break;
            }
            ztc.on_response(&glm_ep, &mock_resp(usage(96_000), &ro_call), false);
            ztc.note_executed("read_file", &serde_json::json!({"path": "a.rs"}), true);
            ztc.end_round(false, false);
        }
        assert!(ztc.rent > 0.0 && fired, "zero-edit safety valve must accrue rent and fire at >= {ZERO_EDIT_SAFETY_ROUNDS} rounds");

        // (c) Exported helpers distinguish Tier-1 obs-prune stubs from destructive compaction digests.
        let stub = ChatMessage::tool("c1", "[read_file output elided (~12 KB) to save context; re-run if needed]");
        assert!(is_obs_prune_stub(&stub));
        assert!(is_obs_prune_stub(&ChatMessage::tool("c1", "[read_file src/lib.rs L10-40 elided (~12 KB); re-read if needed]")));
        assert!(!is_compaction_digest(&stub));
        assert!(!is_obs_prune_stub(&ChatMessage::user("[read_file output elided (~12 KB) to save context; re-run if needed]")));
        assert!(!is_obs_prune_stub(&ChatMessage::tool("c1", "read_file output elided (~12 KB) to save context; re-run if needed]")));
        assert!(!is_obs_prune_stub(&ChatMessage::tool("c1", "[read_file trimmed to save context; re-run if needed]")));
        assert!(!is_obs_prune_stub(&ChatMessage::tool("c1", "[read_file output elided (~12 KB) to save context]")));
        let digest = ChatMessage::user(format!("{DIGEST_PREFIX} 12 earlier messages were compacted]"));
        assert!(is_compaction_digest(&digest));
        assert!(!is_obs_prune_stub(&digest));
        assert!(!is_compaction_digest(&ChatMessage::assistant(Some(format!("{DIGEST_PREFIX} fake]")), None)));
        assert!(!is_compaction_digest(&ChatMessage::user("plain user prompt")));

        // (d) Zero-edit micro-slice spin triggers synthesis cliff compaction even below 80k min_tokens,
        //     ignoring scratch writes to /tmp/openmax-scratch, and caps at 2 spin compactions per turn.
        let mut plain_40k = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for _ in 0..20 {
            plain_40k.push(msg("user", 4_000));
            plain_40k.push(msg("assistant", 4_000));
        }
        let mut spin_tc = TurnCompaction::default();
        assert!(!spin_tc.note_executed("write_file", &serde_json::json!({"path": "/tmp/openmax-scratch/main.asm"}), true));
        assert!(!spin_tc.has_edit, "scratch write must not arm has_edit");
        spin_tc.end_round(false, false);
        for _ in 0..=ZERO_EDIT_SAFETY_ROUNDS {
            spin_tc.on_response(&glm_ep, &mock_resp(usage(40_000), &ro_call), false);
            spin_tc.note_executed("bash", &serde_json::json!({"command": "awk -v s=1 'NR>=s' /tmp/openmax-scratch/main.asm"}), true);
            spin_tc.end_round(false, false);
        }
        let (_, keep, due) = spin_tc.plan(&glm_ep, &settings, 380_000, 500, 1.0, None, false, false, &plain_40k, est);
        assert!(due && !is_obs_prune_keep(keep) && spin_tc.spin_cut_pending, "zero-edit micro-slice spin triggers synthesis cliff compaction below 80k");
        spin_tc.on_cut(false, true);
        assert_eq!((spin_tc.zero_edit_spin_cuts, spin_tc.slice_spin_streak), (1, 0));
    }

    #[test]
    fn zero_reason_collapse_breaker_and_large_window_flat_priced_floor() {
        use crate::config::ReasoningEffort;
        use crate::providers::Prices;
        let est = &ChatMessage::estimated_tokens;
        let ro_call = vec![ToolCall { id: "r1".into(), kind: "function".into(), function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() }, extra_content: None }];
        let settings = crate::config::Settings {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "glm-5.3-flash".into(),
            context_tokens: Some(1_048_576),
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        };
        let mut ep = crate::providers::resolve_endpoint(&settings, Path::new("/nonexistent")).unwrap();
        let glm = Prices { input: 0.15, cached_input: 0.03, output: 0.50, cache_write: None, long_above: None, long_multiplier: None };
        ep.prices = Some(glm);

        let reasoned = |rt: u64| CompletionResult {
            usage: Some(crate::client::Usage { prompt_tokens: 40_000, completion_tokens: 100, output_tokens: 100, reasoning_tokens: Some(rt), ..Default::default() }),
            tool_calls: ro_call.clone(),
            ..Default::default()
        };
        let collapsed = |rt: u64, content: &str| CompletionResult {
            content: content.into(),
            usage: Some(crate::client::Usage { prompt_tokens: 40_000, completion_tokens: 20, output_tokens: 20, reasoning_tokens: Some(rt), ..Default::default() }),
            tool_calls: ro_call.clone(),
            ..Default::default()
        };

        // Build a prunable history with large old tool outputs (~96k) so Tier-1 obs_prune would normally intercept.
        let mut bloated = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for i in 0..12 {
            let mut a = assistant_with_tools("read_file", &format!(r#"{{"path":"f{i}.rs"}}"#));
            a.tool_calls.as_mut().unwrap()[0].id = format!("r_{i}");
            bloated.push(a);
            bloated.push(ChatMessage::tool(format!("r_{i}"), "x".repeat(32_000)));
        }
        for i in 0..OBS_PRUNE_PROTECTED_TURNS {
            let mut a = assistant_with_tools("bash", r#"{"command":"echo ok"}"#);
            a.tool_calls.as_mut().unwrap()[0].id = format!("t_{i}");
            bloated.push(a);
            bloated.push(ChatMessage::tool(format!("t_{i}"), "ok\n"));
        }

        // (a) Before any reasoning is seen, zero-reasoning rounds never trip the breaker (non-reasoning models stay safe).
        let mut unseen = TurnCompaction::default();
        for _ in 0..16 {
            unseen.on_response(&ep, &collapsed(0, ""), false);
            assert!(unseen.take_note().is_none());
        }
        let (_, uk, uc) = unseen.plan(&ep, &settings, 900_000, 500, 1.0, None, false, false, &bloated, est);
        assert!(!uc || is_obs_prune_keep(uk), "no destructive collapse cut before seeing reasoning");

        // (b) Effort unset/None/Minimal never trips the breaker even after seeing reasoning.
        let mut no_effort = ep.clone();
        no_effort.reasoning_effort = Some(ReasoningEffort::Minimal);
        let mut off_tc = TurnCompaction::default();
        off_tc.on_response(&no_effort, &reasoned(50), false);
        for _ in 0..16 {
            off_tc.on_response(&no_effort, &collapsed(0, ""), false);
            assert!(off_tc.take_note().is_none());
        }
        let (_, ok, oc) = off_tc.plan(&no_effort, &settings, 900_000, 500, 1.0, None, false, false, &bloated, est);
        assert!(!oc || is_obs_prune_keep(ok), "Minimal effort never fires collapse cut");

        // (c) 10 consecutive zero-reasoning tool calls emit reflection note; 15 bypass Tier-1 obs_prune and force tight-tail cliff; capped at 2.
        let mut tc = TurnCompaction::default();
        tc.on_response(&ep, &reasoned(40), false);
        for round in 1..=9 {
            tc.on_response(&ep, &collapsed(if round % 2 == 0 { 4 } else { 0 }, "<think></think>"), false);
            assert!(tc.take_note().is_none(), "no note before round 10 (at {round})");
        }
        // Substantive prose (> 24 chars) does not increment streak.
        tc.on_response(&ep, &collapsed(0, "Checking the parser entry point before editing."), false);
        assert_eq!(tc.consec_zero_reason, 9);
        assert!(tc.take_note().is_none());
        // Round 10 emits the reflection note once.
        tc.on_response(&ep, &collapsed(0, ""), false);
        assert_eq!(tc.take_note().as_deref(), Some(ZERO_REASON_NOTE));
        assert!(tc.take_note().is_none(), "note drained once");
        for _ in 11..=14 {
            tc.on_response(&ep, &collapsed(2, ""), false);
            assert!(tc.take_note().is_none());
        }
        let (_, k14, c14) = tc.plan(&ep, &settings, 900_000, 500, 1.0, None, false, false, &bloated, est);
        assert!(!c14 || is_obs_prune_keep(k14), "below 15 does not force collapse cut");
        // Round 15 bypasses Tier-1 obs_prune and forces bounded-tail (<= COLLAPSE_KEEP_TOKENS) destructive cliff!
        tc.on_response(&ep, &collapsed(0, ""), false);
        let disabled = crate::config::Settings { compaction_max_resets: Some(0), ..settings.clone() };
        assert!(!tc.plan(&ep, &disabled, 900_000, 500, 1.0, None, false, false, &bloated, est).2, "compaction_max_resets=0 disables collapse cut");
        let (trig1, keep1, cliff1) = tc.plan(&ep, &settings, 900_000, 500, 1.0, None, false, false, &bloated, est);
        assert!(
            cliff1 && !is_obs_prune_keep(keep1) && keep1 > 0 && keep1 == COLLAPSE_KEEP_TOKENS && trig1 < 100_000,
            "collapse cut #1 bypasses Tier-1 obs_prune with bounded 6k tail (got keep1={keep1})"
        );
        // prompt_ratio scales collapse_keep to <= 6,000 real tokens; smaller compaction_keep_tokens is respected.
        let (_, keep_scaled, cliff_scaled) = tc.plan(&ep, &settings, 900_000, 500, 2.0, Some(2.0), false, false, &bloated, est);
        assert!(cliff_scaled && !is_obs_prune_keep(keep_scaled) && keep_scaled == COLLAPSE_KEEP_TOKENS / 2);
        let small_keep = crate::config::Settings { compaction_keep_tokens: Some(4_000), ..settings.clone() };
        let (_, keep_small, cliff_small) = tc.plan(&ep, &small_keep, 900_000, 500, 1.0, None, false, false, &bloated, est);
        assert!(cliff_small && keep_small == 4_000);
        // Pruning a long history with `collapse_keep` preserves recent tail turns (> bare protected minimum)
        // while compacting away the older collapsed history.
        let mut tail_hist = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for i in 0..20 {
            let mut a = assistant_with_tools("bash", &format!(r#"{{"command":"check {i}"}}"#));
            a.tool_calls.as_mut().unwrap()[0].id = format!("c_{i}");
            tail_hist.push(a);
            tail_hist.push(ChatMessage::tool(format!("c_{i}"), format!("step-{i}: {}", "d".repeat(6_000))));
        }
        let total_hist = 500 + tail_hist.iter().map(est).sum::<usize>();
        let mut kept_collapse = tail_hist.clone();
        let dig_collapse = prune_transcript(&mut kept_collapse, total_hist - 1, keep1, 500, total_hist, 200, est).unwrap();
        let mut kept_zero = tail_hist.clone();
        let _ = prune_transcript(&mut kept_zero, total_hist - 1, 0, 500, total_hist, 200, est).unwrap();
        assert!(dig_collapse.message_count >= 20, "older collapsed turns must still be summarized");
        assert!(
            kept_collapse.len() > kept_zero.len(),
            "bounded collapse_keep must retain more recent turns than keep=0 ({} vs {})",
            kept_collapse.len(),
            kept_zero.len()
        );
        assert!(
            kept_collapse.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("step-18:"))),
            "recent diagnostic turn before the last turn must stay in tail"
        );
        tc.on_cut(false, true);
        assert_eq!((tc.collapse_compactions, tc.consec_zero_reason, tc.priced_resets), (1, 0, 0));

        // Second collapse compaction fires after 15 more zero-reasoning rounds (even post-edit).
        for _ in 1..=15 {
            tc.on_response(&ep, &collapsed(0, ""), true);
        }
        let (_, keep2, cliff2) = tc.plan(&ep, &settings, 900_000, 500, 1.0, None, true, false, &bloated, est);
        assert!(cliff2 && !is_obs_prune_keep(keep2) && keep2 == COLLAPSE_KEEP_TOKENS, "collapse cut #2 fires post-edit with bounded tail");
        tc.on_cut(false, true);
        assert_eq!((tc.collapse_compactions, tc.consec_zero_reason), (2, 0));

        // Capped at 2 collapse compactions per turn.
        for _ in 1..=15 {
            tc.on_response(&ep, &collapsed(0, ""), true);
        }
        assert!(!tc.plan(&ep, &settings, 900_000, 500, 1.0, None, true, false, &bloated, est).2, "capped at 2 collapse compactions per turn");

        // (d) Real workspace edit or substantive reasoning (>4 tokens or >16 chars text) resets streak; scratch write does NOT.
        let mut reset_tc = TurnCompaction::default();
        let text_reason = CompletionResult { reasoning_content: Some("Tracing parser edge case in detail.".into()), tool_calls: ro_call.clone(), ..Default::default() };
        reset_tc.on_response(&ep, &text_reason, false);
        assert!(reset_tc.seen_reasoning);
        for _ in 0..9 {
            reset_tc.on_response(&ep, &collapsed(0, ""), false);
        }
        assert_eq!(reset_tc.consec_zero_reason, 9);
        assert!(!reset_tc.note_executed("write_file", &serde_json::json!({"path": "/tmp/openmax-scratch/run.py"}), true));
        assert_eq!(reset_tc.consec_zero_reason, 9, "scratch write must not reset zero-reason streak");
        // Round 10 triggers pending_note, then a real workspace edit clears BOTH streak and pending_note!
        reset_tc.on_response(&ep, &collapsed(0, ""), false);
        assert!(reset_tc.note_executed("edit_file", &serde_json::json!({"path": "src/main.rs"}), true));
        assert_eq!(reset_tc.consec_zero_reason, 0);
        assert!(reset_tc.take_note().is_none(), "real edit on round 10 clears pending collapse note");
        for _ in 0..8 {
            reset_tc.on_response(&ep, &collapsed(0, ""), true);
        }
        reset_tc.on_response(&ep, &reasoned(5), true);
        assert_eq!(reset_tc.consec_zero_reason, 0, "rt > 4 resets streak cleanly");

        // (e) Flat-priced 1M-window GLM ($0.15/$0.03/$0.50): holds destructive cliff until >= 150k
        //     while still allowing lossless Tier-1 obs_prune around ~88k.
        let mut plain_120k = vec![ChatMessage::system("Rules."), ChatMessage::user("Task.")];
        for _ in 0..60 {
            plain_120k.push(msg("user", 4_000));
            plain_120k.push(msg("assistant", 4_000));
        }
        let mut plain_155k = plain_120k.clone();
        for _ in 0..18 {
            plain_155k.push(msg("user", 4_000));
            plain_155k.push(msg("assistant", 4_000));
        }
        let mut glm_tc = TurnCompaction { has_edit: true, rent: 500_000.0, executed_rounds: OBS_PRUNE_COOLDOWN_REQS, ..Default::default() };
        assert!(!glm_tc.plan(&ep, &settings, 900_000, 500, 1.0, None, true, false, &plain_120k, est).2, "flat-priced 1M GLM blocks destructive cliff at 120k (< 150k)");
        // Lossless Tier-1 obs_prune still activates at ~96k (>= 87.5k cliff_base_tokens).
        let (_, obs_k, obs_c) = glm_tc.plan(&ep, &settings, 900_000, 500, 1.0, None, true, false, &bloated, est);
        assert!(obs_c && is_obs_prune_keep(obs_k), "flat-priced 1M GLM allows Tier-1 obs_prune around ~88-96k");
        // Once context reaches >= 150k on non-prunable history, destructive cliff fires normally.
        let (_, destr_k, destr_c) = glm_tc.plan(&ep, &settings, 900_000, 500, 1.0, None, true, false, &plain_155k, est);
        assert!(destr_c && !is_obs_prune_keep(destr_k), "flat-priced 1M GLM allows destructive cliff at >= 150k");

        // (f) Explicit compaction_max_resets=1 is respected across collapse + rent cuts in BOTH orders.
        let cap_one = crate::config::Settings { compaction_max_resets: Some(1), ..settings.clone() };
        let mut cap_tc = TurnCompaction { has_edit: true, rent: 500_000.0, ..Default::default() };
        cap_tc.on_response(&ep, &reasoned(40), true);
        for _ in 0..15 {
            cap_tc.on_response(&ep, &collapsed(0, ""), true);
        }
        assert!(cap_tc.plan(&ep, &cap_one, 900_000, 500, 1.0, None, true, false, &plain_155k, est).2);
        cap_tc.on_cut(false, true);
        cap_tc.cooldown = 0;
        cap_tc.rent = 500_000.0;
        assert!(
            !cap_tc.plan(&ep, &cap_one, 900_000, 500, 1.0, None, true, false, &plain_155k, est).2,
            "compaction_max_resets=1 blocks rent cut after a collapse cut"
        );
        let mut cap_tc2 = TurnCompaction { has_edit: true, rent: 500_000.0, ..Default::default() };
        assert!(cap_tc2.plan(&ep, &cap_one, 900_000, 500, 1.0, None, true, false, &plain_155k, est).2);
        cap_tc2.on_cut(false, true);
        cap_tc2.on_response(&ep, &reasoned(40), true);
        for _ in 0..15 {
            cap_tc2.on_response(&ep, &collapsed(0, ""), true);
        }
        assert!(
            !cap_tc2.plan(&ep, &cap_one, 900_000, 500, 1.0, None, true, false, &plain_155k, est).2,
            "compaction_max_resets=1 blocks collapse cut after a rent cut"
        );
    }
}
