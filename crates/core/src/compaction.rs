//! Context-window compaction and Monotonic Two-Tier EOQ Epoch Ledger.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use serde_json::Value;
use crate::client::{ChatClient, CompletionResult, StreamDelta, Usage, TRUNCATED};
use crate::hooks::Hooks;
use crate::notes::report_hook_failures;
use crate::providers::{ActiveEndpoint, DEFAULT_CACHE_RATIO, DEFAULT_OUTPUT_CACHE_RATIO};
use crate::sessions::{self, CompactionRecord};
use crate::state::{CancelToken, Core};
use crate::transcript::save_messages;
use crate::types::{estimate_tokens, AgentEvent, ChatMessage};
pub(crate) const DIGEST_PREFIX: &str = "[context note:";
pub(crate) const MILESTONE_PREFIX: &str = "[epoch milestone ";
pub(crate) const EPOCH_FRONTIER_WINDOW: usize = 32_768;
pub(crate) const EOQ_MIN_TOKENS: usize = 80_000;
pub(crate) const EOQ_LARGE_MIN_TOKENS: usize = 180_000;
pub(crate) const EOQ_MAX_TOKENS: usize = 320_000;
pub(crate) const EOQ_WORKSET_FLOOR_TOKENS: usize = 160_000;
pub(crate) const EOQ_WORKSET_READ_TOKENS: usize = 25_000;
pub(crate) const EPOCH_KEEP_EXCHANGES: usize = 5;
pub(crate) const EPOCH_KEEP_MIN_TOKENS: usize = 10_000;
pub(crate) const EPOCH_FIRST_COOLDOWN_TURNS: u32 = 24;
pub(crate) const EPOCH_COOLDOWN_TURNS: u32 = 16;
pub(crate) const EPOCH_AGED_LOW_RD_TURNS: u32 = 40;
pub(crate) const EPOCH_AGED_TURNS: u32 = 50;
pub(crate) const MAX_AUTO_FOLDS: u32 = 3;
pub(crate) const TIER1_TOKEN_CAP: usize = 8_000;
pub(crate) const MAX_DIGEST_SNIPPET_BYTES: usize = 120;
pub(crate) const KEEP_RECENT_TOKENS: usize = 20_000;
pub const IMAGE_BYTES: usize = 16 << 20;
const EOQ_TIER_HEADROOM: usize = 24_000;
const PROJECTION_TIMEOUT: Duration = Duration::from_millis(400);
pub(crate) const MAX_MILESTONE_BYTES: usize = 9_216;
const MAX_EPOCH_SUMMARY_BYTES: usize = 4_000;
const ARCHIVED_READ_STUB: &str = "[earlier read archived by compaction; re-read if needed]";
const MAX_DIGEST_PATHS: usize = 12;
const MAX_DIGEST_TOOLS: usize = 16;
const MAX_DIGEST_PATH_BYTES: usize = 256;
const MAX_DIGEST_TOOL_BYTES: usize = 64;
const MAX_DIGEST_PROMPT_BYTES: usize = 1_000;
const PROMPTS_LABEL: &str = "Later requests from the user, word for word, oldest first: ";
const MAX_SUMMARY_BYTES: usize = 4_000;
const NOTES_CUT_MARK: &str = "\n[the notes end here: the reply limit cut them off]";
const PRUNE_TARGET_PCT: usize = 70;
const COMPACTION_TOKENS_FLOOR: usize = 20_000;
const COMPACTION_KEEP_FLOOR: usize = 4_000;
const DIGEST_NOTE_ALLOWANCE_TOKENS: usize = 2_000;
const MAX_TOKEN_FACTOR: f64 = 4.0;
pub(crate) const NOTES_ASK: &str = "[context note: everything above this message except the original request and the newest exchanges is about to be removed from the conversation to keep requests small. The newest exchanges stay as they are and every edit you made stays on disk, so write the notes you will continue from with only what neither of them shows. Reply with the notes alone: plain text, no tool call (a call in this reply does not run), under 4,000 bytes in all: anything past 4,000 bytes is cut off and lost, so stay dense and concise. Use six labeled parts. Changed: each file you changed, with exact symbols/functions added or edited and their line ranges. Codebase: key read-only and new files with exact function/struct/type signatures, line anchors, conventions, and invariants needed so you do not re-read them. Decisions: what you decided and why. Failed: what you tried that did not work, and why. Check: the exact command that checks the work, and its last result. Open: what the task still requires that is not done yet, with any instruction the user gave after the original request. Copy paths, file/line anchors, exact numbers, memory addresses, byte offsets, coordinates, formulas, verification commands, and error text verbatim. If a context note appears above, carry forward what still holds.]";
const NOTES_ONLY: &str = "[Your reply made a tool call, which did not run: no tool runs for this reply. Reply with the notes alone, in plain text.]";
type Msg = ChatMessage;
type Ctx<'a> = CompactionCtx<'a>;
type Spend = RequestSpend;
type Res<T = usize> = Result<T, String>;
type Opt<T> = Option<T>;
type Est<'a> = &'a dyn Fn(&Msg) -> usize;
type Notes = (String, bool);
type FileEnt = (SystemTime, String, u64);
type Metrics = (usize, usize, usize, usize, usize);
fn sum_tok(ms: &[Msg], est: Est<'_>) -> usize {
    ms.iter().map(est).sum()
}
fn real_tok(ms: &[Msg], f: f64, est: Est<'_>) -> usize {
    to_real(sum_tok(ms, est), f)
}
pub(crate) fn git_cmd(root: &Path, args: &[&str]) -> std::process::Command {
    use std::process::{Command, Stdio};
    let mut c = Command::new("git");
    c.current_dir(root)
        .envs([("GIT_OPTIONAL_LOCKS", "0"), ("GIT_TERMINAL_PROMPT", "0")])
        .args(["-c", "core.fsmonitor=false", "-c", "gc.auto=0", "-c", "core.quotepath=false"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}
fn omitted_clause(n: usize) -> String {
    match n {
        0 => String::new(),
        _ => format!("(earlier requests not shown: {n}; the archive has every one) "),
    }
}
pub(crate) fn take_note_bytes(s: &str, max: usize) -> &str {
    &s[..crate::text::floor_char_boundary(s, max)]
}
#[derive(Default)]
pub(crate) struct CompactionDigest {
    message_count: usize,
    tools: BTreeSet<String>,
    paths: Vec<String>,
    user_snippets: Vec<String>,
    prompts: Vec<String>,
    prompts_omitted: usize,
    dropped: Vec<ChatMessage>,
}
impl CompactionDigest {
    fn record_message(&mut self, msg: &ChatMessage) {
        self.message_count += 1;
        self.dropped.push(msg.clone());
        if msg.role == "user" {
            let Some(c) = msg.content.as_deref() else { return };
            let t = c.trim();
            if t.is_empty() || is_compaction_digest(msg) { return; }
            if msg.effort.is_some() { self.prompts.push(c.into()); }
            let s = take_note_bytes(t, MAX_DIGEST_SNIPPET_BYTES);
            if self.user_snippets.len() < 4 && !self.user_snippets.iter().any(|x| x == s) { self.user_snippets.push(s.into()); }
        } else if msg.role == "assistant" {
            for c in msg.tool_calls.iter().flatten() {
                let n = &c.function.name;
                if !n.is_empty() && n.len() <= MAX_DIGEST_TOOL_BYTES { self.tools.insert(n.clone()); }
                if let Some(p) = serde_json::from_str::<Value>(&c.function.arguments).ok().as_ref().and_then(|v| v["path"].as_str()).filter(|p| p.len() <= MAX_DIGEST_PATH_BYTES) {
                    if self.paths.len() < 8 && !self.paths.iter().any(|x| x == p) { self.paths.push(p.into()); }
                }
            }
        }
    }
    fn absorb_prior(&mut self, prior: &CompactionRecord) {
        self.prompts.splice(0..0, prior.prompts.iter().cloned());
        self.prompts_omitted = prior.prompts_omitted;
        for t in prior.tools.iter().filter(|t| t.len() <= MAX_DIGEST_TOOL_BYTES) {
            if self.tools.len() < MAX_DIGEST_TOOLS { self.tools.insert(t.clone()); }
        }
        for p in prior.paths.iter().filter(|p| p.len() <= MAX_DIGEST_PATH_BYTES) {
            if self.paths.len() < MAX_DIGEST_PATHS && !self.paths.iter().any(|x| x == p) { self.paths.push(p.clone()); }
        }
    }
    fn shown_prompts(&self) -> (Vec<String>, usize) {
        let tot: usize = self.prompts.iter().map(|p| p.len() + 3).sum();
        let fit = self.prompts_omitted == 0 && tot <= MAX_DIGEST_PROMPT_BYTES;
        let cap = MAX_DIGEST_PROMPT_BYTES - usize::from(!fit) * omitted_clause(usize::MAX).len();
        let (mut room, mut shown) = (cap, Vec::new());
        for p in self.prompts.iter().rev() {
            if p.len() + 3 <= room {
                room -= p.len() + 3;
                shown.push(p.clone());
                continue;
            }
            if shown.is_empty() {
                let mk = " [cut short; the archive has it whole]";
                shown.push(format!("{}{mk}", take_note_bytes(p, cap - 3 - mk.len())));
            }
            break;
        }
        let om = self.prompts_omitted + self.prompts.len() - shown.len();
        shown.reverse();
        (shown, om)
    }
    fn prompts_room(&self) -> usize {
        let (s, om) = self.shown_prompts();
        if s.is_empty() {
            return 0;
        }
        let n: usize = s.iter().map(|p| p.len() + 3).sum();
        PROMPTS_LABEL.len() + omitted_clause(om).len() + n
    }
    fn format(&self, summary: Opt<&str>, archive: Opt<&str>) -> String {
        let (n, pre) = (self.message_count, DIGEST_PREFIX);
        let mut p = vec![format!("{pre} {n} earlier messages were compacted.")];
        if let Some(s) = summary {
            p.push(format!("Summary: {s}"));
        } else if !self.tools.is_empty() {
            let ts: Vec<_> = self.tools.iter().map(String::as_str).collect();
            p.push(format!("Tools used: {}.", ts.join(", ")));
        }
        if !self.paths.is_empty() {
            p.push(format!("Files touched: {}.", self.paths.join(", ")));
        }
        let (pr, om) = self.shown_prompts();
        if !pr.is_empty() {
            let (lbl, om, j) = (PROMPTS_LABEL, omitted_clause(om), pr.join(" | "));
            p.push(format!("{lbl}{om}{j}."));
        }
        if summary.is_none() && !self.user_snippets.is_empty() {
            let g = self.user_snippets.join(" | ");
            p.push(format!("Earlier goals: {g}."));
        }
        if let Some(a) = archive {
            let h = "use openmax --recall or targeted bash to inspect";
            p.push(format!("Full dropped messages: {a} ({h})."));
        }
        p.push("The messages after this note are unchanged and continue from it. The removed messages are out of the conversation, but every edit you made is on disk as you left it: the files are the truth. Before you edit a file, look at its current state (in a project under version control, its status and its diff against where the work began show every change so far; otherwise open the file again), and do not redo work already there.".into());
        p.join(" ")
    }
    fn to_record(&self, digest: String) -> CompactionRecord {
        let (prompts, prompts_omitted) = self.shown_prompts();
        CompactionRecord {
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
pub(crate) fn notes_messages(client: &ChatClient, sent: &[Msg]) -> Vec<Msg> {
    let mut m = sent.to_vec();
    let effort = Some(client.effort_stamp());
    m.push(Msg { effort, ..Msg::user(NOTES_ASK) });
    m
}
async fn ask_notes(c: &Ctx<'_>, s: &[Msg], f: &mut bool, sp: &mut Spend) -> Opt<Notes> {
    match summarize_compaction(c, s, f, sp).await {
        Ok(notes) => Some(notes),
        Err(reason) => {
            if !c.cancelled.is_cancelled() {
                c.core.send_agent(c.session_id, AgentEvent::CompactionSkipped { reason });
            }
            None
        }
    }
}
pub(crate) async fn summarize_compaction(c: &Ctx<'_>, s: &[Msg], f: &mut bool, sp: &mut Spend) -> Res<Notes> {
    use crate::config::ReasoningEffort as E;
    let (low, mut msgs) = match c.client.low_effort_notes(s) {
        Some((cl, m)) => (Some(cl), m),
        None => (None, notes_messages(c.client, s)),
    };
    let (nc, core, sid) = (low.as_ref().unwrap_or(c.client), c.core, c.session_id);
    let tok = sum_tok(&msgs, c.estimate) + request_overhead(c.schemas);
    let est = to_real(tok, c.factor);
    if !sp.admits(est) {
        return Err("the notes request would pass the turn's token ceiling".into());
    }
    let hi_eff = low.is_none() && matches!(nc.reasoning_effort, Some(E::Medium | E::High | E::XHigh | E::Max));
    let start = if hi_eff {
        let win_room = nc.reply_bounds.1.saturating_sub(1024 + est).max(nc.reply_reserve);
        nc.reply_reserve.max(8_192).min(nc.reply_bounds.0).min(win_room)
    } else {
        nc.reply_reserve
    };
    let (mut lim, mut again, mut prev) = (sp.cap_reply(start), true, None::<Notes>);
    let (res, body) = loop {
        let mut us = Vec::new();
        let on = |d| { if let StreamDelta::Usage(u) = d { us.push(u); } };
        let out = nc.stream_chat(&msgs, lim, c.schemas, c.cancelled.clone(), on).await;
        us.into_iter().for_each(|u| sp.charge(core, sid, u));
        let r = match out {
            Ok(r) => r,
            Err(e) => {
                sp.tokens = sp.tokens.saturating_add(est + lim);
                if let Some(best) = prev { return Ok(best); }
                return Err(format!("the notes request failed: {}", crate::text::one_line(&e)));
            }
        };
        sp.record(core, sid, est, &r);
        let can = again && !c.cancelled.is_cancelled() && sp.admits(est);
        if !r.tool_calls.is_empty() && can && *f {
            (lim, again, *f) = (sp.cap_reply(lim), false, false);
            if let Some(a) = msgs.last_mut() { a.content = Some(format!("{NOTES_ASK}\n\n{NOTES_ONLY}")); }
            continue;
        }
        let body = crate::client::strip_leading_think(&r.content).unwrap_or_else(|| r.content.clone());
        let cap = (lim * 2).min(nc.reply_bounds.0).min(nc.reply_bounds.1.saturating_sub(1024 + est));
        let room = sp.cap_reply(cap);
        if r.finish_reason == "length" && can && room > lim {
            let trimmed = body.trim().replace('\r', "");
            if !trimmed.is_empty() && r.tool_calls.is_empty() { prev = Some((trimmed, true)); }
            (lim, again) = (room, false);
            continue;
        }
        break (r, body);
    };
    let fr = &res.finish_reason;
    if matches!(fr.as_str(), TRUNCATED | "cancelled") {
        return prev.ok_or_else(|| format!("the notes reply ended {fr}"));
    }
    let (cut, no_calls) = (fr == "length", res.tool_calls.is_empty());
    let mut sum = body;
    if sum.trim().is_empty() && !cut && no_calls {
        sum = res.reasoning_content.or(res.reasoning).unwrap_or_default();
    }
    let sum = sum.trim().replace('\r', "");
    if sum.is_empty() || !no_calls {
        if let Some(best) = prev { return Ok(best); }
        let why = ["made a call", "had no text"][usize::from(no_calls)];
        return Err(format!("the notes reply {why} (finish_reason {fr})"));
    }
    Ok((sum, cut))
}
fn cap_notes(summary: &str, cut: bool, cap: usize) -> String {
    let room = cap.saturating_sub(usize::from(cut) * NOTES_CUT_MARK.len());
    let suf = ["", NOTES_CUT_MARK][usize::from(cut)];
    if summary.len() <= room {
        return format!("{summary}{suf}");
    }
    let mut nl = summary.match_indices('\n').map(|(i, _)| &summary[i + 1..]);
    let tail = nl.rfind(|s| opens_open_part(s)).filter(|t| t.len() <= room / 4).unwrap_or("");
    let r = room - tail.len() - usize::from(!tail.is_empty()) * "…\n".len();
    let head = take_note_bytes(summary, r);
    let end = head.rfind('\n').filter(|&i| i >= r / 2).unwrap_or(head.len());
    let sep = ["", "\n"][usize::from(!tail.is_empty())];
    format!("{}…{sep}{tail}{suf}", head[..end].trim_end())
}
fn opens_open_part(line: &str) -> bool {
    let l = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let hit = |k: &&str| {
        let eq = l.get(..k.len()).is_some_and(|w| w.eq_ignore_ascii_case(k));
        eq && !l[k.len()..].starts_with(char::is_alphanumeric)
    };
    ["open", "unresolved"].iter().any(hit)
}
fn user_has(m: &ChatMessage, p: &str) -> bool {
    m.role == "user" && m.content.as_deref().is_some_and(|c| c.starts_with(p))
}
pub(crate) fn is_digest_message(m: &ChatMessage) -> bool {
    user_has(m, DIGEST_PREFIX)
}
pub(crate) fn is_milestone_message(m: &ChatMessage) -> bool {
    user_has(m, MILESTONE_PREFIX)
}
pub fn is_compaction_digest(m: &ChatMessage) -> bool {
    is_digest_message(m) || is_milestone_message(m)
}
pub fn is_obs_prune_stub(m: &ChatMessage) -> bool {
    let f = |c: &str| {
        let a = c.starts_with('[') && c.contains(" output elided (~");
        let b = c.starts_with("[read_file ") && c.contains(" elided (~");
        (a && c.ends_with(" to save context; re-run if needed]"))
            || (b && c.ends_with("; re-read if needed]"))
    };
    m.role == "tool" && m.content.as_deref().is_some_and(f)
}
fn is_truncation_only_note(m: &ChatMessage) -> bool {
    let tail = |r: &str| {
        let s = r.trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit());
        s.starts_with("older tool outputs were shortened in place")
    };
    let rest = m.content.as_deref().and_then(|c| c.strip_prefix(DIGEST_PREFIX));
    is_digest_message(m) && rest.is_some_and(tail)
}
pub(crate) struct RequestSpend {
    tokens: usize,
    limit: Option<usize>,
    output_limit: Option<(usize, Arc<std::sync::atomic::AtomicUsize>)>,
}
impl RequestSpend {
    pub(crate) fn new(limit: Option<usize>) -> Self {
        Self { tokens: 0, limit, output_limit: None }
    }
    pub(crate) fn for_settings(s: &crate::config::Settings) -> Self {
        let output_limit = s.max_agent_output_tokens.clone();
        Self { tokens: 0, limit: s.max_agent_tokens, output_limit }
    }
    pub(crate) fn admits_output(&self) -> bool {
        self.output_limit.as_ref().is_none_or(|(c, s)| s.load(Relaxed) < *c)
    }
    pub(crate) fn cap_reply(&self, lim: usize) -> usize {
        self.output_limit.as_ref().map_or(lim, |(c, s)| lim.min(c.saturating_sub(s.load(Relaxed)).max(1)))
    }
    fn add_out(&self, n: usize) {
        if let Some((_, s)) = &self.output_limit {
            s.fetch_add(n, Relaxed);
        }
    }
    pub(crate) fn admits(&self, est: usize) -> bool {
        self.limit.is_none_or(|c| self.tokens.saturating_add(est) <= c) && self.admits_output()
    }
    pub(crate) fn record(&mut self, core: &Core, sid: &str, est: usize, r: &CompletionResult) {
        if let Some(u) = r.usage {
            return self.charge(core, sid, u);
        }
        let args = r.tool_calls.iter().fold(0, |a, c| a + c.function.arguments.len());
        let len = |o: &Opt<String>| o.as_ref().map_or(0, String::len);
        let out = estimate_tokens(r.content.len() + len(&r.reasoning_content) + len(&r.reasoning) + args);
        self.tokens = self.tokens.saturating_add(est.saturating_add(out));
        self.add_out(out);
    }
    pub(crate) fn charge(&mut self, core: &Core, sid: &str, u: Usage) {
        let (pt, ct, cc) = (u.prompt_tokens, u.output_tokens, u.cached_tokens);
        let tu = sessions::TokenUsage {
            ts: sessions::unix_now(),
            prompt_tokens: pt,
            completion_tokens: ct,
            cached_tokens: cc,
            cache_write_tokens: u.cache_write_tokens,
        };
        sessions::append_usage(core, sid, &tu);
        let ev = AgentEvent::Usage { prompt_tokens: pt, completion_tokens: ct, cached_tokens: cc };
        core.send_agent(sid, ev);
        self.tokens = self.tokens.saturating_add(pt.saturating_add(ct) as usize);
        self.add_out(ct as usize);
    }
}

#[derive(Clone, Copy)]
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
}

async fn trailing_note(ctx: &Ctx<'_>) -> Opt<Arc<str>> {
    ctx.core.sessions.lock().await.get(ctx.session_id).and_then(|d| d.trailing_note.clone())
}
async fn commit_compacted(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    cand: Vec<Msg>,
    arch: &[Msg],
    rec: &CompactionRecord,
    head: usize,
    emit: Opt<(usize, usize)>,
) -> Res {
    let (core, sid) = (ctx.core, ctx.session_id);
    sessions::commit_compaction(core, sid, &cand, arch, Some(rec), msgs.len(), head)?;
    if let Some(d) = core.sessions.lock().await.get_mut(sid) {
        d.persisted_count = cand.len();
    }
    *msgs = cand;
    if let Some((before, st)) = emit {
        let tokens_before = to_real(before, ctx.factor);
        let tokens_after = to_real(st + sum_tok(msgs, ctx.estimate), ctx.factor);
        let ev = AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages: rec.message_count };
        core.send_agent(sid, ev);
    }
    if let Ok(v) = serde_json::to_value(rec) {
        let fs = ctx.hooks.compaction(sid, ctx.project_root, &v, ctx.cancelled).await;
        report_hook_failures(core, sid, fs);
    }
    Ok(rec.message_count)
}
async fn flush_resume(ctx: &Ctx<'_>, msgs: &[Msg]) -> Res<()> {
    let (core, sid) = (ctx.core, ctx.session_id);
    let dirty = async || core.sessions.lock().await.get(sid).is_some_and(|d| !d.deferred_resume_edits.is_empty());
    if dirty().await && (!save_messages(core, sid, msgs, true).await || dirty().await) {
        let msg = "compaction refused: the session transcript or its replay boundaries could not be saved";
        return Err(msg.into());
    }
    Ok(())
}
pub(crate) async fn compact_messages(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    trig: usize,
    budget: usize,
    st: usize,
    force: bool,
    spend: &mut RequestSpend,
) -> Res {
    let (core, sid, est) = (ctx.core, ctx.session_id, ctx.estimate);
    let total = st + sum_tok(msgs, est);
    if (!force && total <= trig) || schemas_exceed_budget(trig, st) {
        return Ok(0);
    }
    if let Some(r) = sessions::index_diagnostic(core) {
        return Err(format!("compaction refused: {r}"));
    }
    let (slot, note) = (pinned_head(msgs), trailing_note(ctx).await);
    let sep = crate::prompt::NOTE_SEPARATOR.len();
    let room = note.as_deref().map_or(0, |n| estimate_tokens(sep + n.len()));
    if !force && schemas_exceed_budget(trig, st + room) {
        return Ok(0);
    }
    let prior = sessions::last_compaction(core, sid);
    let cap = |xs: &[String], n, c| {
        xs.iter().filter(|f| f.len() <= c).map(|f| f.len() + 2).sum::<usize>().min(n * (c + 2))
    };
    let prior_b = prior.as_ref().map_or(MAX_SUMMARY_BYTES, |p| {
        let pr_sum: usize = p.prompts.iter().map(|s| s.len() + 3).sum();
        let pr_len = pr_sum.min(MAX_DIGEST_PROMPT_BYTES) + PROMPTS_LABEL.len();
        let pr = usize::from(!p.prompts.is_empty()) * pr_len;
        cap(&p.paths, MAX_DIGEST_PATHS, MAX_DIGEST_PATH_BYTES)
            + cap(&p.tools, MAX_DIGEST_TOOLS, MAX_DIGEST_TOOL_BYTES).max(MAX_SUMMARY_BYTES)
            + pr
    });
    let arch_disp = sessions::archive_display(core, sid);
    let g = estimate_tokens(arch_disp.len() + prior_b + 100);
    let mut cand = msgs.clone();
    let Some(mut d) = prune_transcript(&mut cand, trig, ctx.keep, st + room, total + room, g, est) else {
        return Ok(0);
    };
    flush_resume(ctx, msgs).await?;
    let mut first = !ctx.waited && total <= budget;
    let end = [slot + d.message_count, msgs.len()][usize::from(total <= budget)];
    let sum = ask_notes(ctx, &msgs[..end], &mut first, spend).await;
    if sum.is_none() && !force && (first || (ctx.cancelled.is_cancelled() && total <= budget)) {
        return Ok(0);
    }
    prior.as_ref().into_iter().for_each(|p| d.absorb_prior(p));
    let cap = MAX_SUMMARY_BYTES.saturating_sub(d.prompts_room());
    let sum = sum.map(|(n, cut)| cap_notes(&n, cut, cap));
    let text = d.format(sum.as_deref(), Some(&arch_disp));
    if let Some(m) = cand.get_mut(slot).filter(|m| is_digest_message(m)) {
        *m = Msg::note(text.clone());
    }
    crate::notes::store_note(&mut cand, note.as_deref());
    let (rec, em) = (d.to_record(text), (!force).then_some((total, st)));
    commit_compacted(ctx, msgs, cand, &d.dropped, &rec, slot, em).await
}

// === Bet 1: Monotonic Two-Tier EOQ Epoch Ledger & Deterministic WorkspaceProjection ===

pub(crate) fn tier1_end(msgs: &[Msg], head: usize) -> usize {
    let mut i = head.min(msgs.len());
    while msgs.get(i).is_some_and(is_milestone_message) {
        i += 1;
    }
    i
}
fn t1_end(msgs: &[Msg]) -> usize {
    tier1_end(msgs, pinned_head(msgs).min(msgs.len()))
}
pub(crate) fn epoch_tail(ms: &[Msg], t1: usize, f: f64, est: Est<'_>) -> usize {
    tier2_tail_start(ms, t1, EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS, f, est)
}
pub(crate) fn tier2_tail_start(ms: &[Msg], t1: usize, k: usize, m: usize, f: f64, e: Est<'_>) -> usize {
    if k == 0 {
        return ms.len();
    }
    let t1 = t1.min(ms.len());
    let mut idx = (t1..ms.len()).rev().filter(|&i| ms[i].role == "assistant");
    let Some(mut at) = idx.nth(k - 1) else { return t1 };
    let max_t = real_tok(&ms[t1..], f, e) / 2;
    let (floor, mut tail) = (m.min(max_t), sum_tok(&ms[at..], e));
    while let Some(p) = idx.next().filter(|&p| p > t1 && to_real(tail, f) < floor) {
        let next = tail + sum_tok(&ms[p..at], e);
        if to_real(next, f) > max_t {
            break;
        }
        (at, tail) = (p, next);
    }
    at
}
pub(crate) fn tier2_read_tokens(ms: &[Msg], t1: usize, f: f64, est: Est<'_>) -> usize {
    let t2 = &ms[t1.min(ms.len())..];
    let mut ids = BTreeSet::new();
    for m in t2.iter().filter(|m| m.role == "assistant") {
        let calls = m.tool_calls.iter().flatten().filter(|c| c.function.name == "read_file");
        ids.extend(calls.map(|c| c.id.as_str()));
    }
    if ids.is_empty() {
        return 0;
    }
    let hit = |m: &&Msg| m.role == "tool" && m.tool_call_id.as_deref().is_some_and(|i| ids.contains(i));
    to_real(t2.iter().filter(hit).map(est).sum(), f)
}
fn eoq_cap(win: usize, la: Opt<usize>, def: usize) -> usize {
    let hc = win.saturating_mul(85) / 100;
    la.filter(|&t| t > EOQ_TIER_HEADROOM).map_or(def, |t| t - EOQ_TIER_HEADROOM).min(hc)
}
#[allow(clippy::too_many_arguments)]
fn eoq_calc(
    r: f64,
    out_cr: f64,
    re: f64,
    em: f64,
    rd: f64,
    w: usize,
    la: Opt<usize>,
    lo_cap: usize,
    hi_cap: usize,
    payback: bool,
) -> usize {
    let fin = |v: f64, lo: f64, d: f64| if v.is_finite() { v.max(lo) } else { d };
    let (r, ocr) = (fin(r, 1.0, DEFAULT_CACHE_RATIO), fin(out_cr, 1.0, DEFAULT_OUTPUT_CACHE_RATIO));
    let (re, d, rd) = (fin(re, 1_000.0, 1_000.0), fin(em, 500.0, 2_000.0), fin(rd, 0.0, 0.0));
    let k = (r - 1.0) * re + r * 0.40 * rd + 12_000.0 * ocr;
    let eoq = (2.0 * k * d).max(0.0).sqrt();
    let raw = if payback { eoq.max(k / 6.0) } else { eoq };
    let lo_cap = if w >= 512_000 { lo_cap.max(EOQ_LARGE_MIN_TOKENS) } else { lo_cap };
    let hi = eoq_cap(w, la, hi_cap);
    let lo = ((w as f64 * 0.65).floor() as usize).clamp(16_384, lo_cap).min(hi);
    (raw.round() as usize).clamp(lo, hi)
}
#[cfg(test)]
pub(crate) fn eoq_threshold(r: f64, re: f64, em: f64, rd: f64, w: usize, la: Opt<usize>) -> usize {
    let ocr = if r.is_finite() { (r.max(1.0) * 4.0).clamp(1.0, 200.0) } else { DEFAULT_OUTPUT_CACHE_RATIO };
    eoq_calc(r, ocr, re, em, rd, w, la, EOQ_MIN_TOKENS, EOQ_MAX_TOKENS, true)
}
#[derive(Default)]
pub(crate) struct EpochController {
    pub(crate) soft_spent: Opt<usize>,
    pub(crate) resets: u32,
    pub(crate) pre_edit_room: Opt<bool>,
    pub(crate) folds: u32,
    pub(crate) turns_since_fold: u32,
    pub(crate) ema_delta: f64,
    pub(crate) semantic_handoff: bool,
    pub(crate) verified_clean: bool,
    prev_tier2_tok: Opt<usize>,
}
impl EpochController {
    fn epoch_turns(&self, ms: &[Msg], t1: usize) -> u32 {
        if self.folds > 0 {
            return self.turns_since_fold;
        }
        let t2 = ms[t1.min(ms.len())..].iter().filter(|m| m.role == "assistant" && m.tool_calls.is_some()).count();
        self.turns_since_fold.max(u32::try_from(t2).unwrap_or(u32::MAX))
    }
    fn cooldown_turns(&self, win: usize) -> u32 {
        if win <= 64_000 {
            return u32::from(self.folds > 0) * (EPOCH_COOLDOWN_TURNS / 4);
        }
        if self.folds == 0 { EPOCH_FIRST_COOLDOWN_TURNS } else { EPOCH_COOLDOWN_TURNS }
    }
    fn metrics(&self, ep: &ActiveEndpoint, w: usize, ms: &[Msg], f: f64, e: Est<'_>) -> Metrics {
        let t1 = t1_end(ms);
        let tail = epoch_tail(ms, t1, f, e);
        let (act, t_tok) = (real_tok(&ms[t1..], f, e), real_tok(&ms[tail..], f, e));
        let r = ep.prices.map_or(DEFAULT_CACHE_RATIO, |p| p.cache_ratio());
        let ocr = ep.prices.map_or(DEFAULT_OUTPUT_CACHE_RATIO, |p| p.output_cache_ratio());
        let ema = [2_000.0, self.ema_delta][usize::from(self.ema_delta > 0.0)];
        let rd = tier2_read_tokens(ms, t1, f, e);
        let la = ep.prices.and_then(|p| p.long_above);
        let age = self.epoch_turns(ms, t1);
        let aged = (rd < EOQ_WORKSET_READ_TOKENS && age >= EPOCH_AGED_LOW_RD_TURNS) || age >= EPOCH_AGED_TURNS;
        let active_ws = rd >= EOQ_WORKSET_READ_TOKENS && age < EPOCH_AGED_TURNS;
        let eff_rd = if aged { 0.0 } else { rd as f64 };
        let lo_cap = if ep.context_tokens >= 512_000 {
            EOQ_LARGE_MIN_TOKENS
        } else if active_ws {
            EOQ_WORKSET_FLOOR_TOKENS
        } else {
            EOQ_MIN_TOKENS
        };
        let hi_cap = EOQ_MAX_TOKENS.min(ep.compaction_tokens);
        let base = eoq_calc(r, ocr, 1_000.0 + t_tok as f64, ema, eff_rd, w, la, lo_cap, hi_cap, !aged);
        let scale = 1.10_f64.powi(self.folds.min(32) as i32);
        let c = ((base as f64 * scale).round() as usize).min(eoq_cap(w, la, ep.compaction_tokens));
        (t1, tail, act, t_tok, c)
    }
    pub(crate) fn next_epoch_num(&self, msgs: &[Msg]) -> u32 {
        let h = pinned_head(msgs).min(msgs.len());
        let parse = |m: &Msg| {
            let s = m.content.as_deref()?.strip_prefix(MILESTONE_PREFIX)?;
            s.split([' ', '|', ']']).next()?.rsplit("..").next()?.parse::<u32>().ok()
        };
        let seen = msgs[h..tier1_end(msgs, h)].iter().filter_map(parse).max().unwrap_or(0);
        seen.max(self.folds).saturating_add(1)
    }
    fn eligible(&self, ep: &ActiveEndpoint, s: &crate::config::Settings, age: u32) -> bool {
        let cap = s.compaction_max_resets.unwrap_or(MAX_AUTO_FOLDS);
        let ok = ep.context_tokens > EPOCH_FRONTIER_WINDOW && s.compaction_tokens.is_none();
        ok && self.soft_spent.is_none() && self.folds < cap && age >= self.cooldown_turns(ep.context_tokens)
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan(
        &mut self,
        ep: &ActiveEndpoint,
        s: &crate::config::Settings,
        b: usize,
        st: usize,
        f: f64,
        r: Opt<f64>,
        ed: bool,
        forced: bool,
        ms: &[Msg],
        est: Est<'_>,
    ) -> (usize, usize, bool) {
        let keep = requested_keep(s.compaction_keep_tokens, r);
        let total = st + sum_tok(ms, est);
        let pre = *self.pre_edit_room.get_or_insert_with(|| to_real(total, f) <= ep.turn_ceiling(0, false)) && !ed;
        let ceil = ep.turn_ceiling(self.resets, pre);
        let base = compaction_trigger(b, st, ceil, keep, r, ms, est);
        let trig = self.soft_spent.map_or(base, |at| at.saturating_add((base / 4).min(keep)).max(base).min(b));
        if forced {
            return (trig, size_keep(keep, ms, est), false);
        }
        let is_cut = |c: &str| c.starts_with("[reply cut:") || c.starts_with("[empty reply:");
        let cut = ms.last().is_some_and(|m| m.harness_note && m.content.as_deref().is_some_and(is_cut));
        let win = to_real(b, f);
        let ready = total <= trig && self.turns_since_fold > 0 && !cut;
        let fold = ready && {
            let age = self.epoch_turns(ms, t1_end(ms));
            self.eligible(ep, s, age) && {
                let (t1, tail, act, tail_tok, c) = self.metrics(ep, win, ms, f, est);
                let c = if self.verified_clean { c.saturating_add(c / 2) } else { c };
                act >= c && tail > t1 && act > 0 && act.saturating_sub(tail_tok) * 2 >= act
            }
        };
        (trig, keep, fold)
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn step(
        &mut self,
        ctx: &Ctx<'_>,
        ep: &ActiveEndpoint,
        s: &crate::config::Settings,
        b: usize,
        st: usize,
        r: Opt<f64>,
        ed: bool,
        forced: Opt<String>,
        ms: &mut Vec<Msg>,
        sp: &mut RequestSpend,
        read_cache: &crate::tools::ReadCache,
    ) -> Res<(usize, usize)> {
        let is_f = forced.is_some();
        let (trig, keep, fold) = self.plan(ep, s, b, st, ctx.factor, r, ed, is_f, ms, ctx.estimate);
        let before = is_f.then(|| st + sum_tok(ms, ctx.estimate));
        let rc = CompactionCtx { keep, waited: self.soft_spent.is_some(), ..*ctx };
        let res = if fold {
            let snap = read_cache.outline_snapshot();
            let ro = tokio::task::spawn_blocking(move || snap.summarize(3_200)).await.unwrap_or_default();
            let sp_opt = self.semantic_handoff.then_some(sp);
            fold_core(&rc, ms, st, self.next_epoch_num(ms), &ro, sp_opt, None).await
        } else {
            compact_messages(&rc, ms, trig, b, st, is_f, sp).await
        };
        let dropped = match res {
            Ok(d) if d > 0 || !is_f => d,
            r => return Err(forced.or(r.err()).unwrap_or_default()),
        };
        if dropped > 0 {
            self.on_cut(is_f, fold, ms, ctx.factor, ctx.estimate);
        }
        let used = st + sum_tok(ms, ctx.estimate);
        if let Some(b) = before.filter(|_| dropped > 0) {
            let (tb, ta) = (to_real(b, ctx.factor), to_real(used, ctx.factor));
            let ev = AgentEvent::Compacted { tokens_before: tb, tokens_after: ta, compacted_messages: dropped };
            ctx.core.send_agent(ctx.session_id, ev);
        }
        if !fold && used > trig {
            self.soft_spent = Some(used);
        }
        Ok((dropped, used))
    }
    pub(crate) fn observe_round(&mut self, ms: &[Msg], f: f64, est: Est<'_>) {
        self.turns_since_fold = self.turns_since_fold.saturating_add(1);
        let act = real_tok(&ms[t1_end(ms)..], f, est);
        if let Some(prev) = self.prev_tier2_tok.filter(|&p| act > p) {
            let d = (act - prev).clamp(500, 32_000) as f64;
            let e = self.ema_delta;
            self.ema_delta = if e > 0.0 { 0.3 * d + 0.7 * e } else { d };
        }
        self.prev_tier2_tok = Some(act);
    }
    pub(crate) fn on_cut(&mut self, forced: bool, fold: bool, ms: &[Msg], f: f64, est: Est<'_>) {
        self.soft_spent = None;
        if fold {
            (self.folds, self.turns_since_fold) = (self.folds.saturating_add(1), 0);
            self.prev_tier2_tok = Some(real_tok(&ms[t1_end(ms)..], f, est));
        } else {
            self.prev_tier2_tok = None;
            self.resets = self.resets.saturating_add(u32::from(!forced));
        }
    }
}
#[derive(Default)]
pub(crate) struct WorkspaceProjection {
    pub(crate) git_state: Option<String>,
    pub(crate) git_diff: Option<String>,
    pub(crate) workspace_files: Option<String>,
    pub(crate) scratch_files: Option<String>,
    pub(crate) edited_paths: Vec<String>,
    pub(crate) read_paths: Vec<String>,
    pub(crate) read_outlines: Option<String>,
    pub(crate) last_check: Option<String>,
    pub(crate) gloss: Option<String>,
    pub(crate) semantic_handoff: Option<String>,
    pub(crate) user_inputs: Vec<String>,
}
fn clip_one_line(s: &str, max: usize) -> String {
    let f = crate::text::one_line(s);
    let t = f.trim();
    t.char_indices().nth(max).map_or_else(|| t.into(), |(i, _)| format!("{}...", &t[..i]))
}
fn cap_lines_and_bytes(text: &str, max_l: usize, max_b: usize) -> String {
    let ls: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let (mut out, mut n) = (String::new(), 0);
    for l in ls.iter().take(max_l) {
        if out.len() + l.len() + usize::from(!out.is_empty()) > max_b {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(l);
        n += 1;
    }
    if n < ls.len() {
        let suf = format!(" (+{} more)", ls.len() - n);
        if out.is_empty() {
            out.push_str(take_note_bytes(ls[0], max_b.saturating_sub(suf.len())));
        }
        out.push_str(&suf);
    }
    out
}
fn compact_diff_preview(patch: &str) -> String {
    let (mut ls, mut from, mut hunk, mut n) = (Vec::new(), None, false, 0usize);
    for l in patch.lines() {
        if l.starts_with("diff --git ") {
            (from, hunk) = (None, false);
        } else if l.starts_with("@@ ") {
            (hunk, n) = (true, 0);
            ls.push(clip_one_line(l, 140));
        } else if !hunk {
            from = l.strip_prefix("--- a/").or(from);
            if l.starts_with("+++ b/") {
                ls.push(clip_one_line(l, 120));
            } else if let Some(p) = (l == "+++ /dev/null").then(|| from.take()).flatten() {
                ls.push(clip_one_line(&format!("--- a/{p} (deleted)"), 120));
            }
        } else if n < 4 && matches!(l.as_bytes().first(), Some(b'+' | b'-')) {
            n += 1;
            ls.push(clip_one_line(l, 120));
        }
    }
    cap_lines_and_bytes(&ls.join("\n"), 48, 1_800)
}
async fn git_run(root: &Path, args: &str, cap: u64, dur: Duration) -> Opt<String> {
    use tokio::io::AsyncReadExt as _;
    let a: Vec<&str> = args.split(' ').collect();
    let mut cmd = tokio::process::Command::from(git_cmd(root, &a));
    let mut ch = cmd.stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().ok()?;
    let mut out = ch.stdout.take()?.take(cap);
    let read = async move {
        let mut buf = Vec::new();
        out.read_to_end(&mut buf).await.ok()?;
        drop(out);
        if buf.len() as u64 >= cap {
            let _ = ch.kill().await;
            return Some(buf);
        }
        ch.wait().await.ok()?.success().then_some(buf)
    };
    let buf = tokio::time::timeout(dur, read).await.ok()??;
    Some(String::from_utf8_lossy(&buf).into_owned())
}
async fn git_workspace_summary(root: &Path) -> Opt<(String, Opt<String>)> {
    let (t, pt) = (PROJECTION_TIMEOUT, Duration::from_millis(300));
    let g = |a, c, d| git_run(root, a, c, d);
    let a1 = "status --short --untracked-files=normal";
    let a2 = "diff --no-color --no-ext-diff --ignore-submodules --stat";
    let a3 = "diff --no-color --no-ext-diff --ignore-submodules -p -U0";
    let (st, stat, patch) = tokio::join!(g(a1, 65_536, t), g(a2, 65_536, t), g(a3, 262_144, pt));
    let s = cap_lines_and_bytes(&st?, 14, 450);
    let d = cap_lines_and_bytes(stat.as_deref().unwrap_or(""), 14, 550);
    let p = compact_diff_preview(patch.as_deref().unwrap_or(""));
    let state = match (s.is_empty(), d.is_empty()) {
        (true, true) => "git working tree clean".into(),
        (false, true) => format!("status:\n{s}"),
        (true, false) => format!("diff --stat:\n{d}"),
        (false, false) => format!("status:\n{s}\ndiff --stat:\n{d}"),
    };
    Some((state, (!p.is_empty()).then_some(p)))
}

fn fmt_bytes(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=102_399 => format!("{:.1} KB", n as f64 / 1024.0),
        102_400..=1_048_575 => format!("{} KB", n / 1024),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}
fn scratch_ok(m: &std::fs::Metadata, dir: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ok = m.uid() == unsafe { libc::geteuid() };
        ok && (!dir || (m.file_type().is_dir() && (m.mode() & 0o002) == 0))
    }
    #[cfg(not(unix))]
    { !dir || m.file_type().is_dir() }
}
fn collect_recent_files(root: &Path, dl: Instant, only_euid: bool) -> Vec<FileEnt> {
    const SKIP: &str = ".git|node_modules|target|__pycache__|.venv|venv|build|dist";
    let mut q = VecDeque::from([(root.to_path_buf(), String::new(), 0usize)]);
    let (mut out, mut n) = (Vec::new(), 0usize);
    while let Some((dir, pre, d)) = q.pop_front() {
        let rd = (n < 256 && Instant::now() < dl).then(|| std::fs::read_dir(&dir).ok()).flatten();
        for e in rd.into_iter().flatten().flatten() {
            if n >= 256 || (n & 15 == 0 && Instant::now() >= dl) { break; }
            n += 1;
            let ft = e.file_type().ok();
            if ft.is_some_and(|t| t.is_symlink() || (!t.is_dir() && !t.is_file())) { continue; }
            let nm = e.file_name().to_string_lossy().into_owned();
            let dir_ok = d < 3 && !SKIP.split('|').any(|s| s == nm);
            if ft.is_some_and(|t| t.is_dir()) && !dir_ok { continue; }
            let (p, sep) = (e.path(), ["", "/"][usize::from(!pre.is_empty())]);
            let rel = format!("{pre}{sep}{nm}");
            if !only_euid && ft.is_some_and(|t| t.is_dir()) { q.push_back((p, rel, d + 1)); continue; }
            if let Some(m) = std::fs::symlink_metadata(&p).ok().filter(|m| !only_euid || scratch_ok(m, false)) {
                let t = m.file_type();
                if !t.is_symlink() && t.is_dir() && dir_ok { q.push_back((p, rel, d + 1)); }
                else if !t.is_symlink() && t.is_file() { out.push((m.modified().unwrap_or(UNIX_EPOCH), rel, m.len())); }
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    out
}
fn fmt_inventory(pre: &str, items: &[FileEnt], max_f: usize, max_b: usize) -> Opt<String> {
    if items.is_empty() || pre.len() >= max_b {
        return None;
    }
    let (mut out, mut k) = (pre.to_string(), 0usize);
    for (_, rel, sz) in items.iter().take(max_f) {
        let lbl = clip_one_line(rel, 80);
        let ent = format!("{} ({})", take_note_bytes(&lbl, 80), fmt_bytes(*sz));
        let sep = ["", ", "][usize::from(k > 0)];
        if out.len() + sep.len() + ent.len() > max_b {
            break;
        }
        out.push_str(sep);
        out.push_str(&ent);
        k += 1;
    }
    let suf = (items.len() > k).then(|| format!(" (+{} more)", items.len() - k));
    if let Some(s) = suf.filter(|s| k > 0 && out.len() + s.len() <= max_b) {
        out.push_str(&s);
    }
    (k > 0).then_some(out)
}
fn default_scratch_dirs() -> Vec<PathBuf> {
    let mut raw = vec![std::env::temp_dir().join("openmax-scratch")];
    #[cfg(unix)]
    raw.push(PathBuf::from("/tmp/openmax-scratch"));
    raw
}
fn scan_non_git_workspace(root: &Path) -> Opt<String> {
    let files = collect_recent_files(root, Instant::now() + Duration::from_millis(250), false);
    fmt_inventory("", &files, 15, 600)
}
fn scan_scratch_dirs(dirs: &[PathBuf]) -> Opt<String> {
    let dl = Instant::now() + Duration::from_millis(250);
    let (mut seen, mut gs) = (Vec::new(), Vec::new());
    let is_dir = |d: &&PathBuf| std::fs::symlink_metadata(d).is_ok_and(|m| scratch_ok(&m, true));
    for d in dirs.iter().filter(is_dir) {
        let c = d.canonicalize().unwrap_or_else(|_| d.clone());
        if !seen.contains(&c) {
            seen.push(c);
            let fs = collect_recent_files(d, dl, true);
            if !fs.is_empty() {
                gs.push((clip_one_line(&d.display().to_string(), 120), fs));
            }
        }
    }
    let mut all = Vec::new();
    for (d, fs) in &gs {
        all.extend(fs.iter().map(|(t, r, s)| (*t, format!("{d}/{r}"), *s)));
    }
    all.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    match gs.as_slice() {
        [] => None,
        [(d, fs)] => fmt_inventory(&format!("Scratch ({d}): "), fs, 12, 400),
        _ => fmt_inventory("Scratch: ", &all, 12, 400),
    }
}
async fn run_scan<F: FnOnce() -> Opt<String> + Send + 'static>(f: F) -> Opt<String> {
    let task = tokio::task::spawn_blocking(f);
    tokio::time::timeout(PROJECTION_TIMEOUT, task).await.ok()?.ok()?
}
fn read_file_path_label(v: &Value) -> Opt<String> {
    let mut out = clip_one_line(v["path"].as_str().or_else(|| v["file"].as_str())?, 100);
    if out.is_empty() {
        return None;
    }
    if let Ok(Some(rs)) = crate::tools::parse_read_ranges(v) {
        for (i, &(s, e)) in rs.iter().take(2).enumerate() {
            let _ = write!(out, "{}{s}", if i == 0 { " L" } else { "," });
            if e != s {
                let _ = write!(out, "-{e}");
            }
        }
        if rs.len() > 2 {
            out.push_str(",...");
        }
    } else {
        let o = crate::tools::arg(v, "offset", Value::as_u64).map(|o| o.max(1));
        let l = crate::tools::arg(v, "limit", Value::as_u64).filter(|&l| l > 0);
        let _ = match (o, l) {
            (Some(o), Some(l)) => write!(out, " L{o}-{}", o.saturating_add(l - 1)),
            (Some(o), None) => write!(out, " L{o}+"),
            (None, Some(l)) => write!(out, " L1-{l}"),
            _ => Ok(()),
        };
    }
    Some(out)
}
fn read_file_path_labels(v: &Value) -> Vec<String> {
    let mut ls: Vec<String> = read_file_path_label(v).into_iter().collect();
    let items: Opt<Vec<Value>> = match &v["files"] {
        Value::Array(a) => Some(a.clone()),
        Value::String(t) => serde_json::from_str(t).ok(),
        _ => None,
    };
    for item in items.into_iter().flatten() {
        ls.extend(match &item {
            Value::String(s) => Some(clip_one_line(s, 100)).filter(|c| !c.is_empty()),
            Value::Object(_) => read_file_path_label(&item),
            _ => None,
        });
    }
    ls
}
fn push_unique(xs: &mut Vec<String>, item: String, cap: usize) {
    if item.is_empty() {
        return;
    }
    xs.retain(|x| x != &item);
    xs.push(item);
    if xs.len() > cap {
        xs.remove(0);
    }
}
pub(crate) fn git_subcommand<'a>(r: &[&'a str]) -> Opt<&'a str> {
    const VAL: &str = "-C|-c|--git-dir|--work-tree|--namespace|--config-env|--super-prefix";
    let mut i = 0;
    while let Some(&w) = r.get(i) {
        if w == "--" { return None; }
        if VAL.split('|').any(|f| f == w) { i += 2; continue; }
        if w.starts_with('-') { i += 1; continue; }
        return Some(w);
    }
    None
}
pub(crate) fn is_quiet_grep(r: &[&str]) -> bool {
    r.iter()
        .take_while(|&&f| f != "--")
        .any(|&f| f == "--quiet" || f == "--silent" || (f.starts_with('-') && !f.starts_with("--") && f.contains('q')))
}
pub(crate) fn is_trivial_inspect_bash(cmd: &str) -> bool {
    const INS: &str = "ls|stat|cat|head|tail|wc|pwd|echo|printf|find|nl|less|more|file|which";
    const F_WR: &str = "-exec|-execdir|-ok|-okdir|-delete|-fprint|-fprint0|-fprintf|-fls";
    let t = cmd.trim();
    if t.is_empty() || t.contains("$(") || t.contains('`') || t.contains("<<") || t.contains('>') || t.contains("<(") {
        return false;
    }
    let id = |k: &str| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let is_kv = |w: &str| w.split_once('=').is_some_and(|(k, _)| id(k));
    let env = |w: &&str| matches!(*w, "env" | "command") || is_kv(w);
    let has = |r: &[&str], p: &str| r.iter().any(|w| p.split('|').any(|x| x == *w));
    let out = |w: &&str| *w == "--output" || w.starts_with("--output=");
    let ip = |w: &&str| {
        w.strip_prefix('-')
            .is_some_and(|f| f.starts_with("-in-place") || (!f.starts_with('-') && f.contains('i')))
    };
    let seg_ok = |seg: &str| {
        let a: Vec<&str> = seg.split_whitespace().skip_while(env).collect();
        let r = a.get(1..).unwrap_or(&[]);
        match a.first().map(|x| x.rsplit('/').next().unwrap_or(x)) {
            Some("git") => !r.iter().any(out) && git_subcommand(r).is_some_and(|s| has(&[s], "status|diff|log|show|grep")),
            Some("find") => !has(r, F_WR),
            Some("sed") => has(r, "-n|--quiet|--silent") && !r.iter().any(ip),
            Some("grep" | "egrep" | "fgrep" | "rg") => !is_quiet_grep(r),
            Some(p) => INS.split('|').any(|i| i == p),
            None => false,
        }
    };
    let segs = t.split([';', '\n', '|', '&']).map(str::trim);
    let mut segs = segs.filter(|s| !s.is_empty() && !s.starts_with('#'));
    segs.next().is_some_and(seg_ok) && segs.all(seg_ok)
}
fn format_bash_outcome(cmd: &str, content: &str) -> String {
    const WRAP: &str = "exit code |killed by signal |[middle of output truncated|[start of output truncated|[output truncated|[… |[openmax:|[note:|[harness:|[checkpoint ";
    let is_hdr = |l: &str| ["exit code ", "killed by signal ", "command timed out"].iter().any(|p| l.starts_with(p));
    let s = content.strip_prefix("Error: ").unwrap_or(content);
    let fail = content.starts_with("Error: ") || (is_hdr(s) && !s.starts_with("exit code 0"));
    let c = clip_one_line(cmd, 120);
    if !fail {
        return format!("`{c}` -> exit 0");
    }
    let st = s.lines().next().map(str::trim).filter(|l| is_hdr(l)).unwrap_or("failed");
    let skip = |l: &str| l.is_empty() || matches!(l, "[stderr]" | "(no output)");
    let keep = |l: &&str| !skip(l) && !WRAP.split('|').any(|p| l.starts_with(p));
    let mut tail: Vec<_> = s.lines().map(str::trim).filter(keep).rev().take(3).collect();
    if tail.is_empty() {
        return format!("`{c}` -> {st}");
    }
    tail.reverse();
    format!("`{c}` -> {st}: {}", clip_one_line(&tail.join(" | "), 260))
}
fn extract_model_gloss(dropped: &[Msg]) -> Opt<String> {
    let clean = |m: &Msg| -> Opt<String> {
        let raw = (m.role == "assistant").then_some(m.content.as_deref()?)?;
        let body = crate::client::strip_leading_think(raw).unwrap_or_else(|| raw.into());
        let ls: Vec<_> = body.lines().map(str::trim).filter(|l| !l.is_empty()).take(4).collect();
        (!ls.is_empty()).then(|| take_note_bytes(&ls.join("\n"), 500).into())
    };
    dropped.iter().rev().find_map(clean)
}
impl WorkspaceProjection {
    pub(crate) async fn build(root: &Path, dropped: &[Msg], outlines: &str) -> Self {
        const UNRUN: &str = "Not run:|Skipped:|The user cancelled|This session is read-only|blocked|denied";
        let scratch = run_scan(|| scan_scratch_dirs(&default_scratch_dirs()));
        let (git, scratch_files) = tokio::join!(git_workspace_summary(root), scratch);
        let (git_state, git_diff) = git.map_or((None, None), |(s, d)| (Some(s), d));
        let r = root.to_path_buf();
        let workspace_files = match git_state {
            None => run_scan(move || scan_non_git_workspace(&r)).await,
            Some(_) => None,
        };
        let ro = outlines.trim();
        let mut p = Self {
            git_state,
            git_diff,
            workspace_files,
            scratch_files,
            read_outlines: (!ro.is_empty()).then(|| ro.into()),
            gloss: extract_model_gloss(dropped),
            ..Self::default()
        };
        let (mut pend, mut last_v, mut last_any) = (HashMap::<&str, (String, bool)>::new(), None, None);
        for msg in dropped {
            if msg.role == "user" && !msg.harness_note {
                let t = msg.content.as_deref().map_or("", str::trim);
                if !t.is_empty() {
                    push_unique(&mut p.user_inputs, clip_one_line(t, 180), 4);
                }
            } else if msg.role == "assistant" {
                for c in msg.tool_calls.iter().flatten() {
                    let Ok(v) = serde_json::from_str::<Value>(&c.function.arguments) else { continue };
                    match c.function.name.as_str() {
                        "edit_file" | "write_file" => {
                            for ep in crate::tools::edit_target_paths(&v) {
                                push_unique(&mut p.edited_paths, clip_one_line(&ep, 120), 16);
                            }
                            if let Some(vc) = crate::tools::verify_command(&v) {
                                pend.insert(&c.id, (vc.into(), true));
                            }
                        }
                        "read_file" => {
                            for l in read_file_path_labels(&v) {
                                push_unique(&mut p.read_paths, l, 16);
                            }
                        }
                        "bash" => {
                            let cs = crate::tools::bash_commands_for_notes(&v);
                            if !cs.is_empty() {
                                pend.insert(&c.id, (cs.join(" && "), false));
                            }
                        }
                        _ => {}
                    }
                }
            } else if msg.role == "tool" {
                let id = msg.tool_call_id.as_deref();
                let Some((cmd, is_v)) = id.and_then(|id| pend.remove(id)) else { continue };
                let body = msg.content.as_deref().unwrap_or("");
                if UNRUN.split('|').any(|k| body.trim_start().starts_with(k)) {
                    continue;
                }
                if is_v {
                    if let Some((_, r)) = body.rsplit_once("\n[verify ") {
                        if let Some(out) = r.strip_prefix("exit 0]\n") {
                            last_v = Some(format_bash_outcome(&cmd, out));
                        } else if !r.starts_with("skipped:") {
                            last_v = Some(format_bash_outcome(&cmd, &format!("Error: {r}")));
                        }
                    }
                } else {
                    let f = format_bash_outcome(&cmd, body);
                    if !is_trivial_inspect_bash(&cmd) {
                        last_v = Some(f.clone());
                    }
                    last_any = Some(f);
                }
            }
        }
        p.last_check = last_v.or(last_any);
        p
    }
    pub(crate) fn format(&self, num: u32, msgs: usize, tok: usize, arch: &str) -> String {
        let hdr = format!("{MILESTONE_PREFIX}{num} | folded {msgs} msgs (~{tok} tok)]");
        let mut ls = vec![hdr];
        let (ed, rd, ui) = (&self.edited_paths, &self.read_paths, &self.user_inputs);
        if let Some(g) = &self.git_state {
            ls.push(format!("Workspace ({g})"));
        } else {
            let m = (!ed.is_empty()).then(|| format!("Workspace (modified): {}", ed.join(", ")));
            ls.extend(m);
            let wf = self.workspace_files.as_deref();
            ls.extend(wf.map(|w| format!("Workspace files: {w}")));
        }
        ls.extend(self.scratch_files.iter().cloned());
        let mut diff_at = ls.len();
        let mut ps = Vec::new();
        ps.extend((!ed.is_empty()).then(|| format!("edited=[{}]", ed.join(", "))));
        ps.extend((!rd.is_empty()).then(|| format!("read=[{}]", rd.join(", "))));
        let p_s = (!ps.is_empty()).then(|| clip_one_line(&format!("Paths: {}", ps.join("; ")), 1_000));
        ls.extend(p_s);
        let ro = self.read_outlines.as_deref();
        ls.extend(ro.map(|o| format!("Outlines:\n{}", cap_notes(o, false, 3_200))));
        ls.extend(self.last_check.as_deref().map(|c| format!("Last check: {c}")));
        ls.extend((!ui.is_empty()).then(|| format!("User inputs: {}", ui.join(" | "))));
        let tail = "files on disk are the truth; use openmax --recall to inspect";
        ls.push(format!("Archive: {arch} ({tail})."));
        let used = |xs: &[String]| xs.iter().map(|s| s.len() + 1).sum::<usize>();
        let sh = self.semantic_handoff.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let room = MAX_MILESTONE_BYTES.saturating_sub(used(&ls) + 16);
        let sum = sh
            .filter(|_| room >= 128)
            .map(|s| (s, MAX_EPOCH_SUMMARY_BYTES))
            .or_else(|| self.gloss.as_deref().filter(|_| room >= 64).map(|g| (g, 500)));
        if let Some((s, hi)) = sum {
            ls.insert(1, format!("Summary:\n{}", cap_notes(s, false, room.min(hi))));
            diff_at += 1;
        }
        if let Some(diff) = &self.git_diff {
            let room = MAX_MILESTONE_BYTES.saturating_sub(used(&ls) + 38).min(1_800);
            if room >= 64 {
                let body = cap_lines_and_bytes(diff, 48, room);
                ls.insert(diff_at, format!("Active diff:\n{body}"));
            }
        }
        let j = crate::prompt::defuse_note_header(&ls.join("\n")).into_owned();
        if j.len() > MAX_MILESTONE_BYTES {
            return format!("{}…", take_note_bytes(&j, MAX_MILESTONE_BYTES - 3));
        }
        j
    }
}
fn rollup_milestones(old: &[Msg], archive: &str) -> Msg {
    fn tag(m: Opt<&Msg>) -> Opt<&str> {
        let s = m?.content.as_deref()?.strip_prefix(MILESTONE_PREFIX)?;
        s.split([' ', '|']).next()
    }
    let a = tag(old.first()).and_then(|t| t.split("..").next()).unwrap_or("1");
    let b = tag(old.last()).and_then(|t| t.rsplit("..").next()).unwrap_or("?");
    let want = |l: &&str| ["Paths:", "Last check:", "User inputs:"].iter().any(|p| l.starts_with(p));
    let ls = old.iter().filter_map(|m| m.content.as_deref()).flat_map(str::lines);
    let kept: Vec<String> = ls.filter(want).map(|l| clip_one_line(l, 180)).collect();
    let body = cap_lines_and_bytes(&kept.join("\n"), 12, 1_400);
    let (n, sep) = (old.len(), ["", "\n"][usize::from(!body.is_empty())]);
    let s = format!("{MILESTONE_PREFIX}{a}..{b} | rolled up {n} epochs]{sep}{body}\nArchive: {archive}");
    Msg::note(s)
}
fn is_collapsed_unchanged(seg: &str) -> bool {
    let line = seg.trim_end_matches(['\r', '\n']);
    line.strip_prefix("[lines ")
        .and_then(|s| s.strip_suffix(']'))
        .and_then(|s| s.split_once(" unchanged"))
        .is_some_and(|(r, t)| {
            (t.is_empty() || t == " since earlier read")
                && r.split_once('-').is_some_and(|(a, b)| {
                    !a.is_empty() && !b.is_empty() && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
                })
        })
}
pub(crate) fn scrub_dangling_unchanged(m: &mut Msg) {
    let pre = crate::tools::UNCHANGED_READ_PREFIX;
    let Some(c) = (m.role == "tool").then_some(m.content.as_deref()).flatten().filter(|c| c.contains(pre) || c.contains("[lines ")) else { return };
    let (mut out, mut hit) = (String::with_capacity(c.len()), false);
    for seg in c.split_inclusive('\n') {
        if seg.starts_with(pre) || is_collapsed_unchanged(seg) {
            out.push_str(ARCHIVED_READ_STUB);
            if seg.ends_with('\n') { out.push('\n'); }
            hit = true;
        } else {
            out.push_str(seg);
        }
    }
    if hit { m.content = Some(out); }
}
pub(crate) async fn fold_core(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    st: usize,
    num: u32,
    outlines: &str,
    spend: Opt<&mut Spend>,
    handoff: Opt<&str>,
) -> Res {
    if ctx.cancelled.is_cancelled() {
        return Ok(0);
    }
    if let Some(r) = sessions::index_diagnostic(ctx.core) {
        return Err(format!("compaction refused: {r}"));
    }
    let head = pinned_head(msgs).min(msgs.len());
    let t1_at = tier1_end(msgs, head);
    let tail_at = epoch_tail(msgs, t1_at, ctx.factor, ctx.estimate);
    if tail_at <= t1_at {
        return Ok(0);
    }
    flush_resume(ctx, msgs).await?;
    let mut owned = handoff.map(str::to_owned);
    if let Some(sp) = spend {
        let got = ask_notes(ctx, msgs, &mut false, sp).await;
        owned = got.map(|(n, c)| cap_notes(&n, c, MAX_EPOCH_SUMMARY_BYTES));
        if ctx.cancelled.is_cancelled() {
            return Ok(0);
        }
    }
    let before = st + sum_tok(msgs, ctx.estimate);
    let (dropped, tail) = (&msgs[t1_at..tail_at], &msgs[tail_at..]);
    let rest_idx = (!tail.iter().any(|m| m.effort.is_some()))
        .then(|| dropped.iter().rposition(|m| m.effort.is_some()))
        .flatten();
    let actual: Vec<Msg> = dropped
        .iter()
        .enumerate()
        .filter(|&(i, _)| rest_idx != Some(i))
        .map(|(_, m)| m.clone())
        .collect();
    if actual.is_empty() {
        return Ok(0);
    }
    let arch_path = sessions::archive_display(ctx.core, ctx.session_id);
    let drop_tok = to_real(sum_tok(&actual, ctx.estimate), ctx.factor);
    let mut proj = WorkspaceProjection::build(ctx.project_root, &actual, outlines).await;
    proj.semantic_handoff = owned;
    let text = proj.format(num, actual.len(), drop_tok, &arch_path);
    let ms = Msg::note(text.clone());
    let mut d = CompactionDigest::default();
    actual.iter().for_each(|m| d.record_message(m));
    let t1 = &msgs[head..t1_at];
    let (mut cand, mut arch) = (Vec::new(), Vec::new());
    cand.extend_from_slice(&msgs[..head]);
    let ms_tok = (ctx.estimate)(&ms);
    let over = |s: &[Msg], ex: usize| {
        to_real(sum_tok(s, ctx.estimate) + ex, ctx.factor) > TIER1_TOKEN_CAP
    };
    if t1.len() >= 2 && over(t1, ms_tok) {
        let (mut n, mut roll) = (2usize, rollup_milestones(&t1[..2], &arch_path));
        while n < t1.len() && over(&t1[n..], (ctx.estimate)(&roll) + ms_tok) {
            n += 1;
            roll = rollup_milestones(&t1[..n], &arch_path);
        }
        arch.extend_from_slice(&t1[..n]);
        cand.push(roll);
        cand.extend_from_slice(&t1[n..]);
    } else {
        cand.extend_from_slice(t1);
    }
    let commit_head = cand.len();
    cand.push(ms);
    arch.extend_from_slice(&actual);
    cand.extend(rest_idx.map(|i| dropped[i].clone()));
    let tail_start = cand.len();
    cand.extend_from_slice(tail);
    cand[tail_start..].iter_mut().for_each(scrub_dangling_unchanged);
    crate::notes::store_note(&mut cand, trailing_note(ctx).await.as_deref());
    let (rec, em) = (d.to_record(text), Some((before, st)));
    commit_compacted(ctx, msgs, cand, &arch, &rec, commit_head, em).await
}
pub(crate) fn request_overhead(s: &str) -> usize {
    estimate_tokens(s.len())
}
pub(crate) fn pinned_head(msgs: &[Msg]) -> usize {
    let plain = |m: &Msg| m.role == "user" && !is_compaction_digest(m);
    let mut h = 1;
    while let Some(m) = msgs.get(h) {
        if !plain(m) && !(is_truncation_only_note(m) && msgs.get(h + 1).is_some_and(plain)) {
            break;
        }
        h += 1;
    }
    h.max(2)
}
fn protected_tail_start(msgs: &[Msg], head: usize) -> usize {
    let t = msgs.len().saturating_sub(3).max(head);
    if msgs.get(t).is_none_or(|m| m.role != "tool") {
        return t;
    }
    let call = |&i: &usize| msgs[i].role == "assistant" && msgs[i].tool_calls.is_some();
    (head..t).rev().find(|&i| msgs[i].role != "tool").filter(call).unwrap_or(t)
}
pub(crate) fn cut_target(b: usize, k: usize, st: usize, ms: &[Msg], e: Est<'_>) -> usize {
    (st + sum_tok(&ms[..pinned_head(ms).min(ms.len())], e) + (b / 4).min(k)).min(b)
}
pub(crate) fn size_keep(k: usize, ms: &[Msg], est: Est<'_>) -> usize {
    k.min(sum_tok(&ms[pinned_head(ms).min(ms.len())..], est) / 2)
}
#[derive(Default)]
pub(crate) struct SizeSteps {
    step: u8,
    resends: u32,
    pub(crate) cut: Opt<String>,
}
impl SizeSteps {
    pub(crate) fn next(&mut self, ms: &mut [Msg], r: &str) -> Opt<(AgentEvent, bool)> {
        let (step, done) = if self.step < 1 && drop_images(ms, r, true) {
            (1, "each image from before the latest reply is now a line")
        } else if self.step < 2 && drop_images(ms, r, false) {
            (2, "each image a tool just returned is now a line")
        } else if self.resends < 5 {
            (3, "the history is cut")
        } else {
            return None;
        };
        (self.step, self.resends) = (step, self.resends + 1);
        if step == 3 {
            self.cut = Some(r.into());
        }
        let reason = format!("the provider refused the request for its size ({r}); {done}");
        let ev = AgentEvent::Retry { attempt: self.resends + 1, max_attempts: 6, reason };
        Some((ev, step < 3))
    }
}
fn after_last_assistant(msgs: &[Msg]) -> usize {
    msgs.iter().rposition(|m| m.role == "assistant").map_or(0, |i| i + 1)
}
pub(crate) fn drop_images(msgs: &mut [Msg], refusal: &str, older: bool) -> bool {
    let at = after_last_assistant(msgs);
    let reason = crate::client::truncate(refusal.split_once(": ").map_or(refusal, |(_, s)| s), 200);
    let lead = ["the provider refused it", "the provider refused a request this large"][usize::from(older)];
    let why = format!("{lead}: {reason}");
    let (a, b) = msgs.split_at_mut(at);
    let slice = if older { a } else { b };
    let mut dropped = false;
    for m in slice.iter_mut().filter(|m| m.role == "tool" && m.images.is_some()) {
        dropped = true;
        images_as_lines(m, &why);
    }
    dropped
}
fn images_as_lines(m: &mut Msg, why: &str) {
    let out = m.content.get_or_insert_with(String::new);
    for (n, img) in m.images.take().into_iter().flatten().enumerate() {
        let pad = img.data.bytes().rev().take_while(|&c| c == b'=').count();
        let (b, idx) = ((img.data.len() / 4 * 3).saturating_sub(pad), n + 1);
        let line = format!("\n[image {idx} of this result ({b} bytes) not shown: {why}]");
        out.push_str(&line);
    }
}
pub(crate) fn image_bytes(msgs: &[Msg]) -> usize {
    msgs.iter().flat_map(|m| m.images.iter().flatten()).map(|i| i.data.len()).sum()
}
pub(crate) async fn bound_session_images(core: &Core, sid: &str, ms: &mut [Msg], cap: Opt<usize>) {
    let mut ss = core.sessions.lock().await;
    let Some(data) = ss.get_mut(sid) else { return };
    let b = data.image_bytes.unwrap_or(usize::MAX).min(cap.unwrap_or(IMAGE_BYTES));
    let (at, mut left, mut n) = (after_last_assistant(ms), image_bytes(ms), 0);
    let why = format!("a request carries at most {b} bytes of images, the oldest going first; read the file again to see it");
    for m in ms[..at].iter_mut().filter(|m| m.role == "tool" && m.images.is_some()) {
        if left <= b / 2 || (n == 0 && left <= b) {
            break;
        }
        left -= image_bytes(std::slice::from_ref(m));
        n += m.images.as_ref().map_or(0, Vec::len);
        images_as_lines(m, &why);
    }
    if n > 0 {
        data.persisted_count = sessions::PERSISTED_STALE;
        drop(ss);
        let suf = "older images are now lines: the images a request carries passed";
        let ev = AgentEvent::HarnessNote { call_id: String::new(), text: format!("{n} {suf} {b} bytes") };
        core.send_agent(sid, ev);
    }
}
pub(crate) async fn learn_image_bytes(core: &Core, sid: &str, msgs: &[Msg]) {
    let n = image_bytes(msgs);
    if let Some(d) = core.sessions.lock().await.get_mut(sid).filter(|_| n > 0) {
        d.image_bytes = Some(d.image_bytes.unwrap_or(usize::MAX).min(n / 2));
    }
}
fn restored_prompt<'a>(kept: &[Msg], drop: &'a [Msg]) -> Opt<&'a Msg> {
    let has = |m: &Msg| m.effort.is_some();
    (!kept.iter().any(has)).then(|| drop.iter().rev().find(|m| has(m))).flatten()
}
pub(crate) fn schemas_exceed_budget(b: usize, s: usize) -> bool {
    s >= b
}
pub(crate) fn schemas_outgrow_budget(b: usize, s: usize) -> bool {
    s >= b * PRUNE_TARGET_PCT / 100
}
pub(crate) fn requested_trigger(req: usize, r: Opt<f64>, b: usize) -> usize {
    to_estimate(req.max(COMPACTION_TOKENS_FLOOR), token_factor(r)).min(b)
}
pub(crate) fn requested_keep(req: Opt<usize>, r: Opt<f64>) -> usize {
    let f = token_factor(r);
    req.map_or(KEEP_RECENT_TOKENS, |k| to_estimate(k.max(COMPACTION_KEEP_FLOOR), f))
}
pub(crate) fn turn_ceiling(cfg: usize, win: usize, resets: u32, pre: bool) -> usize {
    let (def, base) = (win.saturating_mul(4) / 5, cfg.max(COMPACTION_TOKENS_FLOOR));
    let shift = (resets + u32::from(pre && resets == 0)).min(16);
    base.saturating_mul(1usize << shift).min(def.max(base))
}
pub(crate) fn compaction_trigger(
    b: usize,
    st: usize,
    ceil: usize,
    k: usize,
    r: Opt<f64>,
    ms: &[Msg],
    est: Est<'_>,
) -> usize {
    let trig = requested_trigger(ceil, r, b);
    if trig == b || schemas_outgrow_budget(trig, st) {
        return b;
    }
    let h = pinned_head(ms).min(ms.len());
    let t = protected_tail_start(ms, h);
    let kept = ms[..h].iter().chain(&ms[t..]).chain(restored_prompt(&ms[t..], &ms[h..t]));
    let min_tok: usize = st + DIGEST_NOTE_ALLOWANCE_TOKENS + kept.map(est).sum::<usize>();
    let ok = cut_target(trig, k.max(KEEP_RECENT_TOKENS), st, ms, est) >= min_tok;
    [b, trig][usize::from(ok)]
}
pub(crate) fn over_budget_error_context(used: usize, st: usize, b: usize, ctx: usize) -> String {
    format!("this request was over budget before it was sent: ~{used} tokens ({st} of them frozen tool schemas, re-sent every request) against a send budget of {b} (context_tokens {ctx} minus response headroom). if the provider refused it for length: uninstall tools (`openmax --spec usage` ranks what each costs) and /reload, or raise context_tokens to what the endpoint really serves")
}
pub(crate) fn updated_prompt_ratio(prev: Opt<f64>, r: &CompletionResult, est: usize) -> Opt<f64> {
    let done = !matches!(r.finish_reason.as_str(), TRUNCATED | "cancelled");
    let ok = |u: Usage| {
        let ratio = u.prompt_tokens as f64 / est as f64;
        let low = ratio >= 0.25 && done && u.cached_tokens.is_none_or(|c| c <= u.prompt_tokens);
        (ratio >= 1.0 || low).then_some(ratio)
    };
    r.usage.filter(|u| u.prompt_tokens > 0 && est > 0).and_then(ok).or(prev.filter(|&x| x >= 0.25))
}
pub(crate) fn refusal_ratio(msg: &str, est: usize, fits: usize, factor: f64) -> Opt<f64> {
    refused_for_length(msg).then(|| counted_prompt_ratio(est, fits, factor)).flatten()
}
pub(crate) fn counted_prompt_ratio(est: usize, input: usize, factor: f64) -> Opt<f64> {
    let r = input as f64 / est as f64;
    (r > factor && r <= MAX_TOKEN_FACTOR).then_some(r)
}
pub(crate) fn counted_reply_room(msg: &str, lim: usize, sends: bool) -> Opt<(usize, usize)> {
    if !sends {
        return None;
    }
    let (_, c) = msg.strip_prefix("backend returned 400 ")?.split_once("maximum context length of ")?;
    let (w, c) = c.split_once(" tokens. You requested a total of ")?;
    let (t, c) = c.split_once(" tokens: ")?;
    let (i, c) = c.split_once(" tokens from the input messages and ")?;
    let (a, _) = c.split_once(" tokens for the completion")?;
    let p = |s: &str| s.parse::<usize>().ok();
    let (w, t, i, a) = (p(w)?, p(t)?, p(i)?, p(a)?);
    let room = w.checked_sub(i)?.checked_sub(256)?;
    let ok = a == lim && i.checked_add(a) == Some(t) && t > w && (1024..lim).contains(&room);
    ok.then_some((i, room))
}
pub fn refused_for_length(msg: &str) -> bool {
    const P: &str = "context length|context_length|context size|context window|context limit|prompt is too long|maximum model length|maximum prompt length|input token count|reduce the length of the messages";
    let lo = msg.to_ascii_lowercase();
    P.split('|').any(|p| lo.contains(p))
}
pub(crate) fn route_ratio(s: Opt<&(String, f64)>, origin: &str) -> Opt<f64> {
    s.filter(|(by, _)| by == origin).map(|&(_, r)| r)
}
pub(crate) fn token_factor(r: Opt<f64>) -> f64 {
    r.filter(|x| x.is_finite() && *x > 0.0).map_or(1.0, |x| x.clamp(0.5, MAX_TOKEN_FACTOR))
}
pub(crate) fn to_estimate(t: usize, f: f64) -> usize {
    (t as f64 / f) as usize
}
pub(crate) fn to_real(e: usize, f: f64) -> usize {
    (e as f64 * f).round() as usize
}

#[cfg(test)]
fn enforce_budget(ms: &mut Vec<Msg>, b: usize, k: usize, st: usize, g: usize, e: Est<'_>) -> Opt<CompactionDigest> {
    let total = st + sum_tok(ms, e);
    if total <= b || schemas_exceed_budget(b, st) {
        return None;
    }
    prune_transcript(ms, b, k, st, total, g, e)
}
pub(crate) fn prune_transcript(
    ms: &mut Vec<Msg>,
    b: usize,
    k: usize,
    st: usize,
    mut total: usize,
    g: usize,
    est: Est<'_>,
) -> Opt<CompactionDigest> {
    let (target, head) = (cut_target(b, k, st, ms, est), pinned_head(ms));
    let prot = ms.len().saturating_sub(protected_tail_start(ms, head));
    let notes = ms[head.min(ms.len())..].iter().take_while(|m| is_compaction_digest(m)).count();
    let mut d = CompactionDigest::default();
    let step = |ms: &[Msg], d: &mut CompactionDigest, at: usize, le: Opt<usize>| {
        let tools = || ms[at + 1..].iter().take_while(|m| m.role == "tool").count();
        let end = at + 1 + (ms[at].role == "assistant" && ms[at].tool_calls.is_some()).then(tools).unwrap_or(0);
        let has_eff = le.is_some_and(|i| i >= end);
        let cost = |m: &Msg| { d.record_message(m); usize::from(!(m.effort.is_some() && !has_eff)) * est(m) };
        (end, ms[at..end].iter().map(cost).sum::<usize>())
    };
    let can = ms.len() > head + prot + notes;
    let (mut cut, le) = (head, ms.iter().rposition(|x| x.effort.is_some()));
    while can && (total > target || cut <= head + notes) && ms.len() + head - cut > (head + 4).max(head + prot) {
        let (next, cost) = step(ms, &mut d, cut, le);
        (total, cut) = (total.saturating_sub(cost), next);
    }
    if cut <= head + notes { return None; }
    ms.drain(head..cut);
    let note = Msg::note(d.format(None, None));
    match ms.get_mut(head).filter(|m| is_digest_message(m)) {
        Some(m) => *m = note,
        None => ms.insert(head, note),
    }
    let rest = restored_prompt(&ms[head + 1..], &d.dropped);
    total = st + ms.iter().chain(rest).map(est).sum::<usize>();
    let (mut cut, le) = (head + 1, ms.iter().rposition(|x| x.effort.is_some()));
    while total + g > target && ms.len() + head + 1 - cut > (head + 4).max(head + 1 + prot) {
        let (next, cost) = step(ms, &mut d, cut, le);
        let old = est(&ms[head]);
        ms[head] = Msg::note(d.format(None, None));
        (total, cut) = (total.saturating_sub(cost) - old + est(&ms[head]), next);
    }
    ms.drain(head + 1..cut);
    if let Some(p) = restored_prompt(&ms[head + 1..], &d.dropped) {
        ms.insert(head + 1, p.clone());
        if d.prompts.last() == p.content.as_ref() {
            d.prompts.pop();
            ms[head] = Msg::note(d.format(None, None));
        }
    }
    ms[head + 1..].iter_mut().for_each(scrub_dangling_unchanged);
    Some(d)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::ApprovalMode;
    use crate::notes::execution_policy_note;
    use crate::types::{ToolCall, ToolCallFunction};
    use std::time::Duration;

    pub(crate) fn msg(role: &str, len: usize) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: Some("x".repeat(len)),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            reasoning: None,
            reasoning_details: None,
            reasoning_origin: None,
            effort: None,
            harness_note: false,
            archived_tool_output: None,
            images: None,
        }
    }

    /// The tool schemas the fixtures' requests carry.
    const SCHEMAS: &str =
        r#"[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]"#;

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
        let mut messages = vec![
            ChatMessage::system("rules"),
            ChatMessage::user("Find the build result."),
        ];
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
        let session_id = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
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
        };
        assert!(sessions::save_messages(
            &core,
            &session_id,
            &messages,
            &mut 0,
            true
        ));
        let mut spend = RequestSpend::new(None);
        assert!(
            compact_messages(&ctx, &mut messages, 2_000, 2_000, 0, false, &mut spend)
                .await
                .unwrap()
                > 0
        );
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(*served.lock().unwrap(), 2);
        assert!(messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("Summary: Done."))));
        assert_eq!(spend.tokens, 103 + 105);
    }

    #[test]
    fn budget_preserves_system_and_first_user() {
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..20 {
            messages.push(msg("assistant", 2000));
            messages.push(msg("user", 2000));
        }
        let _ = enforce_budget(
            &mut messages,
            2000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        );
        // Floor is system + first user + digest + a short tail (post-digest
        // drops may trim one more exchange when the digest itself overshoots).
        assert!(
            messages.len() >= 6 && messages.len() <= 7,
            "len={}",
            messages.len()
        );
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(
            messages[1].content.as_deref(),
            Some("x".repeat(400).as_str())
        );
        assert!(messages[2]
            .content
            .as_deref()
            .unwrap()
            .starts_with(DIGEST_PREFIX));
    }

    /// Behind a note-first opening, every prune keeps `[system, note,
    /// request]` and replaces the one digest right after it. A head that ran
    /// past the digest would pin the previous digest and stack a new one per
    /// prune.
    #[test]
    fn reprunes_keep_a_note_first_opening_and_one_digest() {
        let note = execution_policy_note(ApprovalMode::Ask);
        let mut messages = vec![
            msg("system", 400),
            ChatMessage::user(note.clone()),
            ChatMessage::user("the task"),
        ];
        for _ in 0..2 {
            for _ in 0..20 {
                messages.push(msg("assistant", 2000));
                messages.push(msg("user", 2000));
            }
            let digest = enforce_budget(
                &mut messages,
                2000,
                KEEP_RECENT_TOKENS,
                0,
                0,
                &ChatMessage::estimated_tokens,
            );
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
            let digest = enforce_budget(
                &mut messages,
                2000,
                KEEP_RECENT_TOKENS,
                0,
                0,
                &ChatMessage::estimated_tokens,
            );
            assert!(digest.is_some_and(|d| d.message_count > 0));
            assert_eq!(messages[1].content.as_deref(), Some(note.as_str()));
            assert_eq!(messages[2].content.as_deref(), Some(saved));
            assert_eq!(
                messages[3].content.as_deref(),
                Some("the task"),
                "request lost: {messages:?}"
            );
            // One real digest, right after the request, replaced in place by
            // the second prune rather than stacked.
            let compacted = |m: &ChatMessage| {
                is_digest_message(m)
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.contains("earlier messages were compacted"))
            };
            assert!(compacted(&messages[4]), "{messages:?}");
            assert_eq!(messages.iter().filter(|m| compacted(m)).count(), 1);
        }
        // A real digest still ends the head when a user message follows it:
        // only the legacy truncation note is looked past.
        let real = [
            msg("system", 10),
            ChatMessage::user("task"),
            messages[4].clone(),
            ChatMessage::user("next"),
        ];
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
        let id = sessions::create(&core, project.display().to_string())
            .unwrap()
            .id;
        let settings = {
            // A refused connection: the summary falls back to the digest.
            let mut s = core.settings.lock().unwrap();
            s.base_url = "http://127.0.0.1:9".into();
            s.model = "m".into();
            s.context_tokens = Some(16384);
            s.clone()
        };
        let note = format!(
            "{}\n\n{}",
            crate::prompt::NOTE_HEADER,
            "- wordfreq: top-n words {}\n".repeat(150)
        );
        let mut data = crate::transcript::build_session_data(&core, &id, &project).unwrap();
        data.trailing_note = Some(Arc::from(note.as_str()));
        core.sessions.lock().await.insert(id.clone(), data);
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        for i in 0..30 {
            messages.push(assistant_with_tools(
                "read_file",
                &format!(r#"{{"path":"src/{i}.rs"}}"#),
            ));
            messages.push(msg("tool", 2500));
        }
        let stored = messages[3].content.take().unwrap();
        messages[3].content = Some(format!("{stored}{}{note}", crate::prompt::NOTE_SEPARATOR));

        let endpoint = crate::providers::resolve(&settings, &core.data_dir).unwrap();
        let client = ChatClient::from_endpoint(&endpoint);
        let hooks = Hooks::discover(&project, &core.data_dir);
        let cancelled = Arc::new(CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &id,
            project_root: &project,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancelled,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let budget = 16_000;
        // At the window, so the cut is made without notes.
        compact_messages(
            &ctx,
            &mut messages,
            budget,
            budget,
            0,
            false,
            &mut RequestSpend::new(None),
        )
        .await
        .unwrap();
        let carried: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .filter(|c| c.contains(crate::prompt::NOTE_HEADER))
            .collect();
        assert_eq!(carried.len(), 1, "the note is stored again, once");
        assert!(
            messages
                .last()
                .unwrap()
                .content
                .as_deref()
                .unwrap()
                .ends_with(&note),
            "at the end"
        );
        let total: usize = messages.iter().map(ChatMessage::estimated_tokens).sum();
        let target = cut_target(
            budget,
            KEEP_RECENT_TOKENS,
            0,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            total <= target,
            "the transcript is {total} tokens, past the cut's target {target}"
        );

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
            let root =
                std::env::temp_dir().join(format!("openmax-note-growth-{}", uuid::Uuid::new_v4()));
            let dir = (0..depth).fold(root.clone(), |dir, _| dir.join("d".repeat(200)));
            let (core, _) = Core::new(dir.clone()).unwrap();
            let id = sessions::create(&core, dir.display().to_string())
                .unwrap()
                .id;
            sessions::append_compaction(
                &core,
                &id,
                &sessions::CompactionRecord {
                    ts: 0,
                    message_count: 9,
                    // More tools than carry forward, and a path past its cap.
                    tools: (0..4 * MAX_DIGEST_TOOLS)
                        .map(|i| format!("{}{i:02}", "t".repeat(MAX_DIGEST_TOOL_BYTES - 2)))
                        .collect(),
                    paths: std::iter::once("p".repeat(MAX_DIGEST_PATH_BYTES + 1))
                        .chain(
                            (0..MAX_DIGEST_PATHS).map(|i| {
                                format!("{}{i:02}", "p".repeat(MAX_DIGEST_PATH_BYTES - 2))
                            }),
                        )
                        .collect(),
                    user_snippets: Vec::new(),
                    prompts: Vec::new(),
                    prompts_omitted: 0,
                    digest: String::new(),
                },
            );
            let reply = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n", "s".repeat(MAX_SUMMARY_BYTES * 2));
            let (url, _requests) = crate::client::tests::spawn_recording_once(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{reply}data: [DONE]\n\n"
            ));
            let client = ChatClient::new(url, None, "fixture".into(), None, 512);
            let (hooks, cancelled) = (Hooks::default(), Arc::new(CancelToken::default()));
            let ctx = CompactionCtx {
                core: &core,
                session_id: &id,
                project_root: &dir,
                client: &client,
                estimate: &ChatMessage::estimated_tokens,
                hooks: &hooks,
                cancelled: &cancelled,
                schemas: SCHEMAS,
                factor: 1.0,
                keep: KEEP_RECENT_TOKENS,
                waited: false,
            };
            // Small messages, so the cut stops just under its target.
            let mut messages = vec![
                ChatMessage::system("rules"),
                ChatMessage::user("Find the build result."),
            ];
            messages.extend((0..300).map(|_| msg("assistant", 400)));
            assert!(sessions::save_messages(&core, &id, &messages, &mut 0, true));
            assert!(
                compact_messages(
                    &ctx,
                    &mut messages,
                    BUDGET,
                    BUDGET * 2,
                    0,
                    false,
                    &mut RequestSpend::new(None)
                )
                .await
                .unwrap()
                    > 0
            );
            let note = messages[2].content.clone().unwrap();
            assert!(
                note.contains(&format!("Summary: {}…", "s".repeat(MAX_SUMMARY_BYTES))),
                "the summary is at its cap"
            );
            assert!(
                note.contains(&sessions::archive_display(&core, &id)),
                "the note names the archive"
            );
            let total: usize = messages.iter().map(ChatMessage::estimated_tokens).sum();
            let target = cut_target(
                BUDGET,
                KEEP_RECENT_TOKENS,
                0,
                &messages,
                &ChatMessage::estimated_tokens,
            );
            assert!(
                total <= target,
                "with a {}-byte address the transcript is {total} tokens, past its target {target}",
                sessions::archive_display(&core, &id).len()
            );
            // Each dropped reply is 100 tokens, so a prune that keeps only the
            // room the note can take ends within about one reply of the target.
            assert!(
                total + 120 > target,
                "the prune keeps more room than the note can take: {total} of {target}"
            );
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
        let target = cut_target(
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert!(enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(
            total <= target,
            "the cut should reach its target {target}, got {total} of {budget}"
        );

        let snapshot: Vec<Option<String>> = messages.iter().map(|m| m.content.clone()).collect();
        assert!(
            enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "second pass must be a no-op"
        );
        let after: Vec<Option<String>> = messages.iter().map(|m| m.content.clone()).collect();
        assert_eq!(snapshot, after, "no message may change between prunes");
    }

    #[test]
    fn budget_digest_replaced_not_stacked() {
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        for i in 0..12 {
            messages.push(assistant_with_tools(
                "read_file",
                &format!(r#"{{"path":"src/{i}.rs"}}"#),
            ));
            messages.push(msg("tool", 2500));
        }
        let budget = 3000;
        assert!(enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
        assert!(messages[2]
            .content
            .as_deref()
            .unwrap()
            .starts_with(DIGEST_PREFIX));
        let first_digest = messages[2].content.clone();
        assert!(
            enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                0,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "second pass must be a no-op"
        );
        assert_eq!(
            messages[2].content, first_digest,
            "digest must not be replaced on no-op"
        );

        for _ in 0..6 {
            messages.push(assistant_with_tools(
                "edit_file",
                r#"{"path":"src/new.rs"}"#,
            ));
            messages.push(msg("tool", 2500));
        }
        assert!(enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
        let digest_count = messages
            .iter()
            .filter(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(DIGEST_PREFIX))
            })
            .count();
        assert_eq!(digest_count, 1, "only one digest note may exist");
        assert!(messages[2]
            .content
            .as_deref()
            .unwrap()
            .starts_with(DIGEST_PREFIX));
    }

    /// A later prune drops the earlier digest note; its paths and tools must
    /// carry into the new digest by code, not through the summarizer's prose,
    /// and the caps must hold when they do.
    #[test]
    fn digest_absorbs_prior_record_within_caps() {
        let mut digest = CompactionDigest::default();
        digest.record_message(&assistant_with_tools(
            "read_file",
            r#"{"path":"src/new.rs"}"#,
        ));
        let prior = sessions::CompactionRecord {
            ts: 1,
            message_count: 4,
            tools: vec!["bash".into(), "grep".into()],
            paths: (0..20).map(|i| format!("src/old_{i}.rs")).collect(),
            user_snippets: vec!["earlier ask".into()],
            prompts: Vec::new(),
            prompts_omitted: 0,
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
        assert!(
            text.contains("src/new.rs") && text.contains("src/old_0.rs"),
            "{text}"
        );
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
        let digest = enforce_budget(
            &mut messages,
            2500,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        );
        let digest = digest.expect("exchange drop should produce a digest");
        assert_eq!(
            digest.dropped.len(),
            digest.message_count,
            "every dropped message must be captured for the archive"
        );
        assert_eq!(
            before - messages.len() + 1,
            digest.dropped.len(),
            "digest note replaces drops"
        );
        let note = digest.format(None, Some("/tmp/data/sessions/s1.archive.jsonl"));
        assert!(
            note.contains("/tmp/data/sessions/s1.archive.jsonl"),
            "{note}"
        );
    }

    #[test]
    fn budget_digest_includes_tools_paths_and_goals() {
        let mut messages = vec![msg("system", 100), msg("user", 100)];
        messages.push(ChatMessage::user("implement the auth flow carefully"));
        messages.push(assistant_with_tools(
            "read_file",
            r#"{"path":"src/auth.rs"}"#,
        ));
        messages.push(msg("tool", 3000));
        for _ in 0..10 {
            messages.push(msg("assistant", 2000));
            messages.push(msg("user", 2000));
        }
        let digest = enforce_budget(
            &mut messages,
            2500,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        );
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
        let target = cut_target(
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert!(enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(
            total <= target,
            "post-digest total {total} must be <= target {target} (budget {budget})"
        );
        assert!(messages[2]
            .content
            .as_deref()
            .unwrap()
            .starts_with(DIGEST_PREFIX));
        assert!(
            enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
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
            enforce_budget(
                &mut without,
                message_tokens,
                KEEP_RECENT_TOKENS,
                0,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "message-only total at budget must be a no-op"
        );

        // Same messages, same window, schemas now counted: over, so compaction
        // fires. This is the case the old message-only sum missed entirely.
        let mut with = messages.clone();
        let target = cut_target(
            message_tokens,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            enforce_budget(
                &mut with,
                message_tokens,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_some(),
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
            let digest = enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens,
            );
            assert!(
                digest.is_none(),
                "turn {turn}: futile compaction must not run, nor ask for notes"
            );
            let unchanged: Vec<Option<String>> =
                messages.iter().map(|m| m.content.clone()).collect();
            let expected: Vec<Option<String>> = before.iter().map(|m| m.content.clone()).collect();
            assert_eq!(
                unchanged, expected,
                "turn {turn}: transcript must survive intact"
            );
        }
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.starts_with(DIGEST_PREFIX))),
            "no digest may stack up across turns"
        );

        // Just under the target the normal machinery still runs.
        let workable = budget * PRUNE_TARGET_PCT / 100 - 1;
        assert!(!schemas_outgrow_budget(budget, workable));
        assert!(enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            workable,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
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
        assert!(
            schemas_outgrow_budget(budget, schema_tokens),
            "degraded, so it must advise"
        );
        assert!(
            !schemas_exceed_budget(budget, schema_tokens),
            "but not hopeless"
        );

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

        let target = cut_target(
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        let digest = enforce_budget(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            0,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            digest.is_some(),
            "a cut that would work must not be skipped"
        );
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(
            total <= budget,
            "the request must now fit: {total} of {budget}"
        );
        // The schemas, the opening and a quarter of the window would pass the
        // window, so the cut aims at the window itself.
        assert_eq!(target, budget);
        assert!(
            messages.len() > 6,
            "history is pruned, not shredded to the floor"
        );

        // And the reduced target still leaves a gap, so the next turns append
        // instead of re-compacting: this is the thrash the skip guarded against.
        assert!(
            enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "second pass must be a no-op"
        );
        let headroom = budget - total;
        assert!(
            headroom > 0,
            "a hysteresis gap must survive, got {headroom}"
        );
    }

    /// The setting exists for windows compaction never reaches: a transcript
    /// over the setting but far under the window budget must be cut, through
    /// the same machinery, down to the setting's own cut target.
    #[test]
    fn a_compaction_setting_pulls_the_trigger_below_the_window_budget() {
        let budget = 100_000;
        let schema_tokens = 500;
        let mut messages = vec![msg("system", 400), msg("user", 400)];
        while schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>() <= 30_000
        {
            messages.push(msg("assistant", 2_000));
            messages.push(msg("user", 2_000));
        }
        let trigger = compaction_trigger(
            budget,
            schema_tokens,
            30_000,
            KEEP_RECENT_TOKENS,
            None,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert_eq!(trigger, 30_000);
        let target = cut_target(
            trigger,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        let digest = enforce_budget(
            &mut messages,
            trigger,
            KEEP_RECENT_TOKENS,
            schema_tokens,
            0,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            digest.is_some(),
            "over the setting must cut with the window budget still far away"
        );
        let total: usize =
            schema_tokens + messages.iter().map(|m| m.estimated_tokens()).sum::<usize>();
        assert!(
            total <= target,
            "the cut aims at the setting's own target {target}: {total}"
        );
        assert!(
            enforce_budget(
                &mut messages,
                trigger,
                KEEP_RECENT_TOKENS,
                schema_tokens,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "and the gap buys append-only turns, same as at the window"
        );
    }

    /// One direction only: a setting above the budget must not delay
    /// compaction past the point where the request stops fitting the
    /// endpoint.
    #[test]
    fn the_compaction_setting_never_raises_the_trigger() {
        assert_eq!(
            compaction_trigger(
                50_000,
                500,
                400_000,
                KEEP_RECENT_TOKENS,
                None,
                &[],
                &ChatMessage::estimated_tokens
            ),
            50_000
        );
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
        assert_eq!(
            compaction_trigger(
                budget,
                schema_tokens,
                20_000,
                KEEP_RECENT_TOKENS,
                None,
                &[],
                &ChatMessage::estimated_tokens
            ),
            budget
        );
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
            compaction_trigger(
                budget,
                schema_tokens,
                20_000,
                KEEP_RECENT_TOKENS,
                None,
                &messages,
                &ChatMessage::estimated_tokens
            ),
            budget,
            "an unreachable target must not arm per-iteration compaction"
        );
        // The same setting over a lean transcript stays in force.
        let lean = vec![msg("system", 400), msg("user", 400)];
        assert_eq!(
            compaction_trigger(
                budget,
                schema_tokens,
                20_000,
                KEEP_RECENT_TOKENS,
                None,
                &lean,
                &ChatMessage::estimated_tokens
            ),
            20_000
        );

        // And the floor counts only what a maximal cut actually leaves:
        // the pinned head, the note, and the newest three. Six mid-sized
        // messages whose newest three fit the target must not trip the
        // fallback just because all six together would not.
        let mut boundary = vec![msg("system", 400), msg("user", 400)];
        for _ in 0..6 {
            boundary.push(msg("assistant", 3_600));
        }
        assert_eq!(
            compaction_trigger(
                budget,
                schema_tokens,
                20_000,
                KEEP_RECENT_TOKENS,
                None,
                &boundary,
                &ChatMessage::estimated_tokens
            ),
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
            compaction_trigger(
                budget,
                schema_tokens,
                20_000,
                KEEP_RECENT_TOKENS,
                None,
                &note_first,
                &ChatMessage::estimated_tokens
            ),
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
            &format!(
                "{{\"path\":\"{}\"}}",
                "p".repeat(MAX_DIGEST_PATH_BYTES * 40)
            ),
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
            user_snippets: Vec::new(),
            prompts: Vec::new(),
            prompts_omitted: 0,
            digest: String::new(),
        });
        assert_eq!(
            digest.tools.iter().cloned().collect::<Vec<_>>(),
            vec!["read_file"]
        );
        assert_eq!(digest.paths, vec!["src/lib.rs"]);
        assert!(
            digest
                .user_snippets
                .iter()
                .all(|s| s.len() <= MAX_DIGEST_SNIPPET_BYTES),
            "snippets are byte-capped like every other note field"
        );
    }

    /// Many short prompts count their separators too, so the shown prompts
    /// never take more than their share of the summary's bytes.
    #[test]
    fn many_short_prompts_stay_within_their_share() {
        let mut digest = CompactionDigest {
            prompts: (0..MAX_DIGEST_PROMPT_BYTES)
                .map(|_| "q".to_string())
                .collect(),
            ..Default::default()
        };
        let room = digest.prompts_room();
        assert!(
            room <= PROMPTS_LABEL.len() + MAX_DIGEST_PROMPT_BYTES,
            "{room}"
        );
        digest.prompts = vec!["q".repeat(MAX_DIGEST_PROMPT_BYTES * 3)];
        assert!(digest.prompts_room() <= PROMPTS_LABEL.len() + MAX_DIGEST_PROMPT_BYTES);
    }

    /// The other half of the same contract: a digest at every cap must format
    /// to a note within the allowance, or the trigger check would arm a
    /// target enforce_budget can never reach and compact on every iteration.
    /// This is the lockstep gate between the constant and the format.
    #[test]
    fn the_digest_note_at_its_caps_stays_within_the_allowance() {
        let mut digest = CompactionDigest {
            message_count: 999,
            ..Default::default()
        };
        for i in 0..MAX_DIGEST_TOOLS {
            digest
                .tools
                .insert(format!("{}{i:02}", "t".repeat(MAX_DIGEST_TOOL_BYTES - 2)));
        }
        for i in 0..MAX_DIGEST_PATHS {
            digest
                .paths
                .push(format!("{}{i:02}", "p".repeat(MAX_DIGEST_PATH_BYTES - 2)));
        }
        for _ in 0..4 {
            digest.user_snippets.push("s".repeat(120));
        }
        digest.prompts.push("q".repeat(MAX_DIGEST_PROMPT_BYTES * 3));
        let notes_room = MAX_SUMMARY_BYTES - digest.prompts_room();
        let archive = "a".repeat(200);
        // The notes as `summarize_compaction` caps them, ellipsis included.
        let summary = format!(
            "{}…",
            take_note_bytes(&"m".repeat(MAX_SUMMARY_BYTES + 1), notes_room)
        );
        let costs = [
            digest.format(None, Some(&archive)),
            digest.format(Some(&summary), Some(&archive)),
        ]
        .map(|note| ChatMessage::user(note).estimated_tokens());
        for cost in costs {
            assert!(
                cost <= DIGEST_NOTE_ALLOWANCE_TOKENS,
                "a note at every cap costs {cost}, over the {DIGEST_NOTE_ALLOWANCE_TOKENS} allowance"
            );
        }
        // The smallest hundred that holds it, so the floor reserves no more.
        assert!(
            costs
                .iter()
                .any(|&cost| cost + 100 > DIGEST_NOTE_ALLOWANCE_TOKENS),
            "{costs:?}"
        );
    }

    /// Typos do not configure thrash: a tiny setting rides the floor, where
    /// the gap a cut leaves is still worth whole turns.
    #[test]
    fn a_tiny_compaction_setting_is_floored() {
        assert_eq!(
            compaction_trigger(
                100_000,
                500,
                1_000,
                KEEP_RECENT_TOKENS,
                None,
                &[],
                &ChatMessage::estimated_tokens
            ),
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
        while transcript
            .iter()
            .map(ChatMessage::estimated_tokens)
            .sum::<usize>()
            < 18_000
        {
            transcript.push(msg("assistant", 2_000));
            transcript.push(msg("user", 2_000));
        }
        let trigger = compaction_trigger(
            100_000,
            500,
            60_000,
            KEEP_RECENT_TOKENS,
            ratio,
            &transcript,
            &ChatMessage::estimated_tokens,
        );
        assert_eq!(trigger, 15_000);
        assert_eq!(requested_trigger(60_000, ratio, 100_000), trigger);
        assert!(
            enforce_budget(
                &mut transcript,
                trigger,
                KEEP_RECENT_TOKENS,
                500,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_some(),
            "compaction fires at 60k real"
        );
        assert_eq!(
            requested_trigger(1_000, ratio, 100_000),
            to_estimate(COMPACTION_TOKENS_FLOOR, token_factor(ratio))
        );
        assert_eq!(requested_trigger(1_000, Some(0.5), 100_000), 40_000);
        for invalid in [0.0, -0.5, f64::NAN, f64::INFINITY] {
            assert_eq!(requested_trigger(1_000, Some(invalid), 100_000), 20_000);
        }
    }

    /// Provider prompt-token counts calibrate the byte estimator in both
    /// directions within `[0.5, 4.0]`: an under-count scales up, an over-count
    /// scales down, and nonsense reports stay bounded.
    #[test]
    fn the_token_factor_calibrates_both_ways_and_is_bounded() {
        assert_eq!(token_factor(None), 1.0);
        assert_eq!(token_factor(Some(1.25)), 1.25);
        assert_eq!(token_factor(Some(0.6)), 0.6);
        assert_eq!(token_factor(Some(0.2)), 0.5);
        assert_eq!(token_factor(Some(1_000.0)), 4.0);
        assert_eq!(token_factor(Some(f64::NAN)), 1.0);
        // The window converts into estimator units and usage back out of them.
        assert_eq!(to_estimate(100_000, token_factor(Some(1.25))), 80_000);
        assert_eq!(to_real(80_000, token_factor(Some(1.25))), 100_000);
        assert_eq!(to_real(100_000, token_factor(Some(0.6))), 60_000);
        assert_eq!(to_estimate(60_000, token_factor(Some(0.6))), 100_000);
        assert_eq!(to_estimate(100_000, token_factor(None)), 100_000);

        let completion = |usage| CompletionResult {
            finish_reason: "stop".into(),
            usage,
            ..Default::default()
        };
        let reported = |prompt_tokens| {
            completion(Some(crate::client::Usage {
                prompt_tokens,
                ..Default::default()
            }))
        };
        assert_eq!(
            updated_prompt_ratio(None, &reported(1_200), 1_000),
            Some(1.2)
        );
        assert_eq!(
            updated_prompt_ratio(Some(0.6), &reported(0), 1_000),
            Some(0.6),
            "zero prompt_tokens preserves learned downward calibration >= 0.25"
        );
        assert_eq!(
            updated_prompt_ratio(Some(0.6), &completion(None), 1_000),
            Some(0.6),
            "missing usage preserves learned downward calibration >= 0.25"
        );
        assert_eq!(
            updated_prompt_ratio(Some(0.2), &completion(None), 1_000),
            None,
            "invalid prior ratio below 0.25 is not preserved"
        );
        assert_eq!(
            updated_prompt_ratio(None, &reported(10), 1_000),
            None,
            "absurdly small stub/partial prompt_tokens (<0.25x) are ignored"
        );
        assert_eq!(
            updated_prompt_ratio(Some(1.2), &completion(None), 1_000),
            Some(1.2)
        );
        let mut limited = reported(600);
        limited.finish_reason = "length".into();
        assert_eq!(updated_prompt_ratio(None, &limited, 1_000), Some(0.6));
        for reason in [TRUNCATED, "cancelled"] {
            limited.finish_reason = reason.into();
            assert_eq!(updated_prompt_ratio(None, &limited, 1_000), None);
            assert_eq!(updated_prompt_ratio(Some(0.6), &limited, 1_000), Some(0.6));
            assert_eq!(updated_prompt_ratio(Some(1.2), &limited, 1_000), Some(1.2));
        }
        let inconsistent = |prompt_tokens| {
            completion(Some(crate::client::Usage {
                prompt_tokens,
                cached_tokens: Some(prompt_tokens + 1),
                ..Default::default()
            }))
        };
        assert_eq!(
            updated_prompt_ratio(None, &inconsistent(600), 1_000),
            None
        );
        assert_eq!(
            updated_prompt_ratio(Some(0.6), &inconsistent(600), 1_000),
            Some(0.6)
        );
        assert_eq!(
            updated_prompt_ratio(None, &inconsistent(1_200), 1_000),
            Some(1.2)
        );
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
        assert_eq!(
            refusal_ratio(length, 20_000, 28_672, 1.4336),
            None,
            "the budget already assumed it"
        );
        assert_eq!(
            refusal_ratio(length, 30_000, 28_672, 1.0),
            None,
            "a request known to be over"
        );
        assert_eq!(
            refusal_ratio(length, 7_168, 28_672, 1.0),
            Some(4.0),
            "the most a tokenizer explains"
        );
        assert_eq!(
            refusal_ratio(length, 7_167, 28_672, 1.0),
            None,
            "past it the estimate is not what failed"
        );
        assert_eq!(refusal_ratio(length, 0, 28_672, 1.0), None);
        let other = "backend returned 400 Bad Request: Unsupported value: 'temperature'";
        assert_eq!(
            refusal_ratio(other, 20_000, 28_672, 1.0),
            None,
            "not a refusal for length"
        );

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
        let target = cut_target(
            budget,
            KEEP_RECENT_TOKENS,
            0,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            total > target && total <= budget,
            "the fixture must sit inside the gap: {total}"
        );
        assert!(
            enforce_budget(
                &mut messages,
                budget,
                KEEP_RECENT_TOKENS,
                0,
                0,
                &ChatMessage::estimated_tokens
            )
            .is_none(),
            "the budget path holds here"
        );
        let digest = prune_transcript(
            &mut messages,
            budget,
            KEEP_RECENT_TOKENS,
            0,
            total,
            0,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            digest.is_some_and(|d| d.message_count > 0),
            "the forced cut fires where the budget path held"
        );
        let after: usize = messages.iter().map(|m| m.estimated_tokens()).sum();
        assert!(after <= target, "and lands on the same target: {after}");
    }

    /// A turn's prompt, stamped with the effort it ran at, as the agent loop
    /// stamps every prompt.
    fn prompt(text: &str) -> ChatMessage {
        ChatMessage {
            effort: Some("default fixture".into()),
            ..ChatMessage::user(text)
        }
    }

    /// Exchange `i`: one call and its result, `len` bytes unique to `i`.
    fn exchange(i: usize, len: usize) -> [ChatMessage; 2] {
        let mut call = assistant_with_tools(
            "read_file",
            &format!(r#"{{"path":"src/lib.rs","offset":{}}}"#, i + 1),
        );
        call.tool_calls.as_mut().unwrap()[0].id = format!("call_{i}");
        [
            call,
            ChatMessage::tool(
                format!("call_{i}"),
                format!("{i:06}{}", "r".repeat(len.saturating_sub(6))),
            ),
        ]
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
        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("a request");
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
        events: std::sync::Mutex<
            tokio::sync::mpsc::UnboundedReceiver<crate::types::AgentEventEnvelope>,
        >,
    }

    impl Fixture {
        fn new(url: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = std::env::temp_dir().join(format!("openmax-cut-{}", uuid::Uuid::new_v4()));
            let (core, events) = Core::new(dir.join("data")).unwrap();
            let id = sessions::create(&core, dir.display().to_string())
                .unwrap()
                .id;
            std::fs::create_dir_all(dir.join(".openmax/hooks")).unwrap();
            let script = dir.join("hook.sh");
            std::fs::write(
                &script,
                format!("#!/bin/sh\ncat > '{}'\n", dir.join("hooked.json").display()),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let hook = format!(
                "event = \"compaction\"\ncommand = \"{}\"\n",
                script.display()
            );
            std::fs::write(dir.join(".openmax/hooks/cut.toml"), hook).unwrap();
            let hooks = crate::hooks::tests::discover_for_test(&dir);
            assert!(!hooks.is_empty(), "the fixture's hook is live");
            let client = ChatClient::new(url.into(), None, "fixture".into(), None, 512);
            Self {
                dir,
                core,
                id,
                client,
                hooks,
                cancelled: Arc::new(CancelToken::default()),
                events: std::sync::Mutex::new(events),
            }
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
            }
        }

        /// Cut the saved `messages` at `trigger` in a window of `budget`.
        async fn cut(
            &self,
            messages: &mut Vec<ChatMessage>,
            trigger: usize,
            budget: usize,
            spend: &mut RequestSpend,
        ) -> usize {
            assert!(sessions::save_messages(
                &self.core, &self.id, messages, &mut 0, true
            ));
            compact_messages(&self.ctx(), messages, trigger, budget, 0, false, spend)
                .await
                .unwrap()
        }

        /// The reasons of the notes not written reported so far.
        fn skipped(&self) -> Vec<String> {
            self.reported()
                .into_iter()
                .filter_map(|event| match event {
                    AgentEvent::CompactionSkipped { reason } => Some(reason),
                    _ => None,
                })
                .collect()
        }

        /// The events about the cut reported so far, usage aside.
        fn reported(&self) -> Vec<AgentEvent> {
            let mut events = self.events.lock().unwrap();
            std::iter::from_fn(|| events.try_recv().ok())
                .map(|env| env.event)
                .filter(|e| !matches!(e, AgentEvent::Usage { .. }))
                .collect()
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
                messages.extend([
                    call,
                    result,
                    ChatMessage::tool(format!("call_{i}_b"), "y".repeat(1_500)),
                ]);
            } else {
                messages.extend([call, result]);
            }
        }
        let original = messages.clone();
        let digest = enforce_budget(
            &mut messages,
            20_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
        let head = pinned_head(&original);
        assert_eq!(
            messages[..head].iter().map(wire).collect::<Vec<_>>(),
            original[..head].iter().map(wire).collect::<Vec<_>>()
        );
        assert!(is_digest_message(&messages[head]));
        let kept = &messages[head + 1..];
        let tail = &original[original.len() - kept.len()..];
        assert_eq!(
            kept.iter().map(wire).collect::<Vec<_>>(),
            tail.iter().map(wire).collect::<Vec<_>>(),
            "the newest exchanges, unchanged"
        );
        assert_eq!(
            digest.message_count,
            original.len() - head - kept.len(),
            "everything between is cut"
        );
        assert_eq!(
            kept[0].role, "assistant",
            "the first kept message is a call, not a result: {:?}",
            kept[0]
        );
    }

    /// No kept message is rewritten: a large tool result in the tail stays
    /// whole, and no result anywhere is shortened in place.
    #[test]
    fn a_cut_shortens_no_kept_message() {
        let mut messages = session(20, 4_000);
        let original = messages.clone();
        enforce_budget(
            &mut messages,
            12_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
        let last = messages.last().unwrap();
        assert_eq!(
            last.content,
            original.last().unwrap().content,
            "the newest 4,000-byte result is whole"
        );
        assert_eq!(last.content.as_deref().map(str::len), Some(4_000));
        assert!(!messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("older tool output truncated"))));
        for kept in messages.iter().filter(|m| m.role == "tool") {
            assert!(
                original.iter().any(|m| wire(m) == wire(kept)),
                "a kept result was rewritten: {kept:?}"
            );
        }
    }

    /// A cut at a trigger of 40,000 keeps at most a quarter of it, 10,000
    /// tokens, after the opening: the note and the newest exchanges.
    #[test]
    fn a_cut_keeps_a_quarter_of_its_trigger() {
        let mut messages = session(90, 2_000);
        assert!(tokens(&messages) > 40_000);
        let head = pinned_head(&messages);
        enforce_budget(
            &mut messages,
            40_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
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
        let digest = enforce_budget(
            &mut messages,
            400_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
        let kept = tokens(&messages[head..]);
        assert!(
            kept <= KEEP_RECENT_TOKENS,
            "{kept} tokens kept after the opening"
        );
        let next = digest
            .dropped
            .iter()
            .rposition(|m| m.role == "assistant")
            .unwrap();
        let one_more = tokens(&digest.dropped[next..]);
        assert!(
            kept + one_more > KEEP_RECENT_TOKENS,
            "{kept} kept, and the next exchange of {one_more} would fit"
        );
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
        let digest = enforce_budget(
            &mut messages,
            20_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
        assert!(is_digest_message(&messages[head]));
        assert_eq!(
            wire(&messages[head + 1]),
            wire(&turn),
            "the prompt follows the note verbatim"
        );
        assert_eq!(messages[head + 1].effort, turn.effort, "with its stamp");
        assert!(
            digest.dropped.iter().any(|m| wire(m) == wire(&turn)),
            "and the cut still records it"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.content == turn.content)
                .count(),
            1
        );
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
        enforce_budget(
            &mut messages,
            20_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("the first cut");
        messages.extend((60..100).flat_map(|i| exchange(i, 2_000)));
        let digest = enforce_budget(
            &mut messages,
            20_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("the second cut");
        assert!(
            digest.dropped.iter().any(|m| wire(m) == wire(&turn)),
            "the second cut reached the prompt"
        );
        assert!(is_digest_message(&messages[head]));
        assert_eq!(wire(&messages[head + 1]), wire(&turn));
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.content == turn.content)
                .count(),
            1
        );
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
        let trigger = compaction_trigger(
            40_000,
            0,
            20_000,
            KEEP_RECENT_TOKENS,
            None,
            &messages,
            &ChatMessage::estimated_tokens,
        );
        assert_eq!(
            trigger, 40_000,
            "no cut reaches a target of 20,000 with the prompt in it"
        );
        assert!(
            fixture
                .cut(&mut messages, trigger, 40_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        assert!(
            tokens(&messages) <= 40_000,
            "the request after the cut is {} tokens",
            tokens(&messages)
        );
        assert_eq!(
            wire(&messages[pinned_head(&messages) + 1]),
            wire(&turn),
            "the prompt follows the note"
        );
    }

    /// Unset, a cut keeps what it always kept. Set, the setting is floored
    /// in its real tokens and converted by the learned ratio like the
    /// trigger, and a cut keeps at most a quarter of its trigger either way.
    #[test]
    fn the_keep_setting_defaults_to_the_fixed_tail_and_is_floored_and_calibrated() {
        assert_eq!(requested_keep(None, None), KEEP_RECENT_TOKENS);
        assert_eq!(
            requested_keep(None, Some(2.0)),
            KEEP_RECENT_TOKENS,
            "the default does not move with the ratio"
        );
        assert_eq!(requested_keep(Some(5_000), None), 5_000);
        assert_eq!(requested_keep(Some(1), None), COMPACTION_KEEP_FLOOR);
        assert_eq!(requested_keep(Some(5_000), Some(2.0)), 2_500);
        let messages = session(4, 100);
        let head: usize = messages[..pinned_head(&messages)]
            .iter()
            .map(ChatMessage::estimated_tokens)
            .sum();
        assert_eq!(
            cut_target(60_000, 5_000, 0, &messages, &ChatMessage::estimated_tokens),
            head + 5_000
        );
        assert_eq!(
            cut_target(60_000, 40_000, 0, &messages, &ChatMessage::estimated_tokens),
            head + 15_000
        );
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
        assert!(
            cut_target(60_000, 5_000, 0, &messages, estimate)
                < newest + DIGEST_NOTE_ALLOWANCE_TOKENS,
            "fixture: the tail outgrows the small target"
        );
        assert_eq!(
            compaction_trigger(budget, 0, 60_000, 5_000, None, &messages, estimate),
            60_000
        );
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
        assert_eq!(
            compaction_trigger(
                budget,
                0,
                60_000,
                KEEP_RECENT_TOKENS,
                ratio,
                &lean,
                estimate
            ),
            trigger,
            "fixture: the default cuts"
        );
        assert_eq!(
            compaction_trigger(budget, 0, 60_000, keep, ratio, &lean, estimate),
            trigger
        );
        enforce_budget(&mut lean, trigger, keep, 0, 0, estimate).expect("a cut");
        assert!(
            tokens(&lean) <= 200 + 4 * 400 + DIGEST_NOTE_ALLOWANCE_TOKENS,
            "{}",
            tokens(&lean)
        );
        let mut kept_small = messages.clone();
        enforce_budget(&mut kept_small, 60_000, 5_000, 0, 0, estimate).expect("a cut");
        let mut kept_default = messages.clone();
        enforce_budget(
            &mut kept_default,
            60_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            estimate,
        )
        .expect("a cut");
        let (small, default) = (tokens(&kept_small), tokens(&kept_default));
        // The drop loop's floor keeps four messages past the head.
        assert!(
            small <= 200 + 4 * 2_250 + DIGEST_NOTE_ALLOWANCE_TOKENS && small < default,
            "{small} against {default}"
        );
    }

    /// A session of one prompt keeps it in the opening, so the cut adds
    /// nothing beside its note.
    #[test]
    fn a_cut_of_a_single_prompt_session_adds_only_its_note() {
        let mut messages = session(60, 2_000);
        let before = messages.len();
        let digest = enforce_budget(
            &mut messages,
            20_000,
            KEEP_RECENT_TOKENS,
            0,
            0,
            &ChatMessage::estimated_tokens,
        )
        .expect("a cut");
        assert_eq!(messages.len(), before - digest.message_count + 1);
        assert_eq!(
            messages.iter().filter(|m| m.effort.is_some()).count(),
            1,
            "the one prompt, in the opening"
        );
    }

    /// Within the budget the notes request is the whole transcript, each
    /// message as the turn's next request would send it, then the ask, with
    /// the turn's tools: it extends the request before it, as an ordinary
    /// request does. Over the budget, where the whole transcript may not fit
    /// beside the reply, it is the transcript up to the cut, then the ask.
    #[tokio::test]
    async fn the_notes_request_is_the_whole_transcript_then_the_ask_within_the_budget() {
        for (budget, whole) in [(100_000, true), (20_000, false)] {
            let (url, requests) =
                crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            let original = messages.clone();
            let (earlier, sent_before) =
                crate::client::tests::spawn_recording_once(reply("ok", false));
            let client = ChatClient::new(earlier, None, "fixture".into(), None, 512);
            client
                .stream_chat(
                    &original,
                    client.reply_reserve,
                    SCHEMAS,
                    Arc::new(CancelToken::default()),
                    |_| {},
                )
                .await
                .unwrap();
            assert!(
                fixture
                    .cut(&mut messages, 20_000, budget, &mut RequestSpend::new(None))
                    .await
                    > 0
            );
            let (notes, before) = (body(&requests), body(&sent_before));
            let cut = if whole {
                original.len()
            } else {
                original.len() - (messages.len() - pinned_head(&messages) - 1)
            };
            let sent = notes["messages"].as_array().unwrap();
            assert!(
                cut < original.len() || whole,
                "over the budget the cut removes the oldest only"
            );
            assert_eq!(
                sent.len(),
                cut + 1,
                "{budget}: the transcript up to {cut} of {}, then the ask",
                original.len()
            );
            assert_eq!(sent[..cut], before["messages"].as_array().unwrap()[..cut]);
            assert_eq!(
                (&sent[cut]["role"], &sent[cut]["content"]),
                (&"user".into(), &NOTES_ASK.into())
            );
            assert_eq!(notes["tools"], before["tools"]);
            assert_eq!(
                notes["tools"],
                serde_json::from_str::<Value>(SCHEMAS).unwrap(),
                "the turn's tools"
            );
            assert_eq!((&notes["tool_choice"], &before["tool_choice"]), (&"auto".into(), &"auto".into()), "the turn's tool choice: a server that renders the prompt from it renders the cached one");
            assert!(messages[pinned_head(&messages)]
                .content
                .as_deref()
                .unwrap()
                .contains("Summary: State: halfway."));
        }
        // A cut that already waited this turn still sends the whole transcript within the budget, and one the
        // user cancels leaves the history whole: only a failure that is not a cancel cuts without notes.
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let (mut messages, waited) = (
            session(60, 2_000),
            CompactionCtx {
                waited: true,
                ..fixture.ctx()
            },
        );
        assert!(sessions::save_messages(
            &fixture.core,
            &fixture.id,
            &messages,
            &mut 0,
            true
        ));
        let whole = messages.len();
        assert!(
            compact_messages(
                &waited,
                &mut messages,
                20_000,
                100_000,
                0,
                false,
                &mut RequestSpend::new(None)
            )
            .await
            .unwrap()
                > 0
        );
        assert_eq!(
            body(&requests)["messages"].as_array().unwrap().len(),
            whole + 1,
            "the whole transcript, then the ask"
        );
        let fixture = Fixture::new("http://127.0.0.1:9");
        let (mut messages, waited) = (
            session(60, 2_000),
            CompactionCtx {
                waited: true,
                ..fixture.ctx()
            },
        );
        assert!(sessions::save_messages(
            &fixture.core,
            &fixture.id,
            &messages,
            &mut 0,
            true
        ));
        let before = serde_json::to_value(&messages).unwrap();
        fixture.cancelled.cancel();
        assert_eq!(
            compact_messages(
                &waited,
                &mut messages,
                20_000,
                100_000,
                0,
                false,
                &mut RequestSpend::new(None)
            )
            .await
            .unwrap(),
            0
        );
        assert!(
            serde_json::to_value(&messages).unwrap() == before && !fixture.committed(),
            "a cancel cuts nothing"
        );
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
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0,
            "the second ask is spent: the cut lands"
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            !note.contains("Summary:") && !note.contains("re-read"),
            "{note}"
        );
        assert_eq!(
            fixture.skipped(),
            ["the notes reply made a call (finish_reason tool_calls)"]
        );
        assert_eq!(requests.try_iter().count(), 2, "asked twice, not more");
        // The ask for notes alone and the ask at a higher limit share one request: after either, no third.
        let think = stream(&[
            serde_json::json!({ "choices": [{ "delta": { "content": "<think>half a thought" }, "finish_reason": "length" }] }),
        ]);
        for (first, second, cut) in [
            (reply("Let me look.", true), think.clone(), true),
            (think, reply("Let me look.", true), false),
        ] {
            let (url, requests) =
                serve_in_order(vec![first, second, reply("State: halfway.", false)]);
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            assert_eq!(
                fixture
                    .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                    .await
                    > 0,
                cut,
                "a spent ask for notes alone cuts; a spent limit retry waits"
            );
            assert!(!messages[pinned_head(&messages)]
                .content
                .as_deref()
                .unwrap_or_default()
                .contains("Summary:"));
            assert_eq!(requests.try_iter().count(), 2, "two requests, not three");
        }
    }

    /// A reply that makes a call is asked once more, with the same request
    /// but for its last message: the ask, then `NOTES_ONLY`. Notes that then
    /// arrive are the cut's, and nothing of either exchange is kept: not the
    /// call, not the asks.
    #[tokio::test]
    async fn a_reply_with_a_call_is_asked_once_more_for_the_notes_alone() {
        let (url, requests) = serve_in_order(vec![
            reply("Let me re-read the file first.", true),
            reply("State: wired the parser.", false),
        ]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let dropped = fixture
            .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
            .await;
        assert!(dropped > 0);
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains("Summary: State: wired the parser.") && !note.contains("re-read"),
            "{note}"
        );
        let (asked, mut again) = (requests.try_recv().unwrap(), requests.try_recv().unwrap());
        let last = again["messages"].as_array().unwrap().len() - 1;
        assert_eq!(
            again["messages"][last]["content"],
            format!("{NOTES_ASK}\n\n{NOTES_ONLY}")
        );
        again["messages"][last]["content"] = NOTES_ASK.into();
        assert_eq!(
            again, asked,
            "the request is the same but for the ask's text"
        );
        assert!(
            requests.try_recv().is_err() && fixture.skipped().is_empty(),
            "two asks, and notes"
        );
        let archive = sessions::load_archive(&fixture.core, &fixture.id);
        assert_eq!(
            archive.len(),
            dropped,
            "the archive holds what the cut removed and nothing else"
        );
        let leaked = |m: &ChatMessage| {
            m.content
                .as_deref()
                .is_some_and(|c| c.starts_with(NOTES_ASK))
                || m.tool_call_id.as_deref() == Some("notes_call")
                || m.tool_calls
                    .iter()
                    .flatten()
                    .any(|call| call.id == "notes_call")
        };
        assert!(
            !messages.iter().chain(&archive).any(leaked),
            "the notes exchange was stored"
        );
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
        assert!(
            note.contains("Tools used: read_file.") && !note.contains("Summary:"),
            "{note}"
        );
        assert!(fixture.committed(), "the archive, the record and the hook");
        let reported = fixture.reported();
        assert!(
            matches!(&reported[..], [AgentEvent::CompactionSkipped { .. }, AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages }]
            if (*tokens_before, *tokens_after, *compacted_messages) == (before, tokens(&messages), dropped)),
            "{reported:?}"
        );
    }

    /// An endpoint that answers successive connections with the given whole
    /// responses and records each request's body.
    fn serve_in_order(responses: Vec<String>) -> (String, std::sync::mpsc::Receiver<Value>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (url, (sent, bodies)) = (
            format!("http://{}/v1", listener.local_addr().unwrap()),
            std::sync::mpsc::channel(),
        );
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse().unwrap());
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
        assert_eq!(
            (
                sent["messages"].as_array().unwrap().last().unwrap()["content"].as_str(),
                sent["tool_choice"].as_str()
            ),
            (Some(NOTES_ASK), Some("auto"))
        );
    }

    #[tokio::test]
    async fn an_empty_reply_cuts_on_the_digest_without_asking_again() {
        let (url, requests) =
            serve_in_order(vec![reply("", false), reply("State: halfway.", false)]);
        assert_digest_cut_without_notes(&url, &mut RequestSpend::new(None)).await;
        assert!(
            requests.recv_timeout(Duration::from_secs(5)).is_ok()
                && requests.recv_timeout(Duration::from_millis(300)).is_err(),
            "asked once"
        );
    }

    #[tokio::test]
    async fn an_endpoint_error_cuts_on_the_digest() {
        assert_digest_cut_without_notes("http://127.0.0.1:9", &mut RequestSpend::new(None)).await;
    }

    #[tokio::test]
    async fn notes_the_spend_ceiling_refuses_cut_on_the_digest() {
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let mut spend = RequestSpend::new(Some(1_000));
        assert_digest_cut_without_notes(&url, &mut spend).await;
        assert!(
            requests.recv_timeout(Duration::from_millis(300)).is_err(),
            "the refused request is never sent"
        );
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
        assert_eq!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await,
            0
        );
        assert_eq!(
            messages.iter().map(wire).collect::<Vec<_>>(),
            original,
            "the history is whole"
        );
        assert!(!fixture.committed() && fixture.skipped().is_empty());
    }

    /// A reply the limit cut before any text is asked for once more at twice
    /// the limit: notes that then arrive are the cut's, and a second such
    /// reply leaves the digest.
    #[tokio::test]
    async fn a_reply_the_limit_cut_before_any_text_is_asked_again_at_twice_the_limit() {
        let thought = stream(&[
            serde_json::json!({ "choices": [{ "delta": { "reasoning_content": "State: half a thought" }, "finish_reason": "length" }] }),
        ]);
        let (url, requests) =
            serve_in_order(vec![thought.clone(), reply("State: halfway.", false)]);
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        assert!(messages[pinned_head(&messages)]
            .content
            .as_deref()
            .unwrap()
            .contains("Summary: State: halfway."));
        let limits: Vec<Value> = requests
            .try_iter()
            .map(|b| b["max_tokens"].clone())
            .collect();
        assert_eq!(limits, [512, 1024]);

        let (url, requests) = serve_in_order(vec![
            thought.clone(),
            thought.clone(),
            reply("State: halfway.", false),
        ]);
        assert_digest_cut_without_notes(&url, &mut RequestSpend::new(None)).await;
        assert_eq!(
            requests.try_iter().count(),
            2,
            "asked again once, not twice"
        );

        // A thought in a leading think tag is no text either, and the second ask stays within the longest reply
        // and the window the prompt leaves; where neither has room above the first limit it is not sent.
        let think = stream(&[
            serde_json::json!({ "choices": [{ "delta": { "content": "<think>half a thought" }, "finish_reason": "length" }] }),
        ]);
        // Within the budget the prompt is the whole transcript and the ask, the window it leaves is what bounds
        // the second ask, and a cut with no notes waits.
        let whole = notes_messages(
            &Fixture::new("http://127.0.0.1:9").client,
            &session(60, 2_000),
        )
        .iter()
        .map(ChatMessage::estimated_tokens)
        .sum::<usize>()
            + request_overhead(SCHEMAS);
        for (budget, bounds, sent, notes) in [
            (20_000, (768, usize::MAX), vec![512, 768], true),
            (20_000, (usize::MAX, 1_024), vec![512], false),
            (20_000, (512, usize::MAX), vec![512], false),
            (
                100_000,
                (usize::MAX, whole + 1_024 + 768),
                vec![512, 768],
                true,
            ),
            (100_000, (usize::MAX, whole + 1_024 + 512), vec![512], false),
        ] {
            let (url, requests) =
                serve_in_order(vec![think.clone(), reply("State: halfway.", false)]);
            let mut fixture = Fixture::new(&url);
            fixture.client.reply_bounds = bounds;
            let mut messages = session(60, 2_000);
            assert_eq!(
                fixture
                    .cut(&mut messages, 20_000, budget, &mut RequestSpend::new(None))
                    .await
                    > 0,
                notes || budget == 20_000,
                "{bounds:?}"
            );
            assert_eq!(
                messages[pinned_head(&messages)]
                    .content
                    .as_deref()
                    .is_some_and(|c| c.contains("Summary: State: halfway.")),
                notes,
                "{bounds:?}"
            );
            assert_eq!(
                requests
                    .try_iter()
                    .map(|b| b["max_tokens"].as_u64().unwrap())
                    .collect::<Vec<_>>(),
                sent,
                "{bounds:?}"
            );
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
        assert_eq!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await,
            0
        );
        assert_eq!(messages.len(), before.len(), "the history stays whole");
        let choices: Vec<Value> = requests
            .try_iter()
            .map(|b| b["tool_choice"].clone())
            .collect();
        assert_eq!(choices, ["auto"]);
    }

    /// The notes request is admitted in real tokens by the session's learned
    /// factor, as every request is: a ceiling with room for its estimate but
    /// not for twice it refuses the request when the provider counts double.
    #[tokio::test]
    async fn the_spend_ceiling_admits_notes_by_the_learned_factor() {
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let mut spend = RequestSpend::new(None);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut spend)
                .await
                > 0
        );
        let sent = body(&requests)["messages"].as_array().unwrap().len();
        assert!(
            sent > 2 && spend.tokens > 0,
            "the notes request went and was charged"
        );
        // What that request was admitted at, less the reply it was charged for.
        let estimated = spend.tokens - estimate_tokens("State: halfway.".len());

        let (url, _requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(sessions::save_messages(
            &fixture.core,
            &fixture.id,
            &messages,
            &mut 0,
            true
        ));
        let mut spend = RequestSpend::new(Some(estimated * 3 / 2));
        let ctx = CompactionCtx {
            factor: 2.0,
            ..fixture.ctx()
        };
        assert!(
            compact_messages(&ctx, &mut messages, 20_000, 20_000, 0, false, &mut spend)
                .await
                .unwrap()
                > 0,
            "the hard limit forces the cut"
        );
        assert!(!messages[pinned_head(&messages)]
            .content
            .as_deref()
            .unwrap()
            .contains("Summary:"));
        assert_eq!(
            spend.tokens, 0,
            "the refused request is never sent, so nothing is charged"
        );
    }

    /// The notes request is admitted by the route's estimator, as the turn
    /// loop admits every request: reasoning the route does not send is not
    /// charged against the spend ceiling.
    #[tokio::test]
    async fn the_spend_ceiling_admits_notes_by_what_the_route_sends() {
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        for message in messages
            .iter_mut()
            .filter(|message| message.role == "assistant")
        {
            message.reasoning_content = Some("t".repeat(4_000));
        }
        assert!(sessions::save_messages(
            &fixture.core,
            &fixture.id,
            &messages,
            &mut 0,
            true
        ));
        let sent = |message: &ChatMessage| message.estimated_tokens_with_replay(false, false);
        let (routed, full) = (messages.iter().map(sent).sum::<usize>(), tokens(&messages));
        let mut spend = RequestSpend::new(Some(routed + (full - routed) / 4));
        let ctx = CompactionCtx {
            estimate: &sent,
            ..fixture.ctx()
        };
        assert!(
            compact_messages(&ctx, &mut messages, 20_000, 1_000_000, 0, false, &mut spend)
                .await
                .unwrap()
                > 0
        );
        assert!(
            requests.try_recv().is_ok() && spend.tokens > 0,
            "the notes request went and was charged"
        );
    }

    /// When the window forces the cut it is made without notes, and leaves
    /// the deterministic digest: the tools, the paths and the archive.
    #[tokio::test]
    async fn a_cut_the_window_forces_leaves_the_digest_without_notes() {
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(60, 2_000);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains("Tools used: read_file.") && note.contains("Files touched: src/lib.rs."),
            "{note}"
        );
        assert!(!note.contains("Summary:"), "{note}");
        assert!(
            note.contains(&sessions::archive_display(&fixture.core, &fixture.id)),
            "{note}"
        );
        assert!(
            note.contains(
                "every edit you made is on disk as you left it: the files are the truth."
            ),
            "{note}"
        );
        assert!(
            note.ends_with("otherwise open the file again), and do not redo work already there."),
            "{note}"
        );
        assert!(
            fixture.committed() && fixture.dir.join("hooked.json").exists(),
            "the archive, the record and the hook"
        );
    }

    /// A transcript under its trigger is left alone and costs no request.
    #[tokio::test]
    async fn a_transcript_under_its_trigger_is_untouched() {
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(30, 2_000);
        let original: Vec<String> = messages.iter().map(wire).collect();
        assert!(tokens(&messages) < 20_000);
        assert_eq!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await,
            0
        );
        assert_eq!(messages.iter().map(wire).collect::<Vec<_>>(), original);
        assert!(
            requests.recv_timeout(Duration::from_millis(300)).is_err(),
            "no request"
        );
        assert!(!fixture.committed());
    }

    #[tokio::test]
    async fn schemas_and_reserved_note_room_can_prevent_a_cut() {
        let (url, requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        let original: Vec<_> = messages.iter().map(wire).collect();
        crate::transcript::ensure_session_hydrated(&fixture.core, &fixture.id, &fixture.dir)
            .await
            .unwrap();
        let mut sessions = fixture.core.sessions.lock().await;
        sessions.get_mut(&fixture.id).unwrap().trailing_note = Some("a ".repeat(100).into());
        drop(sessions);
        for schema_tokens in [2_000, 1_999] {
            assert_eq!(
                compact_messages(
                    &fixture.ctx(),
                    &mut messages,
                    2_000,
                    100_000,
                    schema_tokens,
                    false,
                    &mut RequestSpend::new(None)
                )
                .await
                .unwrap(),
                0
            );
            assert_eq!(messages.iter().map(wire).collect::<Vec<_>>(), original);
        }
        assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(!fixture.committed());
    }

    /// Notes past 4,000 bytes are cut there, on a char boundary, with an
    /// ellipsis to say so.
    #[tokio::test]
    async fn long_notes_are_cut_on_a_char_boundary() {
        let (url, _requests) =
            crate::client::tests::spawn_recording_once(reply(&"€".repeat(1_500), false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        // 1,333 three-byte chars are 3,999 bytes; the next would pass 4,000.
        assert!(
            note.contains(&format!("Summary: {}… ", "€".repeat(1_333))),
            "{note}"
        );
        assert!(!note.contains(&"€".repeat(1_334)));
    }

    /// Notes over the cap keep their line breaks and end at their last whole
    /// line, so a part they reach is never cut mid-sentence.
    #[tokio::test]
    async fn long_notes_end_at_their_last_whole_line() {
        // 97-byte lines: the cap falls 23 bytes into the 42nd.
        let line = format!("{}\n", "w".repeat(96));
        let (url, _requests) =
            crate::client::tests::spawn_recording_once(reply(&line.repeat(60), false));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        let kept = line.repeat(40) + &"w".repeat(96);
        assert!(note.contains(&format!("Summary: {kept}… ")), "{note}");
        assert!(
            !note.contains(&format!("{kept}\nw")),
            "the part of the line past the cap is dropped: {note}"
        );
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
            (
                format!("STATE: halfway.\n{}{open}", line.repeat(60)),
                Some(open),
            ),
            (
                format!("State: halfway.\n{}Opened: a.rs", line.repeat(60)),
                None,
            ),
            (
                format!(
                    "State: halfway.\n{}Open: {}",
                    line.repeat(60),
                    "o".repeat(1_100)
                ),
                None,
            ),
        ] {
            let (url, _requests) = crate::client::tests::spawn_recording_once(reply(&notes, false));
            let fixture = Fixture::new(&url);
            let mut messages = session(60, 2_000);
            assert!(
                fixture
                    .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                    .await
                    > 0
            );
            let note = messages[pinned_head(&messages)].content.clone().unwrap();
            let summary = note
                .split_once("Summary: ")
                .unwrap()
                .1
                .split_once(" Files touched")
                .unwrap()
                .0;
            assert!(
                summary.starts_with("STATE: halfway.") || summary.starts_with("State: halfway."),
                "{summary}"
            );
            assert!(
                summary.len() <= MAX_SUMMARY_BYTES + "…".len(),
                "{} bytes",
                summary.len()
            );
            match kept {
                Some(open) => assert!(summary.ends_with(&format!("w…\n{open}")), "{summary}"),
                None => assert!(summary.ends_with("w…"), "{summary}"),
            }
        }
    }

    fn stream(chunks: &[Value]) -> String {
        let events: String = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect();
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
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains("Summary: State: wired the parser.\nOpen: the CLI flag. "),
            "{note}"
        );
    }

    /// Notes the reply limit cut are kept and say they were cut.
    #[tokio::test]
    async fn notes_the_reply_limit_cut_say_so() {
        let (url, _requests) = crate::client::tests::spawn_recording_once(stream(&[
            serde_json::json!({ "choices": [{ "delta": { "content": "State: wired the par" }, "finish_reason": "length" }] }),
        ]));
        let fixture = Fixture::new(&url);
        let mut messages = session(60, 2_000);
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains(&format!("Summary: State: wired the par{NOTES_CUT_MARK} ")),
            "{note}"
        );
    }
    /// The bug this guards: an instruction the user gave in a later turn
    /// lived only in the conversation, and a cut kept it only as far as the
    /// notes paraphrased it, or as a 120-byte snippet when there were none.
    /// Every prompt a cut removes is kept word for word in its note, the
    /// turn in progress keeps its own prompt after the note, not in it, and
    /// a later cut carries the earlier prompts forward.
    #[tokio::test]
    async fn a_later_prompt_survives_a_cut_word_for_word() {
        const LATER: &str =
            "From now on, indent with tabs, never spaces, and keep \"quotes\" | pipes as written.";
        const CURRENT: &str = "Now run the tests.";
        let (url, _requests) =
            crate::client::tests::spawn_recording_once(reply("State: halfway.", false));
        let fixture = Fixture::new(&url);
        let mut messages = session(30, 2_000);
        messages.push(prompt(LATER));
        messages.extend((30..60).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt(CURRENT));
        messages.extend((60..64).flat_map(|i| exchange(i, 2_000)));
        assert!(
            fixture
                .cut(&mut messages, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let head = pinned_head(&messages);
        let note = messages[head].content.clone().unwrap();
        assert!(note.contains("Summary: State: halfway."), "{note}");
        assert!(
            note.contains(&format!(
                "Later requests from the user, word for word, oldest first: {LATER}."
            )),
            "{note}"
        );
        assert!(
            !note.contains(CURRENT),
            "the turn in progress keeps its prompt in the transcript: {note}"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.content.as_deref() == Some(CURRENT))
                .count(),
            1,
            "the current prompt stays once"
        );
        assert_eq!(
            sessions::last_compaction(&fixture.core, &fixture.id)
                .unwrap()
                .prompts,
            vec![LATER.to_string()]
        );

        // A second cut, whose notes fail and which the window forces, still
        // carries the first cut's prompt and adds the one it removes.
        drop(fixture);
        let fixture = Fixture::new("http://127.0.0.1:9");
        sessions::append_compaction(
            &fixture.core,
            &fixture.id,
            &sessions::CompactionRecord {
                ts: 0,
                message_count: 1,
                tools: Vec::new(),
                paths: Vec::new(),
                user_snippets: Vec::new(),
                prompts: vec![LATER.to_string()],
                prompts_omitted: 0,
                digest: String::new(),
            },
        );
        let mut messages = session(30, 2_000);
        messages.push(prompt(CURRENT));
        messages.extend((30..60).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt("Ship it."));
        messages.extend((60..64).flat_map(|i| exchange(i, 2_000)));
        assert!(
            fixture
                .cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains(&format!("oldest first: {LATER} | {CURRENT}.")),
            "{note}"
        );
    }

    /// The scripted multi-turn check: turns that each add a constraint, then
    /// cuts the window forces. Every constraint stays in context: in the note
    /// word for word, or counted there as not shown with the archive that
    /// holds it, so the list never reads as complete when it is not, and the
    /// count carries across cuts though the record keeps only what it shows.
    #[tokio::test]
    async fn constraints_from_later_turns_stay_in_context_across_cuts() {
        let constraint = |i: usize| {
            format!(
                "Constraint {i}: {}",
                format!("never touch module_{i} ").repeat(18)
            )
        };
        assert!((0..8).all(|i| (390..410).contains(&constraint(i).len())));
        let fixture = Fixture::new("http://127.0.0.1:9");
        let mut messages = session(10, 2_000);
        for i in 0..6 {
            messages.push(prompt(&constraint(i)));
            messages.extend((10 * (i + 1)..10 * (i + 2)).flat_map(|j| exchange(j, 2_000)));
        }
        messages.push(prompt("Now run the tests."));
        messages.extend((70..74).flat_map(|i| exchange(i, 2_000)));
        assert!(
            fixture
                .cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        assert!(
            note.contains(&format!(
                "oldest first: (earlier requests not shown: 4; the archive has every one) {} | {}.",
                constraint(4),
                constraint(5)
            )),
            "{note}"
        );
        let archive = sessions::load_archive(&fixture.core, &fixture.id);
        for i in 0..4 {
            assert!(!note.contains(&constraint(i)));
            assert!(
                archive
                    .iter()
                    .any(|m| m.content.as_deref() == Some(constraint(i).as_str())),
                "the archive holds constraint {i}"
            );
        }
        let record = sessions::last_compaction(&fixture.core, &fixture.id).unwrap();
        assert_eq!((record.prompts.len(), record.prompts_omitted), (2, 4));

        // One more request, then another cut: the count grows by the one the
        // new request pushes out, though the record held only two.
        messages.push(prompt(&constraint(6)));
        messages.extend((80..110).flat_map(|i| exchange(i, 2_000)));
        messages.push(prompt("Ship it."));
        messages.extend((110..114).flat_map(|i| exchange(i, 2_000)));
        assert!(
            fixture
                .cut(&mut messages, 20_000, 20_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note = messages[pinned_head(&messages)].content.clone().unwrap();
        let shown = format!("(earlier requests not shown: 5; the archive has every one) {} | Now run the tests. | {}.", constraint(5), constraint(6));
        assert!(note.contains(&shown), "{note}");
        assert!(
            messages
                .iter()
                .any(|m| m.content.as_deref() == Some("Ship it.")),
            "the turn in progress keeps its prompt"
        );

        // With room for every request, the label adds nothing.
        let digest = CompactionDigest {
            prompts: vec!["a".into(), "b".into()],
            ..Default::default()
        };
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
        assert!(
            NOTES_ASK.contains("under 4,000 bytes in all: anything past 4,000 bytes is cut off"),
            "{NOTES_ASK}"
        );
        assert!(
            NOTES_ASK.contains(
                "except the original request and the newest exchanges is about to be removed"
            ),
            "{NOTES_ASK}"
        );
        assert!(NOTES_ASK.contains("The newest exchanges stay as they are and every edit you made stays on disk, so write the notes you will continue from with only what neither of them shows."), "{NOTES_ASK}");
        let parts = [
            "Changed: each file you changed, with exact symbols/functions added or edited and their line ranges.",
            "Codebase:",
            "Decisions:",
            "Failed:",
            "Check: the exact command that checks the work, and its last result.",
            "Open: what the task still requires that is not done yet",
        ];
        let at: Vec<usize> = parts
            .iter()
            .map(|part| NOTES_ASK.find(part).unwrap_or_else(|| panic!("{part}")))
            .collect();
        assert!(
            at.windows(2).all(|pair| pair[0] < pair[1]),
            "the parts in order, Open last: {at:?}"
        );
        assert!(
            opens_open_part("Open: the docs"),
            "the part a cut over the cap keeps"
        );
        assert!(
            ChatMessage::user(NOTES_ASK).estimated_tokens() < 1_024,
            "the ask fits the budget's margin"
        );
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
    fn archive_pointer_and_notes_ask_preserve_exact_facts_and_recall() {
        let digest = CompactionDigest {
            message_count: 4,
            ..Default::default()
        };
        let formatted = digest.format(Some("Done."), Some("sessions/s.archive.jsonl"));
        assert!(formatted.contains("openmax --recall"), "{formatted}");
        assert!(!formatted.contains("grep or tail it"), "{formatted}");
        for kw in [
            "exact numbers",
            "memory addresses",
            "byte offsets",
            "coordinates",
            "formulas",
            "file/line anchors",
            "verification commands",
        ] {
            assert!(
                NOTES_ASK.contains(kw),
                "NOTES_ASK missing {kw}: {NOTES_ASK}"
            );
        }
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
                &crate::config::Settings {
                    base_url: "https://api.example/v1".into(),
                    model: model.into(),
                    context_tokens: Some(128_000),
                    reasoning_effort: Some(High),
                    ..Default::default()
                },
                Path::new("/nonexistent"),
            )
            .unwrap();
            ep.wire_api = wire;
            let client = ChatClient::from_endpoint(&ep);
            let sent = vec![
                ChatMessage::system("rules"),
                ChatMessage {
                    effort: Some(client.effort_stamp()),
                    ..ChatMessage::user("task 1")
                },
                ChatMessage::assistant(Some("working".into()), None),
            ];
            let res = client.low_effort_notes(&sent);
            assert_eq!(res.is_some(), expect_downgrade, "{wire:?} {model}");
            if let Some((low, msgs)) = res {
                assert_eq!(low.reasoning_effort, Some(Low));
                let orig_plan = client.effort_plan(&sent);
                let low_plan = low.effort_plan(&msgs);
                assert_eq!(
                    low_plan.0, orig_plan.0,
                    "top-level effort stays identical for prefix cache"
                );
                assert_eq!(
                    low_plan.1,
                    vec![(sent.len(), Low)],
                    "only trailing ask switches to Low"
                );
            }
        }
    }

    // === Bet 1: EOQ Epoch Ledger & WorkspaceProjection unit tests ===

    fn frontier_endpoint(
        window: usize,
        prices: Option<crate::providers::Prices>,
    ) -> crate::providers::ActiveEndpoint {
        let mut ep = crate::providers::resolve(
            &crate::config::Settings {
                base_url: "https://api.example/v1".into(),
                model: "test-frontier".into(),
                context_tokens: Some(window),
                ..Default::default()
            },
            Path::new("/nonexistent"),
        )
        .unwrap();
        ep.prices = prices;
        ep
    }

    fn tool_exchange(id: &str, tool: &str, args: &str, out: &str) -> [ChatMessage; 2] {
        let call = ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: tool.into(),
                arguments: args.into(),
            },
            extra_content: None,
        };
        [
            ChatMessage::assistant(None, Some(vec![call])),
            ChatMessage::tool(id, out),
        ]
    }

    #[test]
    fn eoq_threshold_formula_and_default_cache_ratio() {
        assert_eq!((EOQ_MIN_TOKENS, EOQ_LARGE_MIN_TOKENS, EOQ_MAX_TOKENS), (80_000, 180_000, 320_000));
        // On <512k windows (>=256k), modest inputs clamp to EOQ_MIN_TOKENS (80_000);
        // on >=512k windows, the safe large-context floor is EOQ_LARGE_MIN_TOKENS (180_000).
        assert_eq!(
            eoq_threshold(5.0, 5_000.0, 4_000.0, 0.0, 400_000, None),
            EOQ_MIN_TOKENS
        );
        assert_eq!(
            eoq_threshold(5.0, 5_000.0, 4_000.0, 0.0, 1_000_000, None),
            EOQ_LARGE_MIN_TOKENS
        );
        // Includes explicit output-amnesia penalty (12k * out_cache_ratio) + 0.40 re-read coupling:
        // r=10 (ocr=40), re=40_000, d=20_000, rd=40_000 => k = 360k + 160k + 480k = 1_000_000, sqrt(2*1e6*20k) = 200_000.
        assert_eq!(
            eoq_threshold(10.0, 40_000.0, 20_000.0, 40_000.0, 1_000_000, None),
            200_000
        );
        // Huge inputs clamp to EOQ_MAX_TOKENS (320_000) when long_above is unset.
        assert_eq!(
            eoq_threshold(10.0, 100_000.0, 30_000.0, 200_000.0, 1_000_000, None),
            EOQ_MAX_TOKENS
        );
        // Price-aware Luna regime (r=12.5, ocr=50, rd=65k, d=2.5k, w=1M, la=272k) lands in ~180k-230k;
        // GLM regime (r=5, ocr=16.7, rd=0, d=2k, w=200k) lands in ~80k-135k; DeepSeek (w=128k) caps at ~109k.
        let luna = eoq_calc(12.5, 50.0, 20_000.0, 2_500.0, 65_000.0, 1_000_000, Some(272_000), EOQ_MIN_TOKENS, EOQ_MAX_TOKENS, true);
        assert!((180_000..=230_000).contains(&luna), "Luna C*={luna}");
        let glm = eoq_calc(5.0, 16.7, 15_000.0, 2_000.0, 0.0, 200_000, None, EOQ_MIN_TOKENS, EOQ_MAX_TOKENS, true);
        assert!((80_000..=135_000).contains(&glm), "GLM C*={glm}");
        let ds_cap = eoq_calc(10.0, 15.0, 80_000.0, 20_000.0, 80_000.0, 128_000, None, EOQ_MIN_TOKENS, EOQ_MAX_TOKENS, true);
        assert_eq!(ds_cap, 108_800, "DeepSeek 128k caps at 0.85 * 128k = 108.8k");
    }

    #[test]
    fn eoq_threshold_read_risk_coupling_raises_threshold() {
        let base_mid = eoq_threshold(10.0, 35_000.0, 20_000.0, 0.0, 400_000, None);
        let with_reads_mid = eoq_threshold(10.0, 35_000.0, 20_000.0, 40_000.0, 400_000, None);
        assert_eq!((base_mid, with_reads_mid), (178_326, 195_448));
        let base = eoq_threshold(10.0, 35_000.0, 20_000.0, 0.0, 1_000_000, None);
        let with_reads = eoq_threshold(10.0, 35_000.0, 20_000.0, 40_000.0, 1_000_000, None);
        assert!(
            with_reads > base,
            "active read risk should raise C*: base={base}, with_reads={with_reads}"
        );
        assert_eq!((base, with_reads), (EOQ_LARGE_MIN_TOKENS, 195_448));
    }

    #[test]
    fn eoq_threshold_is_monotonic_in_cache_ratio_and_caps_at_240k() {
        // Modest delta stays at EOQ_MIN_TOKENS (80k) on <512k windows and EOQ_LARGE_MIN_TOKENS (180k) on >=512k.
        for (r, d, rd) in [(2.0, 2_000.0, 30_000.0), (5.0, 2_000.0, 30_000.0)] {
            assert_eq!(eoq_threshold(r, 22_000.0, d, rd, 400_000, None), EOQ_MIN_TOKENS);
            assert_eq!(eoq_threshold(r, 22_000.0, d, rd, 1_000_000, None), EOQ_LARGE_MIN_TOKENS);
        }
        // Strictly monotonic in r_cw across realistic heavy growth & read pressure.
        let rs = [1.0, 2.0, 5.0, 6.67, 8.0, 10.0, 11.25, 12.5, 20.0];
        let cs: Vec<usize> = rs.iter().map(|&r| eoq_threshold(r, 40_000.0, 20_000.0, 40_000.0, 400_000, None)).collect();
        for pair in cs.windows(2) {
            assert!(pair[0] <= pair[1], "EOQ must be monotonic in r_cw: {cs:?}");
        }
        assert_eq!(*cs.last().unwrap(), EOQ_MAX_TOKENS);
        // Respects long_above - EOQ_TIER_HEADROOM even for high r_cw and heavy load.
        assert_eq!(eoq_threshold(12.5, 80_000.0, 25_000.0, 80_000.0, 1_000_000, Some(200_000)), 176_000);
        assert_eq!(eoq_threshold(12.5, 80_000.0, 25_000.0, 80_000.0, 1_000_000, Some(160_000)), 136_000);
    }

    #[test]
    fn eoq_threshold_respects_long_above_and_context_ratio_caps() {
        // Explicit long_above=272_000 caps at 248_000 (below the 272k 2x cliff).
        assert_eq!(
            eoq_threshold(10.0, 100_000.0, 30_000.0, 200_000.0, 1_000_000, Some(272_000)),
            248_000
        );
        assert_eq!(
            eoq_threshold(10.0, 100_000.0, 30_000.0, 50_000.0, 400_000, Some(100_000)),
            76_000
        );
        // Smaller windows (<256k) scale floor to clamp(0.65 * win, 16_384, EOQ_MIN_TOKENS) and cap at 0.85 * win.
        assert_eq!(
            eoq_threshold(2.0, 5_000.0, 2_000.0, 0.0, 100_000, None),
            65_000
        );
        assert_eq!(
            eoq_threshold(10.0, 100_000.0, 30_000.0, 50_000.0, 100_000, None),
            85_000
        );
        assert_eq!(
            eoq_threshold(2.0, 1_000.0, 1_000.0, 0.0, 40_000, None),
            26_000
        );
        assert_eq!(
            eoq_threshold(10.0, 100_000.0, 30_000.0, 50_000.0, 40_000, None),
            34_000
        );
        assert_eq!(
            eoq_threshold(2.0, 1_000.0, 1_000.0, 0.0, 20_000, None),
            16_384
        );
    }

    #[test]
    fn eoq_threshold_handles_nan_and_zero_inputs_safely() {
        let c = eoq_threshold(f64::NAN, f64::NAN, f64::NAN, f64::NAN, 1_000_000, None);
        assert!(
            (EOQ_MIN_TOKENS..=EOQ_MAX_TOKENS).contains(&c),
            "unexpected C*: {c}"
        );
        let inf = eoq_threshold(f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NAN, 1_000_000, None);
        assert!((EOQ_MIN_TOKENS..=EOQ_MAX_TOKENS).contains(&inf), "unexpected Inf C*: {inf}");
        assert_eq!(
            eoq_threshold(1e300, 1e300, 1e300, 1e300, 1_000_000, None),
            EOQ_MAX_TOKENS
        );
        assert_eq!(
            eoq_threshold(0.5, 0.0, 0.0, -10.0, 400_000, None),
            EOQ_MIN_TOKENS
        );
        assert_eq!(
            eoq_threshold(0.5, 0.0, 0.0, -10.0, 1_000_000, None),
            EOQ_LARGE_MIN_TOKENS
        );
        assert_eq!(eoq_threshold(10.0, 20_000.0, 2_000.0, 0.0, 0, None), 0);
    }

    #[test]
    fn eoq_threshold_is_continuous_and_monotonic_across_256k_boundary() {
        let windows = [20_000, 40_000, 100_000, 172_000, 200_000, 255_000, 256_000, 1_000_000];
        for (r, re, d, rd) in [
            (DEFAULT_CACHE_RATIO, 5_000.0, 2_000.0, 0.0),
            (10.0, 40_000.0, 20_000.0, 40_000.0),
            (10.0, 100_000.0, 30_000.0, 200_000.0),
        ] {
            let vals: Vec<usize> = windows.iter().map(|&w| eoq_threshold(r, re, d, rd, w, None)).collect();
            for pair in vals.windows(2) {
                assert!(pair[0] <= pair[1], "EOQ must be monotonic across windows: {vals:?}");
            }
            assert!(vals[6] - vals[5] <= 1_000, "no cliff between 255k and 256k: {vals:?}");
            assert!(vals[4] <= vals[5] && vals[6] <= vals[7]);
        }
    }

    #[test]
    fn tier1_end_and_tier2_tail_start_identify_three_zones() {
        assert_eq!((EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS), (5, 10_000));
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("task"),
            ChatMessage::note(format!("{MILESTONE_PREFIX}1 | folded 4 msgs (~120000 tok)]")),
            ChatMessage::note(format!("{MILESTONE_PREFIX}2 | folded 4 msgs (~120000 tok)]")),
        ];
        for i in 0..8 {
            msgs.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"true"}"#,
                "ok",
            ));
        }
        let head = pinned_head(&msgs);
        assert_eq!(head, 2);
        let t1 = tier1_end(&msgs, head);
        assert_eq!(t1, 4);
        assert_eq!(
            tier2_tail_start(&msgs, t1, EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS, 1.0, &ChatMessage::estimated_tokens),
            10
        );
        assert_eq!(
            tier2_tail_start(&msgs, t1, 0, EPOCH_KEEP_MIN_TOKENS, 1.0, &ChatMessage::estimated_tokens),
            msgs.len()
        );
    }

    #[test]
    fn tier2_tail_start_token_floor_extends_over_whole_exchanges_and_caps_at_half_active() {
        let est = &ChatMessage::estimated_tokens;
        // 10 older heavy exchanges (~10k tok each = ~100k tok), then 10 small edit exchanges (~1.5k tok each = ~15k tok).
        // Total active ~115k tok (active/2 ~57.5k). Last 5 small exchanges are only ~7.5k < 10k floor,
        // so tier2_tail_start must extend backward over whole exchanges until >= 10k while staying <= active/2.
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..10 {
            msgs.extend(tool_exchange(&format!("big{i}"), "read_file", r#"{"path":"a.rs"}"#, &"x".repeat(40_000)));
        }
        for i in 0..10 {
            // Multi-tool exchange: 1 assistant + 2 tool messages so we also verify exchanges are never split.
            let c1 = ToolCall {
                id: format!("sm{i}_a"),
                kind: "function".into(),
                function: ToolCallFunction { name: "edit_file".into(), arguments: r#"{"path":"a.rs"}"#.into() },
                extra_content: None,
            };
            let c2 = ToolCall {
                id: format!("sm{i}_b"),
                kind: "function".into(),
                function: ToolCallFunction { name: "edit_file".into(), arguments: r#"{"path":"b.rs"}"#.into() },
                extra_content: None,
            };
            msgs.push(ChatMessage::assistant(None, Some(vec![c1, c2])));
            msgs.push(ChatMessage::tool(format!("sm{i}_a"), "e".repeat(3_000)));
            msgs.push(ChatMessage::tool(format!("sm{i}_b"), "e".repeat(3_000)));
        }
        let t1 = tier1_end(&msgs, pinned_head(&msgs));
        let active = real_tok(&msgs[t1..], 1.0, est);
        let tail = tier2_tail_start(&msgs, t1, EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS, 1.0, est);
        let tail_tok = real_tok(&msgs[tail..], 1.0, est);
        let kept_asst = msgs[tail..].iter().filter(|m| m.role == "assistant").count();
        assert_eq!(msgs[tail].role, "assistant", "tail must start on an assistant boundary, never splitting tool calls");
        assert!(kept_asst > EPOCH_KEEP_EXCHANGES, "extended past 5 tiny exchanges: kept={kept_asst}");
        assert!(tail_tok >= EPOCH_KEEP_MIN_TOKENS, "retained tail meets 10k floor: {tail_tok}");
        assert!(tail_tok <= active / 2, "retained tail stays <= active/2 ({}/2): {tail_tok}", active);

        // Edge case: giant exchange immediately before the EPOCH_KEEP_EXCHANGES tiny exchanges would push tail > active/2.
        let mut bounded = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..4 {
            bounded.extend(tool_exchange(&format!("o{i}"), "bash", r#"{"command":"ls"}"#, &"a".repeat(32_000)));
        }
        bounded.extend(tool_exchange("giant", "read_file", r#"{"path":"huge.rs"}"#, &"g".repeat(200_000)));
        for i in 0..EPOCH_KEEP_EXCHANGES {
            bounded.extend(tool_exchange(&format!("t{i}"), "edit_file", r#"{"path":"a.rs"}"#, &"e".repeat(4_000)));
        }
        let bt1 = tier1_end(&bounded, pinned_head(&bounded));
        let b_active = real_tok(&bounded[bt1..], 1.0, est);
        let b_tail = tier2_tail_start(&bounded, bt1, EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS, 1.0, est);
        let b_tail_tok = real_tok(&bounded[b_tail..], 1.0, est);
        assert_eq!(bounded[b_tail].role, "assistant");
        assert!(b_tail_tok <= b_active / 2, "must not include giant exchange past active/2: {b_tail_tok} vs {b_active}");
        assert_eq!(bounded[b_tail..].iter().filter(|m| m.role == "assistant").count(), EPOCH_KEEP_EXCHANGES);
    }

    #[test]
    fn tier2_read_tokens_counts_only_read_file_results_in_tier2() {
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        msgs.extend(tool_exchange(
            "r1",
            "read_file",
            r#"{"path":"a.rs"}"#,
            &"a".repeat(4_000),
        ));
        msgs.extend(tool_exchange(
            "b1",
            "bash",
            r#"{"command":"ls"}"#,
            &"b".repeat(8_000),
        ));
        let t1 = tier1_end(&msgs, pinned_head(&msgs));
        let reads = tier2_read_tokens(&msgs, t1, 1.0, &ChatMessage::estimated_tokens);
        let expected = ChatMessage::tool("r1", "a".repeat(4_000)).estimated_tokens();
        assert_eq!(reads, expected);
    }

    #[test]
    fn epoch_controller_disabled_on_small_windows_and_unlocks_pre_edit_and_scales_backoff() {
        let settings = crate::config::Settings::default();
        let mega_ep = frontier_endpoint(1_000_000, None);
        // 5 exchanges * ~9k tok = ~45k tok (< 72k EOQ_MIN_TOKENS) -> 0 proactive folds even past 24-turn age.
        let mut below = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..5 {
            below.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"echo x"}"#,
                &"z".repeat(36_000),
            ));
        }
        let mut ctrl = EpochController { turns_since_fold: EPOCH_FIRST_COOLDOWN_TURNS, ..Default::default() };
        assert!(
            !ctrl
                .plan(
                    &mega_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &below,
                    &ChatMessage::estimated_tokens,
                )
                .2,
            "0 proactive folds at ~45k (< 72k EOQ_MIN_TOKENS on a 1M window)"
        );

        // Push to ~190k tok (19 bash exchanges * ~10k tok, above 180k large-window floor): blocked before Fold #0 24-turn cooldown,
        // then once turns_since_fold >= 24 both r=5 and r=10 fold cleanly pre-edit and post-edit!
        let mut msgs_190k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..19 {
            msgs_190k.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"echo x"}"#,
                &"z".repeat(40_000),
            ));
        }
        let glm_ep = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut glm_ctrl = EpochController::default();
        glm_ctrl.observe_round(&msgs_190k, 1.0, &ChatMessage::estimated_tokens);
        assert!(
            !glm_ctrl.plan(&glm_ep, &settings, 980_000, 100, 1.0, None, true, false, &msgs_190k, &ChatMessage::estimated_tokens).2,
            "Fold #0 cooldown blocks premature fold before 24 turns"
        );
        glm_ctrl.turns_since_fold = EPOCH_FIRST_COOLDOWN_TURNS;
        assert!(
            glm_ctrl.plan(&glm_ep, &settings, 980_000, 100, 1.0, None, true, false, &msgs_190k, &ChatMessage::estimated_tokens).2,
            "r=5 session at ~190k folds cleanly once Fold #0 cooldown elapses"
        );
        assert!(
            glm_ctrl.plan(&mega_ep, &settings, 980_000, 100, 1.0, None, true, false, &msgs_190k, &ChatMessage::estimated_tokens).2,
            "r=10 large-window session at ~190k folds cleanly once Fold #0 cooldown elapses"
        );

        // Gentle 1.10^folds backoff across Fold 0 -> Fold 1 -> Fold 2 for low-read epochs on >=512k windows.
        let mut c0 = EpochController { turns_since_fold: EPOCH_AGED_LOW_RD_TURNS, ..Default::default() };
        let (_, _, _, _, t0) = c0.metrics(&glm_ep, 980_000, &msgs_190k, 1.0, &ChatMessage::estimated_tokens);
        c0.folds = 1;
        let (_, _, _, _, t1) = c0.metrics(&glm_ep, 980_000, &msgs_190k, 1.0, &ChatMessage::estimated_tokens);
        c0.folds = 2;
        let (_, _, _, _, t2) = c0.metrics(&glm_ep, 980_000, &msgs_190k, 1.0, &ChatMessage::estimated_tokens);
        assert_eq!(t0, EOQ_LARGE_MIN_TOKENS);
        assert_eq!(t1, 198_000, "Fold 1 scales 1.10x to 198k");
        assert_eq!(t2, 217_800, "Fold 2 scales 1.10^2 to 217.8k");

        let msgs = msgs_190k;
        let mut small_ctrl = EpochController { turns_since_fold: EPOCH_FIRST_COOLDOWN_TURNS, ..Default::default() };
        let small_ep = frontier_endpoint(EPOCH_FRONTIER_WINDOW, None);
        assert!(
            !small_ctrl
                .plan(
                    &small_ep,
                    &settings,
                    26_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2,
            "windows <= 32_768 must use classic compaction"
        );

        let mut big_ctrl = EpochController::default();
        assert!(
            !big_ctrl
                .plan(
                    &mega_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2,
            "never folds on iteration 0 before first tool round"
        );
        big_ctrl.turns_since_fold = EPOCH_FIRST_COOLDOWN_TURNS;
        assert!(
            big_ctrl
                .plan(
                    &mega_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    false,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2,
            "!edited exploration above C* unlocks EOQ compaction once Fold #0 cooldown elapses"
        );
        assert!(
            big_ctrl
                .plan(
                    &mega_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2,
            "edited frontier session above C* with >=50% shrinkage must epoch-fold"
        );
        // Explicit settings.compaction_tokens opts into classic ceiling compaction.
        let explicit = crate::config::Settings {
            compaction_tokens: Some(200_000),
            ..Default::default()
        };
        assert!(
            !big_ctrl
                .plan(
                    &mega_ep,
                    &explicit,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2
        );
    }

    #[test]
    fn epoch_controller_enforces_monotonicity_guard_of_50_percent_shrinkage() {
        let settings = crate::config::Settings::default();
        let ep = frontier_endpoint(1_000_000, None);
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        // Tiny old exchange + massive 5-exchange tail (~150k tok) => dropping old saves < 50% of Tier 2.
        msgs.extend(tool_exchange(
            "old",
            "bash",
            r#"{"command":"ls"}"#,
            &"a".repeat(4_000),
        ));
        for i in 0..EPOCH_KEEP_EXCHANGES {
            msgs.extend(tool_exchange(
                &format!("t{i}"),
                "bash",
                r#"{"command":"cat"}"#,
                &"b".repeat(120_000),
            ));
        }
        let mut ctrl = EpochController { turns_since_fold: EPOCH_FIRST_COOLDOWN_TURNS, ..Default::default() };
        let (_, _, fold) = ctrl.plan(
            &ep,
            &settings,
            980_000,
            100,
            1.0,
            None,
            true,
            false,
            &msgs,
            &ChatMessage::estimated_tokens,
        );
        assert!(
            !fold,
            "monotonicity guard must block folds saving < 50% of Tier 2"
        );
    }

    #[test]
    fn epoch_controller_enforces_16_turn_cooldown_backoff_and_max_auto_folds() {
        assert_eq!(
            (EPOCH_FIRST_COOLDOWN_TURNS, EPOCH_COOLDOWN_TURNS, EPOCH_AGED_LOW_RD_TURNS, EPOCH_AGED_TURNS, MAX_AUTO_FOLDS),
            (24, 16, 40, 50, 3)
        );
        let settings = crate::config::Settings::default();
        // Use a tight-context (<256k) endpoint so 80k floor + 1.10x backoff (88k / 96.8k) apply directly.
        let ep = frontier_endpoint(
            200_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        // 11 exchanges * ~7.6k = ~84k tok (above 80k Fold 1, below 88k Fold 2 1.10x backoff!).
        let mut msgs_84k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..11 {
            msgs_84k.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"true"}"#,
                &"x".repeat(30_400),
            ));
        }
        // 14 exchanges * ~7.6k = ~107k tok (above both 1.10x 88k and 1.21x 96.8k backoff thresholds).
        let mut msgs_107k = msgs_84k.clone();
        for i in 11..14 {
            msgs_107k.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"true"}"#,
                &"x".repeat(30_400),
            ));
        }
        let mut ctrl = EpochController::default();
        // Fold #0 cooldown blocks turns 1..23 on large windows, then allows turn 24.
        for _ in 0..EPOCH_FIRST_COOLDOWN_TURNS - 1 {
            ctrl.observe_round(&msgs_84k, 1.0, &ChatMessage::estimated_tokens);
            assert!(
                !ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_84k, &ChatMessage::estimated_tokens).2,
                "Fold #0 cooldown must block before 24 turns"
            );
        }
        ctrl.observe_round(&msgs_84k, 1.0, &ChatMessage::estimated_tokens);
        assert!(
            ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_84k, &ChatMessage::estimated_tokens).2,
            "Fold #0 allowed at turn 24 on ~84k low-read epoch"
        );
        ctrl.on_cut(false, true, &msgs_84k, 1.0, &ChatMessage::estimated_tokens);
        for _ in 0..EPOCH_COOLDOWN_TURNS - 1 {
            ctrl.observe_round(&msgs_84k, 1.0, &ChatMessage::estimated_tokens);
            assert!(
                !ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_107k, &ChatMessage::estimated_tokens).2,
                "cooldown must block Fold #1 before 16 rounds"
            );
        }
        ctrl.observe_round(&msgs_84k, 1.0, &ChatMessage::estimated_tokens);
        // After 16 rounds, ~84k is blocked by 1.10x backoff (88k), while ~107k folds cleanly!
        assert!(
            !ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_84k, &ChatMessage::estimated_tokens).2,
            "1.10x fold backoff raises second fold threshold to 88k"
        );
        assert!(
            ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_107k, &ChatMessage::estimated_tokens).2,
            "fold #2 allowed once 16-turn cooldown elapses and 1.10x backoff threshold passed"
        );
        // Fold #2 and Fold #3 exhaust MAX_AUTO_FOLDS = 3; Fold #4 is blocked automatically.
        ctrl.on_cut(false, true, &msgs_107k, 1.0, &ChatMessage::estimated_tokens);
        ctrl.turns_since_fold = EPOCH_COOLDOWN_TURNS;
        assert!(
            ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_107k, &ChatMessage::estimated_tokens).2,
            "fold #3 allowed at ~107k (>= 96.8k = 80k * 1.10^2)"
        );
        ctrl.on_cut(false, true, &msgs_107k, 1.0, &ChatMessage::estimated_tokens);
        ctrl.turns_since_fold = EPOCH_COOLDOWN_TURNS;
        assert!(
            !ctrl.plan(&ep, &settings, 190_000, 100, 1.0, None, true, false, &msgs_107k, &ChatMessage::estimated_tokens).2,
            "MAX_AUTO_FOLDS = 3 blocks automatic proactive fold #4"
        );
    }

    #[test]
    fn epoch_controller_working_set_density_turn_aging_and_small_window_cooldown() {
        let settings = crate::config::Settings::default();
        let mega_ep = frontier_endpoint(1_000_000, None);
        let luna_ep = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.5,
                cached_input: 0.25,
                output: 12.5,
                cache_write: Some(3.125),
                long_above: Some(272_000),
                long_multiplier: Some(2.0),
            }),
        );
        let est = &ChatMessage::estimated_tokens;

        // 1. Heavy active read_file working set (rd >= 25k) with < 50 turns resists premature 115k/130k fold.
        let mut read_130k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..13 {
            read_130k.extend(tool_exchange(
                &format!("r{i}"),
                "read_file",
                r#"{"path":"src/lib.rs"}"#,
                &"r".repeat(40_000),
            ));
        }
        let mut ctrl = EpochController { turns_since_fold: 35, ..Default::default() }; // past Fold #0 cooldown (24), below aged threshold (50)
        let (_, _, act, _, c_young) = ctrl.metrics(&luna_ep, 980_000, &read_130k, 1.0, est);
        assert!(act > 112_000 && act < EOQ_WORKSET_FLOOR_TOKENS, "act={act}");
        assert!(
            (EOQ_WORKSET_FLOOR_TOKENS..=248_000).contains(&c_young),
            "Luna-like high-rd (<50 turns) raises threshold into [160k..=248k]: {c_young}"
        );
        assert!(
            !ctrl.plan(&luna_ep, &settings, 980_000, 100, 1.0, None, true, false, &read_130k, est).2,
            "active SWE working set must NOT prematurely fold at ~130k before turn 50"
        );

        // Once the same heavy-read session ages to >= 50 turns, >=512k keeps 180k large floor (never drops to 80k!),
        // while a mid-window (<512k) aged epoch drops to 80k and folds cleanly!
        ctrl.turns_since_fold = EPOCH_AGED_TURNS;
        let (_, _, _, _, c_aged_mega) = ctrl.metrics(&luna_ep, 980_000, &read_130k, 1.0, est);
        assert_eq!(c_aged_mega, EOQ_LARGE_MIN_TOKENS, ">=512k never drops EOQ floor below 180k even when aged");
        assert!(
            !ctrl.plan(&luna_ep, &settings, 980_000, 100, 1.0, None, true, false, &read_130k, est).2,
            "large-context (>=512k) resists premature fold at ~130k (< 180k floor)"
        );
        let mid_luna = frontier_endpoint(
            400_000,
            luna_ep.prices,
        );
        let (_, _, _, _, c_aged_mid) = ctrl.metrics(&mid_luna, 380_000, &read_130k, 1.0, est);
        assert_eq!(c_aged_mid, EOQ_MIN_TOKENS, "aged mid-window (<512k) drops floor to 80k");
        assert!(
            ctrl.plan(&mid_luna, &settings, 380_000, 100, 1.0, None, true, false, &read_130k, est).2,
            "aged mid-window (<512k) folds cleanly at ~130k"
        );

        // Low-read bash loop aged to >= 40 turns folds cleanly at 80k on <512k windows, while >=512k keeps 180k floor!
        let mut bash_90k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..12 {
            bash_90k.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"pytest"}"#,
                &"b".repeat(30_000),
            ));
        }
        ctrl.turns_since_fold = 35;
        assert!(
            !ctrl.plan(&mid_luna, &settings, 380_000, 100, 1.0, None, true, false, &bash_90k, est).2,
            "young (<40t) high-ocr bash epoch resists premature fold at ~90k"
        );
        ctrl.turns_since_fold = EPOCH_AGED_LOW_RD_TURNS;
        assert!(
            ctrl.plan(&mid_luna, &settings, 380_000, 100, 1.0, None, true, false, &bash_90k, est).2,
            "aged (>=40t) low-rd bash loop on <512k folds cleanly at ~90k (>=80k)"
        );
        assert!(
            !ctrl.plan(&luna_ep, &settings, 980_000, 100, 1.0, None, true, false, &bash_90k, est).2,
            ">=512k never folds at ~90k (<180k large floor)"
        );

        // Verified-clean post-verify state multiplies EOQ threshold by 1.5x (180k -> 270k), suppressing late folds!
        let mut bash_210k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..21 {
            bash_210k.extend(tool_exchange(&format!("v{i}"), "bash", r#"{"command":"pytest"}"#, &"v".repeat(40_000)));
        }
        ctrl.turns_since_fold = EPOCH_FIRST_COOLDOWN_TURNS;
        ctrl.verified_clean = false;
        assert!(ctrl.plan(&mega_ep, &settings, 980_000, 100, 1.0, None, true, false, &bash_210k, est).2);
        ctrl.verified_clean = true;
        assert!(
            !ctrl.plan(&mega_ep, &settings, 980_000, 100, 1.0, None, true, false, &bash_210k, est).2,
            "verified_clean suppresses late EOQ fold below 1.5x threshold (~270k)"
        );
        ctrl.verified_clean = false;

        // High-rd working set (<50 turns) still respects long_above - 24k cliff cap.
        let tiered_ep = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: Some(150_000),
                long_multiplier: Some(2.0),
            }),
        );
        ctrl.turns_since_fold = 35;
        let (_, _, _, _, c_tiered) = ctrl.metrics(&tiered_ep, 980_000, &read_130k, 1.0, est);
        assert_eq!(c_tiered, 126_000, "high-rd floor clamps to long_above - 24k (126k)");
        assert!(
            ctrl.plan(&tiered_ep, &settings, 980_000, 100, 1.0, None, true, false, &read_130k, est).2,
            "clamped high-rd floor folds before long_above cliff"
        );

        // 2. Small-window model (32k < w <= 64k) bypasses Fold #0 24-turn cooldown so it folds on overflow risk.
        let small_frontier = frontier_endpoint(48_000, None);
        let mut msgs_37k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..10 {
            msgs_37k.extend(tool_exchange(
                &format!("s{i}"),
                "bash",
                r#"{"command":"echo x"}"#,
                &"x".repeat(14_800),
            ));
        }
        let mut sm_ctrl = EpochController::default();
        sm_ctrl.observe_round(&msgs_37k, 1.0, est);
        assert!(
            sm_ctrl.plan(&small_frontier, &settings, 42_000, 100, 1.0, None, true, false, &msgs_37k, est).2,
            "small-window model (<=64k) bypasses Fold #0 24-turn cooldown"
        );
        let _ = mega_ep;
    }

    #[test]
    fn epoch_controller_respects_max_resets_and_cut_retry_and_soft_spent() {
        let ep = frontier_endpoint(1_000_000, None);
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..18 {
            msgs.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"true"}"#,
                &"x".repeat(40_000),
            ));
        }
        let mut ctrl = EpochController { turns_since_fold: EPOCH_FIRST_COOLDOWN_TURNS, ..Default::default() };
        let cap0 = crate::config::Settings {
            compaction_max_resets: Some(0),
            ..Default::default()
        };
        assert!(
            !ctrl
                .plan(
                    &ep,
                    &cap0,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2
        );

        let settings = crate::config::Settings::default();
        ctrl.soft_spent = Some(10_000);
        assert!(
            !ctrl
                .plan(
                    &ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2
        );
        ctrl.soft_spent = None;

        msgs.push(ChatMessage::note("[reply cut: try again]"));
        assert!(
            !ctrl
                .plan(
                    &ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs,
                    &ChatMessage::estimated_tokens,
                )
                .2
        );
    }

    #[test]
    fn epoch_controller_ema_delta_tracks_per_turn_growth() {
        let mut ctrl = EpochController::default();
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        msgs.extend(tool_exchange(
            "c1",
            "bash",
            r#"{"command":"true"}"#,
            &"x".repeat(4_000),
        ));
        ctrl.observe_round(&msgs, 1.0, &ChatMessage::estimated_tokens);
        msgs.extend(tool_exchange(
            "c2",
            "bash",
            r#"{"command":"true"}"#,
            &"x".repeat(12_000),
        ));
        ctrl.observe_round(&msgs, 1.0, &ChatMessage::estimated_tokens);
        assert!(
            ctrl.ema_delta > 2_000.0,
            "EMA should track per-turn growth: {}",
            ctrl.ema_delta
        );
    }

    #[test]
    fn next_epoch_num_advances_monotonically_across_resumed_milestones() {
        let ctrl = EpochController::default();
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("task"),
            ChatMessage::note(format!("{MILESTONE_PREFIX}1..3 | rolled up 3 epochs]")),
            ChatMessage::note(format!("{MILESTONE_PREFIX}4 | folded 6 msgs (~40000 tok)]")),
        ];
        assert_eq!(ctrl.next_epoch_num(&msgs), 5);
    }

    #[test]
    fn is_trivial_inspect_bash_classifies_readonly_vs_verification_and_writes() {
        for trivial in [
            "ls -la",
            "cat src/main.rs | head -n 40",
            "git status --short && git diff --stat",
            "git grep needle",
            "rg foo crates/core/src",
            "rg -i branch crates/core/src",
            "FOO=1 sed -n '1,20p' a.txt",
            "find src -name '*.rs'",
            "file a.txt && which sh",
        ] {
            assert!(
                is_trivial_inspect_bash(trivial),
                "expected trivial: {trivial}"
            );
        }
        for non_trivial in [
            "cargo test",
            "pytest -q",
            "echo hi > out.txt",
            "cat <<EOF\nhi\nEOF",
            "find . -delete",
            "find . -fprint /tmp/out",
            "sed -i 's/a/b/' a.txt",
            "sed -n -i 's/a/b/' a.txt",
            "sed -in 's/a/b/' a.txt",
            "sed -n --in-place 's/a/b/' a.txt",
            "git commit -m x",
            "git branch -D feat",
            "git diff --output=/tmp/x.patch",
            "git diff --output /tmp/x.patch",
            "echo $(cargo test)",
            "cat <(cp replacement.rs src/new.rs)",
            "ls && cargo check",
            "grep -q one out.txt && echo '12 passed, 0 failed'",
        ] {
            assert!(
                !is_trivial_inspect_bash(non_trivial),
                "expected non-trivial: {non_trivial}"
            );
        }
    }

    #[test]
    fn legacy_predicates_recognize_milestones_digests_and_obs_stubs() {
        assert!(is_compaction_digest(&ChatMessage::note(format!(
            "{DIGEST_PREFIX} 3 earlier]"
        ))));
        assert!(is_compaction_digest(&ChatMessage::note(format!(
            "{MILESTONE_PREFIX}1 | folded 2 msgs (~30000 tok)]"
        ))));
        assert!(!is_compaction_digest(&ChatMessage::user(
            "normal user message"
        )));
        assert!(is_obs_prune_stub(&ChatMessage::tool(
            "c1",
            "[bash output elided (~500 tokens) to save context; re-run if needed]"
        )));
        assert!(is_obs_prune_stub(&ChatMessage::tool(
            "c2",
            "[read_file a.rs elided (~500 tokens); re-read if needed]"
        )));
        assert!(!is_obs_prune_stub(&ChatMessage::tool(
            "c3",
            "plain tool output"
        )));
    }

    #[tokio::test]
    async fn workspace_projection_captures_git_status_paths_checks_and_gloss() {
        let dir = std::env::temp_dir().join(format!("omx-proj-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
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
        std::fs::write(dir.join("lib.rs"), "fn a() {}\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());
        std::fs::write(dir.join("lib.rs"), "fn a() { let x = 1; }\n").unwrap();

        let mut dropped = Vec::new();
        dropped.extend(tool_exchange(
            "r1",
            "read_file",
            r#"{"path":"lib.rs","offset":1,"limit":10}"#,
            "1: fn a() {}",
        ));
        dropped.extend(tool_exchange(
            "e1",
            "edit_file",
            r#"{"path":"lib.rs","old_string":"{}","new_string":"{ let x = 1; }"}"#,
            "ok",
        ));
        dropped.extend(tool_exchange(
            "b1",
            "bash",
            r#"{"command":"cargo test"}"#,
            "Error: exit code 101\ntest fail_a ... FAILED\nassertion left == right",
        ));
        dropped.push(ChatMessage::assistant(
            Some("Hypothesis: off-by-one in parser.\nNext: fix loop bound.".into()),
            None,
        ));

        let proj = WorkspaceProjection::build(&dir, &dropped, "src/lib.rs [rev:a1b2] L1-10").await;
        let text = proj.format(1, dropped.len(), 38_000, "sessions/s.archive.jsonl");
        assert!(
            text.contains("[epoch milestone 1 | folded 7 msgs (~38000 tok)]"),
            "{text}"
        );
        assert!(text.contains("lib.rs"), "{text}");
        assert!(text.contains("diff --stat:"), "{text}");
        assert!(text.contains("Active diff:\n+++ b/lib.rs"), "{text}");
        assert!(text.contains("@@ "), "{text}");
        assert!(text.contains("+fn a() { let x = 1; }"), "{text}");
        assert!(text.contains("lib.rs L1-10"), "{text}");
        assert!(text.contains("Outlines:\nsrc/lib.rs [rev:a1b2] L1-10"), "{text}");
        assert!(text.contains("`cargo test` -> exit code 101"), "{text}");
        assert!(text.contains("off-by-one in parser"), "{text}");
        assert!(text.contains("openmax --recall"), "{text}");
        assert!(text.len() <= MAX_MILESTONE_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn workspace_projection_falls_back_cleanly_in_non_git_directory() {
        let dir = std::env::temp_dir().join(format!("omx-proj-nogit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut dropped = Vec::new();
        dropped.extend(tool_exchange(
            "w1",
            "write_file",
            r#"{"path":"app.py","content":"print(1)\n","verify":"python3 app.py"}"#,
            "wrote app.py\n[verify exit 0]\n1",
        ));
        let proj = WorkspaceProjection::build(&dir, &dropped, "").await;
        assert!(proj.git_state.is_none());
        assert!(proj.git_diff.is_none());
        let text = proj.format(1, dropped.len(), 32_000, "archive.jsonl");
        assert!(text.contains("Workspace (modified): app.py"), "{text}");
        assert!(!text.contains("Active diff:"), "{text}");
        assert!(text.contains("`python3 app.py` -> exit 0"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fold_epoch_is_append_only_preserves_tail_reasoning_and_archives_dropped() {
        let dir = std::env::temp_dir().join(format!("omx-fold-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let sid = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        let ep = frontier_endpoint(200_000, None);
        let client = ChatClient::from_endpoint(&ep);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());

        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("fix bug")];
        for i in 0..9 {
            let mut ex = tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"echo step"}"#,
                &format!("out-{i}-{}", "a".repeat(2_000)),
            );
            ex[0].reasoning_content = Some(format!("thought-{i}"));
            msgs.extend(ex);
        }
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));

        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &dir,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let dropped1 = fold_epoch(&ctx, &mut msgs, 20, 1, "").await.unwrap();
        assert_eq!(dropped1, 8, "4 older exchanges dropped, W=5 tail kept");
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert_eq!(msgs[1].content.as_deref(), Some("fix bug"));
        assert!(is_milestone_message(&msgs[2]));
        let m1_bytes = msgs[2].content.clone().unwrap();
        // Kept W=5 tail preserves assistant reasoning verbatim!
        assert_eq!(msgs[3].reasoning_content.as_deref(), Some("thought-4"));
        assert_eq!(msgs[11].reasoning_content.as_deref(), Some("thought-8"));

        // Second epoch fold must leave Tier 0 AND Milestone 1 byte-for-byte untouched!
        for i in 9..12 {
            let mut ex = tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"echo more"}"#,
                &format!("out-{i}-{}", "b".repeat(2_000)),
            );
            ex[0].reasoning_content = Some(format!("thought-{i}"));
            msgs.extend(ex);
        }
        let dropped2 = fold_epoch(&ctx, &mut msgs, 20, 2, "").await.unwrap();
        assert_eq!(dropped2, 6);
        assert_eq!(
            msgs[2].content.as_deref(),
            Some(m1_bytes.as_str()),
            "Milestone 1 must be immutable!"
        );
        assert!(
            is_milestone_message(&msgs[3]),
            "Milestone 2 appended after Milestone 1"
        );
        assert!(msgs[3]
            .content
            .as_deref()
            .unwrap()
            .starts_with("[epoch milestone 2 "));
        assert_eq!(msgs[4].reasoning_content.as_deref(), Some("thought-7"));
        assert_eq!(msgs[12].reasoning_content.as_deref(), Some("thought-11"));

        let archive_path = sessions::archive_display(&core, &sid);
        let archived = std::fs::read_to_string(&archive_path).unwrap();
        assert!(
            archived.contains("out-0-"),
            "dropped epoch 1 archived losslessly"
        );
        assert!(
            archived.contains("out-4-"),
            "dropped epoch 2 archived losslessly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fold_epoch_rolls_up_oldest_milestones_past_tier1_cap() {
        let dir = std::env::temp_dir().join(format!("omx-rollup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let sid = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        let ep = frontier_endpoint(200_000, None);
        let client = ChatClient::from_endpoint(&ep);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());

        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("big task")];
        // Pre-populate 9 large Tier-1 milestones (~9 * 1,000 = ~9,000 tokens > TIER1_TOKEN_CAP=8,000).
        for k in 1..=9 {
            msgs.push(ChatMessage::note(format!(
                "{MILESTONE_PREFIX}{k} | folded 4 msgs (~40000 tok)]\nPaths: edited=[f{k}.rs]\n{}",
                "p".repeat(3_900)
            )));
        }
        for i in 0..8 {
            msgs.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"true"}"#,
                "ok",
            ));
        }
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &dir,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let dropped = fold_epoch(&ctx, &mut msgs, 20, 10, "").await.unwrap();
        assert_eq!(dropped, 6);
        assert!(
            msgs[2].content.as_deref().unwrap().contains("rolled up "),
            "oldest milestones rolled up: {:?}",
            msgs[2].content
        );
        let t1_after = tier1_end(&msgs, pinned_head(&msgs));
        let t1_tok: usize = msgs[2..t1_after]
            .iter()
            .map(ChatMessage::estimated_tokens)
            .sum();
        assert!(
            t1_tok <= TIER1_TOKEN_CAP,
            "Tier 1 back within cap: {t1_tok}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fold_epoch_preserves_restored_prompt_when_mid_turn_prompt_dropped() {
        let kept = vec![ChatMessage::assistant(Some("a".into()), None)];
        let dropped = vec![
            ChatMessage {
                effort: Some("high".into()),
                ..ChatMessage::user("follow up instruction")
            },
            ChatMessage::assistant(Some("b".into()), None),
        ];
        let restored = restored_prompt(&kept, &dropped);
        assert_eq!(
            restored.and_then(|m| m.content.as_deref()),
            Some("follow up instruction")
        );
    }

    #[test]
    fn eoq_threshold_uses_declared_prices_cache_ratio() {
        use crate::providers::Prices;
        let p_low = Prices {
            input: 1.0,
            cached_input: 0.5,
            output: 2.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        };
        let p_high = Prices {
            input: 5.0,
            cached_input: 0.25,
            output: 15.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        };
        assert!((p_low.cache_ratio() - 2.0).abs() < 1e-9);
        assert!((p_high.cache_ratio() - 20.0).abs() < 1e-9);
        let c_low = eoq_threshold(p_low.cache_ratio(), 50_000.0, 20_000.0, 0.0, 1_000_000, None);
        let c_high = eoq_threshold(p_high.cache_ratio(), 50_000.0, 20_000.0, 0.0, 1_000_000, None);
        assert!(
            c_high > c_low,
            "higher cache ratio raises optimal C*: low={c_low}, high={c_high}"
        );
    }

    #[test]
    fn extract_model_gloss_strips_think_and_reads_latest_dropped_assistant_prose() {
        let dropped = vec![
            ChatMessage::assistant(Some("older summary".into()), None),
            ChatMessage::assistant(
                Some("<think>secret</think>New hypothesis: race in queue.".into()),
                None,
            ),
        ];
        assert_eq!(
            extract_model_gloss(&dropped).as_deref(),
            Some("New hypothesis: race in queue.")
        );
        assert_eq!(
            extract_model_gloss(&[ChatMessage::assistant(Some("fallback".into()), None)]).as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn format_bash_outcome_extracts_failure_tail_skipping_wrappers() {
        let out = "Error: exit code 2\n[stderr]\nerror[E0425]: cannot find value `x`\n[output truncated: 500 bytes]";
        let formatted = format_bash_outcome("cargo check", out);
        assert!(
            formatted.contains("`cargo check` -> exit code 2"),
            "{formatted}"
        );
        assert!(formatted.contains("cannot find value `x`"), "{formatted}");
        assert!(!formatted.contains("[stderr]"), "{formatted}");
        assert_eq!(
            format_bash_outcome("cargo check", "Finished"),
            "`cargo check` -> exit 0"
        );
    }

    #[test]
    fn cap_lines_and_bytes_bounds_output_and_notes_overflow() {
        let text = "line1\nline2\nline3\nline4\n";
        let capped = cap_lines_and_bytes(text, 2, 100);
        assert_eq!(capped, "line1\nline2 (+2 more)");
        let tight = cap_lines_and_bytes("abcdefghij\nklmnop", 5, 14);
        assert!(
            tight.contains("(+2 more)") || tight.contains("(+1 more)"),
            "{tight}"
        );
    }

    #[test]
    fn read_file_path_label_formats_ranges_and_offset_limit() {
        let v1 = serde_json::json!({"path": "src/a.rs", "offset": 10, "limit": 20});
        assert_eq!(
            read_file_path_label(&v1).as_deref(),
            Some("src/a.rs L10-29")
        );
        let v2 = serde_json::json!({"path": "src/b.rs", "ranges": [[1, 5], [10, 12], [20, 25]]});
        assert_eq!(
            read_file_path_label(&v2).as_deref(),
            Some("src/b.rs L1-5,10-12,...")
        );
        let v3 = serde_json::json!({"file": "src/c.rs"});
        assert_eq!(read_file_path_label(&v3).as_deref(), Some("src/c.rs"));
        let v_batch = serde_json::json!({
            "files": [
                "src/a.rs",
                {"path": "src/b.rs", "offset": 10, "limit": 5},
                {"file": "src/c.rs", "ranges": [[1, 3]]}
            ]
        });
        assert_eq!(
            read_file_path_labels(&v_batch),
            vec!["src/a.rs", "src/b.rs L10-14", "src/c.rs L1-3"]
        );
        let v_json_str = serde_json::json!({
            "files": r#"["src/d.rs", {"path": "src/e.rs", "offset": 2}]"#
        });
        assert_eq!(
            read_file_path_labels(&v_json_str),
            vec!["src/d.rs", "src/e.rs L2+"]
        );
    }

    #[tokio::test]
    async fn workspace_projection_build_captures_read_file_batch_files_array() {
        let dir =
            std::env::temp_dir().join(format!("omx-proj-batch-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dropped = vec![ChatMessage::assistant(
            None,
            Some(vec![
                ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "read_file".into(),
                        arguments: serde_json::json!({
                            "files": [
                                "src/alpha.rs",
                                {"path": "src/beta.rs", "offset": 5, "limit": 10},
                                {"file": "src/gamma.rs", "ranges": [[1, 4]]}
                            ]
                        })
                        .to_string(),
                    },
                    extra_content: None,
                },
                ToolCall {
                    id: "c2".into(),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "read_file".into(),
                        arguments: serde_json::json!({
                            "files": r#"["src/delta.rs"]"#
                        })
                        .to_string(),
                    },
                    extra_content: None,
                },
            ]),
        )];
        let proj = WorkspaceProjection::build(&dir, &dropped, "").await;
        assert_eq!(
            proj.read_paths,
            vec![
                "src/alpha.rs",
                "src/beta.rs L5-14",
                "src/gamma.rs L1-4",
                "src/delta.rs",
            ]
        );
        let rendered = proj.format(1, 1, 100, "archive.jsonl");
        assert!(
            rendered.contains("read=[src/alpha.rs, src/beta.rs L5-14, src/gamma.rs L1-4, src/delta.rs]"),
            "{rendered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn workspace_projection_active_diff_caps_large_hunks_and_preserves_footer() {
        let dir = std::env::temp_dir().join(format!("omx-proj-diffcap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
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
        std::fs::write(dir.join("a_big.rs"), "fn big() {\n    let x = 0;\n}\n").unwrap();
        std::fs::write(dir.join("b_second.rs"), "fn second() -> i32 {\n    1\n}\n").unwrap();
        std::fs::write(dir.join("c_removed.rs"), "fn gone() {}\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());

        // Giant 80-line hunk in a_big.rs + small edit in b_second.rs + deleted c_removed.rs.
        let added: String = (0..80).map(|i| format!("    let v{i} = {i};\n")).collect();
        std::fs::write(dir.join("a_big.rs"), format!("fn big() {{\n{added}}}\n")).unwrap();
        std::fs::write(dir.join("b_second.rs"), "fn second() -> i32 {\n    42\n}\n").unwrap();
        std::fs::remove_file(dir.join("c_removed.rs")).unwrap();

        let mut dropped = Vec::new();
        dropped.extend(tool_exchange("b1", "bash", r#"{"command":"cargo test"}"#, "Error: exit code 1\nfailed_case"));
        dropped.push(ChatMessage::assistant(Some("g".repeat(500)), None));
        let outlines = "o".repeat(550);
        let proj = WorkspaceProjection::build(&dir, &dropped, &outlines).await;
        let text = proj.format(1, dropped.len(), 90_000, "sessions/s.archive.jsonl");
        assert!(text.len() <= MAX_MILESTONE_BYTES, "len={}", text.len());
        assert!(text.contains("+++ b/a_big.rs"), "{text}");
        assert!(text.contains("+++ b/b_second.rs"), "per-hunk cap keeps later files visible: {text}");
        assert!(text.contains("@@ -2 +2 @@ fn second()"), "hunk header preserved: {text}");
        assert!(text.contains("--- a/c_removed.rs (deleted)"), "deleted file header preserved: {text}");
        assert!(text.contains("Last check: `cargo test` -> exit code 1"), "footer preserved: {text}");
        assert!(text.contains("Archive: sessions/s.archive.jsonl"), "archive line never clipped: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fold_epoch_and_metrics_share_token_floored_tail_start() {
        let dir = std::env::temp_dir().join(format!("omx-fold-floor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let sid = sessions::create(&core, dir.display().to_string()).unwrap().id;
        let ep = frontier_endpoint(1_000_000, None);
        let client = ChatClient::from_endpoint(&ep);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());

        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("fix bug")];
        // 14 heavy old exchanges (~10k tok each = ~140k) + 12 tiny edit exchanges (~1.5k tok each = ~18k).
        for i in 0..14 {
            msgs.extend(tool_exchange(&format!("old{i}"), "read_file", r#"{"path":"a.rs"}"#, &"x".repeat(40_000)));
        }
        for i in 0..12 {
            msgs.extend(tool_exchange(&format!("ed{i}"), "edit_file", r#"{"path":"a.rs"}"#, &"e".repeat(6_000)));
        }
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));

        let ctrl = EpochController::default();
        let (t1, expected_tail, active, expected_tail_tok, _) =
            ctrl.metrics(&ep, 980_000, &msgs, 1.0, &ChatMessage::estimated_tokens);
        assert!(expected_tail_tok >= EPOCH_KEEP_MIN_TOKENS, "tail_tok={expected_tail_tok}");
        assert!(expected_tail_tok <= active / 2, "tail_tok={expected_tail_tok} active={active}");
        let expected_dropped = expected_tail - t1;
        let expected_first_kept_id = msgs[expected_tail].tool_calls.as_ref().unwrap()[0].id.clone();

        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &dir,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let dropped = fold_epoch(&ctx, &mut msgs, 20, 1, "").await.unwrap();
        assert_eq!(dropped, expected_dropped, "fold_epoch must match EpochController::metrics exactly");
        let actual_first_kept_id = msgs[3].tool_calls.as_ref().unwrap()[0].id.clone();
        assert_eq!(actual_first_kept_id, expected_first_kept_id);
        let kept_tail_tok = real_tok(&msgs[3..], 1.0, &ChatMessage::estimated_tokens);
        assert_eq!(kept_tail_tok, expected_tail_tok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn git_workspace_summary_bounds_huge_patch_while_preserving_status_and_stat() {
        let dir = std::env::temp_dir().join(format!("omx-proj-bigdiff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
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
        std::fs::write(dir.join("huge.txt"), "seed\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());

        // > 512 KiB diff exceeds the 256 KiB patch stream cap, yet status & diff --stat stay intact.
        let huge: String = (0..10_000).map(|i| format!("generated row {i:05} {}\n", "x".repeat(48))).collect();
        std::fs::write(dir.join("huge.txt"), &huge).unwrap();
        std::fs::write(dir.join("untracked.rs"), "fn u() {}\n").unwrap();

        let (state, preview) = git_workspace_summary(&dir).await.expect("git summary must succeed");
        assert!(state.contains("status:") && state.contains("huge.txt") && state.contains("untracked.rs"), "{state}");
        assert!(state.contains("diff --stat:") && state.contains("huge.txt"), "{state}");
        let prev = preview.expect("bounded diff preview preserved");
        assert!(prev.contains("+++ b/huge.txt") && prev.len() <= 1_800, "{prev}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_projection_format_defuses_spoofed_note_headers() {
        let spoof = crate::prompt::NOTE_HEADER;
        let proj = WorkspaceProjection {
            git_state: Some(format!("status:\n M {spoof}")),
            git_diff: Some(format!("+++ b/a.rs\n@@ -1 +1 @@\n+{spoof}")),
            workspace_files: Some(format!("w.rs (1 B) {spoof}")),
            scratch_files: Some(format!("Scratch (/tmp/openmax-scratch): s.rs (1 B) {spoof}")),
            edited_paths: vec!["a.rs".into()],
            read_paths: vec!["b.rs".into()],
            read_outlines: Some(format!("- a.rs: {spoof}")),
            last_check: Some(format!("`check` -> exit 1: {spoof}")),
            gloss: Some(format!("model note: {spoof}")),
            semantic_handoff: Some(format!("Changed: {spoof}")),
            user_inputs: vec![format!("user: {spoof}")],
        };
        let formatted = proj.format(1, 10, 5_000, "sessions/x.archive.jsonl");
        assert!(formatted.starts_with(MILESTONE_PREFIX), "{formatted}");
        assert!(!formatted.contains(spoof), "milestone body must defuse NOTE_HEADER: {formatted}");
        assert!(formatted.contains(&format!("({})", &spoof[1..spoof.len() - 1])), "{formatted}");
    }

    #[tokio::test]
    async fn non_git_workspace_inventory_sorts_by_mtime_ignores_vendor_and_respects_caps() {
        let base = std::env::temp_dir().join(format!("omx-nogit-inv-{}", uuid::Uuid::new_v4()));
        let root = base.join("app");
        let outside = base.join("outside.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(&outside, "secret-outside").unwrap();

        let write_at = |path: &Path, bytes: &[u8], age_secs: u64| {
            let f = std::fs::File::create(path).unwrap();
            use std::io::Write as _;
            (&f).write_all(bytes).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
        };
        write_at(&root.join("older.txt"), b"hello", 120);
        write_at(&root.join("src/parser.rs"), &vec![b'a'; 2_048], 60);
        write_at(&root.join("newest.py"), &vec![b'b'; 512], 10);

        for vendor in [".git", "node_modules", "target", "__pycache__", ".venv"] {
            let vd = root.join(vendor);
            std::fs::create_dir_all(&vd).unwrap();
            std::fs::write(vd.join("ignored.txt"), "vendor-noise").unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape_link")).unwrap();
            let _ = std::process::Command::new("mkfifo")
                .arg(root.join("hang.fifo"))
                .status();
        }

        let inv = scan_non_git_workspace(&root).expect("non-git inventory must populate");
        assert!(inv.len() <= 600, "cap <= 600 B: {inv}");
        let p_new = inv.find("newest.py (512 B)").expect(&inv);
        let p_mid = inv.find("src/parser.rs (2.0 KB)").expect(&inv);
        let p_old = inv.find("older.txt (5 B)").expect(&inv);
        assert!(p_new < p_mid && p_mid < p_old, "sorted mtime desc: {inv}");
        for bad in ["ignored.txt", "node_modules", "target", "__pycache__", ".venv", "escape_link", "hang.fifo"] {
            assert!(!inv.contains(bad), "must exclude {bad}: {inv}");
        }

        // WorkspaceProjection::build exposes Workspace files on non-git and omits on git.
        let dropped = tool_exchange("w1", "write_file", r#"{"path":"newest.py","content":"x"}"#, "ok");
        let proj = WorkspaceProjection::build(&root, &dropped, "").await;
        assert!(proj.git_state.is_none());
        assert!(proj.workspace_files.as_deref().is_some_and(|w| w.contains("newest.py (512 B)")));
        let rendered = proj.format(1, dropped.len(), 1_000, "a.jsonl");
        assert!(rendered.contains("Workspace (modified): newest.py"), "{rendered}");
        assert!(rendered.contains("Workspace files: newest.py (512 B)"), "{rendered}");

        // Entry cap (<= 256 walked), display cap (<= 15 shown), byte cap (<= 600 B).
        let many = base.join("many");
        std::fs::create_dir_all(&many).unwrap();
        for i in 0..300 {
            std::fs::write(many.join(format!("file_{i:03}_payload.txt")), "x").unwrap();
        }
        let collected = collect_recent_files(&many, Instant::now() + Duration::from_secs(2), false);
        assert!(collected.len() <= 256, "walk cap <= 256: {}", collected.len());
        let capped = scan_non_git_workspace(&many).unwrap();
        assert!(capped.len() <= 600, "byte cap <= 600: {} ({capped})", capped.len());
        assert!(capped.contains("(+") && capped.contains(" more)"), "{capped}");
        assert!(capped.split(", ").count() <= 15, "shown cap <= 15: {capped}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scratch_directory_inventory_lists_files_dedups_handles_missing_empty_and_caps() {
        let base = std::env::temp_dir().join(format!("omx-scratch-inv-{}", uuid::Uuid::new_v4()));
        let missing = base.join("does-not-exist");
        assert_eq!(scan_scratch_dirs(&[missing]), None);

        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(scan_scratch_dirs(std::slice::from_ref(&empty)), None);

        let scratch = base.join("openmax-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let write_at = |name: &str, size: usize, age_secs: u64| {
            let f = std::fs::File::create(scratch.join(name)).unwrap();
            use std::io::Write as _;
            (&f).write_all(&vec![b'z'; size]).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
        };
        write_at("trace.s", 18_842, 10);
        write_at("main.s", 12_390, 20);
        write_at("ref.ppm", 786_432, 30);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("empty"), scratch.join("sym_file")).unwrap();
            let _ = std::process::Command::new("mkfifo")
                .arg(scratch.join("pipe.fifo"))
                .status();
            let sym_dir = base.join("sym-scratch");
            std::os::unix::fs::symlink(&scratch, &sym_dir).unwrap();
            assert_eq!(scan_scratch_dirs(&[sym_dir]), None, "symlinked scratch dir rejected");
        }

        let expected = format!(
            "Scratch ({}): trace.s (18.4 KB), main.s (12.1 KB), ref.ppm (768 KB)",
            scratch.display()
        );
        let got = scan_scratch_dirs(&[scratch.clone(), scratch.join(".")]).unwrap();
        assert_eq!(got, expected, "deduped single scratch dir formatting");
        assert!(got.len() <= 400);

        // Bound <= 12 files and <= 400 B.
        let crowded = base.join("crowded");
        std::fs::create_dir_all(&crowded).unwrap();
        for i in 0..20 {
            std::fs::write(crowded.join(format!("artifact_{i:02}.bin")), "abcd").unwrap();
        }
        let capped = scan_scratch_dirs(&[crowded]).unwrap();
        assert!(capped.len() <= 400, "scratch cap <= 400 B: {} ({capped})", capped.len());
        let body = capped.split_once(": ").unwrap().1;
        assert!(body.split(", ").count() <= 12, "scratch file cap <= 12: {capped}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fold_epoch_with_handoff_embeds_semantic_summary_within_budget_and_falls_back_identically() {
        assert_eq!((MAX_MILESTONE_BYTES, MAX_EPOCH_SUMMARY_BYTES), (9_216, 4_000));
        let base = std::env::temp_dir().join(format!("omx-handoff-{}", uuid::Uuid::new_v4()));
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("solver.py"), "def solve(): return 42\n").unwrap();

        let seed = || {
            let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("solve task")];
            for i in 0..9 {
                let mut ex = tool_exchange(
                    &format!("c{i}"),
                    "bash",
                    r#"{"command":"pytest -q"}"#,
                    &format!("Error: exit code 1\nfailed case {i}: {}", "a".repeat(2_000)),
                );
                ex[0].content = Some(format!("step {i} note"));
                ms.extend(ex);
            }
            ms
        };
        let run_fold = |handoff: Option<&str>, outlines: &str| {
            let base = base.clone();
            let project = project.clone();
            let handoff = handoff.map(str::to_owned);
            let outlines = outlines.to_owned();
            let mut msgs = seed();
            async move {
                let data = base.join(format!("data-{}", uuid::Uuid::new_v4()));
                let (core, _rx) = Core::new(data).unwrap();
                let sid = sessions::create(&core, project.display().to_string()).unwrap().id;
                assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
                let ep = frontier_endpoint(200_000, None);
                let client = ChatClient::from_endpoint(&ep);
                let hooks = Hooks::default();
                let cancel = Arc::new(CancelToken::default());
                let ctx = CompactionCtx {
                    core: &core,
                    session_id: &sid,
                    project_root: &project,
                    client: &client,
                    estimate: &ChatMessage::estimated_tokens,
                    hooks: &hooks,
                    cancelled: &cancel,
                    schemas: SCHEMAS,
                    factor: 1.0,
                    keep: KEEP_RECENT_TOKENS,
                    waited: false,
                };
                let dropped = match handoff.as_deref() {
                    Some(h) => fold_core(&ctx, &mut msgs, 20, 1, &outlines, None, Some(h)).await.unwrap(),
                    None => fold_epoch(&ctx, &mut msgs, 20, 1, &outlines).await.unwrap(),
                };
                (dropped, msgs[2].content.clone().unwrap(), msgs)
            }
        };

        let (d_det, m_det, _) = run_fold(None, "solver.py L1-10").await;
        // Direct None via fold_epoch_with_handoff matches fold_epoch identically (ignoring session archive path).
        let data_none = base.join("data-none");
        let (core_n, _rx_n) = Core::new(data_none).unwrap();
        let sid_n = sessions::create(&core_n, project.display().to_string()).unwrap().id;
        let mut msgs_n = seed();
        assert!(sessions::save_messages(&core_n, &sid_n, &msgs_n, &mut 0, true));
        let ep = frontier_endpoint(200_000, None);
        let client = ChatClient::from_endpoint(&ep);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let ctx_n = CompactionCtx {
            core: &core_n,
            session_id: &sid_n,
            project_root: &project,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let d_none = fold_core(&ctx_n, &mut msgs_n, 20, 1, "solver.py L1-10", None, None).await.unwrap();
        assert_eq!(d_none, d_det);
        let strip_arch = |s: &str| s.split("\nArchive:").next().unwrap().to_owned();
        assert_eq!(strip_arch(msgs_n[2].content.as_deref().unwrap()), strip_arch(&m_det));

        // Semantic handoff embeds alongside deterministic workspace + outlines inside MAX_MILESTONE_BYTES.
        let big_handoff = format!(
            "Changed: solver.py L1.\nDecisions: magic=0xDEADBEEF; {}\nFailed: brute force timed out.\nCheck: pytest -q -> 1 failed.\nOpen: handle negative zero edge case.",
            "detail ".repeat(700)
        );
        let big_outlines = "solver.py: def solve()\n".repeat(65); // ~1,495 B
        let (d_sem, m_sem, _) = run_fold(Some(&big_handoff), &big_outlines).await;
        assert_eq!(d_sem, d_det);
        assert!(m_sem.len() <= MAX_MILESTONE_BYTES, "len={}", m_sem.len());
        assert!(m_sem.contains("Summary:\nChanged: solver.py L1."), "{m_sem}");
        assert!(m_sem.contains("magic=0xDEADBEEF"), "{m_sem}");
        assert!(m_sem.contains("Open: handle negative zero edge case."), "Open preserved: {m_sem}");
        assert!(m_sem.contains("Workspace files: solver.py"), "{m_sem}");
        assert!(m_sem.contains("Outlines:\nsolver.py: def solve()"), "{m_sem}");
        assert!(m_sem.contains("Last check: `pytest -q` -> exit code 1"), "{m_sem}");
        assert!(m_sem.contains("Archive: "), "Archive footer preserved: {m_sem}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fold_epoch_with_summary_uses_cached_prefix_and_falls_back_on_error_or_budget() {
        let base = std::env::temp_dir().join(format!("omx-sem-fold-{}", uuid::Uuid::new_v4()));
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.rs"), "fn main() {}\n").unwrap();

        let make_msgs = || {
            let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("reverse engineer bin")];
            for i in 0..9 {
                let mut ex = tool_exchange(
                    &format!("c{i}"),
                    "bash",
                    r#"{"command":"cargo test"}"#,
                    &format!("out-{i}-{}", "x".repeat(2_000)),
                );
                ex[0].reasoning_content = Some(format!("thought-{i}"));
                ms.extend(ex);
            }
            ms
        };

        // 1. Success path via EpochController::fold_with_summary: 1 cached-prefix call + semantic milestone.
        let handoff_reply = "Changed: main.rs.\nDecisions: xor_key=0x5A.\nFailed: shift-by-3.\nCheck: cargo test -> exit 0.\nOpen: verify footer.";
        let (url, requests) = crate::client::tests::spawn_recording_once(reply(handoff_reply, false));
        let (core, _rx) = Core::new(base.join("d1")).unwrap();
        let sid = sessions::create(&core, project.display().to_string()).unwrap().id;
        let mut msgs = make_msgs();
        let pre_len = msgs.len();
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
        let client = ChatClient::new(url, None, "fixture".into(), None, 512);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let mut spend = RequestSpend::new(None);
        let ctrl = EpochController::default();
        let n = ctrl.next_epoch_num(&msgs);
        let dropped = fold_epoch_with_summary(&ctx, &mut msgs, 20, n, "main.rs L1", &mut spend)
            .await
            .unwrap();
        assert_eq!(dropped, 8);
        let req = body(&requests);
        let sent_msgs = req["messages"].as_array().unwrap();
        assert_eq!(sent_msgs.len(), pre_len + 1, "100% KV-cached pre-compaction msgs + NOTES_ASK");
        assert_eq!(sent_msgs.last().unwrap()["content"].as_str(), Some(NOTES_ASK));
        let ms1 = msgs[2].content.as_deref().unwrap();
        assert!(ms1.starts_with("[epoch milestone 1 | folded 8 msgs"), "{ms1}");
        assert!(ms1.contains("Decisions: xor_key=0x5A."), "{ms1}");
        assert!(ms1.contains("Workspace files: main.rs"), "{ms1}");
        assert!(ms1.contains("Outlines:\nmain.rs L1"), "{ms1}");
        assert_eq!(msgs[3].reasoning_content.as_deref(), Some("thought-4"));
        assert!(spend.tokens > 0);

        // 2. Over-budget fallback: 0 HTTP calls, CompactionSkipped emitted, deterministic fold succeeds!
        let (url_b, served_b) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core_b, mut rx_b) = Core::new(base.join("d2")).unwrap();
        let sid_b = sessions::create(&core_b, project.display().to_string()).unwrap().id;
        let mut msgs_b = make_msgs();
        assert!(sessions::save_messages(&core_b, &sid_b, &msgs_b, &mut 0, true));
        let client_b = ChatClient::new(url_b, None, "fixture".into(), None, 512);
        let ctx_b = CompactionCtx { core: &core_b, session_id: &sid_b, client: &client_b, ..ctx };
        let mut tight = RequestSpend::new(Some(1));
        let d_b = fold_epoch_with_summary(&ctx_b, &mut msgs_b, 20, 1, "", &mut tight).await.unwrap();
        assert_eq!(d_b, 8);
        assert_eq!(*served_b.lock().unwrap(), 0, "over-budget makes zero HTTP calls");
        assert!(is_milestone_message(&msgs_b[2]));
        assert!(msgs_b[2].content.as_deref().unwrap().contains("Workspace files: main.rs"));
        let mut saw_skip = false;
        while let Ok(env) = rx_b.try_recv() {
            if matches!(env.event, AgentEvent::CompactionSkipped { .. }) {
                saw_skip = true;
            }
        }
        assert!(saw_skip, "over-budget fallback emits CompactionSkipped");

        // 3. Tool-call reply fallback: strictly 1 HTTP call (no retry), deterministic fold succeeds!
        let tool_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (url_t, served_t) = crate::client::tests::spawn_sse_sequence(vec![tool_sse.into()]);
        let (core_t, _rx_t) = Core::new(base.join("d3")).unwrap();
        let sid_t = sessions::create(&core_t, project.display().to_string()).unwrap().id;
        let mut msgs_t = make_msgs();
        assert!(sessions::save_messages(&core_t, &sid_t, &msgs_t, &mut 0, true));
        let client_t = ChatClient::new(url_t, None, "fixture".into(), None, 512);
        let ctx_t = CompactionCtx { core: &core_t, session_id: &sid_t, client: &client_t, ..ctx };
        let mut spend_t = RequestSpend::new(None);
        let d_t = fold_epoch_with_summary(&ctx_t, &mut msgs_t, 20, 1, "", &mut spend_t).await.unwrap();
        assert_eq!(d_t, 8);
        assert_eq!(*served_t.lock().unwrap(), 1, "1-call handoff does not retry tool call");
        assert!(is_milestone_message(&msgs_t[2]));

        // 4. Cancelled session: 0 HTTP calls, Ok(0), transcript untouched.
        let (url_c, served_c) = crate::client::tests::spawn_sse_sequence(vec![]);
        let client_c = ChatClient::new(url_c, None, "fixture".into(), None, 512);
        let cancelled = Arc::new(CancelToken::default());
        cancelled.cancel();
        let ctx_c = CompactionCtx { client: &client_c, cancelled: &cancelled, ..ctx_t };
        let mut msgs_c = make_msgs();
        let orig_c = msgs_c.len();
        let d_c = fold_epoch_with_summary(&ctx_c, &mut msgs_c, 20, 1, "", &mut RequestSpend::new(None))
            .await
            .unwrap();
        assert_eq!(d_c, 0);
        assert_eq!(msgs_c.len(), orig_c);
        assert_eq!(*served_c.lock().unwrap(), 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    async fn fold_epoch(c: &Ctx<'_>, m: &mut Vec<Msg>, st: usize, n: u32, ro: &str) -> Res {
        fold_core(c, m, st, n, ro, None, None).await
    }
    async fn fold_epoch_with_summary(c: &Ctx<'_>, m: &mut Vec<Msg>, st: usize, n: u32, ro: &str, sp: &mut Spend) -> Res {
        fold_core(c, m, st, n, ro, Some(sp), None).await
    }

    #[test]
    fn milestone_format_preserves_tail_and_rejects_world_writable_scratch() {
        let big_paths: Vec<String> = (0..16).map(|i| format!("src/deeply/nested/module_{i:02}/component_impl_file_{i:02}.rs")).collect();
        let mut big_outlines = String::new();
        for i in 0..80 {
            big_outlines.push_str(&format!("- src/mod_{i:02}.rs [rev:abcd1234] (120L): fn handler_{i:02} [L1-40]\n"));
        }
        assert!(big_outlines.len() > 3_200);
        let proj = WorkspaceProjection {
            git_state: Some("branch main; dirty: 12 files".into()),
            edited_paths: big_paths.clone(),
            read_paths: big_paths,
            read_outlines: Some(big_outlines),
            last_check: Some("`cargo test` -> exit 0".into()),
            user_inputs: vec!["preserve tail invariant".into()],
            semantic_handoff: Some("Changed: a.rs\nDecisions: keep tail\n".repeat(100)),
            ..Default::default()
        };
        let out = proj.format(1, 30, 80_000, "sessions/x.jsonl");
        assert!(out.len() <= MAX_MILESTONE_BYTES, "milestone overflowed: {}", out.len());
        assert!(out.contains("src/mod_35.rs"), "milestone must preserve >1600B of read_outlines (up to 3200B): {out}");
        assert!(out.contains("Last check: `cargo test` -> exit 0"), "tail chopped: {out}");
        assert!(out.contains("User inputs: preserve tail invariant"), "user inputs chopped: {out}");
        assert!(out.contains("Archive: sessions/x.jsonl"), "archive chopped: {out}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = std::env::temp_dir().join(format!("omx-scratch-perm-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join("probe.txt"), "hi").unwrap();
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(scan_scratch_dirs(std::slice::from_ref(&base)).is_none(), "world-writable scratch dir must be skipped");
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(scan_scratch_dirs(std::slice::from_ref(&base)).is_some_and(|s| s.contains("probe.txt")));
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[tokio::test]
    async fn fold_core_rewrites_dangling_unchanged_read_stubs_in_kept_tail_only() {
        let base = std::env::temp_dir().join(format!("omx-dangling-stub-{}", uuid::Uuid::new_v4()));
        let (data, project) = (base.join("data"), base.join("project"));
        std::fs::create_dir_all(&project).unwrap();
        let (core, _rx) = Core::new(data).unwrap();
        let sid = sessions::create(&core, project.display().to_string()).unwrap().id;

        // 6 older exchanges (archived by fold_core) + 5 kept tail exchanges where 2 tool results carry
        // `[unchanged: ...]` stubs pointing at files whose bodies lived in the archived zone.
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..6 {
            msgs.extend(tool_exchange(
                &format!("old_{i}"),
                "read_file",
                r#"{"path":"docs/config.md"}"#,
                &format!("1 body {i} {}", "x".repeat(12_000)),
            ));
        }
        msgs.extend(tool_exchange(
            "tail_single",
            "read_file",
            r#"{"path":"docs/config.md"}"#,
            "[unchanged: docs/config.md (lines 1-78) is already in context above; edit directly or pass a different offset/limit]",
        ));
        msgs.extend(tool_exchange(
            "tail_multi",
            "read_file",
            r#"{"files":["a.rs","docs/config.md"]}"#,
            "=== a.rs ===\n1 fn keep_me() {}\n[unchanged: docs/config.md (lines 1-78) already in context above]\n2 fn also_kept() {}\n",
        ));
        for i in 0..3 {
            msgs.extend(tool_exchange(
                &format!("tail_{i}"),
                "bash",
                r#"{"command":"echo ok"}"#,
                &format!("ok {i} {}", "y".repeat(16_000)),
            ));
        }
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));

        let client = ChatClient::new("http://127.0.0.1:9".into(), None, "fixture".into(), None, 512);
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &Hooks::default(),
            cancelled: &Arc::new(CancelToken::default()),
            schemas: SCHEMAS,
            factor: 1.0,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let dropped = fold_epoch(&ctx, &mut msgs, 20, 1, "").await.unwrap();
        assert!(dropped > 0);

        let single = msgs.iter().find(|m| m.tool_call_id.as_deref() == Some("tail_single")).unwrap();
        assert_eq!(single.content.as_deref(), Some(ARCHIVED_READ_STUB));

        let multi = msgs.iter().find(|m| m.tool_call_id.as_deref() == Some("tail_multi")).unwrap();
        assert_eq!(
            multi.content.as_deref(),
            Some("=== a.rs ===\n1 fn keep_me() {}\n[earlier read archived by compaction; re-read if needed]\n2 fn also_kept() {}\n")
        );
        assert!(
            msgs.iter().all(|m| !m.content.as_deref().is_some_and(|c| c.contains(crate::tools::UNCHANGED_READ_PREFIX))),
            "no kept message may retain a dangling [unchanged:] pointer"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
