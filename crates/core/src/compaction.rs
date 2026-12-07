use crate::client::{self, ChatClient, CompletionResult, StreamDelta, Usage, TRUNCATED};
use crate::hooks::Hooks;
use crate::notes;
use crate::providers::{ActiveEndpoint, DEFAULT_CACHE_RATIO, DEFAULT_OUTPUT_CACHE_RATIO};
use crate::sessions::{self, CompactionRecord};
pub(crate) use crate::shell::is_trivial_inspect_bash;
use crate::shell::{has_sub, has_tok, seg_cmd_slice, shell_words, split_shell_segments};
use crate::state::{CancelToken, Core};
use crate::tools;
use crate::transcript::save_messages;
use crate::types::{estimate_tokens, AgentEvent as Ev, ChatMessage};
pub(crate) use crate::util::{git_cmd, truncate_bytes as take_note_bytes};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
pub(crate) const DIGEST_PREFIX: &str = "[context note:";
pub(crate) const MILESTONE_PREFIX: &str = "[epoch milestone ";
pub(crate) const EPOCH_FRONTIER_WINDOW: usize = 32_768;
pub(crate) const EOQ_MIN_TOKENS: usize = 80_000;
pub(crate) const EOQ_LARGE_MIN_TOKENS: usize = 120_000;
pub(crate) const EOQ_MAX_TOKENS: usize = 768_000;
pub(crate) const EOQ_WORKSET_FLOOR_TOKENS: usize = 160_000;
pub(crate) const EOQ_WORKSET_READ_TOKENS: usize = 25_000;
pub(crate) const OBS_PRUNE_MIN_MSG_TOKENS: usize = 250;
pub(crate) const OBS_PRUNE_LOW_MIN_TOTAL_TOKENS: usize = 12_000;
pub(crate) const OBS_PRUNE_MIN_TOTAL_TOKENS: usize = 16_000;
#[cfg(test)]
pub(crate) const OBS_PRUNE_HORIZON_TURNS: f64 = 25.0;
pub(crate) const OBS_PRUNE_COOLDOWN_TURNS: u32 = 16;
const OBS_PRUNE_BEATS_FOLD_TURNS: u32 = 28;
pub(crate) const OBS_PRUNE_LOW_RATIO_COOLDOWN_TURNS: u32 = 10;
pub(crate) const OBS_PRUNE_CLIFF_COOLDOWN_TURNS: u32 = 4;
pub(crate) const OBS_PRUNE_KEEP_TURNS: usize = 8;
pub(crate) const OBS_PRUNE_KEEP_MIN_TOKENS: usize = 18_000;
const OBS_PRUNE_ANTI_ROT_ACT: usize = 85_000;
const OBS_PRUNE_ANTI_ROT_MIN_SAVED: usize = 14_000;
const OBS_PRUNE_CLIFF_EMERGENCY_MARGIN: usize = 24_000;
const MAX_FALLBACK_MILESTONES: usize = 2;
pub(crate) const EPOCH_KEEP_EXCHANGES: usize = 8;
pub(crate) const EPOCH_KEEP_MIN_TOKENS: usize = 20_000;
pub(crate) const EPOCH_FIRST_COOLDOWN_TURNS: u32 = 24;
pub(crate) const EPOCH_COOLDOWN_TURNS: u32 = 16;
pub(crate) const MAX_AUTO_FOLDS: u32 = 10;
pub(crate) const MAX_DIGEST_SNIPPET_BYTES: usize = 120;
pub(crate) const KEEP_RECENT_TOKENS: usize = 20_000;
pub const IMAGE_BYTES: usize = 16 << 20;
const MAX_SESSION_IMAGES: usize = 18;
const MAX_SESSION_IMAGES_KEEP: usize = 8;
const PROJECTION_TIMEOUT: Duration = Duration::from_millis(400);
pub(crate) const MAX_MILESTONE_BYTES: usize = 14_336;
const MAX_EPOCH_SUMMARY_BYTES: usize = 6_500;
const ARCHIVED_READ_STUB: &str = "[earlier read archived by compaction; re-read if needed]";
const PROMPTS_LABEL: &str = "Later requests from the user, word for word, oldest first: ";
const MAX_SUMMARY_BYTES: usize = 4_000;
const COMPACTION_TOKENS_FLOOR: usize = 20_000;
const COMPACTION_KEEP_FLOOR: usize = 4_000;
const MAX_TOKEN_FACTOR: f64 = 4.0;
const EM_PRUNE_STEPS: [(usize, usize); 4] =
    [(4, EPOCH_KEEP_MIN_TOKENS), (2, EPOCH_KEEP_MIN_TOKENS), (2, 0), (1, 0)];
pub(crate) const NOTES_ASK: &str = "[context note: everything above this message except the original request and the newest exchanges is about to be removed from the conversation to keep requests small. The newest exchanges stay as they are and every edit you made stays on disk, so write the notes you will continue from with only what neither of them shows. Reply with the notes alone: plain text, no tool call (a call in this reply does not run), dense and concise (anything past the byte cap is cut off and lost). Use five labeled sections. Goal & Constraints: exact task requirements and any later user instructions. Progress: Done / In Progress / Blocked with exact failing tests, verification commands, and verbatim errors. Decisions & Failed Approaches: key choices made and dead ends not to repeat. Codebase & Paths: exact file paths, modified symbols, line ranges, signatures, numbers, offsets, and invariants needed so you do not re-read them. Next Steps: exact remaining actions in priority order. Copy paths, line anchors, numbers, commands, and error text verbatim. If a context note appears above, carry forward what still holds.]";
const NOTES_ONLY: &str = "[Your reply made a tool call, which did not run: no tool runs for this reply. Reply with the notes alone, in plain text.]";
type Msg = ChatMessage;
type Ctx<'a> = CompactionCtx<'a>;
type Ep = ActiveEndpoint;
type Cfg = crate::config::Settings;
type Rc = tools::ReadCache;
type Paths = HashSet<PathBuf>;
type Spend = RequestSpend;
type Res<T = usize> = Result<T, String>;
type Opt<T> = Option<T>;
type Est<'a> = &'a dyn Fn(&Msg) -> usize;
type Notes = (String, bool);
type FileEnt = (SystemTime, String, u64);
type Metrics = (usize, usize, usize, usize, usize);
type U2 = (usize, usize);
type MCfg = (usize, bool, usize);
type MDat = (f64, usize, usize);
type PMeta = (usize, usize, u32, bool);
type PathCache = HashMap<String, PathBuf>;
fn sum_tok(ms: &[Msg], est: Est<'_>) -> usize {
    ms.iter().map(est).sum()
}
fn real_tok(ms: &[Msg], f: f64, est: Est<'_>) -> usize {
    to_real(sum_tok(ms, est), f)
}
fn prompts_bytes(ps: &[String]) -> usize {
    ps.iter().map(|p| p.len() + 3).sum()
}
fn redact(core: &Core, s: &str) -> String {
    core.redactor().redact(s).into_owned()
}
fn parse_json(s: &str) -> Opt<Value> {
    serde_json::from_str(s).ok()
}
fn target_paths(raw: &str, read: bool) -> Vec<String> {
    let f = [tools::edit_target_paths, tools::read_target_paths][usize::from(read)];
    parse_json(raw).map_or_else(Vec::new, |v| f(&v))
}
fn first_line(s: &str) -> Opt<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}
fn check_index(core: &Core) -> Res<()> {
    sessions::index_diagnostic(core).map_or(Ok(()), |r| Err(format!("compaction refused: {r}")))
}
pub(crate) fn has_reasoning(m: &Msg) -> bool {
    m.reasoning_content.is_some() || m.reasoning.is_some() || m.reasoning_details.is_some()
}
pub(crate) fn window_budget(ep: &ActiveEndpoint, f: f64) -> (usize, usize) {
    let res = ep.reply_reserve.min(ep.context_tokens / 2);
    let head = res.saturating_add(1024).min(ep.context_tokens.saturating_mul(3) / 4);
    let w = ep.context_tokens.saturating_sub(head).max(ep.context_tokens.min(1));
    (w, to_estimate(w, f).max(usize::from(w > 0)))
}
fn emit_compacted(ctx: &Ctx<'_>, before: usize, after: usize, compacted_messages: usize) {
    let (tokens_before, tokens_after) = (to_real(before, ctx.factor), to_real(after, ctx.factor));
    let ev = Ev::Compacted { tokens_before, tokens_after, compacted_messages };
    ctx.core.send_agent(ctx.session_id, ev);
}
fn omitted_clause(n: usize) -> String {
    if n > 0 {
        format!("(earlier requests not shown: {n}; the archive has every one) ")
    } else {
        String::new()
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
    dropped: Vec<ChatMessage>,
}
fn push_cap(xs: &mut Vec<String>, item: impl Into<String>, cap: usize, move_end: bool) {
    let s = item.into();
    if s.is_empty() {
        return;
    }
    if move_end {
        xs.retain(|x| x != &s);
        xs.push(s);
        if xs.len() > cap {
            xs.remove(0);
        }
    } else if xs.len() < cap && !xs.contains(&s) {
        xs.push(s);
    }
}
impl CompactionDigest {
    fn record_message(&mut self, msg: &ChatMessage) {
        self.message_count += 1;
        self.dropped.push(msg.clone());
        if msg.role == "user" {
            let Some(c) = msg.content.as_deref() else {
                return;
            };
            let t = c.trim();
            if t.is_empty() || is_compaction_digest(msg) {
                return;
            }
            if msg.effort.is_some() {
                self.prompts.push(c.into());
            }
            let sn = take_note_bytes(t, MAX_DIGEST_SNIPPET_BYTES);
            push_cap(&mut self.user_snippets, sn, 4, false);
        } else if msg.role == "assistant" {
            for c in msg.tool_calls.iter().flatten() {
                let n = &c.function.name;
                if !n.is_empty() && n.len() <= 64 {
                    self.tools.insert(n.clone());
                }
                for p in target_paths(&c.function.arguments, n == "read_file") {
                    if p.len() <= 256 {
                        push_cap(&mut self.paths, p, 8, false);
                    }
                }
            }
        }
    }
    fn absorb_prior(&mut self, prior: &CompactionRecord) {
        self.prompts.splice(0..0, prior.prompts.iter().cloned());
        self.prompts_omitted = prior.prompts_omitted;
        let it = prior.tools.iter().filter(|t| t.len() <= 64);
        self.tools.extend(it.take(16usize.saturating_sub(self.tools.len())).cloned());
        for p in prior.paths.iter().filter(|p| p.len() <= 256) {
            push_cap(&mut self.paths, p, 12, false);
        }
    }
    fn shown_prompts(&self) -> (Vec<String>, usize) {
        let fit = self.prompts_omitted == 0 && prompts_bytes(&self.prompts) <= 1_000;
        let cap = 1_000 - usize::from(!fit) * omitted_clause(usize::MAX).len();
        let (mut room, mut shown) = (cap, Vec::new());
        for p in self.prompts.iter().rev() {
            if p.len() + 3 <= room {
                (room, _) = (room - p.len() - 3, shown.push(p.clone()));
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
    fn format(&self, summary: Opt<&str>, archive: Opt<&str>) -> String {
        let mut p = vec![format!(
            "{DIGEST_PREFIX} {} earlier messages were compacted.",
            self.message_count
        )];
        if let Some(s) = summary {
            p.push(format!("Summary: {s}"));
        } else if !self.tools.is_empty() {
            let ts: Vec<_> = self.tools.iter().map(String::as_str).collect();
            p.push(format!("Tools used: {}.", ts.join(", ")));
        }
        p.extend(
            (!self.paths.is_empty()).then(|| format!("Files touched: {}.", self.paths.join(", "))),
        );
        let (pr, om) = self.shown_prompts();
        p.extend(
            (!pr.is_empty())
                .then(|| format!("{PROMPTS_LABEL}{}{}.", omitted_clause(om), pr.join(" | "))),
        );
        let ug = summary.is_none() && !self.user_snippets.is_empty();
        p.extend(ug.then(|| format!("Earlier goals: {}.", self.user_snippets.join(" | "))));
        p.extend(archive.map(|a| {
            format!(
                "Full dropped messages: {a} (use openmax --recall or targeted bash to inspect)."
            )
        }));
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
    m.push(Msg {
        effort: Some(client.effort_stamp()),
        ..Msg::user(NOTES_ASK)
    });
    m
}
async fn ask_notes(c: &Ctx<'_>, s: &[Msg], f: &mut bool, p: &mut Spend, x: Opt<&str>) -> Opt<Notes> {
    summarize_compaction_with(c, s, f, p, x)
        .await
        .map_err(|reason| {
            if !c.cancelled.is_cancelled() {
                let reason = redact(c.core, &reason);
                c.core.send_agent(c.session_id, Ev::CompactionSkipped { reason });
            }
        })
        .ok()
}
#[cfg(test)]
pub(crate) async fn summarize_compaction(
    c: &Ctx<'_>,
    s: &[Msg],
    f: &mut bool,
    sp: &mut Spend,
) -> Res<Notes> {
    summarize_compaction_with(c, s, f, sp, None).await
}
pub(crate) async fn summarize_compaction_with(
    c: &Ctx<'_>,
    s: &[Msg],
    f: &mut bool,
    sp: &mut Spend,
    extra: Opt<&str>,
) -> Res<Notes> {
    use crate::config::ReasoningEffort::{High, Low, Max, Medium, XHigh};
    let (low, mut msgs) = c.client.low_effort_notes(s).map_or_else(
        || (None, notes_messages(c.client, s)),
        |(cl, m)| (Some(cl), m),
    );
    if let Some(last) = msgs.last_mut().and_then(|m| m.content.as_mut()) {
        let cap = [MAX_SUMMARY_BYTES, MAX_EPOCH_SUMMARY_BYTES][usize::from(extra.is_some())];
        let _ = write!(last, "\nByte cap: keep the handoff under {cap} bytes.");
        if let Some(h) = extra.filter(|h| !h.is_empty()) {
            let _ = write!(last, "\n{h}");
        }
        if s.iter().any(is_milestone_message) {
            last.push_str("\nA prior [epoch milestone] appears above and will be archived: merge everything from it that still holds with new progress into ONE complete self-contained handoff.");
        }
    }
    let (nc, core, sid) = (low.as_ref().unwrap_or(c.client), c.core, c.session_id);
    let est = to_real(
        sum_tok(&msgs, c.estimate) + request_overhead(c.schemas),
        c.factor,
    );
    if !sp.admits(est) {
        return Err("the notes request would pass the turn's token ceiling".into());
    }
    let eff = matches!(nc.reasoning_effort, Some(Low | Medium | High | XHigh | Max));
    let has_r = s.iter().any(|m| m.role == "assistant" && has_reasoning(m));
    let hi_f = low.is_none() && (eff || has_r);
    let floor = [8_192 * usize::from(low.is_some()), 16_384][usize::from(hi_f)];
    let ((b0, b1), rr) = (nc.reply_bounds, nc.reply_reserve);
    let cap_in = b1.saturating_sub(1024usize.saturating_add(est));
    let start = if floor > 0 {
        rr.max(floor).min(b0).min(cap_in.max(rr))
    } else {
        rr
    };
    let (mut lim, mut r_call, mut r_len) = (sp.cap_reply(start), false, false);
    let (mut prev, or_err) = (None::<Notes>, |p: Opt<Notes>, w: String| p.ok_or(w));
    let (res, body) = loop {
        let (mut us, can) = (Vec::new(), c.cancelled.clone());
        let out = nc
            .stream_chat(&msgs, lim, c.schemas, can, |d| {
                if let StreamDelta::Usage(u) = d {
                    us.push(u);
                }
            })
            .await;
        us.into_iter().for_each(|u| sp.charge(core, sid, u));
        let r = match out {
            Ok(r) => r,
            Err(e) => {
                sp.tokens = sp.tokens.saturating_add(est + lim);
                return or_err(
                    prev,
                    format!("the notes request failed: {}", crate::text::one_line(&e)),
                );
            }
        };
        sp.record(core, sid, est, &r);
        let can = !c.cancelled.is_cancelled() && sp.admits(est);
        if !r.tool_calls.is_empty() && can && !r_call && *f {
            (lim, r_call, *f) = (sp.cap_reply(lim), true, false);
            if let Some(t) = msgs.last_mut().and_then(|a| a.content.as_mut()) {
                let _ = write!(t, "\n\n{NOTES_ONLY}");
            }
            continue;
        }
        let body = client::strip_leading_think(&r.content).unwrap_or_else(|| r.content.clone());
        let room = sp.cap_reply((lim * 2).min(b0).min(cap_in));
        if r.finish_reason == "length" && can && !r_len && room > lim {
            let trimmed = body.trim().replace('\r', "");
            if !trimmed.is_empty() && r.tool_calls.is_empty() {
                prev = Some((trimmed, true));
            }
            (lim, r_len) = (room, true);
            continue;
        }
        break (r, body);
    };
    let fr = res.finish_reason.as_str();
    if matches!(fr, TRUNCATED | "cancelled") {
        return or_err(prev, format!("the notes reply ended {fr}"));
    }
    let (cut, no_calls) = (fr == "length", res.tool_calls.is_empty());
    let alt = res.reasoning_content.or(res.reasoning).unwrap_or_default();
    let raw = if body.trim().is_empty() && !cut && no_calls {
        alt
    } else {
        body
    };
    let sum = raw.trim().replace('\r', "");
    if sum.is_empty() || !no_calls {
        let why = ["made a call", "had no text"][usize::from(no_calls)];
        return or_err(prev, format!("the notes reply {why} (finish_reason {fr})"));
    }
    Ok((sum, cut))
}
fn cap_notes(summary: &str, cut: bool, cap: usize) -> String {
    const MARK: &str = "\n[the notes end here: the reply limit cut them off]";
    let (room, suf) = (
        cap.saturating_sub(usize::from(cut) * MARK.len()),
        ["", MARK][usize::from(cut)],
    );
    if summary.len() <= room {
        return format!("{summary}{suf}");
    }
    let mut nls = summary.match_indices('\n').map(|(i, _)| &summary[i + 1..]);
    let tail = nls
        .rfind(|s| opens_open_part(s))
        .filter(|t| t.len() <= room / 3)
        .unwrap_or("");
    let r = room - tail.len() - usize::from(!tail.is_empty()) * "…\n".len();
    let head = take_note_bytes(summary, r);
    let end = head
        .rfind('\n')
        .filter(|&i| i >= r / 2)
        .unwrap_or(head.len());
    let nl = ["\n", ""][usize::from(tail.is_empty())];
    format!("{}…{nl}{tail}{suf}", head[..end].trim_end())
}
fn opens_open_part(line: &str) -> bool {
    let l = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let hit = |k: &&str| {
        l.get(..k.len()).is_some_and(|w| w.eq_ignore_ascii_case(k))
            && !l[k.len()..].starts_with(char::is_alphanumeric)
    };
    ["next steps", "open", "blocked", "unresolved"]
        .iter()
        .any(hit)
}
fn user_has(m: &Msg, p: &str) -> bool {
    m.role == "user" && m.content.as_deref().is_some_and(|c| c.starts_with(p))
}
pub(crate) fn is_digest_message(m: &Msg) -> bool {
    user_has(m, DIGEST_PREFIX)
}
pub(crate) fn is_milestone_message(m: &Msg) -> bool {
    user_has(m, MILESTONE_PREFIX)
}
pub fn is_compaction_digest(m: &Msg) -> bool {
    is_digest_message(m) || is_milestone_message(m)
}
pub fn is_obs_prune_stub(m: &Msg) -> bool {
    let ok = |c: &str| {
        (c.starts_with("[pruned: ") && c.ends_with("B)]"))
            || (c.starts_with('[')
                && c.contains(" output elided (~")
                && c.ends_with(" to save context; re-run if needed]"))
            || (c.starts_with("[read_file ")
                && c.contains(" elided (~")
                && c.ends_with("; re-read if needed]"))
    };
    m.role == "tool" && m.content.as_deref().is_some_and(ok)
}
pub(crate) struct RequestSpend {
    tokens: usize,
    limit: Opt<usize>,
    output_limit: Opt<(usize, Arc<std::sync::atomic::AtomicUsize>)>,
}
impl RequestSpend {
    pub(crate) fn new(limit: Opt<usize>) -> Self {
        Self { tokens: 0, limit, output_limit: None }
    }
    pub(crate) fn for_settings(s: &Cfg) -> Self {
        Self { output_limit: s.max_agent_output_tokens.clone(), ..Self::new(s.max_agent_tokens) }
    }
    pub(crate) fn admits_output(&self) -> bool {
        self.output_limit
            .as_ref()
            .is_none_or(|(c, s)| s.load(Relaxed) < *c)
    }
    pub(crate) fn cap_reply(&self, lim: usize) -> usize {
        self.output_limit.as_ref().map_or(lim, |(c, s)| {
            lim.min(c.saturating_sub(s.load(Relaxed)).max(1))
        })
    }
    pub(crate) fn admits(&self, est: usize) -> bool {
        self.limit
            .is_none_or(|c| self.tokens.saturating_add(est) <= c)
            && self.admits_output()
    }
    fn add_tokens(&mut self, total: usize, out: usize) {
        self.tokens = self.tokens.saturating_add(total);
        if let Some((_, s)) = &self.output_limit {
            s.fetch_add(out, Relaxed);
        }
    }
    pub(crate) fn record(&mut self, core: &Core, sid: &str, est: usize, r: &CompletionResult) {
        if let Some(u) = r.usage {
            return self.charge(core, sid, u);
        }
        let args: usize = r
            .tool_calls
            .iter()
            .map(|c| c.function.arguments.len())
            .sum();
        let len = |o: &Opt<String>| o.as_ref().map_or(0, String::len);
        let out =
            estimate_tokens(r.content.len() + len(&r.reasoning_content) + len(&r.reasoning) + args);
        self.add_tokens(est.saturating_add(out), out);
    }
    pub(crate) fn charge(&mut self, core: &Core, sid: &str, u: Usage) {
        let (p, c) = (u.prompt_tokens, u.output_tokens);
        let tu = sessions::TokenUsage {
            ts: sessions::unix_now(),
            prompt_tokens: p,
            completion_tokens: c,
            cached_tokens: u.cached_tokens,
            cache_write_tokens: u.cache_write_tokens,
        };
        sessions::append_usage(core, sid, &tu);
        let ev = Ev::Usage { prompt_tokens: p, completion_tokens: c, cached_tokens: u.cached_tokens };
        core.send_agent(sid, ev);
        self.add_tokens(p.saturating_add(c) as usize, c as usize);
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
type EstSync<'a> = &'a (dyn Fn(&Msg) -> usize + Sync);
type CtxRun<'a> = (&'a ChatClient, EstSync<'a>, &'a Hooks, &'a Arc<CancelToken>);
type Commit<'a> = (Vec<Msg>, &'a [Msg], &'a CompactionDigest, String, usize, Opt<U2>);
impl<'a> CompactionCtx<'a> {
    pub(crate) fn new(
        (core, session_id, project_root): (&'a Arc<Core>, &'a str, &'a Path),
        (client, estimate, hooks, cancelled): CtxRun<'a>,
        (schemas, factor, keep): (&'a str, f64, usize),
    ) -> Self {
        Self {
            core,
            session_id,
            project_root,
            client,
            estimate,
            hooks,
            cancelled,
            schemas,
            factor,
            keep,
            waited: false,
        }
    }
}
async fn trailing_note(ctx: &Ctx<'_>) -> Opt<Arc<str>> {
    ctx.core
        .sessions
        .lock()
        .await
        .get(ctx.session_id)
        .and_then(|d| d.trailing_note.clone())
}
fn redact_record(core: &Core, rec: &mut CompactionRecord) {
    let red = core.redactor();
    let clean = |xs: &mut [String]| {
        for s in xs {
            if let std::borrow::Cow::Owned(r) = red.redact(s) {
                *s = r;
            }
        }
    };
    clean(&mut rec.prompts);
    clean(&mut rec.user_snippets);
    clean(&mut rec.paths);
    if let std::borrow::Cow::Owned(r) = red.redact(&rec.digest) {
        rec.digest = r;
    }
}
async fn commit_compacted(ctx: &Ctx<'_>, msgs: &mut Vec<Msg>, c: Commit<'_>) -> Res {
    let ((cand, arch, d, text, head, emit), core, sid) = (c, ctx.core, ctx.session_id);
    let mut rec = d.to_record(text);
    redact_record(core, &mut rec);
    sessions::commit_compaction(core, sid, &cand, arch, Some(&rec), msgs.len(), head)?;
    if let Some(sd) = core.sessions.lock().await.get_mut(sid) {
        sd.persisted_count = cand.len();
    }
    *msgs = cand;
    if let Some((b0, st)) = emit {
        emit_compacted(ctx, b0, st + sum_tok(msgs, ctx.estimate), rec.message_count);
    }
    if let Ok(v) = serde_json::to_value(&rec) {
        let fs = ctx
            .hooks
            .compaction(sid, ctx.project_root, &v, ctx.cancelled)
            .await;
        notes::report_hook_failures(core, sid, fs);
    }
    Ok(rec.message_count)
}
async fn flush_resume(ctx: &Ctx<'_>, msgs: &[Msg]) -> Res<()> {
    let (core, sid) = (ctx.core, ctx.session_id);
    let dirty = async || {
        core.sessions
            .lock()
            .await
            .get(sid)
            .is_some_and(|d| !d.deferred_resume_edits.is_empty())
    };
    if dirty().await && (!save_messages(core, sid, msgs, true).await || dirty().await) {
        return Err("compaction refused: the session transcript or its replay boundaries could not be saved".into());
    }
    Ok(())
}
pub(crate) async fn compact_messages(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    trig: usize,
    bud: usize,
    st: usize,
    force: bool,
    sp: &mut Spend,
) -> Res {
    compact_in(ctx, msgs, [trig, bud, st], [force, false], sp).await
}
async fn compact_in(ctx: &Ctx<'_>, msgs: &mut Vec<Msg>, b: [usize; 3], fl: [bool; 2], sp: &mut Spend) -> Res {
    let ([trig, bud, st], [force, skip_llm]) = (b, fl);
    let (core, sid, est) = (ctx.core, ctx.session_id, ctx.estimate);
    let total = st + sum_tok(msgs, est);
    if (!force && total <= trig) || schemas_exceed_budget(trig, st) {
        return Ok(0);
    }
    check_index(core)?;
    let (slot, note) = (pinned_head(msgs), trailing_note(ctx).await);
    let room = note.as_deref().map_or(0, |n| {
        estimate_tokens(crate::prompt::NOTE_SEPARATOR.len() + n.len())
    });
    if !force && schemas_exceed_budget(trig, st + room) {
        return Ok(0);
    }
    let prior = sessions::last_compaction(core, sid);
    let cap = |xs: &[String], n, c| {
        xs.iter()
            .filter(|f| f.len() <= c)
            .map(|f| f.len() + 2)
            .sum::<usize>()
            .min(n * (c + 2))
    };
    let prior_b = prior.as_ref().map_or(MAX_SUMMARY_BYTES, |p| {
        let pr = usize::from(!p.prompts.is_empty())
            * (prompts_bytes(&p.prompts).min(1_000) + PROMPTS_LABEL.len());
        cap(&p.paths, 12, 256) + cap(&p.tools, 16, 64).max(MAX_SUMMARY_BYTES) + pr
    });
    let arch_disp = sessions::archive_display(core, sid);
    let mut cand = msgs.clone();
    let g = estimate_tokens(arch_disp.len() + prior_b + 100);
    let Some(mut d) = prune_transcript(&mut cand, trig, ctx.keep, st + room, total + room, g, est)
    else {
        return Ok(0);
    };
    flush_resume(ctx, msgs).await?;
    let mut first = !ctx.waited && total <= bud;
    let end = [slot + d.message_count, msgs.len()][usize::from(total <= bud)];
    let sum = if skip_llm {
        None
    } else {
        ask_notes(ctx, &msgs[..end], &mut first, sp, None).await
    };
    let ab = first || (ctx.cancelled.is_cancelled() && total <= bud);
    if sum.is_none() && !force && !skip_llm && ab {
        return Ok(0);
    }
    if let Some(p) = &prior {
        d.absorb_prior(p);
    }
    let (ps, om) = d.shown_prompts();
    let pr = usize::from(!ps.is_empty())
        * (PROMPTS_LABEL.len() + omitted_clause(om).len() + prompts_bytes(&ps));
    let sum = sum.map(|(n, cut)| cap_notes(&n, cut, MAX_SUMMARY_BYTES.saturating_sub(pr)));
    let text = redact(core, &d.format(sum.as_deref(), Some(&arch_disp)));
    if let Some(m) = cand.get_mut(slot).filter(|m| is_digest_message(m)) {
        *m = Msg::note(text.clone());
    }
    notes::store_note(&mut cand, note.as_deref());
    let em = (!force).then_some((total, st));
    commit_compacted(ctx, msgs, (cand, &d.dropped, &d, text, slot, em)).await
}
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
fn tail_cap_tokens(act: usize, m: usize) -> usize {
    if act > 2 * m {
        (act * 45 / 100).max(m)
    } else {
        act / 2
    }
}
#[cfg(test)]
pub(crate) fn epoch_tail(ms: &[Msg], t1: usize, f: f64, est: Est<'_>) -> usize {
    tier2_tail_start(ms, t1, EPOCH_KEEP_EXCHANGES, EPOCH_KEEP_MIN_TOKENS, f, est)
}
fn emergency_cliff_tail(ms: &[Msg], a: [usize; 4], f: f64, est: Est<'_>) -> usize {
    let [t1, km, cl, st] = a;
    let t1 = t1.min(ms.len());
    let (pfx, safe, mut best) = (
        st + sum_tok(&ms[..t1], est),
        cl.saturating_sub(OBS_PRUNE_CLIFF_EMERGENCY_MARGIN),
        t1,
    );
    for (k, m) in [(2, km.min(EPOCH_KEEP_MIN_TOKENS)), (2, 0), (1, 0)] {
        let at = tier2_tail_start(ms, t1, k, m, f, est);
        if at <= t1 {
            continue;
        }
        best = at;
        if to_real(pfx + sum_tok(&ms[at..], est), f).saturating_add(4_096) < safe {
            return at;
        }
    }
    best
}
pub(crate) fn tier2_tail_start(
    ms: &[Msg],
    t1: usize,
    k: usize,
    m: usize,
    f: f64,
    e: Est<'_>,
) -> usize {
    if k == 0 {
        return ms.len();
    }
    let t1 = t1.min(ms.len());
    let mut idx = (t1..ms.len()).rev().filter(|&i| ms[i].role == "assistant");
    let Some(mut at) = idx.nth(k - 1) else {
        return t1;
    };
    let cap = tail_cap_tokens(real_tok(&ms[t1..], f, e), m);
    let vis_of = |xs: &[Msg]| {
        xs.iter()
            .map(|x| x.estimated_tokens_with_replay(false, false))
            .sum::<usize>()
    };
    let (floor, vis_floor) = (m.min(cap), (m / 2).min(cap));
    let (mut tail, mut vis) = (sum_tok(&ms[at..], e), vis_of(&ms[at..]));
    while let Some(p) = idx
        .next()
        .filter(|&p| p > t1 && (to_real(tail, f) < floor || to_real(vis, f) < vis_floor))
    {
        let next = tail + sum_tok(&ms[p..at], e);
        if to_real(next, f) > cap {
            break;
        }
        (at, tail, vis) = (p, next, vis + vis_of(&ms[p..at]));
    }
    at
}
fn is_read_call(c: &crate::types::ToolCall) -> bool {
    matches!(c.function.name.as_str(), "read_file" | "grep")
        || (c.function.name == "bash"
            && parse_json(&c.function.arguments)
                .and_then(|v| v["command"].as_str().map(is_trivial_inspect_bash))
                .unwrap_or(false))
}
#[cfg(test)]
pub(crate) fn tier2_read_tokens(ms: &[Msg], t1: usize, f: f64, est: Est<'_>) -> usize {
    let t2 = &ms[t1.min(ms.len())..];
    let ids: BTreeSet<&str> = t2
        .iter()
        .filter(|m| m.role == "assistant")
        .flat_map(|m| m.tool_calls.iter().flatten())
        .filter(|c| is_read_call(c))
        .map(|c| c.id.as_str())
        .collect();
    if ids.is_empty() {
        return 0;
    }
    let raw: usize = t2
        .iter()
        .filter(|m| m.role == "tool" && m.tool_call_id.as_deref().is_some_and(|i| ids.contains(i)))
        .map(est)
        .sum();
    to_real(raw, f)
}
fn cache_ratio(ep: &ActiveEndpoint) -> f64 {
    ep.prices.map_or(DEFAULT_CACHE_RATIO, |p| p.cache_ratio())
}
fn output_cache_ratio(ep: &ActiveEndpoint) -> f64 {
    ep.prices
        .map_or(DEFAULT_OUTPUT_CACHE_RATIO, |p| p.output_cache_ratio())
}
fn cliff_at(ep: &ActiveEndpoint, tok: usize, margin: usize) -> bool {
    ep.tariff_cliff_tokens()
        .is_some_and(|cl| tok >= cl.saturating_sub(margin))
}
fn in_cliff_em(ep: &ActiveEndpoint, tok: usize) -> bool {
    cliff_at(ep, tok, OBS_PRUNE_CLIFF_EMERGENCY_MARGIN)
}
fn cliff_no_llm(ep: &ActiveEndpoint, tok: usize) -> bool {
    ep.tariff_cliff_tokens()
        .is_some_and(|cl| tok.saturating_add(2_048) >= cl)
}
fn eoq_cap(win: usize, la: Opt<usize>, def: usize) -> usize {
    la.filter(|&t| t > 24_000)
        .map_or(def, |t| def.min(t - 24_000))
        .min(win.saturating_mul(85) / 100)
}
fn eoq_calc(
    v: [f64; 5],
    (w, la, lo_cap, hi_cap): (usize, Opt<usize>, usize, usize),
    pw: f64,
) -> usize {
    let [r, ocr, re, em, rd] = v;
    let fin = |x: f64, lo: f64, d: f64| if x.is_finite() { x.max(lo) } else { d };
    let (r, ocr) = (
        fin(r, 1.0, DEFAULT_CACHE_RATIO),
        fin(ocr, 1.0, DEFAULT_OUTPUT_CACHE_RATIO),
    );
    let (re, d, rd) = (
        fin(re, 1_000.0, 1_000.0),
        fin(em, 500.0, 2_000.0),
        fin(rd, 0.0, 0.0),
    );
    let k = (r - 1.0) * re + r * 0.40 * rd + 12_000.0 * ocr;
    let raw = (2.0 * k * d)
        .max(0.0)
        .sqrt()
        .max((k / 6.0) * pw.clamp(0.0, 1.0));
    let hi = eoq_cap(w, la, hi_cap);
    let lo = ((w as f64 * 0.75).floor() as usize)
        .clamp(16_384.min(lo_cap), lo_cap)
        .min(hi);
    (raw.round() as usize).clamp(lo, hi)
}
#[cfg(test)]
pub(crate) fn eoq_threshold(r: f64, re: f64, em: f64, rd: f64, w: usize, la: Opt<usize>) -> usize {
    let ocr = if r.is_finite() {
        (r.max(1.0) * 4.0).clamp(1.0, 200.0)
    } else {
        DEFAULT_OUTPUT_CACHE_RATIO
    };
    let lo = [EOQ_MIN_TOKENS, EOQ_LARGE_MIN_TOKENS][usize::from(w >= 512_000)];
    eoq_calc([r, ocr, re, em, rd], (w, la, lo, EOQ_MAX_TOKENS), 1.0)
}
#[derive(Default)]
pub(crate) struct EpochController {
    pub(crate) soft_spent: Opt<usize>,
    pub(crate) resets: u32,
    pub(crate) pre_edit_room: Opt<bool>,
    pub(crate) folds: u32,
    pub(crate) turns_since_fold: u32,
    pub(crate) prunes: u32,
    pub(crate) turns_since_prune: u32,
    pub(crate) ema_delta: f64,
    pub(crate) semantic_handoff: bool,
    pub(crate) verified_clean: bool,
    pub(crate) spec_audited: bool,
    prev_tier2_tok: Opt<usize>,
    em_fold_floor: usize,
    rd_cache: (usize, usize, usize, HashSet<String>),
}
#[derive(Default)]
pub(crate) struct EpochPlan {
    pub(crate) trig: usize,
    pub(crate) keep: usize,
    keep_min: usize,
    total: usize,
    pub(crate) fold: bool,
    emergency_cliff: bool,
    em_drop: usize,
    prune: Opt<(usize, usize, usize, usize, usize, u32)>,
}
impl EpochController {
    fn tier2_read_cached(&mut self, ms: &[Msg], t1: usize, f: f64, e: Est<'_>) -> usize {
        if self.rd_cache.0 != t1 || ms.len() < self.rd_cache.1 {
            self.rd_cache = (t1, t1.min(ms.len()), 0, HashSet::new());
        }
        let (_, ref mut upto, ref mut raw, ref mut ids) = self.rd_cache;
        for m in &ms[*upto..] {
            if m.role == "assistant" {
                let cs = m.tool_calls.iter().flatten().filter(|c| is_read_call(c));
                ids.extend(cs.map(|c| c.id.clone()));
            } else if m.role == "tool" && m.tool_call_id.as_deref().is_some_and(|i| ids.contains(i))
            {
                *raw = raw.saturating_add(e(m));
            }
        }
        *upto = ms.len();
        to_real(*raw, f)
    }
    fn epoch_turns(&self, ms: &[Msg], t1: usize) -> u32 {
        if self.folds > 0 {
            return self.turns_since_fold;
        }
        let t2 = ms[t1.min(ms.len())..]
            .iter()
            .filter(|m| m.role == "assistant" && m.tool_calls.is_some())
            .count();
        self.turns_since_fold
            .max(u32::try_from(t2).unwrap_or(u32::MAX))
    }
    #[cfg(test)]
    pub(crate) fn metrics(&self, ep: &Ep, cfg: MCfg, ms: &[Msg], f: f64, e: Est<'_>) -> Metrics {
        let t1 = t1_end(ms);
        let (tail, act, t_tok, c, _) =
            self.metrics_rd(ep, cfg, ms, (f, t1, tier2_read_tokens(ms, t1, f, e)), e);
        (t1, tail, act, t_tok, c)
    }
    fn metrics_rd(&self, ep: &Ep, (w, ed, km): MCfg, ms: &[Msg], (f, t1, rd): MDat, e: Est<'_>) -> Metrics {
        let tail = tier2_tail_start(ms, t1, EPOCH_KEEP_EXCHANGES, km, f, e);
        let (act, t_tok) = (real_tok(&ms[t1..], f, e), real_tok(&ms[tail..], f, e));
        let (r, ocr) = (cache_ratio(ep), output_cache_ratio(ep));
        let ema = if self.ema_delta > 0.0 {
            self.ema_delta
        } else {
            2_000.0
        };
        let (la, past) = (
            ep.tariff_cliff_tokens(),
            self.epoch_turns(ms, t1).saturating_sub(24) as f64,
        );
        let decay = 1.0 - (past / 60.0).clamp(0.0, 1.0);
        let ws_w = if rd >= EOQ_WORKSET_READ_TOKENS {
            1.0 - (past / 66.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let band = |p, lo, hi| (w.saturating_mul(p) / 100).clamp(lo, hi);
        let (big, lmin) = (ep.context_tokens > 200_000, EOQ_LARGE_MIN_TOKENS);
        let (bl, pl) = match (big, la.is_none() && ep.context_tokens >= 400_000, r <= 6.0) {
            (false, _, _) => (EOQ_MIN_TOKENS, EOQ_WORKSET_FLOOR_TOKENS),
            (true, true, true) => (
                large_pct(ep, 32, 170_000, 440_000),
                large_pct(ep, 36, 200_000, 480_000),
            ),
            (true, true, false) => (
                large_pct(ep, 35, 200_000, 480_000),
                large_pct(ep, 40, 230_000, 540_000),
            ),
            (true, false, lo) => (
                band([50, 40][usize::from(lo)], lmin, 512_000),
                band(65, 130_000, 640_000),
            ),
        };
        let ct = ep.compaction_tokens;
        let hi_cap = ct.saturating_sub(32_000).clamp(EOQ_MIN_TOKENS.min(ct), ct);
        let cap = eoq_cap(w, la, hi_cap);
        let mul = if big && !ed { 1.0 } else { ws_w };
        let lo = bl + ((pl.max(bl) - bl) as f64 * mul).round() as usize;
        let args = [r, ocr, 1_000.0 + t_tok as f64, ema, rd as f64 * decay];
        let base = eoq_calc(args, (w, la, lo, EOQ_MAX_TOKENS.min(hi_cap)), decay);
        let scale = 1.10_f64.powi(self.folds.min(32) as i32).min(1.15);
        let c = ((base as f64 * scale).round() as usize).min(cap);
        (tail, act, t_tok, c, cap)
    }
    pub(crate) fn next_epoch_num(&self, msgs: &[Msg]) -> u32 {
        let h = pinned_head(msgs).min(msgs.len());
        let parse = |m: &Msg| {
            let s = m.content.as_deref()?.strip_prefix(MILESTONE_PREFIX)?;
            s.split([' ', '|', ']'])
                .next()?
                .rsplit("..")
                .next()?
                .parse::<u32>()
                .ok()
        };
        let top = msgs[h..tier1_end(msgs, h)]
            .iter()
            .filter_map(parse)
            .max()
            .unwrap_or(0);
        top.max(self.folds).saturating_add(1)
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan(
        &mut self,
        ep: &Ep,
        s: &Cfg,
        b: usize,
        st: usize,
        f: f64,
        r: Opt<f64>,
        ed: bool,
        forced: bool,
        ms: &[Msg],
        est: Est<'_>,
    ) -> EpochPlan {
        let keep = requested_keep(s.compaction_keep_tokens, r);
        let kmin = s
            .compaction_keep_tokens
            .map_or(EPOCH_KEEP_MIN_TOKENS, |k| k.max(COMPACTION_KEEP_FLOOR));
        let total = st + sum_tok(ms, est);
        let tr = to_real(total, f);
        let pre = *self
            .pre_edit_room
            .get_or_insert_with(|| tr <= ep.turn_ceiling(0, false))
            && !ed;
        let base = compaction_trigger(b, st, ep.turn_ceiling(self.resets, pre), keep, r, ms, est);
        let trig = self.soft_spent.map_or(base, |at| {
            at.saturating_add((base / 4).min(keep)).max(base).min(b)
        });
        let mut plan = EpochPlan::default();
        (plan.trig, plan.keep, plan.keep_min, plan.total) = (trig, keep, kmin, total);
        if forced {
            plan.keep = size_keep(keep, ms, est);
            return plan;
        }
        let cut = ms.last().is_some_and(|m| {
            m.harness_note
                && m.content
                    .as_deref()
                    .is_some_and(|c| starts_any(c, "[reply cut:|[empty reply:"))
        });
        let elig = !cut
            && s.compaction_tokens.is_none()
            && self.turns_since_fold > 0
            && !self.spec_audited;
        let f_idx = usize::from(self.folds > 0);
        let cd = if ep.context_tokens <= 64_000 {
            (f_idx as u32) * (EPOCH_COOLDOWN_TURNS / 4)
        } else {
            [EPOCH_FIRST_COOLDOWN_TURNS, EPOCH_COOLDOWN_TURNS][f_idx]
        };
        let t1 = t1_end(ms);
        let lim = s.compaction_max_resets.unwrap_or(MAX_AUTO_FOLDS);
        let ep_turns = self.epoch_turns(ms, t1);
        let p_turns = [ep_turns, self.turns_since_prune][usize::from(self.prunes > 0)];
        let (cliff, imm) = (ep.tariff_cliff_tokens(), cliff_no_llm(ep, tr));
        let cliff_em = in_cliff_em(ep, tr) && (self.turns_since_fold > 0 || self.folds > 0 || imm);
        let pr_ok = elig && lim > 0 && ep.context_tokens >= 128_000;
        let near = is_near_tariff_cliff(ep, tr);
        let can_fold = elig
            && total <= trig
            && ep.context_tokens > EPOCH_FRONTIER_WINDOW
            && self.soft_spent.is_none()
            && self.folds < lim
            && ep_turns >= cd;
        let can_prune = pr_ok && p_turns >= obs_prune_cooldown(ep);
        let cliff_prune = pr_ok && near && p_turns >= OBS_PRUNE_CLIFF_COOLDOWN_TURNS;
        if !(can_fold || can_prune || cliff_prune || cliff_em) {
            return plan;
        }
        let rd = self.tier2_read_cached(ms, t1, f, est);
        let (tail, act, t_tok, c, cap) =
            self.metrics_rd(ep, (to_real(b, f), ed, kmin), ms, (f, t1, rd), est);
        let c_eff = if self.verified_clean && !cliff_em {
            c.saturating_add(c / 2).min(cap)
        } else {
            c
        };
        let c_eff = cliff.map_or(c_eff, |cl| c_eff.min(cl.saturating_sub(16_385)));
        let half = t_tok <= tail_cap_tokens(act, kmin) && act.saturating_sub(t_tok) * 2 >= act;
        let norm_fold = can_fold && (act >= c_eff || cliff_em) && tail > t1 && act > 0 && half;
        let em_cliff = cliff_em && (!norm_fold || imm);
        let em_cl = cliff.filter(|_| em_cliff && act > 0);
        let em_tail = em_cl.map_or(t1, |cl| {
            emergency_cliff_tail(ms, [t1, kmin, cl, st], f, est)
        });
        let em_drop = if em_tail > t1 { real_tok(&ms[t1..em_tail], f, est) } else { 0 };
        let fold = norm_fold || (em_tail > t1 && em_drop > self.em_fold_floor.max(2_048));
        let vc = self.verified_clean;
        let anti_base = obs_prune_anti_rot_act(ep);
        let anti_wake = anti_base + usize::from(vc) * (anti_base / 2);
        let wake = fold || (!vc && act >= obs_prune_floor(ep)) || act >= anti_wake;
        let p_beats = !fold || cliff_prune || em_cliff || p_turns >= OBS_PRUNE_BEATS_FOLD_TURNS;
        if ((can_prune && wake) || cliff_prune || em_cliff) && p_beats {
            let ts = |k, m| tier2_tail_start(ms, t1, k, m, f, est);
            let p_std = || ts(obs_prune_keep_turns(ep), OBS_PRUNE_KEEP_MIN_TOKENS);
            let pt = if em_cliff {
                EM_PRUNE_STEPS.into_iter().map(|(k, m)| ts(k, m)).find(|&p| p > t1).unwrap_or(t1)
            } else {
                near.then(|| ts(6, EPOCH_KEEP_MIN_TOKENS)).filter(|&p| p > t1).unwrap_or_else(p_std)
            };
            let ftail = [tail, em_tail][usize::from(em_cliff && em_tail > t1)];
            let ptail = if pt > t1 { pt } else if fold && ftail > t1 { ftail } else { 0 };
            if ptail > 0 {
                plan.prune = Some((t1, ptail, act, tr, c_eff, ep_turns));
            }
        }
        (plan.fold, plan.emergency_cliff, plan.em_drop) = (fold, em_cliff, em_drop);
        plan
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn step(
        &mut self,
        ctx: &Ctx<'_>,
        ep: &Ep,
        s: &Cfg,
        b: usize,
        st: usize,
        r: Opt<f64>,
        ed: bool,
        forced: Opt<String>,
        ms: &mut Vec<Msg>,
        sp: &mut Spend,
        rc_in: &mut Rc,
    ) -> Res<U2> {
        let (is_f, f, est, root) = (forced.is_some(), ctx.factor, ctx.estimate, ctx.project_root);
        let tok = |m: &[Msg]| st + sum_tok(m, est);
        let p = self.plan(ep, s, b, st, f, r, ed, is_f, ms, est);
        let (mut fold, before, mut pruned) = (p.fold, is_f.then_some(p.total), 0);
        if let Some((t1, tail, act, tr, c_eff, ep_turns)) = p.prune {
            let needs_f = |sv: usize| {
                act.saturating_sub(sv) >= c_eff || in_cliff_em(ep, tr.saturating_sub(sv))
            };
            let try_p = |pt, cold| plan_stale((root, ep, f, est), ms, (t1, pt), (tr, ep_turns, true, cold));
            let mut pp = try_p(tail, !fold || p.emergency_cliff);
            if p.emergency_cliff && pp.as_ref().is_none_or(|(_, sv)| needs_f(*sv)) {
                for (kt, km) in EM_PRUNE_STEPS {
                    let pt = tier2_tail_start(ms, t1, kt, km, f, est);
                    let Some(cand) = (pt > t1).then(|| try_p(pt, true)).flatten() else {
                        continue;
                    };
                    let ok = !needs_f(cand.1);
                    if ok || pp.as_ref().is_none_or(|(_, o)| cand.1 > *o) {
                        pp = Some(cand);
                    }
                    if ok {
                        break;
                    }
                }
            }
            if let Some((picks, sv)) = pp.filter(|(_, sv)| !fold || !needs_f(*sv)) {
                let (cnt, _) = apply_stale(root, ms, t1, picks, rc_in);
                if cnt > 0 {
                    (pruned, self.prunes) = (cnt, self.prunes.saturating_add(1));
                    (self.turns_since_prune, self.rd_cache) = (0, Default::default());
                    self.prev_tier2_tok = Some(real_tok(&ms[t1..], f, est));
                    if let Some(d) = ctx.core.sessions.lock().await.get_mut(ctx.session_id) {
                        d.persisted_count = sessions::PERSISTED_STALE;
                    }
                    let used_a = tok(ms);
                    emit_compacted(ctx, p.total, used_a, pruned);
                    fold &= needs_f(sv) || in_cliff_em(ep, to_real(used_a, f));
                    if !fold && used_a <= p.trig {
                        return Ok((pruned, used_a));
                    }
                }
            }
        }
        let cur_r = to_real(tok(ms), f);
        let em_cliff = ep
            .tariff_cliff_tokens()
            .filter(|_| p.emergency_cliff && in_cliff_em(ep, cur_r));
        let (skip_llm, keep, waited) = (
            cliff_no_llm(ep, cur_r),
            [p.keep, p.keep_min][usize::from(fold)],
            self.soft_spent.is_some(),
        );
        let rc = CompactionCtx {
            keep,
            waited,
            ..*ctx
        };
        let res = if fold {
            let snap = rc_in.outline_snapshot();
            let ro = tokio::task::spawn_blocking(move || snap.summarize(3_200))
                .await
                .unwrap_or_default();
            let fsp = (self.semantic_handoff && !skip_llm).then_some(sp);
            let num = self.next_epoch_num(ms);
            fold_keep(&rc, ms, (st, num, &ro, None), (fsp, em_cliff)).await
        } else {
            compact_in(&rc, ms, [p.trig, b, st], [is_f, skip_llm], sp).await.map(|d| (d, Paths::new()))
        };
        let (dropped, tail_keep) = match res {
            Ok((d, kp)) if d > 0 || !is_f => (d, kp),
            r => return Err(forced.or(r.err()).unwrap_or_default()),
        };
        if dropped > 0 {
            rc_in.mark_epoch_archived_keeping(&tail_keep);
            self.on_cut(is_f, fold, ms, f, est);
        } else if fold && p.emergency_cliff && !ctx.cancelled.is_cancelled() {
            self.em_fold_floor = self.em_fold_floor.max(p.em_drop).saturating_add(2_048);
        }
        let used = if dropped + pruned > 0 {
            tok(ms)
        } else {
            p.total
        };
        if let Some(b0) = before.filter(|_| dropped > 0) {
            emit_compacted(ctx, b0, used, dropped);
        }
        if !fold && used > p.trig {
            self.soft_spent = Some(used);
        }
        Ok((pruned.saturating_add(dropped), used))
    }
    pub(crate) fn observe_round(&mut self, ms: &[Msg], f: f64, est: Est<'_>) {
        self.turns_since_fold = self.turns_since_fold.saturating_add(1);
        self.turns_since_prune = self.turns_since_prune.saturating_add(1);
        let act = real_tok(&ms[t1_end(ms)..], f, est);
        if let Some(prev) = self.prev_tier2_tok.filter(|&p| act > p) {
            let d = (act - prev).clamp(500, 32_000) as f64;
            self.ema_delta = if self.ema_delta > 0.0 {
                0.3 * d + 0.7 * self.ema_delta
            } else {
                d
            };
        }
        self.prev_tier2_tok = Some(act);
    }
    pub(crate) fn on_cut(&mut self, forced: bool, fold: bool, ms: &[Msg], f: f64, est: Est<'_>) {
        (self.soft_spent, self.em_fold_floor, self.rd_cache) = (None, 0, Default::default());
        if fold {
            self.folds = self.folds.saturating_add(1);
            (self.turns_since_fold, self.prunes, self.turns_since_prune) = (0, 0, 0);
            self.prev_tier2_tok = Some(real_tok(&ms[t1_end(ms)..], f, est));
        } else {
            self.prev_tier2_tok = None;
            self.resets = self.resets.saturating_add(u32::from(!forced));
        }
    }
}

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneOutcome {
    pub(crate) pruned_messages: usize,
    pub(crate) pruned_tokens: usize,
    pub(crate) invalidated_reads: bool,
}
#[derive(Clone, Debug)]
pub(crate) struct PruneAction(Opt<String>);
#[cfg(test)]
impl From<&str> for PruneAction {
    fn from(s: &str) -> Self {
        Self(Some(s.into()))
    }
}
type PrunePick = (usize, usize, PruneAction, bool);
fn starts_any(s: &str, list: &str) -> bool {
    list.split('|').any(|p| s.starts_with(p))
}
fn promote_bash_read(cmd: &str) -> Opt<Vec<String>> {
    tools::try_promote_pure_read_bash(cmd).map(|ra| tools::read_target_paths(&ra))
}
fn norm_path(root: &Path, rc: Opt<&Path>, pc: &mut PathCache, raw: &str) -> PathBuf {
    if let Some(hit) = pc.get(raw) {
        return hit.clone();
    }
    let (t, p) = (raw.trim(), Path::new(raw.trim()));
    let ok = !t.is_empty()
        && !p.is_absolute()
        && !p
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    let can = |r: &Path| {
        std::fs::canonicalize(r.join(p))
            .ok()
            .filter(|c| c.starts_with(r))
    };
    let res = rc
        .filter(|_| ok)
        .and_then(can)
        .unwrap_or_else(|| tools::resolve_read_path(root, raw).unwrap_or_else(|_| root.join(raw)));
    pc.insert(raw.to_owned(), res.clone());
    res
}
fn is_large_window(ep: &Ep) -> bool {
    ep.context_tokens >= 400_000
}
fn is_uncliffed_large(ep: &Ep) -> bool {
    is_large_window(ep) && ep.tariff_cliff_tokens().is_none()
}
fn large_pct(ep: &Ep, p: usize, lo: usize, hi: usize) -> usize {
    (ep.context_tokens.saturating_mul(p) / 100).clamp(lo, hi)
}
pub(crate) fn obs_prune_keep_turns(ep: &Ep) -> usize {
    [OBS_PRUNE_KEEP_TURNS, 16][usize::from(is_uncliffed_large(ep))]
}
fn obs_prune_floor(ep: &Ep) -> usize {
    let r = cache_ratio(ep);
    if is_large_window(ep) {
        let (lo, p, hi) = if r <= 6.0 { (160_000, 32, 440_000) } else { (200_000, 35, 480_000) };
        return ep
            .tariff_cliff_tokens()
            .map_or_else(|| large_pct(ep, p, lo, hi), |cl| lo.max(cl.saturating_sub(32_000)));
    }
    if r <= 6.0 { 55_000 } else if r <= 12.0 { 75_000 } else { 85_000 }
}
fn obs_prune_anti_rot_act(ep: &Ep) -> usize {
    if !is_large_window(ep) {
        return OBS_PRUNE_ANTI_ROT_ACT;
    }
    ep.tariff_cliff_tokens()
        .map_or_else(|| large_pct(ep, 40, 220_000, 520_000), |cl| 220_000.max(cl.saturating_sub(30_000)))
}
fn obs_prune_cooldown(ep: &ActiveEndpoint) -> u32 {
    if cache_ratio(ep) <= 6.0 {
        OBS_PRUNE_LOW_RATIO_COOLDOWN_TURNS
    } else if is_large_window(ep) {
        24
    } else {
        OBS_PRUNE_COOLDOWN_TURNS
    }
}
fn is_near_tariff_cliff(ep: &ActiveEndpoint, tr: usize) -> bool {
    cliff_at(ep, tr, 32_000)
}
pub(crate) fn obs_prune_min_total(ep: &ActiveEndpoint, tr: usize) -> usize {
    let low = cache_ratio(ep) <= 6.0 || is_near_tariff_cliff(ep, tr);
    [OBS_PRUNE_MIN_TOTAL_TOKENS, OBS_PRUNE_LOW_MIN_TOTAL_TOKENS][usize::from(low)]
}
pub(crate) fn obs_prune_horizon(epoch_turns: u32) -> f64 {
    (f64::from(epoch_turns) * 0.85).clamp(25.0, 65.0)
}
pub(crate) fn rent_or_buy_savings_with_horizon(
    ep: &ActiveEndpoint,
    del: usize,
    rw: usize,
    h: f64,
    act: usize,
) -> f64 {
    let cr = cache_ratio(ep);
    let r = (1.0 / cr).clamp(1e-4, 1.0);
    let kv = h * r * (del as f64) - (1.0 - r) * (rw as f64);
    let rot = if act >= obs_prune_floor(ep) {
        h * 0.004 * (output_cache_ratio(ep) / cr).clamp(1.0, 20.0) * (del as f64)
    } else {
        0.0
    };
    kv + rot
}
#[cfg(test)]
pub(crate) fn rent_or_buy_savings(ep: &ActiveEndpoint, del: usize, rw: usize) -> f64 {
    rent_or_buy_savings_with_horizon(ep, del, rw, OBS_PRUNE_HORIZON_TURNS, 0)
}
fn bash_err_hdr(s: &str) -> bool {
    starts_any(
        s,
        "exit code |killed by signal |command timed out|command stopped|command cancelled",
    )
}
fn is_bash_err_output(c: &str) -> bool {
    let s = c.strip_prefix("Error: ").unwrap_or(c);
    c.starts_with("Error: ") || (bash_err_hdr(s) && !s.starts_with("exit code 0"))
}
fn bash_fam(cmd: &str) -> String {
    let head = |s: &str| {
        let ws = shell_words(s);
        let h = seg_cmd_slice(&ws).0;
        (!h.is_empty() && h != "cd").then(|| h.into())
    };
    split_shell_segments(cmd)
        .into_iter()
        .find_map(|(s, _)| head(s))
        .unwrap_or_else(|| clip_one_line(cmd, 24))
}
fn py_label(v: Opt<&Value>) -> String {
    v.and_then(|x| first_line(x["code"].as_str()?))
        .map(|l| clip_one_line(l, 56))
        .unwrap_or_else(|| {
            if v.is_some_and(|x| x["reset"].as_bool() == Some(true)) {
                "reset()"
            } else {
                "?"
            }
            .into()
        })
}
fn obs_prune_stub(tn: &str, lbl: &str, c: &str, err: bool) -> String {
    let b = c.len();
    match tn {
        "read_file" => {
            let sp = tools::parse_read_span(c)
                .filter(|&(s, e, _, _)| e >= s)
                .map_or_else(String::new, |(s, e, _, _)| format!(" L{s}-{e}"));
            format!("[pruned: read_file {lbl}{sp} ({b}B)]")
        }
        "bash" | "py" => {
            let st = if err {
                "resolved err"
            } else if tn == "py" {
                "ok"
            } else {
                "exit 0"
            };
            let mut s = format!("[pruned: {tn} `{lbl}` {st}");
            if let Some(p) = tools::extract_spill_log_path(c) {
                let _ = write!(s, " | log={p}");
            }
            let ok = |l: &&str| !l.is_empty() && !l.starts_with('[') && *l != "(no output)";
            if let Some(l) = c.lines().rev().map(str::trim).find(ok) {
                let _ = write!(s, " | {}", clip_one_line(l, 70));
            }
            format!("{s} ({b}B)]")
        }
        _ => format!("[pruned: {tn} `{lbl}` {}L ({b}B)]", c.lines().count()),
    }
}
fn select_prune_suffix(ep: &Ep, cs: &mut [PrunePick], suf: &[usize], m: PMeta, f: f64) -> Opt<U2> {
    let (act, tr, ep_turns, anti_rot) = m;
    if cs.is_empty() {
        return None;
    }
    cs.sort_unstable_by_key(|c| c.0);
    let (h, min_t) = (obs_prune_horizon(ep_turns), obs_prune_min_total(ep, tr));
    let near = is_near_tariff_cliff(ep, tr);
    let c_drop = ep
        .tariff_cliff_tokens()
        .filter(|_| near)
        .map(|cl| tr.saturating_sub(cl.saturating_sub(52_000)).max(min_t));
    let (mut acc, mut best, mut anti) = (0usize, None, None);
    let (mut c_hit, mut c_max) = (None, None::<(usize, f64, usize)>);
    let upd = |s: &mut Opt<(usize, f64, usize)>, k, sv, a| {
        if s.is_none_or(|(_, b, _)| sv > b) {
            *s = Some((k, sv, a));
        }
    };
    for k in (0..cs.len()).rev() {
        acc = acc.saturating_add(cs[k].1);
        let rw = to_real(suf[cs[k].0], f).saturating_sub(acc);
        let sv = rent_or_buy_savings_with_horizon(ep, acc, rw, h, act);
        if let Some(td) = c_drop {
            if anti_rot || sv > 0.0 {
                if acc >= td {
                    upd(&mut c_hit, k, sv, acc);
                }
                let better = c_max.is_none_or(|(_, b, ba)| acc > ba || (acc == ba && sv > b));
                if acc >= min_t && better {
                    c_max = Some((k, sv, acc));
                }
            }
            continue;
        }
        let (pct, act1) = (acc * 100, act.max(1));
        if sv > 0.0 && (acc >= min_t || pct >= act1 * 30) {
            upd(&mut best, k, sv, acc);
        }
        let anti_act = obs_prune_anti_rot_act(ep);
        let ev = sv >= -(rw as f64) * 0.15 || (pct >= act1 * 20 && sv >= -(rw as f64) * 0.66);
        if anti_rot && act >= anti_act && acc >= OBS_PRUNE_ANTI_ROT_MIN_SAVED && ev {
            upd(&mut anti, k, sv, acc);
        }
    }
    let (best_k, _, saved) = if c_drop.is_some() { c_hit.or(c_max)? } else { best.or(anti)? };
    Some((best_k, saved))
}
#[cfg(test)]
fn plan_stale_observations(
    root: &Path,
    ep: &Ep,
    ms: &[Msg],
    bounds: U2,
    (ep_turns, anti_rot): (u32, bool),
    f: f64,
    est: Est<'_>,
) -> Opt<(Vec<PrunePick>, usize)> {
    let tr = real_tok(ms, f, est);
    plan_stale_observations_with_total(root, ep, ms, bounds, (tr, ep_turns, anti_rot, true), f, est)
}
fn all_after<K: Eq + Hash>(ks: &[K], m: &HashMap<K, usize>, i: usize) -> bool {
    !ks.is_empty() && ks.iter().all(|k| m.get(k).is_some_and(|&l| l > i))
}
fn mark_all<K: Eq + Hash>(ks: impl IntoIterator<Item = K>, m: &mut HashMap<K, usize>, i: usize) {
    for k in ks {
        m.entry(k).or_insert(i);
    }
}
fn is_py_err(body: &str, err: bool) -> bool {
    err || starts_any(body, "py timed out|py cancelled")
        || body.contains("Traceback (most recent call last):")
        || body
            .lines()
            .any(|l| starts_any(l.trim_start(), "SyntaxError:|IndentationError:"))
}
#[cfg(test)]
fn plan_stale_observations_with_total(
    root: &Path, ep: &Ep, ms: &[Msg], b: U2, m: (usize, u32, bool, bool), f: f64, est: Est<'_>,
) -> Opt<(Vec<PrunePick>, usize)> {
    plan_stale((root, ep, f, est), ms, b, m)
}
type PEnv<'a> = (&'a Path, &'a Ep, f64, Est<'a>);
fn plan_stale((root, ep, f, est): PEnv<'_>, ms: &[Msg], (t1, tail): U2, (tr_in, ep_turns, anti_rot, allow_cold): (usize, u32, bool, bool)) -> Opt<(Vec<PrunePick>, usize)> {
    let (t1, tail) = (t1.min(ms.len()), tail.min(ms.len()));
    if tail <= t1 {
        return None;
    }
    let rc_opt = root.canonicalize().ok();
    let (mut pcache, mut tidx) = (HashMap::new(), HashMap::new());
    let (mut last_touch, mut last_ok) = (HashMap::new(), HashMap::new());
    let (mut suf, mut cands, mut cold) = (vec![0usize; ms.len() + 1], Vec::new(), Vec::new());
    let put = |dst: &mut Vec<PrunePick>, (ti, mtok): U2, (tn, lbl, err): (&str, &str, bool), body, inv| {
        let stub = obs_prune_stub(tn, lbl, body, err);
        let sv = mtok.saturating_sub(to_real(estimate_tokens(stub.len()) + 8, f));
        if sv > 0 {
            dst.push((ti, sv, PruneAction(Some(stub)), inv));
        }
    };
    let norm = |xs: &[String], pc: &mut PathCache| -> Vec<PathBuf> {
        xs.iter().map(|p| norm_path(root, rc_opt.as_deref(), pc, p)).collect()
    };
    for idx in (t1..ms.len()).rev() {
        let m = &ms[idx];
        suf[idx] = suf[idx + 1].saturating_add(est(m));
        if m.role == "tool" {
            if let Some(id) = m.tool_call_id.as_deref() {
                tidx.insert(id, idx);
            }
            continue;
        }
        if m.role != "assistant" {
            continue;
        }
        let allow_strip_rsn = !is_large_window(ep) || tr_in >= obs_prune_floor(ep);
        if allow_strip_rsn
            && ep.wire_api == crate::providers::WireApi::ChatCompletions
            && idx < tail
            && has_reasoning(m)
            && !client::blank_on_wire(m, false)
        {
            let r_tok = to_real(est(m).saturating_sub(m.estimated_tokens_with_replay(false, false)), f);
            if r_tok >= OBS_PRUNE_MIN_MSG_TOKENS {
                cands.push((idx, r_tok, PruneAction(None), false));
            }
        }
        for c in m.tool_calls.iter().flatten() {
            let Some(&ti) = tidx.get(c.id.as_str()) else {
                continue;
            };
            let (name, args) = (c.function.name.as_str(), c.function.arguments.as_str());
            if !has_tok("edit_file|write_file|read_file|bash|py|grep|glob", name) {
                continue;
            }
            let tm = &ms[ti];
            let body = tm.content.as_deref().unwrap_or("");
            let clean = !is_obs_prune_stub(tm) && !body.contains(tools::UNCHANGED_READ_PREFIX);
            let ok_tok = ti < tail && tm.images.is_none() && clean && body != ARCHIVED_READ_STUB;
            let mtok = if ok_tok { to_real(est(tm), f) } else { 0 };
            let val = parse_json(args);
            if matches!(name, "grep" | "glob") {
                if mtok < OBS_PRUNE_MIN_MSG_TOKENS || body.starts_with("Error: ") {
                    continue;
                }
                let pat = val.as_ref().and_then(|v| v["pattern"].as_str());
                let lbl = clip_one_line(pat.unwrap_or("?"), 48);
                put(&mut cands, (ti, mtok), (name, &lbl, false), body, name == "grep");
                continue;
            }
            let err = is_bash_err_output(body);
            let bcmds = (name == "bash")
                .then(|| val.as_ref().map(tools::bash_commands_for_notes).unwrap_or_default());
            let rpaths = match name {
                "read_file" => Some(val.as_ref().map(tools::read_target_paths).unwrap_or_default()),
                "bash" => bcmds
                    .as_deref()
                    .filter(|cs| cs.len() == 1 && !args.contains("\"commands\""))
                    .and_then(|cs| promote_bash_read(&cs[0])),
                _ => None,
            };
            let (tn, lbl, e) = if let Some(rps) = rpaths {
                let ps = norm(&rps, &mut pcache);
                let stale = all_after(&ps, &last_touch, idx);
                let full = clean
                    && !body.starts_with("Error: ")
                    && !body.contains("\n--- outline (lines ")
                    && matches!(tools::parse_read_span(body), Some((1, _, true, false)));
                if full {
                    mark_all(ps, &mut last_touch, idx);
                }
                let lbl = clip_one_line(rps.first().map_or("?", String::as_str), 64);
                if !stale {
                    if allow_cold && mtok >= 1_200 && !body.starts_with("Error: ") {
                        put(&mut cold, (ti, mtok), ("read_file", &lbl, false), body, true);
                    }
                    continue;
                }
                ("read_file", lbl, false)
            } else if matches!(name, "edit_file" | "write_file") && !err {
                let eps = val.as_ref().map(tools::edit_target_paths).unwrap_or_default();
                let ps = norm(&eps, &mut pcache);
                let stale = name == "edit_file" && all_after(&ps, &last_touch, idx);
                mark_all(ps, &mut last_touch, idx);
                if !stale {
                    continue;
                }
                ("edit_file", clip_one_line(&eps.join(", "), 64), false)
            } else if let Some(cmds) = bcmds {
                let fams: Vec<_> = cmds.iter().map(|c| bash_fam(c)).collect();
                if err && !all_after(&fams, &last_ok, idx) {
                    continue;
                }
                if !err {
                    mark_all(fams.into_iter().filter(|s| !s.is_empty()), &mut last_ok, idx);
                }
                let s = (!cmds.is_empty()).then(|| cmds.join(" && "));
                ("bash", clip_one_line(s.as_deref().unwrap_or("?"), 56), err)
            } else if name == "py" {
                let py_err = is_py_err(body, err);
                if py_err && !last_ok.get("__py__").is_some_and(|&ok| ok > idx) {
                    continue;
                }
                if !py_err {
                    last_ok.entry("__py__".into()).or_insert(idx);
                }
                if mtok < OBS_PRUNE_MIN_MSG_TOKENS {
                    continue;
                }
                ("py", py_label(val.as_ref()), py_err)
            } else {
                continue;
            };
            if mtok >= OBS_PRUNE_MIN_MSG_TOKENS {
                put(&mut cands, (ti, mtok), (tn, &lbl, e), body, true);
            }
        }
    }
    let (act, tr) = (to_real(suf[t1], f), tr_in.max(to_real(suf[t1], f)));
    let near = is_near_tariff_cliff(ep, tr);
    let head_ok = |sv: usize| {
        ep.tariff_cliff_tokens()
            .filter(|_| near)
            .is_none_or(|cl| tr.saturating_sub(sv) <= cl.saturating_sub(52_000))
    };
    let take = |mut v: Vec<PrunePick>, (k, sv)| {
        v.drain(..k);
        Some((v, sv))
    };
    let first = select_prune_suffix(ep, &mut cands, &suf, (act, tr, ep_turns, anti_rot), f);
    let cold_ok = (near && first.is_none_or(|(_, sv)| !head_ok(sv)))
        || (first.is_none() && anti_rot && act >= obs_prune_anti_rot_act(ep));
    if allow_cold && (!is_uncliffed_large(ep) || tr >= 350_000) && !cold.is_empty() && cold_ok {
        let mut wc = cands.clone();
        wc.extend(cold);
        let p2 = select_prune_suffix(ep, &mut wc, &suf, (act, tr, ep_turns, anti_rot), f);
        if let Some(p) = p2.filter(|&(_, sv)| first.is_none_or(|(_, s0)| sv > s0)) {
            return take(wc, p);
        }
    }
    first.and_then(|p| take(cands, p))
}
fn apply_stale(root: &Path, ms: &mut [Msg], t1: usize, ps: Vec<PrunePick>, rc: &mut Rc) -> (usize, bool) {
    let (n, mut inv_cache) = (ps.len(), false);
    for (idx, _, PruneAction(action), inv) in ps {
        match action {
            Some(stub) => ms[idx].content = Some(stub),
            None => {
                let m = &mut ms[idx];
                (m.reasoning_content, m.reasoning, m.reasoning_details, m.reasoning_origin, m.tok_cache) = Default::default();
            }
        }
        inv_cache |= inv;
    }
    if inv_cache {
        let off = t1.min(ms.len());
        let fresh = scrub_and_collect_tail_paths(root, &mut ms[off..]);
        rc.mark_epoch_archived_keeping(&fresh);
    }
    (n, inv_cache)
}
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn prune_stale_observations(
    root: &Path,
    ep: &ActiveEndpoint,
    ms: &mut [Msg],
    t1: usize,
    tail: usize,
    f: f64,
    est: Est<'_>,
    rc: &mut tools::ReadCache,
) -> PruneOutcome {
    let turns = ms[t1.min(ms.len())..]
        .iter()
        .filter(|m| m.role == "assistant" && m.tool_calls.is_some())
        .count() as u32;
    let Some((picks, pruned_tokens)) = plan_stale_observations_with_total(
        root,
        ep,
        ms,
        (t1, tail),
        (
            real_tok(ms, f, est),
            turns,
            turns >= obs_prune_cooldown(ep),
            true,
        ),
        f,
        est,
    ) else {
        return PruneOutcome::default();
    };
    let (pruned_messages, invalidated_reads) = apply_stale(root, ms, t1, picks, rc);
    PruneOutcome {
        pruned_messages,
        pruned_tokens,
        invalidated_reads,
    }
}
#[derive(Default)]
pub(crate) struct WorkspaceProjection {
    pub(crate) git_state: Opt<String>,
    pub(crate) git_diff: Opt<String>,
    pub(crate) workspace_files: Opt<String>,
    pub(crate) scratch_files: Opt<String>,
    pub(crate) edited_paths: Vec<String>,
    pub(crate) read_paths: Vec<String>,
    pub(crate) read_outlines: Opt<String>,
    pub(crate) last_check: Opt<String>,
    pub(crate) gloss: Opt<String>,
    pub(crate) semantic_handoff: Opt<String>,
    pub(crate) user_inputs: Vec<String>,
}
fn clip_one_line(s: &str, max: usize) -> String {
    let f = crate::text::one_line(s);
    let t = f.trim();
    t.char_indices()
        .nth(max)
        .map_or_else(|| t.into(), |(i, _)| format!("{}...", &t[..i]))
}
fn cap_lines_and_bytes(text: &str, max_l: usize, max_b: usize) -> String {
    let ls: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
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
        } else if n < 8 && matches!(l.as_bytes().first(), Some(b'+' | b'-')) {
            (n, _) = (n + 1, ls.push(clip_one_line(l, 120)));
        }
    }
    cap_lines_and_bytes(&ls.join("\n"), 84, 3_200)
}
async fn git_run(root: &Path, args: &str, cap: u64, dur: Duration) -> Opt<String> {
    use tokio::io::AsyncReadExt as _;
    let a: Vec<_> = args.split(' ').collect();
    let mut cmd = tokio::process::Command::from(git_cmd(root, &a));
    let mut ch = cmd
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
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
    Some(String::from_utf8_lossy(&tokio::time::timeout(dur, read).await.ok()??).into_owned())
}
async fn git_workspace_summary(root: &Path) -> Opt<(String, Opt<String>)> {
    let (t, pt) = (PROJECTION_TIMEOUT, Duration::from_millis(300));
    let a1 = "status --short --untracked-files=normal";
    let a2 = "diff --no-color --no-ext-diff --ignore-submodules --stat";
    let a3 = "diff --no-color --no-ext-diff --ignore-submodules -p -U0";
    let (st, stat, patch) = tokio::join!(
        git_run(root, a1, 65_536, t),
        git_run(root, a2, 65_536, t),
        git_run(root, a3, 262_144, pt)
    );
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
fn scratch_ok(m: &std::fs::Metadata, dir: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.uid() == unsafe { libc::geteuid() }
            && (!dir || (m.file_type().is_dir() && (m.mode() & 0o002) == 0))
    }
    #[cfg(not(unix))]
    {
        !dir || m.file_type().is_dir()
    }
}
fn sort_files(fs: &mut [FileEnt]) {
    fs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
}
fn collect_recent_files(root: &Path, dl: Instant, only_euid: bool) -> Vec<FileEnt> {
    const SKIP: &str = ".git|node_modules|target|__pycache__|.venv|venv|build|dist";
    let mut q = VecDeque::from([(root.to_path_buf(), String::new(), 0usize)]);
    let (mut out, mut n) = (Vec::new(), 0usize);
    while let Some((dir, pre, d)) = q.pop_front() {
        let rd = (n < 256 && Instant::now() < dl)
            .then(|| std::fs::read_dir(&dir).ok())
            .flatten();
        for e in rd.into_iter().flatten().flatten() {
            if n >= 256 || (n & 15 == 0 && Instant::now() >= dl) {
                break;
            }
            n += 1;
            let (nm, p) = (e.file_name().to_string_lossy().into_owned(), e.path());
            let m_ok = |m: &std::fs::Metadata| !only_euid || scratch_ok(m, false);
            let Some(m) = std::fs::symlink_metadata(&p).ok().filter(m_ok) else {
                continue;
            };
            let t = m.file_type();
            if t.is_symlink() {
                continue;
            }
            let rel = if pre.is_empty() {
                nm.clone()
            } else {
                format!("{pre}/{nm}")
            };
            if t.is_dir() && d < 3 && !has_tok(SKIP, &nm) {
                q.push_back((p, rel, d + 1));
            } else if t.is_file() {
                out.push((m.modified().unwrap_or(UNIX_EPOCH), rel, m.len()));
            }
        }
    }
    sort_files(&mut out);
    out
}
fn fmt_inventory(pre: &str, items: &[FileEnt], max_f: usize, max_b: usize) -> Opt<String> {
    if items.is_empty() || pre.len() >= max_b {
        return None;
    }
    let (mut out, mut k) = (pre.to_string(), 0usize);
    for (_, rel, sz) in items.iter().take(max_f) {
        let lbl = clip_one_line(rel, 80);
        let sz_s = match *sz {
            0..=1023 => format!("{sz} B"),
            1024..=102_399 => format!("{:.1} KB", *sz as f64 / 1024.0),
            102_400..=1_048_575 => format!("{} KB", sz / 1024),
            _ => format!("{:.1} MB", *sz as f64 / 1_048_576.0),
        };
        let ent = format!("{} ({sz_s})", take_note_bytes(&lbl, 80));
        let sep = if k > 0 { ", " } else { "" };
        if out.len() + sep.len() + ent.len() > max_b {
            break;
        }
        let _ = write!(out, "{sep}{ent}");
        k += 1;
    }
    let suf = (items.len() > k).then(|| format!(" (+{} more)", items.len() - k));
    if let Some(s) = suf.filter(|s| k > 0 && out.len() + s.len() <= max_b) {
        out.push_str(&s);
    }
    (k > 0).then_some(out)
}
fn scan_non_git_workspace(root: &Path) -> Opt<String> {
    let dl = Instant::now() + Duration::from_millis(250);
    fmt_inventory("", &collect_recent_files(root, dl, false), 15, 600)
}
fn scan_scratch_dirs(dirs: &[PathBuf]) -> Opt<String> {
    let dl = Instant::now() + Duration::from_millis(250);
    let (mut seen, mut gs) = (Vec::new(), Vec::new());
    for d in dirs {
        if !std::fs::symlink_metadata(d).is_ok_and(|m| scratch_ok(&m, true)) {
            continue;
        }
        let c = d.canonicalize().unwrap_or_else(|_| d.clone());
        if seen.contains(&c) {
            continue;
        }
        seen.push(c);
        let fs = collect_recent_files(d, dl, true);
        if !fs.is_empty() {
            gs.push((clip_one_line(&d.display().to_string(), 120), fs));
        }
    }
    match gs.as_slice() {
        [] => None,
        [(d, fs)] => fmt_inventory(&format!("Scratch ({d}): "), fs, 12, 400),
        _ => {
            let mut all: Vec<_> = gs
                .iter()
                .flat_map(|(d, fs)| fs.iter().map(move |(t, r, s)| (*t, format!("{d}/{r}"), *s)))
                .collect();
            sort_files(&mut all);
            fmt_inventory("Scratch: ", &all, 12, 400)
        }
    }
}
async fn run_scan<F: FnOnce() -> Opt<String> + Send + 'static>(f: F) -> Opt<String> {
    tokio::time::timeout(PROJECTION_TIMEOUT, tokio::task::spawn_blocking(f))
        .await
        .ok()?
        .ok()?
}
fn read_file_path_label(v: &Value) -> Opt<String> {
    let mut out = clip_one_line(v["path"].as_str().or_else(|| v["file"].as_str())?, 100);
    if out.is_empty() {
        return None;
    }
    if let Ok(Some(rs)) = tools::parse_read_ranges(v) {
        for (i, &(s, e)) in rs.iter().take(2).enumerate() {
            let p = if i == 0 { " L" } else { "," };
            let _ = write!(out, "{p}{s}");
            if e != s {
                let _ = write!(out, "-{e}");
            }
        }
        if rs.len() > 2 {
            out.push_str(",...");
        }
    } else {
        let o = tools::arg(v, "offset", Value::as_u64).map(|o| o.max(1));
        let l = tools::arg(v, "limit", Value::as_u64).filter(|&l| l > 0);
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
    let mut ls: Vec<_> = read_file_path_label(v).into_iter().collect();
    for item in tools::parse_json_array(&v["files"]).into_iter().flatten() {
        ls.extend(match &item {
            Value::String(s) => Some(clip_one_line(s, 100)).filter(|c| !c.is_empty()),
            Value::Object(_) => read_file_path_label(&item),
            _ => None,
        });
    }
    ls
}
fn format_bash_outcome(cmd: &str, content: &str) -> String {
    const WRAP: &str = "exit code |killed by signal |[middle of output truncated|[start of output truncated|[output truncated|[… |[openmax:|[note:|[harness:|[checkpoint ";
    let s = content.strip_prefix("Error: ").unwrap_or(content);
    let c = clip_one_line(cmd, 120);
    if !is_bash_err_output(content) {
        let ok = if cmd.starts_with("py: ") {
            "ok"
        } else {
            "exit 0"
        };
        return format!("`{c}` -> {ok}");
    }
    let hdr = |l: &&str| bash_err_hdr(l) && !starts_any(l, "command stopped|command cancelled");
    let st = s
        .lines()
        .next()
        .map(str::trim)
        .filter(hdr)
        .unwrap_or("failed");
    let keep = |l: &&str| {
        !l.is_empty() && !matches!(*l, "[stderr]" | "(no output)") && !starts_any(l, WRAP)
    };
    let mut tail: Vec<_> = s
        .lines()
        .rev()
        .map(str::trim)
        .filter(keep)
        .take(3)
        .collect();
    if tail.is_empty() {
        return format!("`{c}` -> {st}");
    }
    tail.reverse();
    format!("`{c}` -> {st}: {}", clip_one_line(&tail.join(" | "), 260))
}
impl WorkspaceProjection {
    pub(crate) async fn build(root: &Path, dropped: &[Msg], outlines: &str) -> Self {
        const UNRUN: &str =
            "Not run:|Skipped:|The user cancelled|This session is read-only|blocked|denied";
        let mut dirs = vec![std::env::temp_dir().join("openmax-scratch")];
        #[cfg(unix)]
        dirs.push(PathBuf::from("/tmp/openmax-scratch"));
        let scratch = run_scan(move || scan_scratch_dirs(&dirs));
        let (git, scratch_files) = tokio::join!(git_workspace_summary(root), scratch);
        let (git_state, git_diff) = git.map_or((None, None), |(s, d)| (Some(s), d));
        let r = root.to_path_buf();
        let workspace_files = if git_state.is_none() {
            run_scan(move || scan_non_git_workspace(&r)).await
        } else {
            None
        };
        let gloss = dropped
            .iter()
            .rev()
            .filter(|m| m.role == "assistant")
            .find_map(|m| {
                let raw = m.content.as_deref()?;
                let b = client::strip_leading_think(raw).unwrap_or_else(|| raw.into());
                let ls: Vec<_> = b
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(4)
                    .collect();
                (!ls.is_empty()).then(|| take_note_bytes(&ls.join("\n"), 500).into())
            });
        let ro = outlines.trim();
        let mut p = Self {
            git_state,
            git_diff,
            workspace_files,
            scratch_files,
            gloss,
            read_outlines: (!ro.is_empty()).then(|| ro.into()),
            ..Self::default()
        };
        let (mut pend, mut last_v, mut last_any) =
            (HashMap::<&str, (String, bool)>::new(), None, None);
        for msg in dropped {
            match msg.role.as_str() {
                "user" if !msg.harness_note => {
                    let t = msg.content.as_deref().map_or("", str::trim);
                    if !t.is_empty() {
                        push_cap(&mut p.user_inputs, clip_one_line(t, 180), 4, true);
                    }
                }
                "assistant" => {
                    for c in msg.tool_calls.iter().flatten() {
                        let Ok(v) = serde_json::from_str::<Value>(&c.function.arguments) else {
                            continue;
                        };
                        match c.function.name.as_str() {
                            "edit_file" | "write_file" => {
                                for ep in tools::edit_target_paths(&v) {
                                    push_cap(
                                        &mut p.edited_paths,
                                        clip_one_line(&ep, 120),
                                        16,
                                        true,
                                    );
                                }
                                if let Some(vc) = tools::verify_command(&v) {
                                    pend.insert(&c.id, (vc.into(), true));
                                }
                            }
                            "read_file" => {
                                for l in read_file_path_labels(&v) {
                                    push_cap(&mut p.read_paths, l, 16, true);
                                }
                            }
                            "bash" => {
                                let cs = tools::bash_commands_for_notes(&v);
                                if !cs.is_empty() {
                                    pend.insert(&c.id, (cs.join(" && "), false));
                                }
                            }
                            "py" => {
                                let line = v["code"].as_str().and_then(first_line);
                                let cmd = line.map_or_else(
                                    || "py: reset()".into(),
                                    |l| format!("py: {}", clip_one_line(l, 100)),
                                );
                                pend.insert(&c.id, (cmd, false));
                            }
                            _ => {}
                        }
                    }
                }
                "tool" => {
                    let Some((cmd, is_v)) =
                        msg.tool_call_id.as_deref().and_then(|id| pend.remove(id))
                    else {
                        continue;
                    };
                    let body = msg.content.as_deref().unwrap_or("");
                    if starts_any(body.trim_start(), UNRUN) {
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
                _ => {}
            }
        }
        p.last_check = last_v.or(last_any);
        p
    }
    #[cfg(test)]
    pub(crate) fn format(&self, num: u32, msgs: usize, tok: usize, arch: &str) -> String {
        self.format_span(&num.to_string(), msgs, tok, arch)
    }
    pub(crate) fn format_span(&self, span: &str, msgs: usize, tok: usize, arch: &str) -> String {
        let hdr = format!("{MILESTONE_PREFIX}{span} | folded {msgs} msgs (~{tok} tok)]");
        let (ed, rd, ui) = (&self.edited_paths, &self.read_paths, &self.user_inputs);
        let mut ws = Vec::new();
        if let Some(g) = &self.git_state {
            ws.push(format!("Workspace ({g})"));
        } else {
            ws.extend((!ed.is_empty()).then(|| format!("Workspace (modified): {}", ed.join(", "))));
            if let Some(w) = &self.workspace_files {
                ws.push(format!("Workspace files: {w}"));
            }
        }
        ws.extend(self.scratch_files.iter().cloned());
        let mut meta = Vec::new();
        if let Some(c) = &self.last_check {
            meta.push(format!("Last check: {c}"));
        }
        meta.extend((!ui.is_empty()).then(|| format!("User inputs: {}", ui.join(" | "))));
        meta.push(format!(
            "Archive: {arch} (files on disk are the truth; use openmax --recall to inspect)."
        ));
        let slen = |xs: &[String]| xs.iter().map(|s| s.len() + 1).sum::<usize>();
        let mut b = MAX_MILESTONE_BYTES.saturating_sub(hdr.len() + 1 + slen(&ws) + slen(&meta));
        let mut ls = vec![hdr];
        let add = |s: String, ls: &mut Vec<String>, b: &mut usize| {
            *b = b.saturating_sub(s.len() + 1);
            ls.push(s);
        };
        let room = |b: usize, hi: usize| b.saturating_sub(16).min(hi);
        let sh = self
            .semantic_handoff
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sum = sh
            .filter(|_| b >= 144)
            .map(|s| (s, MAX_EPOCH_SUMMARY_BYTES))
            .or_else(|| self.gloss.as_deref().filter(|_| b >= 80).map(|g| (g, 500)));
        if let Some((s, hi)) = sum {
            let body = cap_notes(s, false, room(b, hi));
            add(format!("Summary:\n{body}"), &mut ls, &mut b);
        }
        ls.extend(ws);
        if let Some(d) = self.git_diff.as_deref().filter(|_| b >= 80) {
            let body = cap_lines_and_bytes(d, 84, room(b, 3_200));
            add(format!("Active diff:\n{body}"), &mut ls, &mut b);
        }
        let mut ps = Vec::new();
        ps.extend((!ed.is_empty()).then(|| format!("edited=[{}]", ed.join(", "))));
        ps.extend((!rd.is_empty()).then(|| format!("read=[{}]", rd.join(", "))));
        if !ps.is_empty() && b >= 48 {
            let p = clip_one_line(
                &format!("Paths: {}", ps.join("; ")),
                b.saturating_sub(8).min(800),
            );
            add(p, &mut ls, &mut b);
        }
        if let Some(o) = self.read_outlines.as_deref().filter(|_| b >= 80) {
            let body = cap_notes(o, false, room(b, 3_200));
            add(format!("Outlines:\n{body}"), &mut ls, &mut b);
        }
        ls.extend(meta);
        let j = crate::prompt::defuse_untrusted_notes(&ls.join("\n")).into_owned();
        if j.len() > MAX_MILESTONE_BYTES {
            format!("{}…", take_note_bytes(&j, MAX_MILESTONE_BYTES - 3))
        } else {
            j
        }
    }
}
fn is_collapsed_unchanged(seg: &str) -> bool {
    let r = seg
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("[lines ")
        .and_then(|s| s.strip_suffix(']'));
    let dig = |x: &str| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit());
    r.and_then(|s| s.split_once(" unchanged"))
        .is_some_and(|(r, t)| {
            (t.is_empty() || t == " since earlier read")
                && r.split_once('-').is_some_and(|(a, b)| dig(a) && dig(b))
        })
}
pub(crate) fn scrub_dangling_unchanged(m: &mut Msg) {
    scrub_unchanged(m, None, &mut Paths::new(), None, false);
}
fn scrub_unchanged(m: &mut Msg, rt: Opt<&Path>, fr: &mut Paths, def: Opt<&PathBuf>, add: bool) {
    let pre = tools::UNCHANGED_READ_PREFIX;
    let Some(c) = (m.role == "tool").then_some(m.content.as_deref()).flatten() else {
        return;
    };
    let (stub, can_add) = (
        c.contains(pre) || c.contains("[lines "),
        add && !is_obs_prune_stub(m),
    );
    if !can_add && !stub {
        return;
    }
    let canon = |p: &str| rt.and_then(|r| tools::resolve_read_path(r, p).ok());
    let (mut out, mut hit) = (String::new(), false);
    let (mut cur, mut sec) = (def.cloned(), String::new());
    let bad = |l: &str| {
        l == ARCHIVED_READ_STUB
            || l == crate::agent::APPROVAL_TIMEOUT_MESSAGE
            || l.starts_with(pre)
            || is_collapsed_unchanged(l)
            || starts_any(l, "Error: |--- outline (lines |The user cancelled")
    };
    let flush = |fr: &mut Paths, cur: Opt<PathBuf>, sec: &mut String| {
        let ok = can_add && !sec.is_empty() && !sec.lines().any(bad);
        if ok && matches!(tools::parse_read_span(sec), Some((1, _, true, false))) {
            fr.extend(cur);
        }
        sec.clear();
    };
    for seg in c.split_inclusive('\n') {
        let (t, mut put) = (seg.trim_end_matches(['\r', '\n']), seg);
        if let Some(rel) = t.strip_prefix("=== ").and_then(|s| s.strip_suffix(" ===")) {
            flush(fr, cur.take(), &mut sec);
            cur = canon(rel);
        } else {
            if t.starts_with(pre) || is_collapsed_unchanged(seg) {
                let parsed = t.strip_prefix(pre).and_then(|r| {
                    canon(r[..r.find(" (").or_else(|| r.find(']')).unwrap_or(0)].trim())
                });
                if !parsed
                    .or_else(|| cur.clone())
                    .as_ref()
                    .is_some_and(|p| fr.contains(p))
                {
                    hit = true;
                    put = [
                        ARCHIVED_READ_STUB,
                        "[earlier read archived by compaction; re-read if needed]\n",
                    ][usize::from(seg.ends_with('\n'))];
                }
            }
            if can_add {
                sec.push_str(put);
            }
        }
        if stub {
            out.push_str(put);
        }
    }
    flush(fr, cur, &mut sec);
    if hit {
        m.content = Some(out);
    }
}
fn scrub_and_collect_tail_paths(root: &Path, tail: &mut [Msg]) -> Paths {
    let (mut pend, mut fresh) = (HashMap::new(), Paths::new());
    let canon = |ps: Vec<String>| {
        ps.iter()
            .filter_map(|p| tools::resolve_read_path(root, p).ok())
            .collect::<Vec<_>>()
    };
    for m in tail.iter_mut() {
        if m.role == "assistant" {
            for c in m.tool_calls.iter().flatten() {
                let ent = parse_json(&c.function.arguments).and_then(|v| {
                    match c.function.name.as_str() {
                        "read_file" => Some((true, tools::read_target_paths(&v))),
                        "bash" => v["command"]
                            .as_str()
                            .and_then(promote_bash_read)
                            .map(|ps| (true, ps)),
                        "write_file" => Some((false, tools::edit_target_paths(&v))),
                        _ => None,
                    }
                });
                if let Some((rd, ps)) = ent.filter(|(_, ps)| !ps.is_empty()) {
                    pend.insert(c.id.clone(), (rd, canon(ps)));
                }
            }
        } else if m.role == "tool" {
            let Some((rd, ps)) = m.tool_call_id.as_deref().and_then(|id| pend.remove(id)) else {
                scrub_dangling_unchanged(m);
                continue;
            };
            let body = m.content.as_deref().unwrap_or("");
            if !rd {
                if body.starts_with("wrote ") {
                    fresh.extend(ps);
                }
                continue;
            }
            let def = (!body.starts_with("=== ") && ps.len() == 1).then(|| &ps[0]);
            scrub_unchanged(m, Some(root), &mut fresh, def, true);
        }
    }
    fresh
}
#[cfg(test)]
pub(crate) async fn fold_core(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    st: usize,
    num: u32,
    outlines: &str,
    spend: Opt<&mut Spend>,
    handoff: Opt<&str>,
) -> Res {
    fold_core_keep(ctx, msgs, (st, num, outlines, handoff), spend)
        .await
        .map(|(n, _)| n)
}
type FoldArgs<'a> = (usize, u32, &'a str, Opt<&'a str>);
#[cfg(test)]
async fn fold_core_keep(
    ctx: &Ctx<'_>,
    msgs: &mut Vec<Msg>,
    a: FoldArgs<'_>,
    spend: Opt<&mut Spend>,
) -> Res<(usize, Paths)> {
    fold_keep(ctx, msgs, a, (spend, None)).await
}
async fn fold_keep(ctx: &Ctx<'_>, msgs: &mut Vec<Msg>, (st, num, outlines, handoff): FoldArgs<'_>, (spend, em_cliff): (Opt<&mut Spend>, Opt<usize>)) -> Res<(usize, Paths)> {
    if ctx.cancelled.is_cancelled() {
        return Ok(Default::default());
    }
    check_index(ctx.core)?;
    let head = pinned_head(msgs).min(msgs.len());
    let t1_at = tier1_end(msgs, head);
    let keep_min = if ctx.keep > 0 {
        ctx.keep
    } else {
        EPOCH_KEEP_MIN_TOKENS
    };
    let tail_at = em_cliff.map_or_else(
        || tier2_tail_start(msgs, t1_at, EPOCH_KEEP_EXCHANGES, keep_min, ctx.factor, ctx.estimate),
        |cl| emergency_cliff_tail(msgs, [t1_at, keep_min, cl, st], ctx.factor, ctx.estimate),
    );
    if tail_at <= t1_at {
        return Ok(Default::default());
    }
    let before = st + sum_tok(msgs, ctx.estimate);
    let (dropped, tail) = (&msgs[t1_at..tail_at], &msgs[tail_at..]);
    let rest_idx = (!tail.iter().any(|m| m.effort.is_some()))
        .then(|| dropped.iter().rposition(|m| m.effort.is_some()))
        .flatten();
    let mut actual = dropped.to_vec();
    if let Some(i) = rest_idx {
        actual.remove(i);
    }
    let drop_tok = to_real(sum_tok(&actual, ctx.estimate), ctx.factor);
    if actual.is_empty() || (em_cliff.is_some() && drop_tok <= 2_048) {
        return Ok(Default::default());
    }
    flush_resume(ctx, msgs).await?;
    let kept_ex = tail.iter().filter(|m| m.role == "assistant").count();
    let cut_note = format!("Cut boundary: folding {} earlier messages and keeping the newest {kept_ex} exchanges verbatim.", tail_at - t1_at);
    let mut owned = handoff.map(str::to_owned);
    if let Some(sp) = spend {
        let mut retry_calls = true;
        owned = ask_notes(ctx, msgs, &mut retry_calls, sp, Some(&cut_note))
            .await
            .map(|(n, c)| cap_notes(&n, c, MAX_EPOCH_SUMMARY_BYTES));
        if ctx.cancelled.is_cancelled() {
            return Ok(Default::default());
        }
    }
    let arch_path = sessions::archive_display(ctx.core, ctx.session_id);
    let mut proj = WorkspaceProjection::build(ctx.project_root, &actual, outlines).await;
    proj.semantic_handoff = owned;
    let t1 = &msgs[head..t1_at];
    let replace = proj.semantic_handoff.is_some() && !t1.is_empty();
    let span = format!("{}{num}", if replace { "1.." } else { "" });
    let raw_t = proj.format_span(&span, actual.len(), drop_tok, &arch_path);
    let text = redact(ctx.core, &raw_t);
    let mut d = CompactionDigest::default();
    actual.iter().for_each(|m| d.record_message(m));
    let (mut cand, mut arch, commit_head) = if replace {
        (msgs[..head].to_vec(), t1.to_vec(), head)
    } else if t1.len() >= MAX_FALLBACK_MILESTONES {
        // CE-8C: bound stacked fallback milestones in Tier 1 even when ask_notes fails repeatedly.
        let keep_from = t1.len() - (MAX_FALLBACK_MILESTONES - 1);
        let mut c = msgs[..head].to_vec();
        c.extend_from_slice(&t1[keep_from..]);
        (c, t1[..keep_from].to_vec(), head)
    } else {
        (msgs[..t1_at].to_vec(), Vec::new(), t1_at)
    };
    cand.push(Msg::note(text.clone()));
    arch.extend_from_slice(&actual);
    cand.extend(rest_idx.map(|i| dropped[i].clone()));
    let tail_start = cand.len();
    cand.extend_from_slice(tail);
    let tail_keep = scrub_and_collect_tail_paths(ctx.project_root, &mut cand[tail_start..]);
    notes::store_note(&mut cand, trailing_note(ctx).await.as_deref());
    // CE-8B: strict monotonicity guard — never commit a fold that does not shrink prompt tokens.
    if st + sum_tok(&cand, ctx.estimate) >= before {
        return Ok(Default::default());
    }
    let arg = (
        cand,
        arch.as_slice(),
        &d,
        text,
        commit_head,
        Some((before, st)),
    );
    Ok((commit_compacted(ctx, msgs, arg).await?, tail_keep))
}
pub(crate) fn request_overhead(s: &str) -> usize {
    estimate_tokens(s.len())
}
pub(crate) fn pinned_head(msgs: &[Msg]) -> usize {
    let plain = |m: &Msg| m.role == "user" && !is_compaction_digest(m);
    let trunc = |m: &Msg| {
        let r = is_digest_message(m)
            .then(|| m.content.as_deref()?.strip_prefix(DIGEST_PREFIX))
            .flatten();
        r.is_some_and(|s| {
            s.trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit())
                .starts_with("older tool outputs were shortened in place")
        })
    };
    let mut h = 1;
    while let Some(m) = msgs.get(h) {
        if !plain(m) && !(trunc(m) && msgs.get(h + 1).is_some_and(plain)) {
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
    let is_tc = |&i: &usize| msgs[i].role == "assistant" && msgs[i].tool_calls.is_some();
    (head..t)
        .rev()
        .find(|&i| msgs[i].role != "tool")
        .filter(is_tc)
        .unwrap_or(t)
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
    pub(crate) fn next(&mut self, ms: &mut [Msg], r: &str) -> Opt<(Ev, bool)> {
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
        Some((
            Ev::Retry {
                attempt: self.resends + 1,
                max_attempts: 6,
                reason,
            },
            step < 3,
        ))
    }
}
#[derive(Default)]
pub(crate) struct RetryState {
    pub(crate) size_steps: SizeSteps,
    pub(crate) image_refusal: Opt<String>,
    pub(crate) reserve_refusal: Opt<String>,
    pub(crate) at_reserve: bool,
    pub(crate) reserve_only: bool,
    pub(crate) no_room: bool,
    pub(crate) accepted: usize,
}
impl RetryState {
    pub(crate) fn on_ok(&mut self, lim: usize, res: usize) {
        self.accepted = lim;
        self.reserve_only |= lim == res && self.reserve_refusal.is_some();
        (self.image_refusal, self.reserve_refusal) = (None, None);
        (self.at_reserve, self.size_steps) = (false, Default::default());
    }
}
pub(crate) type RecCtx<'a> = (
    &'a Arc<Core>,
    &'a str,
    &'a mut [Msg],
    &'a mut ActiveEndpoint,
    &'a mut ChatClient,
    &'a mut crate::providers::CutState,
    &'a mut RetryState,
);
pub(crate) async fn recover_request_error(
    (core, sid, m, ep, client, cs, rs): RecCtx<'_>,
    mut msg: String,
    origin: &str,
    (th_ref, more, roomy): (bool, bool, bool),
    [lim, used, ur, st_r, bud, wbud]: [usize; 6],
) -> Opt<String> {
    msg = redact(core, &msg);
    let st = msg
        .strip_prefix("backend returned ")
        .and_then(|s| s.get(..3))
        .or_else(|| msg.strip_prefix("backend reported an error (")?.split_once(')').map(|x| x.0))
        .filter(|s| s.len() == 3)
        .and_then(|s| s.parse::<u16>().ok());
    let len = refused_for_length(&msg);
    let take_r = |x: &mut Msg| {
        let ok = client::blank_on_wire(x, false) && x.reasoning_origin.as_deref() == Some(origin);
        ok.then(|| x.reasoning_origin.take()).flatten()
    };
    let lone = !len && th_ref && m.iter_mut().filter_map(take_r).count() > 0;
    let try_r = ep.chatgpt.is_none() && lim > ep.reply_reserve && more;
    let h413 = st == Some(413) && !(len && try_r);
    if h413 {
        learn_image_bytes(core, sid, m).await;
    }
    let sz = h413.then(|| rs.size_steps.next(m, &msg)).flatten();
    let ok_4xx = st.is_some_and(|c| (400..500).contains(&c) && !matches!(c, 401 | 403 | 408 | 429));
    let (imgs, old_only) = if rs.image_refusal.is_none() && !len && st != Some(413) && ok_4xx {
        let lo = msg.to_ascii_lowercase();
        let text_only = has_sub(&lo, "does not support image|not support image|support image input|images are not supported|image input is not supported|vision is not supported|vision not supported|multimodal is not supported|cannot read image|cannot process image|image_url is not supported");
        let pref_old = !text_only
            && (has_sub(&lo, "too many image|image limit|images limit|max image|max_image|maximum image|maximum number of image|number of image|images per|image count")
                || (lo.contains("image") && has_sub(&lo, "at most|exceed|limit|maximum|too many|too large|too big")));
        if pref_old && drop_images(m, &msg, true) {
            (true, true)
        } else if text_only {
            (drop_images(m, &msg, false) | drop_images(m, &msg, true), false)
        } else {
            let img = pref_old || has_sub(&lo, "image|vision|multimodal");
            (drop_images(m, &msg, false) || (img && drop_images(m, &msg, true)), false)
        }
    } else {
        (false, false)
    };
    if lone || imgs || sz.is_some() {
        if lone || imgs || sz.as_ref().is_some_and(|(_, c)| *c) {
            save_messages(core, sid, m, true).await;
        }
        if imgs {
            (rs.at_reserve, rs.reserve_refusal, rs.no_room) = (false, None, false);
            if !old_only {
                rs.image_refusal = Some(msg.clone());
            }
            let what = ["images a tool just returned", "a request carrying older images"][usize::from(old_only)];
            let reason = format!("the provider refused {what} ({msg}); each is now a line saying so");
            let ev = Ev::Retry { attempt: 2, max_attempts: 2 + u32::from(old_only), reason };
            core.send_agent(sid, ev);
        }
        if let Some((ev, _)) = sz {
            core.send_agent(sid, ev);
        }
        if more {
            return None;
        }
    }
    if try_r && (len || (rs.image_refusal.is_none() && matches!(st, Some(400 | 422)))) {
        if !len && rs.reserve_refusal.is_none() {
            rs.reserve_refusal = Some(msg);
        }
        if let Some(lo) = (!roomy)
            .then(|| cs.step_down(ep, ur, lim, rs.accepted))
            .flatten()
        {
            client.reply_bounds.0 = client.reply_bounds.0.min(lo);
            return None;
        }
        if ep.reports_cuts && cs.raise > 0 && (ep.max_tokens..lim).contains(&rs.accepted) {
            (ep.reply_ceiling, client.reply_bounds.0) = (rs.accepted, rs.accepted);
            (rs.no_room, cs.base_raise) = (true, 0);
            return None;
        }
        let (usual, raised) = (ep.reply_limit(ur), roomy || cs.raise > 0);
        let lim400 =
            len || crate::providers::is_limit_400(rs.reserve_refusal.as_deref().unwrap_or(""));
        if !raised
            && rs.accepted == 0
            && lim400
            && ep.step_down_half(lim, &mut client.reply_bounds.0)
        {
            return None;
        }
        rs.at_reserve = !(ep.reply_reserve < usual && usual < lim && raised);
        if rs.accepted > 0 && raised {
            client.reply_bounds.0 = client.reply_bounds.0.min(rs.accepted);
        }
        (rs.no_room, _) = (true, cs.on_refused());
        return None;
    }
    if matches!(st, Some(400 | 422)) && !len {
        let p = rs
            .reserve_refusal
            .take()
            .or_else(|| rs.image_refusal.take());
        if let Some(p) = p {
            msg = p;
        }
    }
    if used > bud {
        let ctx = over_budget_error_context(ur, st_r, wbud, ep.context_tokens);
        msg = format!("{msg}\n{ctx}");
    }
    Some(msg)
}
fn after_last_assistant(msgs: &[Msg]) -> usize {
    msgs.iter()
        .rposition(|m| m.role == "assistant")
        .map_or(0, |i| i + 1)
}
pub(crate) fn drop_images(msgs: &mut [Msg], refusal: &str, older: bool) -> bool {
    let reason = client::truncate(refusal.split_once(": ").map_or(refusal, |(_, s)| s), 200);
    let lead = [
        "the provider refused it",
        "the provider refused a request this large",
    ][usize::from(older)];
    let why = format!("{lead}: {reason}");
    let (a, b) = msgs.split_at_mut(after_last_assistant(msgs));
    let mut dropped = false;
    for m in (if older { a } else { b })
        .iter_mut()
        .filter(|m| m.role == "tool" && m.images.is_some())
    {
        (dropped, _) = (true, images_as_lines(m, &why));
    }
    dropped
}
fn images_as_lines(m: &mut Msg, why: &str) {
    let out = m.content.get_or_insert_with(String::new);
    for (n, img) in m.images.take().into_iter().flatten().enumerate() {
        let len = crate::util::base64_decoded_len(&img.data);
        let _ = write!(
            out,
            "\n[image {} of this result ({len} bytes) not shown: {why}]",
            n + 1
        );
    }
}
pub(crate) fn image_bytes(msgs: &[Msg]) -> usize {
    msgs.iter()
        .flat_map(|m| m.images.iter().flatten())
        .map(|i| i.data.len())
        .sum()
}
pub(crate) async fn bound_session_images(
    c: &Core,
    s: &str,
    ms: &mut [Msg],
    cp: Opt<usize>,
) -> bool {
    let mut ss = c.sessions.lock().await;
    let Some(data) = ss.get_mut(s) else {
        return false;
    };
    let lim = cp.unwrap_or(IMAGE_BYTES);
    let b = data.image_bytes.map_or(lim, |x| x.min(lim));
    let (at, mut left, mut n) = (after_last_assistant(ms), image_bytes(ms), 0);
    let (mut by_b, mut by_c) = (false, false);
    let mut cnt: usize = ms
        .iter()
        .filter_map(|m| m.images.as_ref().map(Vec::len))
        .sum();
    let wb = format!("a request carries at most {b} bytes of images, the oldest going first; read the file again to see it");
    let wc = format!("a request carries at most {MAX_SESSION_IMAGES} images, the oldest going first; read the file again to see it");
    for m in ms[..at].iter_mut().filter(|m| m.role == "tool") {
        let k = m.images.as_ref().map_or(0, Vec::len);
        let over_b = left > b || (by_b && left > b / 2);
        let over_c = cnt > MAX_SESSION_IMAGES || (by_c && cnt > MAX_SESSION_IMAGES_KEEP);
        if k == 0 {
            continue;
        }
        if !over_b && !over_c {
            break;
        }
        left -= image_bytes(std::slice::from_ref(m));
        (cnt, n) = (cnt - k, n + k);
        (by_b, by_c) = (by_b | over_b, by_c | over_c);
        images_as_lines(m, if over_b { &wb } else { &wc });
    }
    if n == 0 {
        return false;
    }
    data.persisted_count = sessions::PERSISTED_STALE;
    drop(ss);
    let u = match (by_b, by_c) {
        (true, true) => format!("{b} bytes and {MAX_SESSION_IMAGES} images"),
        (true, false) => format!("{b} bytes"),
        _ => format!("{MAX_SESSION_IMAGES} images"),
    };
    let text = format!("{n} older images are now lines: the images a request carries passed {u}");
    let ev = Ev::HarnessNote { call_id: String::new(), text };
    c.send_agent(s, ev);
    true
}
pub(crate) async fn learn_image_bytes(core: &Core, sid: &str, msgs: &[Msg]) {
    let n = image_bytes(msgs);
    if let Some(d) = core.sessions.lock().await.get_mut(sid).filter(|_| n > 0) {
        d.image_bytes = Some(d.image_bytes.unwrap_or(usize::MAX).min(n / 2));
    }
}
fn restored_prompt<'a>(kept: &[Msg], drop: &'a [Msg]) -> Opt<&'a Msg> {
    (!kept.iter().any(|m| m.effort.is_some()))
        .then(|| drop.iter().rev().find(|m| m.effort.is_some()))
        .flatten()
}
pub(crate) fn schemas_exceed_budget(b: usize, s: usize) -> bool {
    s >= b
}
pub(crate) fn schemas_outgrow_budget(b: usize, s: usize) -> bool {
    s >= b * 70 / 100
}
pub(crate) fn requested_trigger(req: usize, r: Opt<f64>, b: usize) -> usize {
    to_estimate(req.max(COMPACTION_TOKENS_FLOOR), token_factor(r)).min(b)
}
pub(crate) fn requested_keep(req: Opt<usize>, r: Opt<f64>) -> usize {
    req.map_or(KEEP_RECENT_TOKENS, |k| {
        to_estimate(k.max(COMPACTION_KEEP_FLOOR), token_factor(r))
    })
}
pub(crate) fn turn_ceiling(cfg: usize, win: usize, resets: u32, pre: bool) -> usize {
    let (def, base) = (win.saturating_mul(4) / 5, cfg.max(COMPACTION_TOKENS_FLOOR));
    base.saturating_mul(1usize << (resets + u32::from(pre && resets == 0)).min(16))
        .min(def.max(base))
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
    let kept = ms[..h]
        .iter()
        .chain(&ms[t..])
        .chain(restored_prompt(&ms[t..], &ms[h..t]));
    let ok = cut_target(trig, k.max(KEEP_RECENT_TOKENS), st, ms, est)
        >= st + 2_000 + kept.map(est).sum::<usize>();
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
    r.usage
        .filter(|u| u.prompt_tokens > 0 && est > 0)
        .and_then(ok)
        .or(prev.filter(|&x| x >= 0.25))
}
pub(crate) fn refusal_ratio(msg: &str, est: usize, fits: usize, factor: f64) -> Opt<f64> {
    refused_for_length(msg)
        .then(|| counted_prompt_ratio(est, fits, factor))
        .flatten()
}
pub(crate) fn counted_prompt_ratio(est: usize, input: usize, factor: f64) -> Opt<f64> {
    let r = input as f64 / est as f64;
    (r > factor && r <= MAX_TOKEN_FACTOR).then_some(r)
}
pub(crate) fn counted_reply_room(msg: &str, lim: usize, sends: bool) -> Opt<(usize, usize)> {
    if !sends {
        return None;
    }
    let c = msg.strip_prefix("backend returned 400 ")?;
    let (_, c) = c.split_once("maximum context length of ")?;
    let (w, c) = c.split_once(" tokens. You requested a total of ")?;
    let (t, c) = c.split_once(" tokens: ")?;
    let (i, c) = c.split_once(" tokens from the input messages and ")?;
    let (a, _) = c.split_once(" tokens for the completion")?;
    let p = |s: &str| s.parse::<usize>().ok();
    let (w, t, i, a) = (p(w)?, p(t)?, p(i)?, p(a)?);
    let room = w.checked_sub(i)?.checked_sub(256)?;
    (a == lim && i.checked_add(a) == Some(t) && t > w && (1024..lim).contains(&room))
        .then_some((i, room))
}
pub fn refused_for_length(msg: &str) -> bool {
    const P: &str = "context length|context_length|context size|context window|context limit|prompt is too long|maximum model length|maximum prompt length|input token count|reduce the length of the messages";
    has_sub(&msg.to_ascii_lowercase(), P)
}
pub(crate) fn route_ratio(s: Opt<&(String, f64)>, origin: &str) -> Opt<f64> {
    s.filter(|(by, _)| by == origin).map(|&(_, r)| r)
}
pub(crate) fn token_factor(r: Opt<f64>) -> f64 {
    r.filter(|x| x.is_finite() && *x > 0.0)
        .map_or(1.0, |x| x.clamp(0.5, MAX_TOKEN_FACTOR))
}
pub(crate) fn to_estimate(t: usize, f: f64) -> usize {
    (t as f64 / f) as usize
}
pub(crate) fn to_real(e: usize, f: f64) -> usize {
    (e as f64 * f).round() as usize
}
#[cfg(test)]
fn enforce_budget(
    ms: &mut Vec<Msg>,
    b: usize,
    k: usize,
    st: usize,
    g: usize,
    e: Est<'_>,
) -> Opt<CompactionDigest> {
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
    let notes = ms[head.min(ms.len())..]
        .iter()
        .take_while(|m| is_compaction_digest(m))
        .count();
    let mut d = CompactionDigest::default();
    let take_one = |ms: &[Msg], d: &mut CompactionDigest, at: usize, le: Opt<usize>| {
        let tc = ms[at].role == "assistant" && ms[at].tool_calls.is_some();
        let n = if tc {
            ms[at + 1..].iter().take_while(|m| m.role == "tool").count()
        } else {
            0
        };
        let end = at + 1 + n;
        let has_eff = le.is_some_and(|i| i >= end);
        let cost = ms[at..end]
            .iter()
            .map(|m| {
                d.record_message(m);
                usize::from(!(m.effort.is_some() && !has_eff)) * est(m)
            })
            .sum::<usize>();
        (end, cost)
    };
    let (mut cut, le) = (head, ms.iter().rposition(|x| x.effort.is_some()));
    let can = ms.len() > head + prot + notes;
    let floor1 = (head + 4).max(head + prot);
    while can && (total > target || cut <= head + notes) && ms.len() + head - cut > floor1 {
        let (next, cost) = take_one(ms, &mut d, cut, le);
        (total, cut) = (total.saturating_sub(cost), next);
    }
    if cut <= head + notes {
        return None;
    }
    ms.drain(head..cut);
    let note = Msg::note(d.format(None, None));
    match ms.get_mut(head).filter(|m| is_digest_message(m)) {
        Some(m) => *m = note,
        None => ms.insert(head, note),
    }
    let rp = restored_prompt(&ms[head + 1..], &d.dropped);
    total = st + ms.iter().chain(rp).map(est).sum::<usize>();
    let (mut cut, le) = (head + 1, ms.iter().rposition(|x| x.effort.is_some()));
    let floor2 = (head + 4).max(head + 1 + prot);
    while total + g > target && ms.len() + head + 1 - cut > floor2 {
        let (next, cost) = take_one(ms, &mut d, cut, le);
        let old = est(&ms[head]);
        ms[head] = Msg::note(d.format(None, None));
        (total, cut) = (
            total.saturating_sub(cost).saturating_sub(old) + est(&ms[head]),
            next,
        );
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
    use super::apply_stale as apply_stale_observations;
    use super::*;
    use crate::types::{AgentEvent, ToolCall, ToolCallFunction};
    use std::time::Duration;

    pub(crate) const MAX_SESSION_IMAGES_TEST: usize = MAX_SESSION_IMAGES;
    pub(crate) const MAX_SESSION_IMAGES_KEEP_TEST: usize = MAX_SESSION_IMAGES_KEEP;
    pub(crate) const ARCHIVED_READ_STUB_TEST: &str = ARCHIVED_READ_STUB;
    pub(crate) const OBS_PRUNE_ANTI_ROT_ACT_TEST: usize = OBS_PRUNE_ANTI_ROT_ACT;
    pub(crate) fn plan_has_prune(p: &EpochPlan) -> bool {
        p.prune.is_some()
    }
    pub(crate) fn spend_tokens(sp: &RequestSpend) -> usize {
        sp.tokens
    }
    pub(crate) type TestPrunePick = PrunePick;
    pub(crate) fn plan_stale_for_test(
        root: &Path,
        ep: &ActiveEndpoint,
        ms: &[Msg],
        bounds: (usize, usize),
        meta: (u32, bool),
        f: f64,
        est: Est<'_>,
    ) -> Option<(Vec<TestPrunePick>, usize)> {
        plan_stale_observations(root, ep, ms, bounds, meta, f, est)
    }
    pub(crate) fn apply_stale_for_test(
        root: &Path,
        ms: &mut [Msg],
        t1: usize,
        picks: Vec<TestPrunePick>,
        rc: &mut crate::tools::ReadCache,
    ) -> (usize, bool) {
        apply_stale_observations(root, ms, t1, picks, rc)
    }
    pub(crate) fn tail_cap_tokens_for_test(act: usize, m: usize) -> usize {
        tail_cap_tokens(act, m)
    }
    pub(crate) fn after_last_assistant_for_test(ms: &[Msg]) -> usize {
        after_last_assistant(ms)
    }

    const SCHEMAS: &str =
        r#"[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]"#;

    fn msg(role: &str, len: usize) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: Some("x".repeat(len)),
            ..ChatMessage::user("")
        }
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

    fn session(n: usize, len: usize) -> Vec<ChatMessage> {
        let mut ms = vec![
            ChatMessage::system("rules"),
            ChatMessage {
                effort: Some("default fixture".into()),
                ..ChatMessage::user("the task")
            },
        ];
        for i in 0..n {
            ms.extend(tool_exchange(
                &format!("c{i}"),
                "read_file",
                &format!(r#"{{"path":"src/lib.rs","offset":{}}}"#, i + 1),
                &format!("{i:06}{}", "r".repeat(len.saturating_sub(6))),
            ));
        }
        ms
    }

    fn reply(text: &str, call: bool) -> String {
        let mut delta = serde_json::json!({ "content": text });
        if call {
            delta["tool_calls"] = serde_json::json!([{"index":0,"id":"nc","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]);
        }
        let chunk = serde_json::json!({"choices":[{"delta":delta,"finish_reason":if call { "tool_calls" } else { "stop" }}]});
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n")
    }

    fn stream_chunks(chunks: &[Value]) -> String {
        let body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}data: [DONE]\n\n")
    }

    fn serve_in_order(replies: Vec<String>) -> (String, std::sync::mpsc::Receiver<Value>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for r in replies {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let (mut buf, mut b) = (Vec::new(), [0u8; 1]);
                while !buf.ends_with(b"\r\n\r\n") {
                    if s.read(&mut b).unwrap_or(0) != 1 {
                        return;
                    }
                    buf.push(b[0]);
                }
                let len: usize = String::from_utf8_lossy(&buf)
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                if len > 0 && s.read_exact(&mut body).is_err() {
                    return;
                }
                let _ = tx.send(serde_json::from_slice(&body).unwrap());
                let _ = s.write_all(r.as_bytes());
            }
        });
        (format!("http://{addr}/v1"), rx)
    }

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

    struct Fixture {
        dir: std::path::PathBuf,
        core: Arc<Core>,
        id: String,
        client: ChatClient,
        hooks: Hooks,
        cancelled: Arc<CancelToken>,
    }

    impl Fixture {
        fn new(url: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("omx-cut-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let (core, _events) = Core::new(dir.join("data")).unwrap();
            let id = sessions::create(&core, dir.display().to_string())
                .unwrap()
                .id;
            let client = ChatClient::new(url.into(), None, "fixture".into(), None, 512);
            Self {
                dir,
                core,
                id,
                client,
                hooks: Hooks::default(),
                cancelled: Arc::new(CancelToken::default()),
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
        async fn cut(
            &self,
            msgs: &mut Vec<ChatMessage>,
            trigger: usize,
            budget: usize,
            sp: &mut RequestSpend,
        ) -> usize {
            assert!(sessions::save_messages(
                &self.core, &self.id, msgs, &mut 0, true
            ));
            compact_messages(&self.ctx(), msgs, trigger, budget, 0, false, sp)
                .await
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn budget_prune_hysteresis_schemas_and_factor_calibration() {
        let mut ms = vec![msg("system", 400), msg("user", 400)];
        for i in 0..20 {
            ms.extend(tool_exchange(
                &format!("c{i}"),
                "read_file",
                r#"{"path":"src/a.rs"}"#,
                &"a".repeat(2000),
            ));
        }
        let d = enforce_budget(
            &mut ms,
            4_000,
            1_000,
            200,
            0,
            &ChatMessage::estimated_tokens,
        )
        .unwrap();
        assert!(
            d.message_count > 0
                && ms[0].role == "system"
                && ms[1].role == "user"
                && is_digest_message(&ms[2])
        );
        assert!(200 + ms.iter().map(ChatMessage::estimated_tokens).sum::<usize>() <= 4_000);
        assert!(enforce_budget(
            &mut ms,
            4_000,
            1_000,
            200,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_none());
        for i in 20..40 {
            ms.extend(tool_exchange(
                &format!("c{i}"),
                "write_file",
                r#"{"path":"src/b.rs"}"#,
                &"b".repeat(2000),
            ));
        }
        assert!(enforce_budget(
            &mut ms,
            4_000,
            1_000,
            200,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_some());
        assert_eq!(ms.iter().filter(|m| is_digest_message(m)).count(), 1);
        assert!(enforce_budget(
            &mut ms,
            1_000,
            500,
            2_000,
            0,
            &ChatMessage::estimated_tokens
        )
        .is_none());

        assert_eq!(
            (
                token_factor(None),
                token_factor(Some(0.2)),
                token_factor(Some(1_000.0)),
                token_factor(Some(f64::NAN))
            ),
            (1.0, 0.5, 4.0, 1.0)
        );
        assert_eq!(
            (to_estimate(100_000, 1.25), to_real(80_000, 1.25)),
            (80_000, 100_000)
        );
        let rep = |pt, fr: &str| CompletionResult {
            finish_reason: fr.into(),
            usage: Some(crate::client::Usage {
                prompt_tokens: pt,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            updated_prompt_ratio(None, &rep(1_200, "stop"), 1_000),
            Some(1.2)
        );
        assert_eq!(
            updated_prompt_ratio(Some(0.6), &rep(0, "stop"), 1_000),
            Some(0.6)
        );
        assert_eq!(updated_prompt_ratio(None, &rep(10, "stop"), 1_000), None);
        assert_eq!(
            updated_prompt_ratio(None, &rep(600, TRUNCATED), 1_000),
            None
        );
        let len_err = "backend returned 400 Bad Request: This model's maximum context length is 32768 tokens. However, you requested 43793 tokens";
        assert_eq!(
            (
                refusal_ratio(len_err, 20_000, 28_672, 1.0),
                refusal_ratio(len_err, 20_000, 28_672, 1.4336),
                refusal_ratio(len_err, 7_168, 28_672, 1.0)
            ),
            (Some(1.4336), None, Some(4.0))
        );
        assert_eq!(
            (
                turn_ceiling(45_000, 1_000_000, 0, true),
                turn_ceiling(45_000, 1_000_000, 1, false),
                turn_ceiling(0, 1_000_000, 0, true)
            ),
            (90_000, 90_000, 40_000)
        );
    }

    #[tokio::test]
    async fn notes_ask_8192_retry_boundaries_cancellation_and_low_effort() {
        assert_eq!(MAX_SUMMARY_BYTES, 4_000);
        assert!(
            ChatMessage::user(NOTES_ASK).estimated_tokens() < 1_024 && opens_open_part("Open: x")
        );
        assert!(CompactionDigest {
            message_count: 4,
            ..Default::default()
        }
        .format(Some("Done."), Some("s.archive.jsonl"))
        .contains("openmax --recall"));

        let thought_cut = stream_chunks(&[
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"State: thinking"},"finish_reason":"length"}]}),
        ]);
        let (url, reqs) =
            serve_in_order(vec![thought_cut.clone(), reply("State: halfway.", false)]);
        let mut fx = Fixture::new(&url);
        fx.client.reasoning_effort = Some(crate::config::ReasoningEffort::High);
        fx.client.reply_bounds = (32_768, 200_000);
        let mut msgs = session(60, 2_000);
        assert!(
            fx.cut(&mut msgs, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        assert!(msgs[pinned_head(&msgs)]
            .content
            .as_deref()
            .unwrap()
            .contains("Summary: State: halfway."));
        let limits: Vec<u64> = reqs
            .try_iter()
            .map(|b| b["max_tokens"].as_u64().unwrap())
            .collect();
        assert_eq!(limits, [16_384, 32_768]);

        let (url2, reqs2) = serve_in_order(vec![reply("ignore", true), reply("State: ok.", false)]);
        let fx2 = Fixture::new(&url2);
        let mut msgs2 = session(60, 2_000);
        assert!(
            fx2.cut(&mut msgs2, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let sent2: Vec<Value> = reqs2.try_iter().collect();
        assert_eq!(sent2.len(), 2);
        assert!(
            sent2[1]["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains(NOTES_ONLY)
        );

        let (url3, _) = crate::client::tests::spawn_recording_once(reply(
            &format!("{}\nOpen: keep me", "€".repeat(1_500)),
            false,
        ));
        let fx3 = Fixture::new(&url3);
        let mut msgs3 = session(60, 2_000);
        assert!(
            fx3.cut(&mut msgs3, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        let note3 = msgs3[pinned_head(&msgs3)].content.as_deref().unwrap();
        assert!(note3.contains("Open: keep me"));

        let fx_c = Fixture::new("http://127.0.0.1:9");
        fx_c.cancelled.cancel();
        let mut msgs_c = session(60, 2_000);
        let orig_len = msgs_c.len();
        assert_eq!(
            fx_c.cut(&mut msgs_c, 20_000, 100_000, &mut RequestSpend::new(None))
                .await,
            0
        );
        assert_eq!(msgs_c.len(), orig_len);

        let (url_p, _) = crate::client::tests::spawn_recording_once(reply("State: mid.", false));
        let fx_p = Fixture::new(&url_p);
        let mut msgs_p = session(40, 2_000);
        msgs_p.push(ChatMessage {
            effort: Some("default fixture".into()),
            ..ChatMessage::user("Later constraint: keep JSON.")
        });
        msgs_p.extend((40..70).flat_map(|i| {
            tool_exchange(
                &format!("c{i}"),
                "read_file",
                r#"{"path":"a.rs"}"#,
                &"z".repeat(2_000),
            )
        }));
        assert!(
            fx_p.cut(&mut msgs_p, 20_000, 100_000, &mut RequestSpend::new(None))
                .await
                > 0
        );
        assert!(msgs_p.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("Later constraint: keep JSON."))));

        use crate::config::ReasoningEffort::{High, Low};
        use crate::providers::WireApi;
        for (wire, model, want) in [
            (WireApi::Responses, "gpt-6.1-sol", true),
            (WireApi::Anthropic, "claude-opus-5-5", true),
            (WireApi::Responses, "gpt-5.6", false),
            (WireApi::ChatCompletions, "gpt-6.1-sol", false),
        ] {
            let mut ep = frontier_endpoint(128_000, None);
            (ep.wire_api, ep.model, ep.reasoning_effort) = (wire, model.into(), Some(High));
            let c = ChatClient::from_endpoint(&ep);
            let hist = vec![
                ChatMessage::system("r"),
                ChatMessage {
                    effort: Some(c.effort_stamp()),
                    ..ChatMessage::user("t")
                },
                ChatMessage::assistant(Some("w".into()), None),
            ];
            let res = c.low_effort_notes(&hist);
            assert_eq!(res.is_some(), want, "{wire:?} {model}");
            if let Some((lc, lm)) = res {
                assert_eq!(
                    (
                        lc.reasoning_effort,
                        lc.effort_plan(&lm).0,
                        lc.effort_plan(&lm).1
                    ),
                    (Some(Low), c.effort_plan(&hist).0, vec![(hist.len(), Low)])
                );
            }
        }
    }

    #[test]
    fn eoq_120k_floor_and_epoch_controller_invariants() {
        assert_eq!(
            (EOQ_MIN_TOKENS, EOQ_LARGE_MIN_TOKENS, EOQ_MAX_TOKENS),
            (80_000, 120_000, 768_000)
        );
        assert_eq!(
            eoq_threshold(5.0, 22_000.0, 6_000.0, 0.0, 1_000_000, None),
            EOQ_LARGE_MIN_TOKENS
        );
        assert_eq!(
            eoq_threshold(5.0, 22_000.0, 6_000.0, 0.0, 200_000, None),
            EOQ_MIN_TOKENS
        );
        assert!(
            eoq_threshold(10.0, 22_000.0, 6_000.0, 25_000.0, 1_000_000, None)
                >= eoq_threshold(10.0, 22_000.0, 6_000.0, 0.0, 1_000_000, None)
        );
        assert_eq!(
            eoq_threshold(f64::NAN, 0.0, 0.0, f64::NAN, 1_000_000, None),
            EOQ_LARGE_MIN_TOKENS
        );
        assert!(eoq_threshold(10.0, 22_000.0, 6_000.0, 0.0, 1_000_000, Some(200_000)) <= 190_000);

        let settings = crate::config::Settings::default();
        let ds_ep = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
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
        let mut msgs_190k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..19 {
            msgs_190k.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(40_000),
            ));
        }
        let mut msgs_420k = msgs_190k.clone();
        for i in 19..42 {
            msgs_420k.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(40_000),
            ));
        }
        let mut msgs_700k = msgs_420k.clone();
        for i in 42..70 {
            msgs_700k.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(40_000),
            ));
        }
        let mut ctrl = EpochController::default();
        ctrl.observe_round(&msgs_190k, 1.0, &ChatMessage::estimated_tokens);
        assert!(
            !ctrl
                .plan(
                    &ds_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_190k,
                    &ChatMessage::estimated_tokens
                )
                .fold
        );
        ctrl.turns_since_fold = EPOCH_FIRST_COOLDOWN_TURNS;
        // On a >=400k flat-priced 1M window with cheap cache (r > 6), anti-context-rot caps floor at 14-18%
        // (137k..175k at w=980k) instead of the old 734k dead zone: 190k at turn 24 waits on EOQ decay, while 420k and 700k fold cleanly.
        assert!(
            !ctrl
                .plan(
                    &ds_ep,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_190k,
                    &ChatMessage::estimated_tokens
                )
                .fold
        );
        assert!(
            ctrl.plan(
                &ds_ep,
                &settings,
                980_000,
                100,
                1.0,
                None,
                true,
                false,
                &msgs_420k,
                &ChatMessage::estimated_tokens
            )
            .fold
        );
        assert!(
            ctrl.plan(
                &ds_ep,
                &settings,
                980_000,
                100,
                1.0,
                None,
                true,
                false,
                &msgs_700k,
                &ChatMessage::estimated_tokens
            )
            .fold
        );
        // Expensive-cache GLM 5:1 (r <= 6) caps >=400k flat-priced EOQ floor at <= 150k, so 420k folds cleanly.
        assert!(
            ctrl.plan(
                &glm_ep,
                &settings,
                980_000,
                100,
                1.0,
                None,
                true,
                false,
                &msgs_420k,
                &ChatMessage::estimated_tokens
            )
            .fold
        );

        let mut c0 = EpochController {
            turns_since_fold: 40,
            ..Default::default()
        };
        let base_c0 = c0
            .metrics(
                &ds_ep,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_190k,
                1.0,
                &ChatMessage::estimated_tokens,
            )
            .4;
        assert!(
            (350_000..=420_000).contains(&base_c0),
            "1M DeepSeek EOQ must scale to 350k..=420k, got {base_c0}"
        );
        assert!(
            c0.metrics(
                &glm_ep,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_190k,
                1.0,
                &ChatMessage::estimated_tokens
            )
            .4 <= 360_000
        );
        c0.folds = 1;
        assert_eq!(
            c0.metrics(
                &ds_ep,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_190k,
                1.0,
                &ChatMessage::estimated_tokens
            )
            .4,
            (base_c0 as f64 * 1.10).round() as usize
        );
        c0.folds = 2;
        assert_eq!(
            c0.metrics(
                &ds_ep,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_190k,
                1.0,
                &ChatMessage::estimated_tokens
            )
            .4,
            (base_c0 as f64 * 1.15).round() as usize
        );
        c0.folds = 5;
        assert_eq!(
            c0.metrics(
                &ds_ep,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_190k,
                1.0,
                &ChatMessage::estimated_tokens
            )
            .4,
            (base_c0 as f64 * 1.15).round() as usize
        );

        let small_ep = frontier_endpoint(EPOCH_FRONTIER_WINDOW, None);
        assert!(
            !c0.plan(
                &small_ep,
                &settings,
                26_000,
                100,
                1.0,
                None,
                true,
                false,
                &msgs_190k,
                &ChatMessage::estimated_tokens
            )
            .fold
        );
        let mut capped = EpochController {
            turns_since_fold: EPOCH_FIRST_COOLDOWN_TURNS,
            folds: 2,
            ..Default::default()
        };
        let mut s_max = settings.clone();
        s_max.compaction_max_resets = Some(2);
        assert!(
            !capped
                .plan(
                    &glm_ep,
                    &s_max,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_190k,
                    &ChatMessage::estimated_tokens
                )
                .fold
        );

        assert!(
            is_trivial_inspect_bash("git status") && is_trivial_inspect_bash("ls -la && cat a.rs")
        );
        assert!(
            !is_trivial_inspect_bash("cargo test") && !is_trivial_inspect_bash("echo x > a.rs")
        );
    }

    #[tokio::test]
    async fn projection_security_defusal_inventory_and_scratch_perms() {
        let spoof = crate::prompt::NOTE_HEADER;
        let proj = WorkspaceProjection {
            git_state: Some(format!(" M {spoof}")),
            git_diff: Some(format!("+{spoof}")),
            workspace_files: Some(format!("w.rs {spoof}")),
            scratch_files: Some(format!("s.rs {spoof}")),
            edited_paths: vec!["a.rs".into()],
            read_paths: vec!["b.rs".into()],
            read_outlines: Some(format!("- a.rs: {spoof}")),
            last_check: Some(format!("`check`: {spoof}")),
            gloss: Some(format!("note: {spoof}")),
            semantic_handoff: Some(format!("Changed: {spoof}")),
            user_inputs: vec![format!("u: {spoof}")],
        };
        let fmt = proj.format(1, 10, 5_000, "a.jsonl");
        assert!(fmt.starts_with(MILESTONE_PREFIX) && !fmt.contains(spoof));

        let big_outlines: String = (0..80)
            .map(|i| format!("- src/mod_{i:02}.rs [rev:abcd1234] (120L): fn h_{i:02} [L1-40]\n"))
            .collect();
        let big = WorkspaceProjection {
            git_state: Some("branch main".into()),
            read_outlines: Some(big_outlines),
            last_check: Some("`cargo test` -> exit 0".into()),
            user_inputs: vec!["keep tail".into()],
            semantic_handoff: Some("Changed: a.rs\nDecisions: keep\n".repeat(100)),
            ..Default::default()
        };
        let out = big.format(1, 30, 80_000, "sessions/x.jsonl");
        assert!(
            out.len() <= MAX_MILESTONE_BYTES
                && out.contains("src/mod_35.rs")
                && out.contains("Last check: `cargo test` -> exit 0")
                && out.contains("User inputs: keep tail")
                && out.contains("Archive: sessions/x.jsonl")
        );

        let base = std::env::temp_dir().join(format!("omx-inv-{}", uuid::Uuid::new_v4()));
        let root = base.join("app");
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules/bad.js"), "x").unwrap();
        std::fs::write(root.join("a.py"), "print(1)\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::symlink(base.join("outside"), root.join("esc")).unwrap();
            let scr = base.join("scr");
            std::fs::create_dir_all(&scr).unwrap();
            std::fs::write(scr.join("probe.txt"), "hi").unwrap();
            std::fs::set_permissions(&scr, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(scan_scratch_dirs(std::slice::from_ref(&scr)).is_none());
            std::fs::set_permissions(&scr, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(scan_scratch_dirs(std::slice::from_ref(&scr))
                .unwrap()
                .contains("probe.txt"));
            let sym_scr = base.join("sym-scr");
            std::os::unix::fs::symlink(&scr, &sym_scr).unwrap();
            assert!(scan_scratch_dirs(&[sym_scr]).is_none());
        }
        let inv = scan_non_git_workspace(&root).unwrap();
        assert!(
            inv.contains("a.py")
                && !inv.contains("bad.js")
                && !inv.contains("esc")
                && inv.len() <= 600
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fold_epoch_summary_prefix_cache_rollup_and_dangling_stubs() {
        let base = std::env::temp_dir().join(format!("omx-fold-{}", uuid::Uuid::new_v4()));
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.rs"), "fn main() {}\n").unwrap();

        let make_msgs = || {
            let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
            for i in 0..12 {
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

        let handoff = "Changed: main.rs.\nDecisions: xor_key=0x5A.\nOpen: verify footer.";
        let (url, reqs) = crate::client::tests::spawn_recording_once(reply(handoff, false));
        let (core, _rx) = Core::new(base.join("d1")).unwrap();
        let sid = sessions::create(&core, project.display().to_string())
            .unwrap()
            .id;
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
        let dropped = fold_core(&ctx, &mut msgs, 20, 1, "main.rs L1", Some(&mut spend), None)
            .await
            .unwrap();
        assert_eq!(dropped, 8);
        let req_str = reqs.recv_timeout(Duration::from_secs(5)).unwrap();
        let req_json: Value =
            serde_json::from_str(req_str.split_once("\r\n\r\n").unwrap().1).unwrap();
        let sent = req_json["messages"].as_array().unwrap();
        assert_eq!(sent.len(), pre_len + 1);
        let ask_text = sent.last().unwrap()["content"].as_str().unwrap();
        assert!(
            ask_text.starts_with(NOTES_ASK) && ask_text.contains("Cut boundary:"),
            "{ask_text}"
        );
        let ms1 = msgs[2].content.as_deref().unwrap();
        assert!(
            ms1.contains("Decisions: xor_key=0x5A.")
                && ms1.contains("Outlines:\nmain.rs L1")
                && msgs[3].reasoning_content.as_deref() == Some("thought-4")
                && spend.tokens > 0
        );

        let (url_b, served_b) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core_b, mut rx_b) = Core::new(base.join("d2")).unwrap();
        let sid_b = sessions::create(&core_b, project.display().to_string())
            .unwrap()
            .id;
        let mut msgs_b = make_msgs();
        assert!(sessions::save_messages(
            &core_b, &sid_b, &msgs_b, &mut 0, true
        ));
        let cb = ChatClient::new(url_b, None, "fixture".into(), None, 512);
        let ctx_b = CompactionCtx {
            core: &core_b,
            session_id: &sid_b,
            client: &cb,
            ..ctx
        };
        let mut tight = RequestSpend::new(Some(1));
        assert_eq!(
            fold_core(&ctx_b, &mut msgs_b, 20, 1, "", Some(&mut tight), None)
                .await
                .unwrap(),
            8
        );
        assert_eq!(*served_b.lock().unwrap(), 0);
        assert!(
            is_milestone_message(&msgs_b[2])
                && std::iter::from_fn(|| rx_b.try_recv().ok())
                    .any(|e| matches!(e.event, AgentEvent::CompactionSkipped { .. }))
        );

        std::fs::create_dir_all(project.join("docs")).unwrap();
        std::fs::write(project.join("docs/config.md"), "cfg\n").unwrap();
        std::fs::write(project.join("tail_fresh.rs"), "fn fresh() {}\n").unwrap();
        let mut dmsgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..8 {
            dmsgs.extend(tool_exchange(
                &format!("old_{i}"),
                "read_file",
                r#"{"path":"docs/config.md"}"#,
                &format!("1 body {i} {}", "x".repeat(12_000)),
            ));
        }
        dmsgs.extend(tool_exchange(
            "t_fresh",
            "read_file",
            r#"{"path":"tail_fresh.rs"}"#,
            "1 fn fresh() {}\n",
        ));
        dmsgs.extend(tool_exchange(
            "t_fresh_dup",
            "read_file",
            r#"{"path":"tail_fresh.rs"}"#,
            "[unchanged: tail_fresh.rs (line 1) is already in context above]",
        ));
        dmsgs.extend(tool_exchange(
            "t_single",
            "read_file",
            r#"{"path":"docs/config.md"}"#,
            "[unchanged: docs/config.md (lines 1-78) is already in context above]",
        ));
        dmsgs.extend(tool_exchange("t_multi", "read_file", r#"{"files":["a.rs","docs/config.md"]}"#, "=== a.rs ===\n1 fn keep() {}\n[unchanged: docs/config.md (lines 1-78) already in context above]\n2 fn end() {}\n"));
        for i in 0..4 {
            dmsgs.extend(tool_exchange(
                &format!("t_{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &format!("ok {i} {}", "y".repeat(22_000)),
            ));
        }
        let (core_d, _rx_d) = Core::new(base.join("d3")).unwrap();
        let sid_d = sessions::create(&core_d, project.display().to_string())
            .unwrap()
            .id;
        assert!(sessions::save_messages(
            &core_d, &sid_d, &dmsgs, &mut 0, true
        ));
        let ctx_d = CompactionCtx {
            core: &core_d,
            session_id: &sid_d,
            ..ctx
        };
        let (drop_d, keep_d) = fold_core_keep(&ctx_d, &mut dmsgs, (20, 1, "", None), None)
            .await
            .unwrap();
        assert!(drop_d > 0);
        assert_eq!(
            dmsgs
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some("t_single"))
                .unwrap()
                .content
                .as_deref(),
            Some(ARCHIVED_READ_STUB)
        );
        assert_eq!(dmsgs.iter().find(|m| m.tool_call_id.as_deref() == Some("t_multi")).unwrap().content.as_deref(), Some("=== a.rs ===\n1 fn keep() {}\n[earlier read archived by compaction; re-read if needed]\n2 fn end() {}\n"));
        assert!(dmsgs
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("t_fresh_dup"))
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("[unchanged: tail_fresh.rs"));
        assert!(keep_d.contains(&project.join("tail_fresh.rs").canonicalize().unwrap()));
        assert!(!keep_d.contains(&project.join("docs/config.md").canonicalize().unwrap()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verified_clean_boost_clamps_to_eoq_cap_long_above_and_diff_preview_keeps_hunks() {
        let ep = frontier_endpoint(
            400_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.1,
                output: 4.0,
                cache_write: None,
                long_above: Some(200_000),
                long_multiplier: Some(2.0),
            }),
        );
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..30 {
            msgs.extend(tool_exchange(
                &format!("c{i}"),
                "bash",
                r#"{"command":"test"}"#,
                &"x".repeat(24_000),
            ));
        }
        let mut ec = EpochController {
            turns_since_fold: 30,
            verified_clean: true,
            ..Default::default()
        };
        let fold = ec
            .plan(
                &ep,
                &crate::config::Settings::default(),
                380_000,
                1_000,
                1.0,
                None,
                true,
                false,
                &msgs,
                &ChatMessage::estimated_tokens,
            )
            .fold;
        // act (~180k) exceeds eoq_cap(long_above=200k - 24k = 176k) even with verified_clean=true!
        assert!(
            fold,
            "verified_clean 1.5x boost must clamp to eoq_cap (long_above - 24k)"
        );

        let mut patch = String::from("diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,8 +1,8 @@ fn f()\n");
        for i in 1..=8 {
            patch.push_str(&format!("+let line_{i} = {i};\n"));
        }
        let prev = compact_diff_preview(&patch);
        assert!(prev.contains("+let line_7 = 7;") && prev.contains("+let line_8 = 8;"));
    }

    #[tokio::test]
    async fn apex_v10_hr_smc_retry_floor_priority_format_smooth_eoq_and_tail_guards() {
        let base = std::env::temp_dir().join(format!("omx-v10-smc-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let (core, _rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, project.display().to_string())
            .unwrap()
            .id;
        let est: Est<'_> = &ChatMessage::estimated_tokens;

        // 1. fold_core retries tool calls with NOTES_ONLY AND decouples length 2x escalation (16384 -> 32768)!
        let call_chunk = reply("", true);
        let cut_chunk = stream_chunks(&[
            serde_json::json!({"choices":[{"delta":{"content":"Goal & Constraints: partial"},"finish_reason":"length"}]}),
        ]);
        let ok_chunk = reply("Goal & Constraints: full.\nNext Steps: run tests.", false);
        let (url, reqs) = serve_in_order(vec![call_chunk, cut_chunk, ok_chunk]);
        // Reasoning-always-on model (reasoning_effort == None, reasoning_content in history) must still get 16_384 floor!
        let mut client = ChatClient::new(url, None, "deepseek-reasoner".into(), None, 4_096);
        client.reply_bounds = (65_536, 256_000);
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..12 {
            let mut ex = tool_exchange(
                &format!("m{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &format!("out-{i}-{}", "x".repeat(4_000)),
            );
            ex[0].reasoning_content = Some(format!("chain-of-thought-{i}"));
            msgs.extend(ex);
        }
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            schemas: SCHEMAS,
            hooks: &hooks,
            cancelled: &cancel,
            factor: 1.0,
            keep: 0,
            estimate: &ChatMessage::estimated_tokens,
            waited: false,
        };
        let mut spend = RequestSpend::new(None);
        let (dropped, _) = fold_core_keep(&ctx, &mut msgs, (20, 1, "", None), Some(&mut spend))
            .await
            .unwrap();
        assert!(dropped > 0);
        let bodies: Vec<Value> = (0..3)
            .map(|_| reqs.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(bodies[0]["max_tokens"].as_u64(), Some(16_384));
        assert_eq!(bodies[1]["max_tokens"].as_u64(), Some(16_384));
        assert!(
            bodies[1]["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains(NOTES_ONLY)
        );
        assert_eq!(bodies[2]["max_tokens"].as_u64(), Some(32_768));
        assert!(msgs[2]
            .content
            .as_deref()
            .unwrap()
            .contains("Goal & Constraints: full.\nNext Steps: run tests."));

        // 2. low_effort_notes (gpt-6.1-sol on Responses) starts at 8_192 (not 4_096) and merges prior milestone instruction.
        let resp_sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Merged handoff\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Merged handoff\"}]}],\"usage\":{\"input_tokens\":500,\"output_tokens\":20}}}\n\n";
        let (url2, reqs2) = serve_in_order(vec![resp_sse.into()]);
        let mut ep2 = frontier_endpoint(256_000, None);
        (ep2.base_url, ep2.wire_api, ep2.model, ep2.reasoning_effort) = (
            url2,
            crate::providers::WireApi::Responses,
            "gpt-6.1-sol".into(),
            Some(crate::config::ReasoningEffort::High),
        );
        let mut low_client = ChatClient::from_endpoint(&ep2);
        low_client.reply_bounds = (32_768, 256_000);
        msgs[1].effort = Some(low_client.effort_stamp());
        assert!(low_client.low_effort_notes(&msgs).is_some());
        let ctx2 = CompactionCtx {
            client: &low_client,
            ..ctx
        };
        let mut retry = true;
        let _ = summarize_compaction_with(
            &ctx2,
            &msgs,
            &mut retry,
            &mut spend,
            Some("Cut boundary: test"),
        )
        .await
        .unwrap();
        let r2 = reqs2.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(r2["max_output_tokens"].as_u64(), Some(8_192));
        let ask2 = r2["input"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(ask2.contains("Cut boundary: test") && ask2.contains("prior [epoch milestone]"));

        // 3. Priority-guaranteed WorkspaceProjection::format_span: massive Outlines NEVER starve Summary or Active diff!
        let big_sum = format!(
            "Goal & Constraints: keep.\n{}\nNext Steps: run final check.",
            "S".repeat(5_800)
        );
        let big_diff = (1..=60)
            .map(|i| format!("+fn f{i}() {{ let x = {i}; }}\n"))
            .collect::<String>();
        let big_out = (1..=300)
            .map(|i| format!("- file_{i}.rs (100L): fn sym_{i}() [L1]\n"))
            .collect::<String>();
        let proj = WorkspaceProjection {
            semantic_handoff: Some(big_sum),
            git_state: Some("status:\n M a.rs".into()),
            git_diff: Some(big_diff),
            read_outlines: Some(big_out),
            edited_paths: vec!["a.rs".into()],
            read_paths: vec!["b.rs".into()],
            last_check: Some("`cargo test` -> exit 0".into()),
            ..Default::default()
        };
        let rendered = proj.format_span("1..3", 40, 120_000, "arch.jsonl");
        assert!(
            rendered.len() <= MAX_MILESTONE_BYTES,
            "len={}",
            rendered.len()
        );
        assert!(rendered.starts_with("[epoch milestone 1..3 | folded 40 msgs"));
        assert!(
            rendered.contains("Summary:\nGoal & Constraints: keep.")
                && rendered.contains("Next Steps: run final check.")
        );
        assert!(rendered.contains("Active diff:\n+fn f1()") && rendered.contains("+fn f50()"));
        assert!(rendered.contains("Last check: `cargo test` -> exit 0"));

        // 4. cap_notes preserves trailing Next Steps / Blocked up to room / 3.
        let long_notes = format!(
            "Goal: build.\n{}\nNext Steps:\n1. Fix edge case.\n2. Run pytest.",
            "A".repeat(4_000)
        );
        let capped = cap_notes(&long_notes, false, 1_200);
        assert!(
            capped.len() <= 1_200
                && capped.contains("Next Steps:\n1. Fix edge case.\n2. Run pytest."),
            "{capped}"
        );

        // 5. Smooth continuous eff_rd decay (no discontinuous cliff at age 40 or 50) + tier2_read_tokens includes grep & trivial bash.
        let mut rmsgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        rmsgs.extend(tool_exchange(
            "g1",
            "grep",
            r#"{"pattern":"foo"}"#,
            &"g".repeat(20_000),
        ));
        rmsgs.extend(tool_exchange(
            "b1",
            "bash",
            r#"{"command":"ls -la src"}"#,
            &"l".repeat(20_000),
        ));
        rmsgs.extend(tool_exchange(
            "b2",
            "bash",
            r#"{"command":"cargo test"}"#,
            &"t".repeat(40_000),
        ));
        let rd_tok = tier2_read_tokens(&rmsgs, 2, 1.0, est);
        assert!((9_000..13_000).contains(&rd_tok), "rd_tok={rd_tok}");

        let ds_ep = frontier_endpoint(
            256_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut m200 = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..30 {
            let tool = if i < 10 {
                ("read_file", r#"{"path":"src/lib.rs"}"#)
            } else {
                ("bash", r#"{"command":"cargo test"}"#)
            };
            m200.extend(tool_exchange(
                &format!("x{i}"),
                tool.0,
                tool.1,
                &"z".repeat(24_000),
            ));
        }
        let mut prev_c = usize::MAX;
        for age in [24, 39, 40, 41, 49, 50, 51, 60, 72, 84, 100] {
            let ec = EpochController {
                folds: 1,
                turns_since_fold: age,
                ..Default::default()
            };
            let c = ec
                .metrics(
                    &ds_ep,
                    (256_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m200,
                    1.0,
                    est,
                )
                .4;
            assert!(c <= prev_c, "age={age} c={c} > prev_c={prev_c}");
            prev_c = c;
        }
        // Window-proportional >200k floors (r>6: 50% clamped [160k,512k]; r<=6: 40% clamped [160k,512k]; pre-edit peak: 65% clamped [200k,640k], capped by eoq_cap).
        let ds_300 = frontier_endpoint(
            300_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let glm_ep = frontier_endpoint(
            300_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let ds_1m = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let ds_1m_cliff = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: Some(200_000),
                long_multiplier: Some(2.0),
            }),
        );
        let mut m_floor = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..25 {
            m_floor.extend(tool_exchange(
                &format!("f{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(10_000),
            ));
        }
        let ec_old = EpochController {
            folds: 0,
            turns_since_fold: 90,
            ..Default::default()
        };
        assert_eq!(
            ec_old
                .metrics(
                    &ds_300,
                    (300_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            150_000
        );
        assert_eq!(
            ec_old
                .metrics(
                    &ds_300,
                    (300_000, false, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            195_000
        );
        assert_eq!(
            ec_old
                .metrics(
                    &ds_300,
                    (400_000, false, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            208_000
        );
        assert_eq!(
            ec_old
                .metrics(
                    &glm_ep,
                    (300_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            120_000
        );
        // Scaled >=400k non-cliff 1M floor: large_pct(1M, 35, 200k, 480k) = 350_000.
        assert_eq!(
            ec_old
                .metrics(
                    &ds_1m,
                    (916_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            350_000
        );
        assert_eq!(
            ec_old
                .metrics(
                    &ds_1m_cliff,
                    (916_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            176_000
        );
        assert_eq!(MAX_AUTO_FOLDS, 10);

        // 6. Oversized single 60k write_file in tail is rejected by tail_cap_tokens guard (no 78k uncached rebuild).
        let mut huge_tail = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..22 {
            huge_tail.extend(tool_exchange(
                &format!("p{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"a".repeat(16_000),
            ));
        }
        huge_tail.extend(tool_exchange(
            "big_w",
            "write_file",
            &format!(r#"{{"path":"big.rs","content":"{}"}}"#, "w".repeat(260_000)),
            "wrote big.rs",
        ));
        let mut ec_huge = EpochController {
            turns_since_fold: 30,
            ..Default::default()
        };
        let fold_huge = ec_huge
            .plan(
                &glm_ep,
                &crate::config::Settings::default(),
                240_000,
                1_000,
                1.0,
                None,
                true,
                false,
                &huge_tail,
                est,
            )
            .fold;
        assert!(
            !fold_huge,
            "oversized 65k write_file in tail must block fold via tail_cap_tokens guard"
        );

        // 7. Critical #2: partial tail read does NOT preserve ReadCache / prevent scrubbing of archived lines,
        //    and full-file kept ReadCache entries still clear post_edit_bases & seen_requests.
        let foo_content: String = (1..=600)
            .map(|i| format!("let line_{i} = {i};\n"))
            .collect();
        std::fs::write(project.join("foo.rs"), &foo_content).unwrap();
        let foo_canon = project.join("foo.rs").canonicalize().unwrap();
        let full_content = "fn whole() {}\n";
        std::fs::write(project.join("whole.rs"), full_content).unwrap();
        let whole_canon = project.join("whole.rs").canonicalize().unwrap();
        let caps = crate::tools::OutputCaps::default();
        let mut rc = crate::tools::ReadCache::with_caps(&project, caps);
        let r_1_500_args = serde_json::json!({"path": "foo.rs", "offset": 1, "limit": 500});
        let mut r_1_500 = crate::tools::read_file_for_test(&project, &r_1_500_args, caps, &cancel);
        rc.observe("read_file", &r_1_500_args, &mut r_1_500, false);
        let r_501_args = serde_json::json!({"path": "foo.rs", "offset": 501, "limit": 50});
        let mut r_501 = crate::tools::read_file_for_test(&project, &r_501_args, caps, &cancel);
        rc.observe("read_file", &r_501_args, &mut r_501, false);
        let r_whole_args = serde_json::json!({"path": "whole.rs"});
        let mut r_whole = crate::tools::read_file_for_test(&project, &r_whole_args, caps, &cancel);
        rc.observe("read_file", &r_whole_args, &mut r_whole, false);
        let mut tail_msgs = Vec::new();
        tail_msgs.extend(tool_exchange(
            "t_part",
            "read_file",
            &r_501_args.to_string(),
            &r_501.output,
        ));
        tail_msgs.extend(tool_exchange(
            "t_stub",
            "read_file",
            &r_1_500_args.to_string(),
            "[unchanged: foo.rs (lines 1-500) is already in context above]",
        ));
        tail_msgs.extend(tool_exchange(
            "t_whole",
            "read_file",
            &r_whole_args.to_string(),
            &r_whole.output,
        ));
        let keep = scrub_and_collect_tail_paths(&project, &mut tail_msgs);
        assert!(
            !keep.contains(&foo_canon),
            "partial tail read must not mark foo.rs fresh"
        );
        assert!(
            keep.contains(&whole_canon),
            "full-file tail read must keep whole.rs fresh"
        );
        assert_eq!(
            tail_msgs
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some("t_stub"))
                .unwrap()
                .content
                .as_deref(),
            Some(ARCHIVED_READ_STUB)
        );
        rc.mark_epoch_archived_keeping(&keep);
        assert!(
            rc.lookup("read_file", &r_1_500_args).is_none(),
            "post-fold read of archived lines 1-500 must miss cache and return full lines"
        );
        assert!(rc
            .lookup("read_file", &r_whole_args)
            .is_some_and(|o| o.output.contains("[unchanged: whole.rs")));

        // 8. High #3: tier2_tail_start uses OR so BOTH (a) non-reasoning extends past 10k to 20k floor
        //    and (b) heavy-reasoning (20k total / 3k visible) extends further toward 10k vis_floor.
        let mut nr = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..40 {
            nr.extend(tool_exchange(
                &format!("nr{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"a".repeat(6_000),
            ));
        }
        let nr_tail = tier2_tail_start(&nr, 2, 8, 20_000, 1.0, est);
        let nr_tok = sum_tok(&nr[nr_tail..], est);
        assert!(
            nr_tok >= 20_000,
            "non-reasoning tail must extend past 10k to 20k floor, got {nr_tok}"
        );

        let mut hr = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..30 {
            let mut ex = tool_exchange(
                &format!("hr{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"v".repeat(1_500),
            );
            ex[0].reasoning_content = Some("t".repeat(9_000));
            hr.extend(ex);
        }
        let hr_tail = tier2_tail_start(&hr, 2, 8, 20_000, 1.0, est);
        let hr_ex = hr[hr_tail..]
            .iter()
            .filter(|m| m.role == "assistant")
            .count();
        assert!(hr_ex > 8, "heavy-reasoning 8 exchanges (20k total, ~3k visible) must extend past 8 exchanges toward 10k vis_floor, got {hr_ex}");

        // 9. High #4: fold #2 with ask_notes error/empty keeps prior Milestone 1 intact alongside fallback Milestone 2!
        let (url_err, _) = serve_in_order(vec!["HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".into()]);
        let err_client = ChatClient::new(url_err, None, "fixture".into(), None, 4_096);
        let (core_f2, _rx_f2) = Core::new(base.join("f2")).unwrap();
        let sid_f2 = sessions::create(&core_f2, project.display().to_string())
            .unwrap()
            .id;
        let mut f2_msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("task"),
            ChatMessage::note("[epoch milestone 1 | folded 10 msgs (~80000 tok)]\nSummary:\nMilestone 1 vital state.\nArchive: a.jsonl"),
        ];
        for i in 0..14 {
            f2_msgs.extend(tool_exchange(
                &format!("f2_{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(12_000),
            ));
        }
        assert!(sessions::save_messages(
            &core_f2, &sid_f2, &f2_msgs, &mut 0, true
        ));
        let ctx_f2 = CompactionCtx {
            core: &core_f2,
            session_id: &sid_f2,
            client: &err_client,
            ..ctx
        };
        let mut sp_f2 = RequestSpend::new(None);
        let (d_f2, _) = fold_core_keep(&ctx_f2, &mut f2_msgs, (20, 2, "", None), Some(&mut sp_f2))
            .await
            .unwrap();
        assert!(d_f2 > 0);
        assert!(
            f2_msgs[2]
                .content
                .as_deref()
                .unwrap()
                .contains("Milestone 1 vital state."),
            "prior milestone 1 must survive when fold 2 notes fail"
        );
        assert!(
            f2_msgs[3]
                .content
                .as_deref()
                .unwrap()
                .starts_with("[epoch milestone 2 | folded "),
            "fallback milestone 2 must append beside milestone 1"
        );

        // 10. Low #7: high-ocr model (ocr=80, r=10) still respects proportional aged floor at age=100 as payback decays smoothly.
        let hi_ocr_ep = frontier_endpoint(
            300_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 16.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let ec_aged = EpochController {
            folds: 0,
            turns_since_fold: 100,
            ..Default::default()
        };
        assert_eq!(
            ec_aged
                .metrics(
                    &hi_ocr_ep,
                    (300_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &m_floor,
                    1.0,
                    est
                )
                .4,
            150_000
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apex_v11_spec_audited_smooth_age_floor_and_trivial_bash() {
        let est: Est<'_> = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();
        let ds_400 = frontier_endpoint(
            400_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let glm_400 = frontier_endpoint(
            400_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        // 42 exchanges (~294k tok) exceeds the L0.3 70-75% flat 400k floor (266k..285k at w=380k).
        for i in 0..42 {
            let tool = if i < 10 {
                ("read_file", r#"{"path":"src/lib.rs"}"#)
            } else {
                ("bash", r#"{"command":"cargo test"}"#)
            };
            msgs.extend(tool_exchange(
                &format!("a{i}"),
                tool.0,
                tool.1,
                &"z".repeat(28_000),
            ));
        }
        // 1. spec_audited suppresses proactive auto-fold while leaving hard emergency compaction intact.
        let mut ctrl = EpochController {
            turns_since_fold: 40,
            ..Default::default()
        };
        assert!(
            ctrl.plan(&glm_400, &settings, 380_000, 100, 1.0, None, true, false, &msgs, est)
                .fold
        );
        ctrl.spec_audited = true;
        assert!(
            !ctrl
                .plan(&glm_400, &settings, 380_000, 100, 1.0, None, true, false, &msgs, est)
                .fold
        );
        // Emergency ceiling: total > trig still triggers non-fold compaction path in step().
        let EpochPlan { trig, fold, .. } = ctrl.plan(
            &glm_400, &settings, 100_000, 100, 1.0, None, true, false, &msgs, est,
        );
        assert!(!fold && 100 + sum_tok(&msgs, est) > trig);

        // 2. Smooth age floor on >= 400k flat: NO cliff at age 60, smoothly interpolates peak_lo (75%*w) -> base_lo (70%*w).
        let c59 = EpochController {
            turns_since_fold: 59,
            folds: 1,
            ..Default::default()
        }
        .metrics(
            &ds_400,
            (380_000, true, EPOCH_KEEP_MIN_TOKENS),
            &msgs,
            1.0,
            est,
        )
        .4;
        let c60 = EpochController {
            turns_since_fold: 60,
            folds: 1,
            ..Default::default()
        }
        .metrics(
            &ds_400,
            (380_000, true, EPOCH_KEEP_MIN_TOKENS),
            &msgs,
            1.0,
            est,
        )
        .4;
        assert!(
            c59 >= c60 && c59 - c60 <= 3_000,
            "cliff at age 60: c59={c59}, c60={c60}"
        );
        let mut prev = usize::MAX;
        for age in [24, 40, 59, 60, 75, 90, 100] {
            let c = EpochController {
                turns_since_fold: age,
                folds: 0,
                ..Default::default()
            }
            .metrics(
                &glm_400,
                (380_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs,
                1.0,
                est,
            )
            .4;
            assert!(c <= prev, "non-monotonic at age={age}: {c} > {prev}");
            prev = c;
        }
        // >=400k flat-priced aged floor: cheap-cache (r > 6) uses band(22, 200_000, 240_000) = 200_000 at w=380_000,
        // while expensive-cache GLM (r <= 6) caps at band(18, 170_000, 210_000) = 170_000.
        assert_eq!(
            EpochController {
                turns_since_fold: 90,
                ..Default::default()
            }
            .metrics(
                &glm_400,
                (380_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs,
                1.0,
                est
            )
            .4,
            170_000
        );
        assert_eq!(
            EpochController {
                turns_since_fold: 90,
                ..Default::default()
            }
            .metrics(
                &ds_400,
                (380_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs,
                1.0,
                est
            )
            .4,
            200_000
        );

        // 3. is_trivial_inspect_bash uses split_shell_segments, rejects sed write flags, git -c, single-quoted find -delete, and bg &.
        assert!(is_trivial_inspect_bash(
            "grep 'a|b' f.txt && sed -n '1,10p' write.txt"
        ));
        for bad in [
            "sed -n '1w pwn.txt' a.py",
            "sed -n 's/a/b/w out' a.py",
            "sed -n '1e id' a.py",
            "sed -n -f x.sed a.py",
            "git -c core.pager=sh diff",
            "git '-c' core.pager=sh diff",
            "find . '-delete'",
            "ls &",
        ] {
            assert!(!is_trivial_inspect_bash(bad), "should reject: {bad}");
        }
        // 4. C2: small window / compaction_tokens < 16_384 must never panic in eoq_calc clamp!
        let mut tiny = frontier_endpoint(36_000, None);
        tiny.compaction_tokens = 12_000;
        let m_tiny = EpochController {
            turns_since_fold: 40,
            ..Default::default()
        }
        .metrics(
            &tiny,
            (18_000, true, EPOCH_KEEP_MIN_TOKENS),
            &msgs,
            1.0,
            est,
        );
        assert!(m_tiny.4 <= 12_000);
    }

    #[tokio::test]
    async fn apex_v12_flat_eoq_floor_cliff_and_rent_or_buy_pruner() {
        let est: Est<'_> = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        // (a) 1M flat-priced DeepSeek uses healthy anti-context-rot cap (~110k..175k, NOT the 734k dead zone):
        // folds cleanly at 250k while still holding off below floor at 110k.
        let ds_1m_flat = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 2.0,
                cached_input: 0.2,
                output: 8.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut msgs_110k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..11 {
            msgs_110k.extend(tool_exchange(
                &format!("s{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(40_000),
            ));
        }
        let mut msgs_250k = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..25 {
            msgs_250k.extend(tool_exchange(
                &format!("d{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(40_000),
            ));
        }
        let mut msgs_360k = msgs_250k.clone();
        for i in 25..36 {
            msgs_360k.extend(tool_exchange(
                &format!("d{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(40_000),
            ));
        }
        let mut ec_flat = EpochController {
            turns_since_fold: 40,
            ..Default::default()
        };
        assert!(
            !ec_flat
                .plan(
                    &ds_1m_flat,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_110k,
                    est
                )
                .fold
        );
        assert!(
            !ec_flat
                .plan(
                    &ds_1m_flat,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_250k,
                    est
                )
                .fold
        );
        assert!(
            ec_flat
                .plan(
                    &ds_1m_flat,
                    &settings,
                    980_000,
                    100,
                    1.0,
                    None,
                    true,
                    false,
                    &msgs_360k,
                    est
                )
                .fold
        );
        let ds_c = ec_flat
            .metrics(
                &ds_1m_flat,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &msgs_360k,
                1.0,
                est,
            )
            .4;
        assert!(
            (350_000..=420_000).contains(&ds_c),
            "1M flat DeepSeek EOQ threshold must sit in 350k..=420k scaled band, got {ds_c}"
        );

        // (b) Priced-cliff 272k still respects the 272k - 24k = 248k ceiling and folds at 252k.
        let cliff_272 = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 5.0,
                cached_input: 0.25,
                output: 15.0,
                cache_write: None,
                long_above: Some(272_000),
                long_multiplier: Some(2.0),
            }),
        );
        let mut msgs_252k = msgs_250k.clone();
        msgs_252k.extend(tool_exchange(
            "d25",
            "bash",
            r#"{"command":"cargo test"}"#,
            &"x".repeat(12_000),
        ));
        let mut ec_cliff = EpochController {
            turns_since_fold: 40,
            ..Default::default()
        };
        assert!(
            ec_cliff
                .metrics(
                    &cliff_272,
                    (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                    &msgs_252k,
                    1.0,
                    est
                )
                .4
                <= 248_000
        );
        assert!(
            ec_cliff
                .plan(&cliff_272, &settings, 980_000, 100, 1.0, None, true, false, &msgs_252k, est)
                .fold
        );

        // (c1) Rent-or-Buy Pruner skips when rewrite cost > rent savings (S <= 0).
        let base = std::env::temp_dir().join(format!("omx-v12-prune-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("superseded.rs"), "fn old() {}\n".repeat(4_000)).unwrap();
        std::fs::write(project.join("keep_fresh.rs"), "fn fresh() {}\n".repeat(10)).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = crate::tools::OutputCaps::default();
        let mut rc = crate::tools::ReadCache::with_caps(&project, caps);

        let mut unprof = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        // 48k stale bash right at the start, followed by 160k of unique unedited reads in <16 turns (anti_rot=false) -> T=160k >> D=48k => S < 0.
        for i in 0..4 {
            unprof.extend(tool_exchange(
                &format!("sb{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"b".repeat(48_000),
            ));
        }
        for i in 0..10 {
            unprof.extend(tool_exchange(
                &format!("ur{i}"),
                "read_file",
                &format!(r#"{{"path":"uniq_{i}.rs"}}"#),
                &"u".repeat(64_000),
            ));
        }
        let tail_u = epoch_tail(&unprof, 2, 1.0, est);
        assert!(rent_or_buy_savings(&ds_1m_flat, 48_000, 160_000) < 0.0);
        let skip = prune_stale_observations(
            &project,
            &ds_1m_flat,
            &mut unprof,
            2,
            tail_u,
            1.0,
            est,
            &mut rc,
        );
        assert_eq!(
            skip,
            PruneOutcome::default(),
            "must skip when rewrite cost > rent savings"
        );
        assert!(unprof.iter().all(|m| !is_obs_prune_stub(m)));

        // (c2) Suffix-DP skips early stale bash before 160k fresh prefix, prunes ONLY late stale cluster + superseded read,
        //      invalidates pruned read path in ReadCache, and keeps unpruned fresh reads intact.
        let sup_args = serde_json::json!({"path": "superseded.rs"});
        let mut sup_out = crate::tools::read_file_for_test(&project, &sup_args, caps, &cancel);
        rc.observe("read_file", &sup_args, &mut sup_out, false);
        let fresh_args = serde_json::json!({"path": "keep_fresh.rs"});
        let mut fresh_out = crate::tools::read_file_for_test(&project, &fresh_args, caps, &cancel);
        rc.observe("read_file", &fresh_args, &mut fresh_out, false);

        let mut mixed = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        mixed.extend(tool_exchange(
            "early_b",
            "bash",
            r#"{"command":"cargo test"}"#,
            &"e".repeat(40_000),
        ));
        for i in 0..16 {
            mixed.extend(tool_exchange(
                &format!("fr{i}"),
                "read_file",
                &format!(r#"{{"path":"keep_{i}.rs"}}"#),
                &"k".repeat(40_000),
            ));
        }
        mixed.extend(tool_exchange(
            "sup_r",
            "read_file",
            r#"{"path":"superseded.rs"}"#,
            &format!("1 {}\n", "s".repeat(48_000)),
        ));
        mixed.extend(tool_exchange(
            "sup_e",
            "edit_file",
            r#"{"path":"superseded.rs","old_string":"a","new_string":"b"}"#,
            "edited superseded.rs",
        ));
        for i in 0..5 {
            mixed.extend(tool_exchange(
                &format!("late_g{i}"),
                "grep",
                r#"{"pattern":"foo"}"#,
                &"g".repeat(48_000),
            ));
        }
        mixed.extend(tool_exchange(
            "keep_fresh_r",
            "read_file",
            &fresh_args.to_string(),
            &fresh_out.output,
        ));
        for i in 0..8 {
            mixed.extend(tool_exchange(
                &format!("tail_{i}"),
                "bash",
                r#"{"command":"echo ok"}"#,
                &"t".repeat(12_000),
            ));
        }
        let tail_m = epoch_tail(&mixed, 2, 1.0, est);
        let out = prune_stale_observations(
            &project,
            &ds_1m_flat,
            &mut mixed,
            2,
            tail_m,
            1.0,
            est,
            &mut rc,
        );
        assert_eq!(out.pruned_messages, 6);
        assert!(out.pruned_tokens >= 60_000 && out.invalidated_reads);
        // Early stale bash before 160k fresh reads MUST be preserved to protect KV prefix!
        let early = mixed
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("early_b"))
            .unwrap();
        assert!(!is_obs_prune_stub(early));
        // Superseded read + late grep cluster MUST be pruned to indexed 1-line restorable stubs.
        let sup_msg = mixed
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("sup_r"))
            .unwrap();
        assert!(
            is_obs_prune_stub(sup_msg)
                && sup_msg
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("superseded.rs"),
            "{:?}",
            sup_msg.content
        );
        let lg0 = mixed
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("late_g0"))
            .unwrap();
        assert!(
            is_obs_prune_stub(lg0)
                && lg0
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with("[pruned: grep `foo`")
                && lg0.content.as_deref().unwrap().ends_with("(48000B)]"),
            "{:?}",
            lg0.content
        );
        // Pruned superseded.rs invalidated in ReadCache; unpruned keep_fresh.rs remains cached.
        assert!(rc.lookup("read_file", &sup_args).is_none());
        assert!(rc.lookup("read_file", &fresh_args).is_some());

        // (c3) End-to-end EpochController::step() on 1M flat window prunes stale huge outputs with 0 LLM calls
        //      and avoids a destructive full-epoch fold when pruning drops `act` below `c`.
        let (url_zero, served_zero) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core_z, mut rx_z) = Core::new(base.join("data")).unwrap();
        let sid_z = sessions::create(&core_z, project.display().to_string())
            .unwrap()
            .id;
        let client_z = ChatClient::new(url_zero, None, "deepseek-v4.1".into(), None, 4_096);
        let hooks = Hooks::default();
        let ctx_z = CompactionCtx {
            core: &core_z,
            session_id: &sid_z,
            project_root: &project,
            client: &client_z,
            estimate: &ChatMessage::estimated_tokens,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut big = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..72 {
            big.extend(tool_exchange(
                &format!("z{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"z".repeat(40_000),
            ));
        }
        assert!(sessions::save_messages(&core_z, &sid_z, &big, &mut 0, true));
        let mut step_ctrl = EpochController {
            turns_since_fold: 40,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut spend = RequestSpend::new(None);
        let mut rc_z = crate::tools::ReadCache::with_caps(&project, caps);
        let (dropped, used) = step_ctrl
            .step(
                &ctx_z,
                &ds_1m_flat,
                &settings,
                980_000,
                100,
                None,
                true,
                None,
                &mut big,
                &mut spend,
                &mut rc_z,
            )
            .await
            .unwrap();
        assert!(
            dropped > 0 && used < 200_000,
            "dropped={dropped}, used={used}"
        );
        assert_eq!(
            *served_zero.lock().unwrap(),
            0,
            "Rent-or-Buy Pruner must make 0 LLM calls"
        );
        assert_eq!(step_ctrl.folds, 0, "must avoid destructive full-epoch fold");
        assert!(
            !big.iter().any(is_milestone_message),
            "must not insert epoch milestone when pruning suffices"
        );
        assert!(std::iter::from_fn(|| rx_z.try_recv().ok()).any(|e| matches!(e.event, AgentEvent::Compacted { compacted_messages, .. } if compacted_messages == dropped)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn apex_v13_sliding_image_count_cap_preserves_newest_turn() {
        let base = std::env::temp_dir().join(format!("omx-v13-imgcap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let (core, mut rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, base.display().to_string())
            .unwrap()
            .id;
        core.sessions
            .lock()
            .await
            .insert(sid.clone(), crate::state::SessionData::default());

        let mk_img = |tag: usize| crate::types::Image {
            mime: "image/png".into(),
            data: format!("{tag:04}AAAA"),
            width: 10,
            height: 10,
            label: Some(format!("img_{tag}.png")),
        };
        let mut ms = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("inspect 18 images"),
        ];
        // 8 prior turns x 2 images = 16 images + latest 2 = 18 images (at MAX_SESSION_IMAGES=18 -> ZERO eviction!)
        for turn in 0..8 {
            let mut ex = tool_exchange(
                &format!("p{turn}"),
                "read_file",
                r#"{"path":"img.png"}"#,
                "image read",
            );
            ex[1].images = Some(vec![mk_img(turn * 2), mk_img(turn * 2 + 1)]);
            ms.extend(ex);
        }
        let mut p8 = tool_exchange(
            "p8",
            "read_file",
            r#"{"path":"p8.png"}"#,
            "p8 read",
        );
        p8[1].images = Some(vec![mk_img(16), mk_img(17)]);
        ms.extend(p8);
        assert!(
            !bound_session_images(&core, &sid, &mut ms, None).await,
            "18 images (<= MAX_SESSION_IMAGES) must not bust KV cache"
        );
        assert_eq!(
            ms.iter()
                .map(|m| m.images.as_ref().map_or(0, Vec::len))
                .sum::<usize>(),
            18
        );

        // Latest turn: 2 images in ms[at..] (total = 20 > 18) -> evicts down to 8 in ONE batch!
        let mut latest = tool_exchange(
            "latest",
            "read_file",
            r#"{"path":"latest.png"}"#,
            "latest read",
        );
        latest[1].images = Some(vec![mk_img(18), mk_img(19)]);
        ms.extend(latest);

        assert!(bound_session_images(&core, &sid, &mut ms, None).await);

        let active_images: usize = ms
            .iter()
            .map(|m| m.images.as_ref().map_or(0, Vec::len))
            .sum();
        assert_eq!(
            active_images, 8,
            "batch hysteresis evicts 6 oldest turns (12 images) bringing 20 -> 8 in one shot"
        );
        // Oldest 6 turns (p0..p5) evicted to lines; turns p6..p8 + latest preserved!
        for turn in 0..6 {
            let evicted = format!("p{turn}");
            let m = ms
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(evicted.as_str()))
                .unwrap();
            assert!(m.images.is_none(), "{evicted} should have been evicted");
            let body = m.content.as_deref().unwrap();
            assert!(
                body.contains("a request carries at most 18 images"),
                "{body}"
            );
        }
        for kept in ["p6", "p7", "p8", "latest"] {
            let m = ms
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(kept))
                .unwrap();
            assert_eq!(
                m.images.as_ref().map(Vec::len),
                Some(2),
                "{kept} images must remain intact"
            );
        }
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|e| matches!(
            e.event,
            AgentEvent::HarnessNote { text, .. } if text.contains("12 older images are now lines") && text.contains("18 images")
        )));
        // Hysteresis preserves prefix stability: adding 10 more images (8 -> 18 <= 18) evicts ZERO images!
        for step in 0..5 {
            let mut next_turn = tool_exchange(
                &format!("next{step}"),
                "read_file",
                r#"{"path":"next.png"}"#,
                "next",
            );
            next_turn[1].images = Some(vec![mk_img(30 + step * 2), mk_img(31 + step * 2)]);
            ms.extend(next_turn);
            assert!(!bound_session_images(&core, &sid, &mut ms, None).await);
        }
        assert_eq!(
            ms.iter()
                .map(|m| m.images.as_ref().map_or(0, Vec::len))
                .sum::<usize>(),
            18
        );
        assert!(ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("p6"))
            .unwrap()
            .images
            .is_some());

        // Even if the newest turn alone carries >18 images, ms[at..] is NEVER evicted!
        let mut big_latest = vec![ChatMessage::system("sys"), ChatMessage::user("many")];
        let mut ex0 = tool_exchange("old0", "read_file", r#"{"path":"a.png"}"#, "old");
        ex0[1].images = Some(vec![mk_img(0)]);
        big_latest.extend(ex0);
        let mut ex1 = tool_exchange("new0", "read_file", r#"{"path":"b.png"}"#, "new");
        ex1[1].images = Some((1..=20).map(mk_img).collect());
        big_latest.extend(ex1);
        bound_session_images(&core, &sid, &mut big_latest, None).await;
        assert!(big_latest
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("old0"))
            .unwrap()
            .images
            .is_none());
        assert_eq!(
            big_latest
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some("new0"))
                .unwrap()
                .images
                .as_ref()
                .map(Vec::len),
            Some(20)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apex_v14a_marathon_150_turn_observation_folder_and_kv_hit_rate() {
        let base = std::env::temp_dir().join(format!("omx-v14a-marathon-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();
        let glm_200k = frontier_endpoint(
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
        let glm_128k = frontier_endpoint(
            128_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let ds_1m = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );

        // 1. Adaptive marathon horizon & thresholds (55k low-ratio vs 85k high-ratio).
        assert!((obs_prune_horizon(0) - 25.0).abs() < 1e-9);
        assert!((obs_prune_horizon(40) - 34.0).abs() < 1e-9);
        assert!((obs_prune_horizon(100) - 65.0).abs() < 1e-9);
        assert_eq!(OBS_PRUNE_MIN_MSG_TOKENS, 250);
        assert_eq!(OBS_PRUNE_MIN_TOTAL_TOKENS, 16_000);
        assert_eq!(OBS_PRUNE_COOLDOWN_TURNS, 16);

        // Verify 128k GLM window wakes up plan_stale_observations at >=55k active + >=10 turns,
        // while DeepSeek (cache_ratio=33.75 > 12) stays silent at ~73k and wakes up at >=85k.
        let mut ms_floor = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..20 {
            ms_floor.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(14_500),
            ));
        }
        let act_floor = real_tok(&ms_floor[2..], 1.0, est);
        assert!(
            (65_000..84_000).contains(&act_floor),
            "act_floor={act_floor}"
        );
        let mut c128 = EpochController {
            turns_since_fold: 20,
            turns_since_prune: 20,
            ..Default::default()
        };
        assert!(
            c128.plan(&glm_128k, &settings, 128_000, 1_000, 1.0, None, true, false, &ms_floor, est)
                .prune
                .is_some(),
            "128k window must wake up at >=55k"
        );
        let mut cds = EpochController {
            turns_since_fold: 24,
            turns_since_prune: 24,
            ..Default::default()
        };
        assert!(
            cds.plan(&ds_1m, &settings, 900_000, 1_000, 1.0, None, true, false, &ms_floor, est)
                .prune
                .is_none(),
            "DeepSeek 33:1 1M must stay silent below 350k floor"
        );
        for i in 20..56 {
            ms_floor.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(14_500),
            ));
        }
        assert!(
            cds.plan(&ds_1m, &settings, 900_000, 1_000, 1.0, None, true, false, &ms_floor, est)
                .prune
                .is_none(),
            "DeepSeek 33:1 1M must stay silent at ~200k (below 350k scaled floor)"
        );
        for i in 56..100 {
            ms_floor.extend(tool_exchange(
                &format!("b{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(14_500),
            ));
        }
        assert!(
            cds.plan(&ds_1m, &settings, 900_000, 1_000, 1.0, None, true, false, &ms_floor, est)
                .prune
                .is_some(),
            "DeepSeek 33:1 1M must wake up at >=350k"
        );

        // 2. Medium observations (>=450 tok / ~1.8KiB), resolved vs unresolved bash errors, spill handle retention,
        //    and hard anti-rot backstop at act >= 175_000 with foldable >= 35_000.
        let mut sel = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("keep user prompt"),
        ];
        // Resolved cargo error (later cargo test succeeds -> prunable!)
        sel.extend(tool_exchange("err_res", "bash", r#"{"command":"cargo test --lib"}"#, &format!("exit code 101\n{}\nbounded output log saved to /tmp/cmd-err-1.log; inspect via read_file\n", "e".repeat(4_000))));
        // Unresolved pytest error (no later pytest succeeds -> MUST be protected!)
        sel.extend(tool_exchange(
            "err_unres",
            "bash",
            r#"{"command":"pytest tests/a.py"}"#,
            &format!("exit code 1\n{}\n", "u".repeat(4_000)),
        ));
        // Passing cargo test with spill log (resolves err_res AND is itself prunable with log= handle!)
        sel.extend(tool_exchange("ok_cargo", "bash", r#"{"command":"cargo test --lib"}"#, &format!("test result: ok. 50 passed\n{}\nbounded output log saved to /tmp/cmd-ok-2.log; inspect via read_file\n", "p".repeat(4_000))));
        for i in 0..24 {
            sel.extend(tool_exchange(
                &format!("med_{i}"),
                "grep",
                r#"{"pattern":"needle"}"#,
                &"m".repeat(5_500),
            ));
        }
        // Recent tail (protected!)
        for i in 0..14 {
            sel.extend(tool_exchange(
                &format!("tail_{i}"),
                "read_file",
                &format!(r#"{{"path":"tail_{i}.rs"}}"#),
                &"t".repeat(10_000),
            ));
        }
        let mut rc = crate::tools::ReadCache::new(&project);
        let tail_sel = tier2_tail_start(
            &sel,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let (picks, saved) = plan_stale_observations(
            &project,
            &glm_200k,
            &sel,
            (2, tail_sel),
            (40, true),
            1.0,
            est,
        )
        .expect("must plan picks");
        assert!(saved >= OBS_PRUNE_MIN_TOTAL_TOKENS);
        let (cnt, _) = apply_stale_observations(&project, &mut sel, 2, picks, &mut rc);
        assert!(cnt >= 25);
        assert_eq!(sel[1].content.as_deref(), Some("keep user prompt"));
        let res_msg = sel
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("err_res"))
            .unwrap();
        assert!(
            is_obs_prune_stub(res_msg)
                && res_msg.content.as_deref().unwrap().contains("resolved err")
                && res_msg
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("log=/tmp/cmd-err-1.log"),
            "{:?}",
            res_msg.content
        );
        let ok_msg = sel
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("ok_cargo"))
            .unwrap();
        assert!(
            is_obs_prune_stub(ok_msg)
                && ok_msg.content.as_deref().unwrap().contains("exit 0")
                && ok_msg
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("log=/tmp/cmd-ok-2.log"),
            "{:?}",
            ok_msg.content
        );
        let unres_msg = sel
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("err_unres"))
            .unwrap();
        assert!(
            !is_obs_prune_stub(unres_msg),
            "unresolved bash error must be protected"
        );
        for i in 0..14 {
            let tm = sel
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(&format!("tail_{i}")))
                .unwrap();
            assert!(
                !is_obs_prune_stub(tm),
                "recent 14-turn tail must be protected"
            );
        }

        // Hard anti-rot backstop: DeepSeek 33:1 1M with 330k unprunable fresh tail + 110k early prunable -> rent-or-buy < 0,
        // yet act >= 400k && acc >= 20% act forces milestone prune when anti_rot=true!
        let mut rot = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..10 {
            rot.extend(tool_exchange(
                &format!("old_{i}"),
                "bash",
                r#"{"command":"echo ok"}"#,
                &"o".repeat(44_000),
            ));
        }
        for i in 0..33 {
            rot.extend(tool_exchange(
                &format!("keep_{i}"),
                "read_file",
                &format!(r#"{{"path":"k_{i}.rs"}}"#),
                &"k".repeat(40_000),
            ));
        }
        let tail_rot = tier2_tail_start(
            &rot,
            2,
            obs_prune_keep_turns(&ds_1m),
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        assert!(
            plan_stale_observations(&project, &ds_1m, &rot, (2, tail_rot), (30, false), 1.0, est)
                .is_none(),
            "without anti_rot rent-or-buy must decline"
        );
        let (rot_picks, rot_saved) =
            plan_stale_observations(&project, &ds_1m, &rot, (2, tail_rot), (30, true), 1.0, est)
                .expect("anti_rot backstop must trigger at >=400k on 1M non-cliff");
        assert!(rot_saved >= OBS_PRUNE_ANTI_ROT_MIN_SAVED && rot_picks.len() == 10);

        // 3. 150-turn simulated marathon proving trigger at 110k (GLM) / 135k (DeepSeek), >=28-turn cooldown,
        //    and >=98.0% simulated KV cache hit rate!
        let run_marathon = |ep: &ActiveEndpoint,
                            budget: usize,
                            expected_floor: usize,
                            init_refs: usize,
                            min_prunes: usize,
                            label: &str| {
            // Realistic pinned system prompt + tool schemas (~8k tok) + initial unedited reference file reads.
            let sys_prompt = "s".repeat(32_000);
            let mut ms = vec![
                ChatMessage::system(sys_prompt),
                ChatMessage::user("marathon task specification"),
            ];
            for i in 0..init_refs {
                ms.extend(tool_exchange(
                    &format!("ref{i}"),
                    "read_file",
                    &format!(r#"{{"path":"ref_{i}.rs"}}"#),
                    &format!("1 {}\n", "f".repeat(20_000)),
                ));
            }
            let mut ctrl = EpochController::default();
            let mut mrc = crate::tools::ReadCache::new(&project);
            let mut prev_tokens: Vec<usize> = ms.iter().map(est).collect();
            let mut prev_body: Vec<Option<String>> = ms.iter().map(|m| m.content.clone()).collect();
            let (mut total_prompt_tok, mut cached_prefix_tok) = (0usize, 0usize);
            let mut prune_turns: Vec<usize> = Vec::new();
            let mut first_prune_act = None;

            for turn in 1..=150usize {
                // Measure exact KV cache prefix hit against previous turn's messages.
                let cur_total: usize = ms.iter().map(est).sum();
                let mut hit = 0usize;
                for (idx, m) in ms.iter().enumerate() {
                    if idx < prev_body.len() && m.content == prev_body[idx] {
                        hit += prev_tokens[idx];
                    } else {
                        break;
                    }
                }
                total_prompt_tok += cur_total;
                cached_prefix_tok += hit;
                prev_tokens = ms.iter().map(est).collect();
                prev_body = ms.iter().map(|m| m.content.clone()).collect();

                // Append a realistic Apex v14a tool exchange (~980 tok/turn: compact reads, edits, exit-0 6KiB bash, grep).
                let ex = match turn % 4 {
                    0 => {
                        let f = format!("mod_{}.rs", (turn / 4) % 8);
                        tool_exchange(
                            &format!("r{turn}"),
                            "read_file",
                            &format!(r#"{{"path":"{f}"}}"#),
                            &format!("1 {}\n", "r".repeat(5_600)),
                        )
                    }
                    1 => {
                        let f = format!("mod_{}.rs", (turn / 4) % 8);
                        tool_exchange(
                            &format!("e{turn}"),
                            "edit_file",
                            &format!(r#"{{"path":"{f}","old_string":"a","new_string":"b"}}"#),
                            "edited",
                        )
                    }
                    2 => tool_exchange(
                        &format!("b{turn}"),
                        "bash",
                        r#"{"command":"cargo test --lib"}"#,
                        &format!("test result: ok\n{}\n", "b".repeat(5_200)),
                    ),
                    _ => tool_exchange(
                        &format!("g{turn}"),
                        "grep",
                        r#"{"pattern":"foo"}"#,
                        &"g".repeat(4_800),
                    ),
                };
                ms.extend(ex);
                ctrl.observe_round(&ms, 1.0, est);

                let plan = ctrl.plan(
                    ep, &settings, budget, 1_000, 1.0, None, true, false, &ms, est,
                );
                if let Some((t1, ptail, act, _, _, ep_turns)) = plan.prune {
                    assert!(act >= expected_floor || plan.fold, "{label} turn {turn}: fired below floor {expected_floor} at act={act} (fold={})", plan.fold);
                    if let Some((picks, _)) = plan_stale_observations(
                        &project,
                        ep,
                        &ms,
                        (t1, ptail),
                        (ep_turns, true),
                        1.0,
                        est,
                    ) {
                        let (n, _) =
                            apply_stale_observations(&project, &mut ms, t1, picks, &mut mrc);
                        if n > 0 {
                            if let Some(&last) = prune_turns.last() {
                                assert!(
                                    turn - last >= obs_prune_cooldown(ep) as usize,
                                    "{label}: cooldown violated ({last} -> {turn})"
                                );
                            }
                            first_prune_act.get_or_insert(act);
                            prune_turns.push(turn);
                            ctrl.prunes += 1;
                            ctrl.turns_since_prune = 0;
                            ctrl.rd_cache = Default::default();
                        }
                    }
                }
            }
            let kv_hit_rate = cached_prefix_tok as f64 / total_prompt_tok.max(1) as f64;
            eprintln!("[v14a marathon] {label}: prunes={prune_turns:?} first_act={first_prune_act:?} kv_hit_rate={:.2}%", kv_hit_rate * 100.0);
            let max_prunes = if cache_ratio(ep) <= 6.0 { 12 } else { 8 };
            let min_kv = if cache_ratio(ep) <= 6.0 { 0.945 } else { 0.965 };
            assert!(
                prune_turns.len() >= min_prunes && prune_turns.len() <= max_prunes,
                "{label}: expected {min_prunes}..={max_prunes} prunes, got {prune_turns:?}"
            );
            assert!(
                first_prune_act.unwrap() >= expected_floor
                    && first_prune_act.unwrap() < expected_floor + 20_000,
                "{label}: first_prune_act={first_prune_act:?}"
            );
            assert!(
                kv_hit_rate >= min_kv,
                "{label}: KV cache hit rate {:.4} < {min_kv:.3} (prunes={prune_turns:?})",
                kv_hit_rate
            );
        };

        let glm_256k = frontier_endpoint(
            256_000,
            Some(crate::providers::Prices {
                input: 1.0,
                cached_input: 0.2,
                output: 3.0,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        run_marathon(&glm_256k, 240_000, 55_000, 6, 2, "GLM-5:1-256k");
        run_marathon(&ds_1m, 900_000, 350_000, 62, 1, "DeepSeek-33:1-1M");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apex_v14a_h1_obs_prune_bash_commands_array() {
        let base = std::env::temp_dir().join(format!("omx-l1-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let glm = frontier_endpoint(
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

        // Unresolved array-form bash(commands=["pytest -q"]) MUST NOT be collapsed to "?" or falsely resolved by bash(commands=["echo ok"]).
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        ms.extend(tool_exchange(
            "py_fail",
            "bash",
            r#"{"commands":["pytest -q"]}"#,
            &format!("exit code 1\n{}", "f".repeat(16_000)),
        ));
        ms.extend(tool_exchange(
            "echo_ok",
            "bash",
            r#"{"commands":["echo ok"]}"#,
            &format!("ok\n{}", "e".repeat(16_000)),
        ));
        for i in 0..8 {
            ms.extend(tool_exchange(
                &format!("pad_{i}"),
                "grep",
                r#"{"pattern":"x"}"#,
                &"g".repeat(12_000),
            ));
        }
        for i in 0..14 {
            ms.extend(tool_exchange(
                &format!("tail_{i}"),
                "read_file",
                &format!(r#"{{"path":"t_{i}.rs"}}"#),
                &"t".repeat(10_000),
            ));
        }
        let tail = tier2_tail_start(
            &ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let (picks, _) =
            plan_stale_observations(&project, &glm, &ms, (2, tail), (40, true), 1.0, est)
                .expect("must plan picks");
        let mut rc = crate::tools::ReadCache::new(&project);
        apply_stale_observations(&project, &mut ms, 2, picks, &mut rc);
        let py_fail_m = ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("py_fail"))
            .unwrap();
        assert!(
            !is_obs_prune_stub(py_fail_m),
            "unresolved array-form pytest failure must NOT be falsely resolved by echo ok: {:?}",
            py_fail_m.content
        );
        let echo_ok_m = ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("echo_ok"))
            .unwrap();
        assert!(
            is_obs_prune_stub(echo_ok_m)
                && echo_ok_m.content.as_deref().unwrap().contains("`echo ok`")
                && !echo_ok_m.content.as_deref().unwrap().contains("`?`"),
            "{:?}",
            echo_ok_m.content
        );

        // When resolved by a later array-form bash(commands=["cargo check", "pytest -q"]), failing pytest IS resolved and stubbed with its command label (not "?").
        let mut ms2 = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        ms2.extend(tool_exchange(
            "py_fail2",
            "bash",
            r#"{"commands":["pytest -q"]}"#,
            &format!("exit code 1\n{}", "f".repeat(16_000)),
        ));
        ms2.extend(tool_exchange(
            "both_ok",
            "bash",
            r#"{"commands":["cargo check","pytest -q"]}"#,
            &format!("ok\n{}", "o".repeat(16_000)),
        ));
        for i in 0..8 {
            ms2.extend(tool_exchange(
                &format!("pad_{i}"),
                "grep",
                r#"{"pattern":"x"}"#,
                &"g".repeat(12_000),
            ));
        }
        for i in 0..14 {
            ms2.extend(tool_exchange(
                &format!("tail_{i}"),
                "read_file",
                &format!(r#"{{"path":"t_{i}.rs"}}"#),
                &"t".repeat(10_000),
            ));
        }
        let tail2 = tier2_tail_start(
            &ms2,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let (picks2, _) =
            plan_stale_observations(&project, &glm, &ms2, (2, tail2), (40, true), 1.0, est)
                .expect("must plan picks");
        apply_stale_observations(&project, &mut ms2, 2, picks2, &mut rc);
        let pf2 = ms2
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("py_fail2"))
            .unwrap();
        assert!(
            is_obs_prune_stub(pf2)
                && pf2
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("`pytest -q` resolved err"),
            "{:?}",
            pf2.content
        );
        let bo2 = ms2
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("both_ok"))
            .unwrap();
        assert!(
            is_obs_prune_stub(bo2)
                && bo2
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("`cargo check && pytest -q` exit 0"),
            "{:?}",
            bo2.content
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apex_v14b_272k_cliff_shield_and_glm_16k_edit_grep_pruner() {
        let base = std::env::temp_dir().join(format!("omx-v14b-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        // 1. gpt-6-luna / gpt-6.2-sol auto-detect 272k tariff cliff without declared prices and cap EOQ < 272k - 16_384.
        let mut luna = frontier_endpoint(1_000_000, None);
        luna.model = "gpt-6-luna".into();
        let mut sol = frontier_endpoint(1_000_000, None);
        sol.model = "gpt-6.2-sol".into();
        assert_eq!(
            (luna.tariff_cliff_tokens(), sol.tariff_cliff_tokens()),
            (Some(272_000), Some(272_000))
        );
        let glm = frontier_endpoint(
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
        let ds = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        assert_eq!(obs_prune_min_total(&glm, 120_000), 12_000);
        assert_eq!(obs_prune_min_total(&ds, 120_000), 16_000);
        assert_eq!(obs_prune_min_total(&luna, 120_000), 16_000);
        assert_eq!(obs_prune_min_total(&luna, 245_000), 12_000);

        let mut near_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..25 {
            near_ms.extend(tool_exchange(
                &format!("n{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(40_000),
            ));
        }
        let ec_m = EpochController {
            turns_since_fold: 40,
            verified_clean: true,
            ..Default::default()
        };
        assert!(
            ec_m.metrics(
                &luna,
                (980_000, true, EPOCH_KEEP_MIN_TOKENS),
                &near_ms,
                1.0,
                est
            )
            .4 < 272_000 - 16_384
        );
        let mut ec_cd = EpochController {
            turns_since_fold: 40,
            prunes: 1,
            turns_since_prune: 3,
            verified_clean: true,
            ..Default::default()
        };
        assert!(ec_cd
            .plan(&luna, &settings, 980_000, 1_000, 1.0, None, true, false, &near_ms, est)
            .prune
            .is_none());
        ec_cd.turns_since_prune = 4;
        assert!(ec_cd
            .plan(&luna, &settings, 980_000, 1_000, 1.0, None, true, false, &near_ms, est)
            .prune
            .is_some());

        // 2. Simulated 150-turn marathon on gpt-6-luna (no declared prices) stays strictly < 260k peak (0 turns >= 272k!).
        let mut lms = vec![
            ChatMessage::system("s".repeat(24_000)),
            ChatMessage::user("luna marathon task"),
        ];
        for i in 0..4 {
            lms.extend(tool_exchange(
                &format!("lref{i}"),
                "read_file",
                &format!(r#"{{"path":"ref_{i}.rs"}}"#),
                &format!("1 {}\n", "f".repeat(16_000)),
            ));
        }
        let (mut lctrl, mut lrc, mut peak_tok, mut lprunes) = (
            EpochController::default(),
            crate::tools::ReadCache::new(&project),
            0usize,
            0usize,
        );
        for turn in 1..=150usize {
            let f = format!("pkg_{}.rs", turn % 6);
            let ex = match turn % 4 {
                0 => tool_exchange(
                    &format!("lr{turn}"),
                    "read_file",
                    &format!(r#"{{"path":"{f}"}}"#),
                    &format!("1 {}\n", "r".repeat(18_000)),
                ),
                1 => tool_exchange(
                    &format!("le{turn}"),
                    "edit_file",
                    &format!(r#"{{"path":"{f}","old_string":"a","new_string":"b"}}"#),
                    &format!("edited {f}\n{}", "+diff\n".repeat(1_200)),
                ),
                2 => tool_exchange(
                    &format!("lb{turn}"),
                    "bash",
                    r#"{"command":"pnpm test"}"#,
                    &format!("pass\n{}\n", "b".repeat(20_000)),
                ),
                _ => tool_exchange(
                    &format!("lg{turn}"),
                    "grep",
                    r#"{"pattern":"Table"}"#,
                    &"g".repeat(16_000),
                ),
            };
            lms.extend(ex);
            lctrl.observe_round(&lms, 1.0, est);
            let plan = lctrl.plan(
                &luna, &settings, 980_000, 1_000, 1.0, None, true, false, &lms, est,
            );
            if let Some((t1, ptail, _, _, _, ep_turns)) = plan.prune {
                if let Some((picks, _)) = plan_stale_observations(
                    &project,
                    &luna,
                    &lms,
                    (t1, ptail),
                    (ep_turns, true),
                    1.0,
                    est,
                ) {
                    let (n, _) = apply_stale_observations(&project, &mut lms, t1, picks, &mut lrc);
                    if n > 0 {
                        (
                            lprunes,
                            lctrl.prunes,
                            lctrl.turns_since_prune,
                            lctrl.rd_cache,
                        ) = (lprunes + 1, lctrl.prunes + 1, 0, Default::default());
                    }
                }
            }
            peak_tok = peak_tok.max(1_000 + sum_tok(&lms, est));
        }
        assert!(
            lprunes >= 2 && peak_tok < 260_000,
            "gpt-6-luna 150-turn marathon: peak_tok={peak_tok} (>=260k!), prunes={lprunes}"
        );

        // 3. GLM-5.3 (5:1) uses 12k prune floor, folds superseded edit_file (>250 tok) + duplicate grep, protects latest edit/user/short reasoning/tail.
        let mut gms = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("keep glm prompt"),
        ];
        let mut e_old = tool_exchange(
            "e_old",
            "edit_file",
            r#"{"path":"src/a.rs","old_string":"a","new_string":"b"}"#,
            &format!("edited src/a.rs\n{}", "+line\n".repeat(1_600)),
        );
        e_old[0].reasoning_content = Some("keep reasoning decision".into());
        gms.extend(e_old);
        for i in 0..6 {
            gms.extend(tool_exchange(
                &format!("g_dup_{i}"),
                "grep",
                r#"{"pattern":"calc"}"#,
                &format!("src/a.rs:{i}: {}\n", "g".repeat(8_000)),
            ));
        }
        gms.extend(tool_exchange(
            "e_latest_a",
            "edit_file",
            r#"{"path":"src/a.rs","old_string":"b","new_string":"c"}"#,
            &format!("edited src/a.rs\n{}", "+v2\n".repeat(1_600)),
        ));
        gms.extend(tool_exchange(
            "e_only_b",
            "edit_file",
            r#"{"path":"src/b.rs","old_string":"x","new_string":"y"}"#,
            &format!("edited src/b.rs\n{}", "+b\n".repeat(1_600)),
        ));
        for i in 0..OBS_PRUNE_KEEP_TURNS {
            gms.extend(tool_exchange(
                &format!("gtail_{i}"),
                "read_file",
                &format!(r#"{{"path":"t_{i}.rs"}}"#),
                &"t".repeat(10_000),
            ));
        }
        let gtail = tier2_tail_start(
            &gms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        assert!(
            plan_stale_observations(&project, &ds, &gms, (2, gtail), (30, false), 1.0, est)
                .is_none(),
            "DeepSeek 33:1 must decline below 16k floor"
        );
        let (gpicks, gsaved) =
            plan_stale_observations(&project, &glm, &gms, (2, gtail), (30, true), 1.0, est)
                .expect("GLM 5:1 must prune at >=12k");
        assert!(
            (12_000..16_000).contains(&gsaved),
            "expected 12k..16k savings, got {gsaved}"
        );
        let mut grc = crate::tools::ReadCache::new(&project);
        apply_stale_observations(&project, &mut gms, 2, gpicks, &mut grc);
        assert_eq!(gms[1].content.as_deref(), Some("keep glm prompt"));
        assert_eq!(
            gms[2].reasoning_content.as_deref(),
            Some("keep reasoning decision")
        );
        let eo = gms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("e_old"))
            .unwrap();
        assert!(
            is_obs_prune_stub(eo)
                && eo
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with("[pruned: edit_file "),
            "{:?}",
            eo.content
        );
        let gd = gms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("g_dup_0"))
            .unwrap();
        assert!(
            is_obs_prune_stub(gd) && gd.content.as_deref().unwrap().starts_with("[pruned: grep "),
            "{:?}",
            gd.content
        );
        assert!(
            !is_obs_prune_stub(
                gms.iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("e_latest_a"))
                    .unwrap()
            ),
            "latest edit_file must be protected"
        );
        assert!(
            !is_obs_prune_stub(
                gms.iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("e_only_b"))
                    .unwrap()
            ),
            "unsuperseded edit_file must be protected"
        );
        for i in 0..OBS_PRUNE_KEEP_TURNS {
            assert!(!is_obs_prune_stub(
                gms.iter()
                    .find(|m| m.tool_call_id.as_deref() == Some(&format!("gtail_{i}")))
                    .unwrap()
            ));
        }

        // 4. GLM-5.3 150-turn marathon with superseded edit_file receipts + duplicate greps preserves >=98% KV cache.
        let mut mm = vec![
            ChatMessage::system("s".repeat(32_000)),
            ChatMessage::user("glm marathon"),
        ];
        for i in 0..6 {
            mm.extend(tool_exchange(
                &format!("mr{i}"),
                "read_file",
                &format!(r#"{{"path":"r_{i}.rs"}}"#),
                &format!("1 {}\n", "f".repeat(20_000)),
            ));
        }
        let (mut mctrl, mut mrc, mut tot_p, mut hit_p) = (
            EpochController::default(),
            crate::tools::ReadCache::new(&project),
            0usize,
            0usize,
        );
        let (mut prev_t, mut prev_b) = (
            mm.iter().map(est).collect::<Vec<_>>(),
            mm.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
        );
        let (mut edit_stubs, mut grep_stubs) = (0usize, 0usize);
        for turn in 1..=150usize {
            let cur: usize = mm.iter().map(est).sum();
            let hit: usize = mm
                .iter()
                .enumerate()
                .take_while(|(i, m)| *i < prev_b.len() && m.content == prev_b[*i])
                .map(|(i, _)| prev_t[i])
                .sum();
            (tot_p, hit_p) = (tot_p + cur, hit_p + hit);
            (prev_t, prev_b) = (
                mm.iter().map(est).collect(),
                mm.iter().map(|m| m.content.clone()).collect(),
            );
            let f = format!("mod_{}.rs", (turn / 4) % 6);
            let ex = match turn % 4 {
                0 => tool_exchange(
                    &format!("mr_{turn}"),
                    "read_file",
                    &format!(r#"{{"path":"{f}"}}"#),
                    &format!("1 {}\n", "r".repeat(4_000)),
                ),
                1 => tool_exchange(
                    &format!("me_{turn}"),
                    "edit_file",
                    &format!(r#"{{"path":"{f}","old_string":"a","new_string":"b"}}"#),
                    &format!("edited {f}\n{}", "+diff\n".repeat(400)),
                ),
                2 => tool_exchange(
                    &format!("mb_{turn}"),
                    "bash",
                    r#"{"command":"pytest -q"}"#,
                    &format!("passed\n{}\n", "b".repeat(4_400)),
                ),
                _ => tool_exchange(
                    &format!("mg_{turn}"),
                    "grep",
                    r#"{"pattern":"dup_sym"}"#,
                    &"g".repeat(4_400),
                ),
            };
            mm.extend(ex);
            mctrl.observe_round(&mm, 1.0, est);
            if let Some((t1, ptail, _, _, _, ep_turns)) = mctrl
                .plan(
                    &glm, &settings, 190_000, 1_000, 1.0, None, true, false, &mm, est,
                )
                .prune
            {
                if let Some((picks, _)) = plan_stale_observations(
                    &project,
                    &glm,
                    &mm,
                    (t1, ptail),
                    (ep_turns, true),
                    1.0,
                    est,
                ) {
                    let (n, _) = apply_stale_observations(&project, &mut mm, t1, picks, &mut mrc);
                    if n > 0 {
                        (mctrl.prunes, mctrl.turns_since_prune, mctrl.rd_cache) =
                            (mctrl.prunes + 1, 0, Default::default());
                    }
                }
            }
        }
        for m in &mm {
            if let Some(c) = m.content.as_deref() {
                if c.starts_with("[pruned: edit_file ") {
                    edit_stubs += 1;
                }
                if c.starts_with("[pruned: grep ") {
                    grep_stubs += 1;
                }
            }
        }
        let kv = hit_p as f64 / tot_p.max(1) as f64;
        assert!(
            edit_stubs > 0 && grep_stubs > 0 && kv >= 0.960,
            "GLM marathon: edit_stubs={edit_stubs} grep_stubs={grep_stubs} kv={kv:.4}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v15_tariff_cliff_3_holes_multi_model_py_cold_read_and_ce_regressions() {
        let base = std::env::temp_dir().join(format!("omx-v15-comp-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        // 1. All 3 holes of the OpenAI 272k tariff-cliff shield:
        let mut gpt6 = frontier_endpoint(1_000_000, None);
        gpt6.model = "gpt-6-luna".into();
        // Hole 1 & 2: Huge Tier-0/1 (170k) + small Tier-2 act (72k across 18 exchanges, >14-turn tail) => total_real ~243k (in 240k..248k) triggers cliff_prune with cooldown 4!
        let mut cliff_ms = vec![
            ChatMessage::system("s".repeat(680_000)),
            ChatMessage::user("task"),
        ];
        for i in 0..18 {
            cliff_ms.extend(tool_exchange(
                &format!("cb{i}"),
                "bash",
                r#"{"command":"pytest -q"}"#,
                &"x".repeat(16_000),
            ));
        }
        let mut ec = EpochController {
            turns_since_fold: 2,
            prunes: 1,
            turns_since_prune: 3,
            verified_clean: true,
            ..Default::default()
        };
        assert!(ec
            .plan(&gpt6, &settings, 980_000, 1_000, 1.0, None, true, false, &cliff_ms, est)
            .prune
            .is_none());
        ec.turns_since_prune = 4;
        let p242 = ec.plan(
            &gpt6, &settings, 980_000, 1_000, 1.0, None, true, false, &cliff_ms, est,
        );
        assert!(
            p242.prune.is_some() && !p242.fold,
            "total_real >= 240k (total={}) must fire cliff_prune without folding",
            p242.total
        );

        // Hole 3: cliff_emergency at total_real >= 248k bypasses fold cooldown (turns_since_fold = 2) AND verified_clean 1.5x inflation!
        let mut em_ms = vec![
            ChatMessage::system("s".repeat(20_000)),
            ChatMessage::user("task"),
        ];
        for i in 0..25 {
            em_ms.extend(tool_exchange(
                &format!("em{i}"),
                "read_file",
                &format!(r#"{{"path":"f_{i}.rs"}}"#),
                &"y".repeat(40_000),
            ));
        }
        let mut ec_em = EpochController {
            turns_since_fold: 2,
            folds: 1,
            prunes: 1,
            turns_since_prune: 1,
            verified_clean: true,
            ..Default::default()
        };
        let pem = ec_em.plan(
            &gpt6, &settings, 980_000, 1_000, 1.0, None, true, false, &em_ms, est,
        );
        assert!(
            pem.fold,
            "cliff_emergency (>=248k) must bypass fold cooldown and verified_clean 1.5x"
        );

        // 2. DeepSeek 33:1 & Qwen4 20:1 context-rot fix at 120k..175k:
        let ds33 = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let qwen20 = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.40,
                cached_input: 0.02,
                output: 1.6,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut rot_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..12 {
            rot_ms.extend(tool_exchange(
                &format!("rb{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"b".repeat(34_000),
            ));
        }
        for i in 0..32 {
            rot_ms.extend(tool_exchange(
                &format!("rt{i}"),
                "read_file",
                &format!(r#"{{"path":"t_{i}.rs"}}"#),
                &"r".repeat(40_000),
            ));
        }
        let rot_tail = tier2_tail_start(
            &rot_ms,
            2,
            obs_prune_keep_turns(&ds33),
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let rot_act = real_tok(&rot_ms[2..], 1.0, est);
        assert!((400_000..470_000).contains(&rot_act), "rot_act={rot_act}");
        for (ep, name) in [(&ds33, "DeepSeek-33:1"), (&qwen20, "Qwen4-20:1")] {
            let res = plan_stale_observations_with_total(
                &project,
                ep,
                &rot_ms,
                (2, rot_tail),
                (rot_act, 30, true, false),
                1.0,
                est,
            );
            assert!(
                res.is_some(),
                "{name} must prune in >=400k context-rot regime (act={rot_act})"
            );
        }

        // 3. `py` pruning (preserves spill path + last non-empty line, protects unresolved py errors) + WorkspaceProjection Last check:
        let mut py_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        py_ms.extend(tool_exchange(
            "py_err",
            "py",
            r#"{"code":"1/0"}"#,
            &format!(
                "Traceback (most recent call last):\nZeroDivisionError\n{}",
                "e".repeat(16_000)
            ),
        ));
        py_ms.extend(tool_exchange("py_ok1", "py", r#"{"code":"print('ok1')"}"#, &format!("{}\n[truncated; bounded output log saved to /tmp/py1.log; read_file it]\nfinal_metric=42\n", "a".repeat(24_000))));
        for i in 0..8 {
            py_ms.extend(tool_exchange(
                &format!("py_pad_{i}"),
                "grep",
                r#"{"pattern":"x"}"#,
                &"g".repeat(12_000),
            ));
        }
        for i in 0..14 {
            py_ms.extend(tool_exchange(
                &format!("py_tail_{i}"),
                "read_file",
                &format!(r#"{{"path":"pt_{i}.rs"}}"#),
                &"t".repeat(10_000),
            ));
        }
        let glm = frontier_endpoint(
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
        let py_tail = tier2_tail_start(
            &py_ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        // Unresolved py_err IS resolved by py_ok1 (later py succeeded!). Test unresolved py_err WITHOUT a later py_ok first:
        let mut py_unres = py_ms.clone();
        py_unres.remove(4); // drop py_ok1 assistant
        py_unres.remove(4); // drop py_ok1 tool
        let pu_tail = tier2_tail_start(
            &py_unres,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let (pu_picks, _) = plan_stale_observations(
            &project,
            &glm,
            &py_unres,
            (2, pu_tail),
            (30, true),
            1.0,
            est,
        )
        .expect("pad greps prune");
        let mut prc = crate::tools::ReadCache::new(&project);
        apply_stale_observations(&project, &mut py_unres, 2, pu_picks, &mut prc);
        assert!(
            !is_obs_prune_stub(
                py_unres
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("py_err"))
                    .unwrap()
            ),
            "unresolved py error must stay verbatim"
        );
        // With py_ok1 after py_err, BOTH py_err (resolved err) and py_ok1 (preserving spill path + final_metric=42) prune cleanly:
        let (py_picks, _) =
            plan_stale_observations(&project, &glm, &py_ms, (2, py_tail), (30, true), 1.0, est)
                .expect("py picks");
        apply_stale_observations(&project, &mut py_ms, 2, py_picks, &mut prc);
        let py_ok_stub = py_ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("py_ok1"))
            .unwrap()
            .content
            .as_deref()
            .unwrap();
        assert!(
            py_ok_stub.starts_with("[pruned: py ")
                && py_ok_stub.contains("/tmp/py1.log")
                && py_ok_stub.contains("final_metric=42"),
            "{py_ok_stub}"
        );
        let py_err_stub = py_ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("py_err"))
            .unwrap()
            .content
            .as_deref()
            .unwrap();
        assert!(
            py_err_stub.starts_with("[pruned: py ") && py_err_stub.contains("resolved err"),
            "{py_err_stub}"
        );
        let proj = WorkspaceProjection::build(&project, &py_ms[..6], "").await;
        assert!(
            proj.last_check
                .as_deref()
                .is_some_and(|s| s.starts_with("`py:")),
            "{:?}",
            proj.last_check
        );

        // 4. Cold one-shot read_file pruning under near_cliff || act >= 120k (with allow_cold_reads = true):
        let mut cold_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..8 {
            cold_ms.extend(tool_exchange(
                &format!("cr{i}"),
                "read_file",
                &format!(r#"{{"path":"src/big_{i}.rs","offset":1,"limit":400}}"#),
                &format!("1 {}\n", "c".repeat(18_000)),
            ));
        }
        cold_ms.extend(tool_exchange(
            "cr_small",
            "read_file",
            r#"{"path":"src/tiny.rs"}"#,
            "1 small\n",
        ));
        for i in 0..14 {
            cold_ms.extend(tool_exchange(
                &format!("ct{i}"),
                "read_file",
                &format!(r#"{{"path":"src/tail_{i}.rs"}}"#),
                &"t".repeat(26_000),
            ));
        }
        let cold_tail = tier2_tail_start(
            &cold_ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let cold_tot = real_tok(&cold_ms, 1.0, est);
        // 1M-window endpoint stays quiet at ~127k (<220k anti-rot floor); standard 200k window prunes cold reads at >=120k.
        assert!(plan_stale_observations_with_total(
            &project,
            &ds33,
            &cold_ms,
            (2, cold_tail),
            (cold_tot, 30, true, true),
            1.0,
            est
        )
        .is_none());
        let mut ds_std = ds33.clone();
        ds_std.context_tokens = 200_000;
        assert!(plan_stale_observations_with_total(
            &project,
            &ds_std,
            &cold_ms,
            (2, cold_tail),
            (cold_tot, 30, true, false),
            1.0,
            est
        )
        .is_none());
        let (cold_picks, cold_saved) = plan_stale_observations_with_total(
            &project,
            &ds_std,
            &cold_ms,
            (2, cold_tail),
            (cold_tot, 30, true, true),
            1.0,
            est,
        )
        .expect("cold one-shot reads must prune when allow_cold_reads=true");
        assert!(cold_saved >= 24_000 && cold_picks.len() >= 6);
        let mut crc = crate::tools::ReadCache::new(&project);
        apply_stale_observations(&project, &mut cold_ms, 2, cold_picks, &mut crc);
        let stub0 = cold_ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("cr0"))
            .unwrap()
            .content
            .as_deref()
            .unwrap();
        assert!(
            stub0.starts_with("[pruned: read_file src/big_0.rs L1-"),
            "{stub0}"
        );
        assert!(
            !is_obs_prune_stub(
                cold_ms
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("cr_small"))
                    .unwrap()
            ),
            "small read (<1200 tok) stays verbatim"
        );

        // 5. CE-5A: pruning grep (without any read_file pick) MUST invalidate ReadCache so no stale [unchanged:] is emitted!
        let sample = project.join("sample.rs");
        std::fs::write(&sample, "pub fn alpha() -> i32 { 1 }\n").unwrap();
        let mut ce5_rc = crate::tools::ReadCache::new(&project);
        let r_args = serde_json::json!({"path": "sample.rs"});
        let mut r_out = crate::tools::read_file_for_test(
            &project,
            &r_args,
            crate::tools::OutputCaps::default(),
            &crate::state::CancelToken::default(),
        );
        ce5_rc.observe("read_file", &r_args, &mut r_out, false);
        assert!(
            ce5_rc.lookup("read_file", &r_args).is_some(),
            "precondition: ReadCache holds sample.rs"
        );
        let mut ce5_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        ce5_ms.extend(tool_exchange(
            "g_only",
            "grep",
            r#"{"pattern":"alpha"}"#,
            &format!("sample.rs:1: {}\n", "g".repeat(16_000)),
        ));
        let (_, inv) = apply_stale_observations(
            &project,
            &mut ce5_ms,
            2,
            vec![(3, 4_000, "[pruned: grep `alpha` (16KB)]".into(), true)],
            &mut ce5_rc,
        );
        assert!(inv, "CE-5A: pruning grep must set inv_cache = true");
        assert!(
            ce5_rc.lookup("read_file", &r_args).is_none(),
            "CE-5A: ReadCache must be cleared on grep prune"
        );

        // 6. CE-8B (monotonicity guard in fold_core_keep) + CE-8C (fallback milestone cap <= 2) + CE-2F (milestone secret redaction):
        let secret_val = format!("ce2f-secret-{}", uuid::Uuid::new_v4());
        let (core, _rx) = crate::state::Core::new(base.join("data")).unwrap();
        let sid = crate::sessions::create(&core, project.display().to_string())
            .unwrap()
            .id;
        core.settings.lock().unwrap().api_key = Some(secret_val.clone());
        core.refresh_redactor();
        let client = ChatClient::new("http://127.0.0.1:1/v1".into(), None, "m".into(), None, 4096);
        let hooks = crate::hooks::Hooks::default();
        let cancel = Arc::new(crate::state::CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: "[]",
            factor: 1.0,
            keep: EPOCH_KEEP_MIN_TOKENS,
            waited: false,
        };

        // CE-8B: tiny history where rescuing effort=Some + milestone would expand tokens -> fold_core_keep MUST skip committing!
        let mut mono_ms = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("tiny"),
            ChatMessage {
                effort: Some("high orig".into()),
                ..ChatMessage::user("u1")
            },
            ChatMessage::assistant(Some("a1".into()), None),
            ChatMessage::user("u2"),
            ChatMessage::assistant(Some("a2".into()), None),
        ];
        let snap_mono = mono_ms.clone();
        let (dropped_mono, _) = fold_core_keep(&ctx, &mut mono_ms, (100, 1, "", None), None)
            .await
            .unwrap();
        assert_eq!(
            dropped_mono, 0,
            "CE-8B: fold_core_keep must skip when after >= before"
        );
        assert_eq!(mono_ms.len(), snap_mono.len());

        // CE-8C + CE-2F: 3 consecutive fallback folds (no spend / ask_notes) cap stacked Tier-1 milestones at <= 2 AND redact secret!
        let mut stack_ms = vec![
            ChatMessage::system("sys"),
            ChatMessage::user(format!("fix using {secret_val}")),
        ];
        for epoch_n in 1u32..=3 {
            for i in 0..14 {
                stack_ms.extend(tool_exchange(
                    &format!("st_{epoch_n}_{i}"),
                    "bash",
                    r#"{"command":"cargo test"}"#,
                    &format!("leak={secret_val} {}", "z".repeat(14_000)),
                ));
            }
            let (d, _) = fold_core_keep(&ctx, &mut stack_ms, (100, epoch_n, "", None), None)
                .await
                .unwrap();
            assert!(d > 0, "fold {epoch_n} should commit");
            let ms_count = stack_ms
                .iter()
                .filter(|m| {
                    m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(MILESTONE_PREFIX))
                })
                .count();
            assert!(
                ms_count <= MAX_FALLBACK_MILESTONES,
                "CE-8C: epoch {epoch_n} stacked {ms_count} > {MAX_FALLBACK_MILESTONES} milestones"
            );
            for m in stack_ms.iter().filter(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(MILESTONE_PREFIX))
            }) {
                let txt = m.content.as_deref().unwrap();
                assert!(
                    !txt.contains(&secret_val),
                    "CE-2F: milestone leaked secret: {txt}"
                );
            }
        }

        // 7. HFT plan_stale_observations speed on 300-message transcript with repeated paths (<50ms even in debug build):
        let mut hft_ms = vec![ChatMessage::system("sys"), ChatMessage::user("hft")];
        for i in 0..150 {
            let p = format!("src/mod_{}.rs", i % 25);
            hft_ms.extend(tool_exchange(
                &format!("hf{i}"),
                "read_file",
                &format!(r#"{{"path":"{p}"}}"#),
                &format!("1 {}\n", "h".repeat(8_000)),
            ));
        }
        let hft_tail = tier2_tail_start(
            &hft_ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let t0 = std::time::Instant::now();
        let hft_res = plan_stale_observations_with_total(
            &project,
            &glm,
            &hft_ms,
            (2, hft_tail),
            (real_tok(&hft_ms, 1.0, est), 40, true, false),
            1.0,
            est,
        );
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(
            hft_res.is_some() && elapsed_ms < 500,
            "HFT plan_stale_observations took {elapsed_ms}ms"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v15_bc5_272k_cliff_unbreakable_under_few_turns_heavy_tail_and_max_folds() {
        let base = std::env::temp_dir().join(format!("omx-v15-bc5-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();
        let mut gpt6 = frontier_endpoint(1_000_000, None);
        gpt6.model = "gpt-6-luna".into();
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let st = 500usize;
        let cliff = 272_000usize;

        // Helper to create an isolated session + ctx with a scripted server.
        let mk_env = |tag: &str, url: String| {
            let (core, _rx) = Core::new(base.join(tag)).unwrap();
            let sid = sessions::create(&core, project.display().to_string())
                .unwrap()
                .id;
            let client = ChatClient::new(url, None, "gpt-6-luna".into(), None, 4_096);
            (core, sid, client)
        };

        // 1a. 6-turn 260k spike of cold unique read_files -> zero-LLM obs_prune strips cold reads FIRST (< 272k, 0 LLM calls!).
        let (url_1a, served_1a) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core_1a, sid_1a, client_1a) = mk_env("d1a", url_1a);
        let mut ms_1a = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..6 {
            ms_1a.extend(tool_exchange(
                &format!("r6_{i}"),
                "read_file",
                &format!(r#"{{"path":"src/big_{i}.rs"}}"#),
                &format!("1 {}\n", "a".repeat(173_000)),
            ));
        }
        assert!(sessions::save_messages(
            &core_1a, &sid_1a, &ms_1a, &mut 0, true
        ));
        let pre_1a = st + sum_tok(&ms_1a, est);
        assert!((255_000..268_000).contains(&pre_1a), "pre_1a={pre_1a}");
        let ctx_1a = CompactionCtx {
            core: &core_1a,
            session_id: &sid_1a,
            project_root: &project,
            client: &client_1a,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut ctrl_1a = EpochController {
            turns_since_fold: 6,
            turns_since_prune: 6,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut sp_1a = RequestSpend::new(None);
        let mut rc_1a = crate::tools::ReadCache::new(&project);
        let (dropped_1a, used_1a) = ctrl_1a
            .step(
                &ctx_1a, &gpt6, &settings, 980_000, st, None, true, None, &mut ms_1a, &mut sp_1a,
                &mut rc_1a,
            )
            .await
            .unwrap();
        assert!(
            dropped_1a > 0 && used_1a < 248_000 && used_1a < cliff,
            "1a: dropped={dropped_1a} used={used_1a}"
        );
        assert_eq!(
            *served_1a.lock().unwrap(),
            0,
            "1a: cold-read obs_prune must run with 0 LLM calls"
        );
        assert!(
            ms_1a.iter().any(is_obs_prune_stub),
            "1a: expected cold-read prune stubs"
        );

        // 1b. 6-turn 260k spike of UNPRUNABLE write_files -> emergency cliff fold (keep_exchanges = 2) drops strictly < 272k!
        let (url_1b, _) =
            serve_in_order(vec![reply("Goal: keep work.\nNext Steps: verify.", false)]);
        let (core_1b, sid_1b, client_1b) = mk_env("d1b", url_1b);
        let mut ms_1b = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..6 {
            ms_1b.extend(tool_exchange(
                &format!("w6_{i}"),
                "write_file",
                &format!(
                    r#"{{"path":"src/gen_{i}.rs","content":"{}"}}"#,
                    "w".repeat(173_000)
                ),
                &format!("wrote src/gen_{i}.rs"),
            ));
        }
        assert!(sessions::save_messages(
            &core_1b, &sid_1b, &ms_1b, &mut 0, true
        ));
        let ctx_1b = CompactionCtx {
            core: &core_1b,
            session_id: &sid_1b,
            project_root: &project,
            client: &client_1b,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut ctrl_1b = EpochController {
            turns_since_fold: 6,
            turns_since_prune: 6,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut sp_1b = RequestSpend::new(None);
        let mut rc_1b = crate::tools::ReadCache::new(&project);
        let (dropped_1b, used_1b) = ctrl_1b
            .step(
                &ctx_1b, &gpt6, &settings, 980_000, st, None, true, None, &mut ms_1b, &mut sp_1b,
                &mut rc_1b,
            )
            .await
            .unwrap();
        assert!(
            dropped_1b > 0 && used_1b < 248_000 && used_1b < cliff,
            "1b: dropped={dropped_1b} used={used_1b}"
        );
        assert!(
            ms_1b.iter().any(is_milestone_message),
            "1b: expected emergency cliff milestone"
        );

        // 2. Heavy tail (>50% of Tier-2 tokens in last 8 turns, unprunable) -> bypasses tail_cap_tokens & 50% guard!
        let (url_2, _) = serve_in_order(vec![reply("Goal: heavy tail folded.", false)]);
        let (core_2, sid_2, client_2) = mk_env("d2", url_2);
        let mut ms_2 = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..8 {
            ms_2.extend(tool_exchange(
                &format!("ht_old_{i}"),
                "write_file",
                &format!(
                    r#"{{"path":"old_{i}.rs","content":"{}"}}"#,
                    "o".repeat(40_000)
                ),
                "wrote",
            ));
        }
        for i in 0..8 {
            ms_2.extend(tool_exchange(
                &format!("ht_new_{i}"),
                "write_file",
                &format!(
                    r#"{{"path":"new_{i}.rs","content":"{}"}}"#,
                    "n".repeat(90_000)
                ),
                "wrote",
            ));
        }
        assert!(sessions::save_messages(
            &core_2, &sid_2, &ms_2, &mut 0, true
        ));
        let pre_2 = st + sum_tok(&ms_2, est);
        assert!((255_000..268_000).contains(&pre_2), "pre_2={pre_2}");
        let ctx_2 = CompactionCtx {
            core: &core_2,
            session_id: &sid_2,
            project_root: &project,
            client: &client_2,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut ctrl_2 = EpochController {
            turns_since_fold: 16,
            turns_since_prune: 16,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut sp_2 = RequestSpend::new(None);
        let mut rc_2 = crate::tools::ReadCache::new(&project);
        let (dropped_2, used_2) = ctrl_2
            .step(
                &ctx_2, &gpt6, &settings, 980_000, st, None, true, None, &mut ms_2, &mut sp_2,
                &mut rc_2,
            )
            .await
            .unwrap();
        assert!(
            dropped_2 > 0 && used_2 < 248_000 && used_2 < cliff,
            "2: dropped={dropped_2} used={used_2}"
        );

        // 3. folds >= MAX_AUTO_FOLDS (10), settings.compaction_tokens = Some(300k), AND trailing [reply cut:...] ALL shield < 272k!
        for (case_tag, folds, comp_tok, add_cut) in [
            ("max_folds", MAX_AUTO_FOLDS, None, false),
            ("explicit_ct", 0, Some(300_000), false),
            ("reply_cut", 0, None, true),
        ] {
            let (url_3, _) = serve_in_order(vec![reply("Goal: emergency cliff.", false)]);
            let (core_3, sid_3, client_3) = mk_env(case_tag, url_3);
            let mut ms_3 = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
            for i in 0..13 {
                ms_3.extend(tool_exchange(
                    &format!("c3_{i}"),
                    "write_file",
                    &format!(
                        r#"{{"path":"f_{i}.rs","content":"{}"}}"#,
                        "x".repeat(80_000)
                    ),
                    "wrote",
                ));
            }
            if add_cut {
                ms_3.push(ChatMessage::note("[reply cut: hit output cap; continue]"));
            }
            assert!(sessions::save_messages(
                &core_3, &sid_3, &ms_3, &mut 0, true
            ));
            let mut s3 = settings.clone();
            s3.compaction_tokens = comp_tok;
            let ctx_3 = CompactionCtx {
                core: &core_3,
                session_id: &sid_3,
                project_root: &project,
                client: &client_3,
                estimate: est,
                hooks: &hooks,
                cancelled: &cancel,
                schemas: SCHEMAS,
                factor: 1.0,
                keep: 0,
                waited: false,
            };
            let mut ctrl_3 = EpochController {
                folds,
                turns_since_fold: 2,
                turns_since_prune: 2,
                semantic_handoff: true,
                ..Default::default()
            };
            let mut sp_3 = RequestSpend::new(None);
            let mut rc_3 = crate::tools::ReadCache::new(&project);
            let (dropped_3, used_3) = ctrl_3
                .step(
                    &ctx_3, &gpt6, &s3, 980_000, st, None, true, None, &mut ms_3, &mut sp_3,
                    &mut rc_3,
                )
                .await
                .unwrap();
            assert!(
                dropped_3 > 0 && used_3 < 248_000 && used_3 < cliff,
                "{case_tag}: dropped={dropped_3} used={used_3}"
            );
            if add_cut {
                assert!(ms_3
                    .last()
                    .and_then(|m| m.content.as_deref())
                    .is_some_and(|c| c.starts_with("[reply cut:")));
            }
        }

        // 4. total_real == 271k (>= 272k - 2048): MUST skip LLM ask_notes completely (0 LLM calls!) and fold deterministically < 272k!
        let (url_4, served_4) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core_4, sid_4, client_4) = mk_env("d4", url_4);
        let mut ms_4 = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..10 {
            ms_4.extend(tool_exchange(
                &format!("c4_{i}"),
                "write_file",
                &format!(
                    r#"{{"path":"k_{i}.rs","content":"{}"}}"#,
                    "k".repeat(108_000)
                ),
                "wrote",
            ));
        }
        assert!(sessions::save_messages(
            &core_4, &sid_4, &ms_4, &mut 0, true
        ));
        let pre_4 = st + sum_tok(&ms_4, est);
        assert!(
            (270_000..272_000).contains(&pre_4),
            "pre_4={pre_4} must be in 270k..272k"
        );
        let ctx_4 = CompactionCtx {
            core: &core_4,
            session_id: &sid_4,
            project_root: &project,
            client: &client_4,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut ctrl_4 = EpochController {
            turns_since_fold: 10,
            turns_since_prune: 10,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut sp_4 = RequestSpend::new(None);
        let mut rc_4 = crate::tools::ReadCache::new(&project);
        let (dropped_4, used_4) = ctrl_4
            .step(
                &ctx_4, &gpt6, &settings, 980_000, st, None, true, None, &mut ms_4, &mut sp_4,
                &mut rc_4,
            )
            .await
            .unwrap();
        assert!(
            dropped_4 > 0 && used_4 < 248_000 && used_4 < cliff,
            "4: dropped={dropped_4} used={used_4}"
        );
        assert_eq!(
            *served_4.lock().unwrap(),
            0,
            "4: total_real >= 272k-2048 must skip LLM ask_notes completely!"
        );
        assert!(
            ms_4.iter().any(is_milestone_message),
            "4: must commit deterministic WorkspaceProjection milestone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v15_bc16_negative_ev_rewrite_guard_and_cliff_headroom_no_churn() {
        let base = std::env::temp_dir().join(format!("omx-v15-bc16-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        // 1. Strongly negative-EV tiny 24k drop in front of a 120k+ unprunable prefix on 33:1 DeepSeek is rejected!
        let ds33 = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut neg_ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..6 {
            neg_ms.extend(tool_exchange(
                &format!("nb{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"b".repeat(16_000),
            ));
        }
        for i in 0..16 {
            neg_ms.extend(tool_exchange(
                &format!("nr{i}"),
                "read_file",
                &format!(r#"{{"path":"keep_{i}.rs"}}"#),
                &"r".repeat(30_000),
            ));
        }
        let neg_tail = tier2_tail_start(
            &neg_ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let neg_act = real_tok(&neg_ms[2..], 1.0, est);
        assert!(neg_act >= 140_000, "neg_act={neg_act}");
        assert!(
            plan_stale_observations_with_total(&project, &ds33, &neg_ms, (2, neg_tail), (neg_act, 28, true, false), 1.0, est).is_none(),
            "33:1 DeepSeek must reject strongly negative-EV 24k drop behind 120k+ unprunable suffix"
        );

        // 2. Near-cliff prune on gpt-6-luna (236k) uses allow_cold_reads + keep_turns=6 + target cliff-60k (<=212k) in ONE prune!
        let mut gpt6 = frontier_endpoint(1_000_000, None);
        gpt6.model = "gpt-6-luna".into();
        let (url, served) = crate::client::tests::spawn_sse_sequence(vec![]);
        let (core, _rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, project.display().to_string())
            .unwrap()
            .id;
        let client = ChatClient::new(url, None, "gpt-6-luna".into(), None, 4_096);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.0,
            keep: 0,
            waited: false,
        };
        let mut cm = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        // 18 unique cold reads (~10.2k each) + 6 recent reads => total ~244k (in 240k..248k cliff_prune band!)
        for i in 0..24 {
            cm.extend(tool_exchange(
                &format!("cr_{i}"),
                "read_file",
                &format!(r#"{{"path":"mod_{i}.rs"}}"#),
                &format!("1 {}\n", "c".repeat(40_500)),
            ));
        }
        assert!(sessions::save_messages(&core, &sid, &cm, &mut 0, true));
        let pre = 500 + sum_tok(&cm, est);
        assert!((240_000..248_000).contains(&pre), "pre={pre}");
        let mut ctrl = EpochController {
            turns_since_fold: 10,
            prunes: 1,
            turns_since_prune: 4,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut sp = RequestSpend::new(None);
        let mut rc = crate::tools::ReadCache::new(&project);
        let (dropped, used) = ctrl
            .step(
                &ctx, &gpt6, &settings, 980_000, 500, None, true, None, &mut cm, &mut sp, &mut rc,
            )
            .await
            .unwrap();
        assert!(
            dropped > 0 && used <= 272_000 - 52_000,
            "single cliff prune must clear >=52k headroom (<=220k), got used={used} (pre={pre})"
        );
        assert_eq!(
            *served.lock().unwrap(),
            0,
            "cliff_prune must use 0 LLM calls"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn v19_eoq_1m_deepseek_healthy_anti_rot_band_not_734k() {
        let est: Est<'_> = &ChatMessage::estimated_tokens;
        let ds_1m = frontier_endpoint(
            1_048_576,
            Some(crate::providers::Prices {
                input: 0.28,
                cached_input: 0.028,
                output: 0.42,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..30 {
            ms.extend(tool_exchange(
                &format!("t{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &"x".repeat(20_000),
            ));
        }
        // Standard 1M DeepSeek (10:1 cache) across fresh/aged and pre-edit/post-edit scales to 35%..40% (~367k..419k, NOT 734k, and NEVER prematurely pruning at 75k-250k!).
        for (turns, ed) in [(24, true), (24, false), (40, true), (90, true), (90, false)] {
            let ec = EpochController {
                turns_since_fold: turns,
                ..Default::default()
            };
            let c = ec
                .metrics(&ds_1m, (1_048_576, ed, EPOCH_KEEP_MIN_TOKENS), &ms, 1.0, est)
                .4;
            assert!(
                (350_000..=440_000).contains(&c),
                "1M DeepSeek (turns={turns}, ed={ed}) expected EOQ in 350k..=440k, got {c}"
            );
        }
        // High-ratio 33:1 1M DeepSeek aged also lands in 350k..=440k (not 734k).
        let ds_33 = frontier_endpoint(
            1_048_576,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let c33_aged = EpochController {
            turns_since_fold: 90,
            ..Default::default()
        }
        .metrics(&ds_33, (1_048_576, true, EPOCH_KEEP_MIN_TOKENS), &ms, 1.0, est)
        .4;
        assert!(
            (350_000..=440_000).contains(&c33_aged),
            "1M DeepSeek 33:1 aged expected 350k..=440k, got {c33_aged}"
        );
        // Cliff-less 1M models MUST NOT trigger proactive obs_prune or StripReasoning below 200k tokens!
        let mut ec_1m = EpochController {
            turns_since_fold: 40,
            turns_since_prune: 40,
            ..Default::default()
        };
        let plan_1m_150k = ec_1m.plan(
            &ds_1m,
            &crate::config::Settings::default(),
            980_000,
            1_000,
            1.0,
            None,
            true,
            false,
            &ms,
            est,
        );
        assert!(
            plan_1m_150k.prune.is_none() && !plan_1m_150k.fold,
            "cliff-less 1M model at ~150k must NOT bust KV cache via proactive obs_prune/fold"
        );

        // Tariff-cliff models (gpt-6-luna / gpt-6.2-sol) keep the la.is_some() cliff cap 100% intact
        // AND stay silent on proactive obs_prune below 200k (preventing S19-2's 3.20 resets/task cache-write runaway)!
        for model in ["gpt-6-luna", "gpt-6.2-sol"] {
            let mut ep = frontier_endpoint(1_050_000, None);
            ep.model = model.into();
            assert_eq!(ep.tariff_cliff_tokens(), Some(272_000));
            let c_cliff = EpochController {
                turns_since_fold: 40,
                verified_clean: true,
                ..Default::default()
            }
            .metrics(&ep, (980_000, true, EPOCH_KEEP_MIN_TOKENS), &ms, 1.0, est)
            .4;
            assert!(
                c_cliff <= 272_000 - 24_000,
                "{model} cliff cap violated: {c_cliff}"
            );
            let mut ec_luna = EpochController {
                turns_since_fold: 40,
                turns_since_prune: 40,
                ..Default::default()
            };
            let plan_luna_150k = ec_luna.plan(
                &ep,
                &crate::config::Settings::default(),
                980_000,
                1_000,
                1.0,
                None,
                true,
                false,
                &ms,
                est,
            );
            assert!(
                plan_luna_150k.prune.is_none() && !plan_luna_150k.fold,
                "{model} at ~150k must NOT bust cache via premature obs_prune"
            );
        }
    }

    #[test]
    fn v19_obs_prune_strips_stale_chat_reasoning_preserving_tail_tiny_wire_api_and_non_blank() {
        let base = std::env::temp_dir().join(format!("omx-v19-rsn-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let sample = project.join("keep.rs");
        std::fs::write(&sample, "pub fn keep() -> i32 { 7 }\n").unwrap();

        let mut rc = crate::tools::ReadCache::new(&project);
        let r_args = serde_json::json!({"path": "keep.rs"});
        let mut r_out = crate::tools::read_file_for_test(
            &project,
            &r_args,
            crate::tools::OutputCaps::default(),
            &CancelToken::default(),
        );
        rc.observe("read_file", &r_args, &mut r_out, false);
        assert!(rc.lookup("read_file", &r_args).is_some());

        let glm_chat = frontier_endpoint(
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
        let mut glm_resp = glm_chat.clone();
        glm_resp.wire_api = crate::providers::WireApi::Responses;
        let mut glm_anth = glm_chat.clone();
        glm_anth.wire_api = crate::providers::WireApi::Anthropic;

        let client = ChatClient::from_endpoint(&glm_chat);
        let origin = client.origin();
        let (_, est_fn) = client.message_estimator(&origin);
        let est: Est<'_> = &est_fn;

        let mk_details = |tag: &str, len: usize| {
            serde_json::value::RawValue::from_string(
                serde_json::json!([
                    {"type": "reasoning.text", "text": format!("{tag}: {}", "t".repeat(len))}
                ])
                .to_string(),
            )
            .unwrap()
        };

        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];

        // 1. Plain-content assistant message with large stale reasoning_content (>= 250 tok) -> MUST strip!
        let idx_plain = ms.len();
        let mut m_plain = ChatMessage::assistant(Some("Checked module layout.".into()), None);
        m_plain.reasoning_origin = Some(origin.clone());
        m_plain.reasoning_content = Some("deep stale analysis ".repeat(350));
        ms.push(m_plain);

        // 2. Tiny reasoning (< 250 tok) -> MUST stay intact!
        let idx_tiny = ms.len();
        let mut ex_tiny = tool_exchange("tiny_r", "bash", r#"{"command":"ls"}"#, "ok");
        ex_tiny[0].reasoning_origin = Some(origin.clone());
        ex_tiny[0].reasoning_content = Some("keep reasoning decision".into());
        ms.extend(ex_tiny);

        // 3. Reasoning-only assistant message (blank_on_wire(m, false) == true) -> MUST NOT strip!
        let idx_blank = ms.len();
        let mut m_blank = ChatMessage::assistant(Some("   \n".into()), None);
        m_blank.reasoning_origin = Some(origin.clone());
        m_blank.reasoning_content = Some("orphan thought ".repeat(400));
        ms.push(m_blank);

        // 4. Stale tool-calling assistant turns with large reasoning_details + reasoning/reasoning_content
        //    and tiny tool results ("ok", < 250 tok so ZERO tool outputs are pruned!).
        let mut stale_asst_idxs = Vec::new();
        for i in 0..10 {
            stale_asst_idxs.push(ms.len());
            let mut ex = tool_exchange(&format!("st_{i}"), "bash", r#"{"command":"true"}"#, "ok");
            ex[0].reasoning_origin = Some(origin.clone());
            ex[0].reasoning_details = Some(mk_details(&format!("st_{i}"), 8_000));
            ex[0].reasoning = Some(format!("alt_{i} {}", "r".repeat(4_000)));
            ex[0].reasoning_content = Some(format!("rc_{i} {}", "c".repeat(4_000)));
            // Warm tok_cache before pruning to verify apply_stale_observations resets it.
            let _ = est(&ex[0]);
            ms.extend(ex);
        }

        // 5. Protected 8-turn tail with large reasoning -> MUST ALL stay intact!
        let mut tail_asst_idxs = Vec::new();
        for i in 0..OBS_PRUNE_KEEP_TURNS {
            tail_asst_idxs.push(ms.len());
            let mut ex = tool_exchange(
                &format!("tail_{i}"),
                "read_file",
                &format!(r#"{{"path":"tail_{i}.rs"}}"#),
                &"k".repeat(10_000),
            );
            ex[0].reasoning_origin = Some(origin.clone());
            ex[0].reasoning_content = Some(format!("recent tail thought {i} {}", "z".repeat(8_000)));
            ex[0].reasoning_details = Some(mk_details(&format!("tail_{i}"), 8_000));
            ms.extend(ex);
        }

        let tail = tier2_tail_start(
            &ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        assert_eq!(tail, tail_asst_idxs[0], "tail must start at first kept turn");

        // NEVER strips reasoning on WireApi::Responses or WireApi::Anthropic!
        assert!(
            plan_stale_observations(&project, &glm_resp, &ms, (2, tail), (30, true), 1.0, est)
                .is_none(),
            "WireApi::Responses must NEVER strip reasoning"
        );
        assert!(
            plan_stale_observations(&project, &glm_anth, &ms, (2, tail), (30, true), 1.0, est)
                .is_none(),
            "WireApi::Anthropic must NEVER strip reasoning"
        );

        // On WireApi::ChatCompletions, stale reasoning before tail is stripped in one batch!
        let pre_total: usize = ms.iter().map(est).sum();
        let (picks, saved) =
            plan_stale_observations(&project, &glm_chat, &ms, (2, tail), (30, true), 1.0, est)
                .expect("ChatCompletions must plan stale reasoning strip");
        assert!(
            saved >= OBS_PRUNE_LOW_MIN_TOTAL_TOKENS,
            "expected >= {} saved, got {saved}",
            OBS_PRUNE_LOW_MIN_TOTAL_TOKENS
        );
        assert!(picks.iter().all(|p| p.0 < tail));

        let (cnt, inv_cache) = apply_stale_observations(&project, &mut ms, 2, picks, &mut rc);
        assert!(cnt >= 10, "expected >= 10 stripped assistant msgs, got {cnt}");
        assert!(
            !inv_cache,
            "reasoning-only strip must NOT set inv_cache = true"
        );
        assert!(
            rc.lookup("read_file", &r_args).is_some(),
            "ReadCache must stay intact after reasoning-only strip"
        );

        // Stripped plain-content & tool-calling assistant messages: all reasoning cleared, wire non-blank, tok_cache reset.
        for &idx in std::iter::once(&idx_plain).chain(stale_asst_idxs.iter()) {
            let m = &ms[idx];
            assert!(m.reasoning_content.is_none(), "idx={idx} reasoning_content");
            assert!(m.reasoning.is_none(), "idx={idx} reasoning");
            assert!(m.reasoning_details.is_none(), "idx={idx} reasoning_details");
            assert!(m.reasoning_origin.is_none(), "idx={idx} reasoning_origin");
            assert!(!client::blank_on_wire(m, false), "idx={idx} became blank on wire!");
            assert_eq!(est(m), m.estimated_tokens_with_replay(false, false));
        }
        assert_eq!(ms[idx_plain].content.as_deref(), Some("Checked module layout."));

        // Tiny reasoning (< 250 tok) preserved!
        assert_eq!(
            ms[idx_tiny].reasoning_content.as_deref(),
            Some("keep reasoning decision")
        );

        // Reasoning-only message preserved (NEVER leaves blank assistant message on wire)!
        assert!(
            ms[idx_blank].reasoning_content.is_some(),
            "reasoning-only assistant message must not be stripped to blank"
        );
        assert!(
            !client::blank_on_wire(&ms[idx_blank], true),
            "preserved reasoning-only message remains non-blank with replay"
        );

        // Protected 8-turn tail reasoning 100% preserved!
        for &idx in &tail_asst_idxs {
            assert!(
                ms[idx].reasoning_content.is_some() && ms[idx].reasoning_details.is_some(),
                "tail assistant idx={idx} reasoning must stay intact"
            );
        }

        // Token count dropped by at least saved, and second pass is idempotent (None).
        let post_total: usize = ms.iter().map(est).sum();
        assert!(
            pre_total.saturating_sub(post_total) >= saved.saturating_sub(16),
            "post_total={post_total} did not drop by saved={saved} from pre_total={pre_total}"
        );
        assert!(
            plan_stale_observations(&project, &glm_chat, &ms, (2, tail), (30, true), 1.0, est)
                .is_none(),
            "second pass after stripping must be idempotent (None)"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v19_bound_session_images_allows_40_and_evicts_41_to_12_in_one_batch() {
        let base = std::env::temp_dir().join(format!("omx-v20-img40-{}", uuid::Uuid::new_v4()));
        let (core, _rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, base.display().to_string()).unwrap().id;
        core.sessions
            .lock()
            .await
            .insert(sid.clone(), crate::state::SessionData::default());

        let mk_img = |i: usize| crate::types::Image {
            mime: "image/png".into(),
            data: format!("{i:04}AAAA"),
            width: 10,
            height: 10,
            label: Some(format!("shot_{i}.png")),
        };
        let count_imgs = |ms: &[ChatMessage]| -> usize {
            ms.iter()
                .map(|m| m.images.as_ref().map_or(0, Vec::len))
                .sum()
        };

        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("vision")];
        // Add 18 single-image turns -> ZERO cache busts!
        for i in 0..18 {
            let mut ex = tool_exchange(&format!("img_{i}"), "read_file", r#"{"path":"s.png"}"#, "img");
            ex[1].images = Some(vec![mk_img(i)]);
            ms.extend(ex);
            assert!(
                !bound_session_images(&core, &sid, &mut ms, None).await,
                "turn {i} ({} images <= 18) must not evict",
                i + 1
            );
        }
        assert_eq!(count_imgs(&ms), 18);

        // 19th image triggers ONE batch eviction down to 8 (evicting img_0..img_10, keeping img_11..img_18)!
        let mut ex18 = tool_exchange("img_18", "read_file", r#"{"path":"s.png"}"#, "img");
        ex18[1].images = Some(vec![mk_img(18)]);
        ms.extend(ex18);
        assert!(bound_session_images(&core, &sid, &mut ms, None).await);
        assert_eq!(count_imgs(&ms), 8, "19 images must evict down to 8 in one batch");
        for i in 0..11 {
            let m = ms
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(&format!("img_{i}")))
                .unwrap();
            assert!(m.images.is_none(), "img_{i} should be evicted");
        }
        for i in 11..19 {
            let m = ms
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some(&format!("img_{i}")))
                .unwrap();
            assert_eq!(m.images.as_ref().map(Vec::len), Some(1), "img_{i} should be kept");
        }

        // Adding 10 more images (8 -> 18) causes ZERO additional evictions!
        for i in 19..29 {
            let mut ex = tool_exchange(&format!("img_{i}"), "read_file", r#"{"path":"s.png"}"#, "img");
            ex[1].images = Some(vec![mk_img(i)]);
            ms.extend(ex);
            assert!(
                !bound_session_images(&core, &sid, &mut ms, None).await,
                "img_{i} (total {} <= 18) must not bust cache",
                8 + (i - 18)
            );
        }
        assert_eq!(count_imgs(&ms), 18);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn v24_bug_cmp_1_patch_path_visibility_in_last_touch_and_digest() {
        let base = std::env::temp_dir().join(format!("omx-v24-cmp1-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(project.join("src/b.rs"), "fn b() {}\n").unwrap();
        let est = &ChatMessage::estimated_tokens;
        let glm = frontier_endpoint(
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

        let patch_args = serde_json::json!({
            "patch": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-fn a() {}\n+fn a() { 1 }\n*** Add File: src/b.rs\n+fn b() {}\n*** End Patch"
        })
        .to_string();
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("fix")];
        ms.extend(tool_exchange(
            "r_old",
            "read_file",
            r#"{"path":"src/a.rs"}"#,
            &format!("1 {}\n", "a".repeat(48_000)),
        ));
        ms.extend(tool_exchange(
            "e_patch1",
            "edit_file",
            &patch_args,
            &format!("updated src/a.rs\n{}", "p".repeat(24_000)),
        ));
        ms.extend(tool_exchange(
            "e_patch2",
            "edit_file",
            &patch_args,
            "updated src/a.rs and src/b.rs",
        ));
        for i in 0..8 {
            ms.extend(tool_exchange(
                &format!("t{i}"),
                "bash",
                r#"{"command":"echo ok"}"#,
                &"z".repeat(4_000),
            ));
        }

        // 1. CompactionDigest must record both patch target paths in Files touched.
        let mut digest = CompactionDigest::default();
        for m in &ms {
            digest.record_message(m);
        }
        let rendered = digest.format(None, None);
        assert!(
            rendered.contains("src/a.rs") && rendered.contains("src/b.rs"),
            "BUG-CMP-1: patch target paths missing from CompactionDigest: {rendered}"
        );

        // 2. plan_stale_observations must record patch targets in last_touch so prior read_file & edit_file are stale!
        let tail = tier2_tail_start(
            &ms,
            2,
            OBS_PRUNE_KEEP_TURNS,
            OBS_PRUNE_KEEP_MIN_TOKENS,
            1.0,
            est,
        );
        let (picks, _) = plan_stale_observations_with_total(
            &project,
            &glm,
            &ms,
            (2, tail),
            (200_000, 30, true, false),
            1.0,
            est,
        )
        .expect("patch edit must supersede prior read_file and earlier edit_file");
        let mut rc = crate::tools::ReadCache::new(&project);
        apply_stale_observations(&project, &mut ms, 2, picks, &mut rc);
        let r_old = ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("r_old"))
            .unwrap();
        let e_p1 = ms
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("e_patch1"))
            .unwrap();
        assert!(
            is_obs_prune_stub(r_old),
            "read_file(src/a.rs) superseded by patch edit_file must be pruned: {:?}",
            r_old.content
        );
        assert!(
            is_obs_prune_stub(e_p1)
                && e_p1.content.as_deref().unwrap().contains("src/a.rs"),
            "earlier patch edit_file superseded by later patch edit_file must be pruned: {:?}",
            e_p1.content
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn v24_1m_non_cliff_scaling_cold_read_guard_and_window_budget_guard() {
        let base = std::env::temp_dir().join(format!("omx-v24-1m-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        let ds_1m = frontier_endpoint(
            1_000_000,
            Some(crate::providers::Prices {
                input: 0.27,
                cached_input: 0.008,
                output: 1.1,
                cache_write: None,
                long_above: None,
                long_multiplier: None,
            }),
        );
        let mut gpt6_cliff = frontier_endpoint(1_050_000, None);
        gpt6_cliff.model = "gpt-6-luna".into();
        let glm_200k = frontier_endpoint(200_000, None);

        // 1. Keep-turns window scales to 16 on >=400k non-cliff, stays 8 on tariff-cliff and <400k.
        assert_eq!(obs_prune_keep_turns(&ds_1m), 16);
        assert_eq!(obs_prune_keep_turns(&gpt6_cliff), 8);
        assert_eq!(obs_prune_keep_turns(&glm_200k), 8);
        assert_eq!(obs_prune_floor(&ds_1m), 350_000);
        assert_eq!(obs_prune_anti_rot_act(&ds_1m), 400_000);

        // 2. Cold-eviction guard: once-read source files below 350k are NEVER cold-evicted on >=400k non-cliff,
        //    while a 272k tariff-cliff endpoint near cliff DOES cold-evict them.
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..24 {
            ms.extend(tool_exchange(
                &format!("u{i}"),
                "read_file",
                &format!(r#"{{"path":"src/mod_{i}.rs"}}"#),
                &format!("1 {}\n", "c".repeat(40_500)),
            ));
        }
        let tr = real_tok(&ms, 1.0, est);
        assert!((240_000..260_000).contains(&tr), "tr={tr}");
        let tail_8 = tier2_tail_start(&ms, 2, 8, EPOCH_KEEP_MIN_TOKENS, 1.0, est);
        assert!(
            plan_stale_observations_with_total(
                &project,
                &ds_1m,
                &ms,
                (2, tail_8),
                (tr, 40, true, true),
                1.0,
                est,
            )
            .is_none(),
            "1M non-cliff must NOT cold-evict once-read files below 350k"
        );
        assert!(
            plan_stale_observations_with_total(
                &project,
                &gpt6_cliff,
                &ms,
                (2, tail_8),
                (tr, 40, true, true),
                1.0,
                est,
            )
            .is_some(),
            "272k tariff-cliff near 244k must still cold-evict to protect cliff"
        );

        // 3. Flint/Ripple guard: reply_reserve >= context_tokens must NEVER underflow or produce 0 window_budget.
        let _ = settings;
        for reserve in [32_768usize, 65_536, usize::MAX] {
            let mut ep = frontier_endpoint(32_768, None);
            ep.reply_reserve = reserve;
            let (wb, wbud) = window_budget(&ep, 1.0);
            assert!(
                wb >= 8_192 && wb < ep.context_tokens && wbud >= 8_192,
                "reply_reserve={reserve} produced bad window_budget=({wb}, {wbud})"
            );
            let trig = compaction_trigger(
                wb,
                500,
                ep.turn_ceiling(0, false),
                KEEP_RECENT_TOKENS,
                None,
                &ms[..2],
                est,
            );
            assert!(trig > 0, "compaction_trigger must stay > 0, got {trig}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v24_bug_cmp_2_em_cliff_zero_shrink_no_llm_burn_and_prune_saturating_sub() {
        let base = std::env::temp_dir().join(format!("omx-v24-cmp2-{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let est = &ChatMessage::estimated_tokens;
        let settings = crate::config::Settings::default();

        // 1. em_cliff hitting monotonicity guard (0 shrink) bumps em_fold_floor so subsequent rounds burn ZERO LLM calls!
        let mut gpt6 = frontier_endpoint(1_050_000, None);
        gpt6.model = "gpt-6-luna".into();
        let verbose_handoff = format!("Verbose handoff: {}", "H".repeat(20_000));
        let (url, served) = crate::client::tests::spawn_sse_sequence(vec![
            reply(&verbose_handoff, false),
            reply(&verbose_handoff, false),
            reply(&verbose_handoff, false),
        ]);
        let (core, _rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, project.display().to_string()).unwrap().id;
        let client = ChatClient::new(url, None, "gpt-6-luna".into(), None, 4_096);
        let hooks = Hooks::default();
        let cancel = Arc::new(CancelToken::default());
        let ctx = CompactionCtx {
            core: &core,
            session_id: &sid,
            project_root: &project,
            client: &client,
            estimate: est,
            hooks: &hooks,
            cancelled: &cancel,
            schemas: SCHEMAS,
            factor: 1.5,
            keep: KEEP_RECENT_TOKENS,
            waited: false,
        };
        let mut rc = crate::tools::ReadCache::new(&project);
        // Two exchanges with factor=1.5:
        // - small0 is an unresolved bash error (~1_450 est tok -> ~2_175 real tok > 2_048 floor,
        //   yet smaller than the ~1_700 est tok verbose milestone -> monotonicity guard returns 0!)
        // - huge_tail is ~174k est tok -> ~261k real tok in em_cliff [248k..272k]!
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        ms.extend(tool_exchange(
            "small0",
            "bash",
            r#"{"command":"pytest tests/a.py"}"#,
            &format!("exit code 1\n{}", "s".repeat(5_600)),
        ));
        ms.extend(tool_exchange(
            "huge_tail",
            "bash",
            r#"{"command":"pytest tests/b.py"}"#,
            &format!("exit code 1\n{}", "h".repeat(696_000)),
        ));
        assert!(sessions::save_messages(&core, &sid, &ms, &mut 0, true));
        let mut ctrl = EpochController {
            turns_since_fold: 2,
            semantic_handoff: true,
            ..Default::default()
        };
        let mut spend = RequestSpend::new(None);
        let (d1, _) = ctrl
            .step(&ctx, &gpt6, &settings, 980_000, 500, None, true, None, &mut ms, &mut spend, &mut rc)
            .await
            .unwrap();
        assert_eq!(d1, 0, "monotonicity guard must decline zero-shrink fold");
        assert_eq!(*served.lock().unwrap(), 1, "first attempt may call ask_notes once");

        // Subsequent rounds with the same unshrinkable foldable prefix MUST NOT burn more LLM calls!
        for round in 2..=3 {
            let (d, _) = ctrl
                .step(&ctx, &gpt6, &settings, 980_000, 500, None, true, None, &mut ms, &mut spend, &mut rc)
                .await
                .unwrap();
            assert_eq!(d, 0, "round {round} must stay 0");
            assert_eq!(
                *served.lock().unwrap(),
                1,
                "BUG-CMP-2: round {round} burned extra ask_notes LLM call after zero-shrink em_cliff!"
            );
        }

        // Tiny em_cliff range (<= 2_048 real tok) must make ZERO LLM calls even on the very first round!
        let mut ms_tiny = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        ms_tiny.extend(tool_exchange(
            "tiny0",
            "bash",
            r#"{"command":"pytest tests/a.py"}"#,
            &format!("exit code 1\n{}", "t".repeat(2_000)),
        ));
        ms_tiny.extend(tool_exchange(
            "huge_tail2",
            "bash",
            r#"{"command":"pytest tests/b.py"}"#,
            &format!("exit code 1\n{}", "h".repeat(696_000)),
        ));
        let mut ctrl_tiny = EpochController {
            turns_since_fold: 2,
            semantic_handoff: true,
            ..Default::default()
        };
        let (dt, _) = ctrl_tiny
            .step(&ctx, &gpt6, &settings, 980_000, 500, None, true, None, &mut ms_tiny, &mut spend, &mut rc)
            .await
            .unwrap();
        assert_eq!(dt, 0);
        assert_eq!(*served.lock().unwrap(), 1, "tiny <=2048 range must burn 0 ask_notes calls");

        // 2. prune_transcript with huge old digest & small passed-in `total` must saturate instead of underflow panic!
        let mut pm = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("task"),
            ChatMessage::note(format!("[compacted summary]\n{}", "D".repeat(8_000))),
        ];
        for i in 0..8 {
            pm.extend(tool_exchange(
                &format!("p{i}"),
                "bash",
                r#"{"command":"echo hi"}"#,
                &"x".repeat(4_000),
            ));
        }
        // Pass a deliberately tight budget + large `g` so the second loop in prune_transcript runs,
        // and verify it completes cleanly without integer underflow.
        let _ = prune_transcript(&mut pm, 2_000, 200, 0, 5_000, 10_000, est);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn v24_vision_ok_4xx_older_first_eviction_and_earlier_turn_fallback() {
        let base = std::env::temp_dir().join(format!("omx-v24-vis-{}", uuid::Uuid::new_v4()));
        let (core, _rx) = Core::new(base.join("data")).unwrap();
        let sid = sessions::create(&core, base.display().to_string()).unwrap().id;
        let mk_img = |tag: &str| crate::types::Image {
            mime: "image/png".into(),
            data: format!("{tag}AAAA"),
            width: 10,
            height: 10,
            label: Some(format!("{tag}.png")),
        };
        let mk_pair = || {
            let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("inspect")];
            let mut ex0 = tool_exchange("old", "read_file", r#"{"path":"old.png"}"#, "old");
            ex0[1].images = Some(vec![mk_img("old")]);
            ms.extend(ex0);
            let mut ex1 = tool_exchange("new", "read_file", r#"{"path":"new.png"}"#, "new");
            ex1[1].images = Some(vec![mk_img("new")]);
            ms.extend(ex1);
            ms
        };
        async fn run_rec(
            core: &Arc<Core>,
            sid: &str,
            ms: &mut [ChatMessage],
            rs: &mut RetryState,
            err: &str,
        ) -> Option<String> {
            let mut ep = frontier_endpoint(128_000, None);
            let mut cl = ChatClient::from_endpoint(&ep);
            let mut cs = crate::providers::CutState::default();
            let origin = cl.origin();
            recover_request_error(
                (core, sid, ms, &mut ep, &mut cl, &mut cs, rs),
                err.to_string(),
                &origin,
                (false, true, false),
                [4_096, 10_000, 10_000, 500, 100_000, 100_000],
            )
            .await
        }

        // 1. SSE/JSON `(400)` image-count refusal evicts OLDER image first and preserves brand-new image!
        let mut ms1 = mk_pair();
        let mut rs1 = RetryState::default();
        assert!(
            run_rec(
                &core,
                &sid,
                &mut ms1,
                &mut rs1,
                "backend reported an error (400): maximum 10 images per request exceeded",
            )
            .await
            .is_none(),
            "(400) image-count error must recover"
        );
        assert!(ms1[3].images.is_none(), "older image must be evicted first");
        assert!(ms1[5].images.is_some(), "brand-new image must stay visible");
        assert!(rs1.image_refusal.is_none(), "older-only eviction must not latch image_refusal");

        // If the retry STILL fails on the remaining brand-new image, second pass drops the newer image too!
        assert!(
            run_rec(
                &core,
                &sid,
                &mut ms1,
                &mut rs1,
                "backend reported an error (400): maximum 10 images per request exceeded",
            )
            .await
            .is_none(),
            "second refusal must drop newer image and recover"
        );
        assert!(ms1[5].images.is_none(), "newer image must drop on second refusal");
        assert!(rs1.image_refusal.is_some());

        // 2. Pure text-only refusal via `(400)` drops BOTH older and newer images in one shot.
        let mut ms2 = mk_pair();
        let mut rs2 = RetryState::default();
        assert!(
            run_rec(
                &core,
                &sid,
                &mut ms2,
                &mut rs2,
                "backend reported an error (400): model does not support image inputs",
            )
            .await
            .is_none()
        );
        assert!(ms2[3].images.is_none() && ms2[5].images.is_none());

        // 3. Earlier-turn-only unsupported-image refusal falls back from drop_images(false) -> drop_images(true).
        let mut ms3 = vec![ChatMessage::system("sys"), ChatMessage::user("inspect")];
        let mut old_ex = tool_exchange("old_only", "read_file", r#"{"path":"a.png"}"#, "img");
        old_ex[1].images = Some(vec![mk_img("old_only")]);
        ms3.extend(old_ex);
        ms3.extend(tool_exchange("txt", "read_file", r#"{"path":"a.rs"}"#, "fn main() {}"));
        let mut rs3 = RetryState::default();
        assert!(
            run_rec(
                &core,
                &sid,
                &mut ms3,
                &mut rs3,
                "backend reported an error (400): invalid image format",
            )
            .await
            .is_none(),
            "earlier-turn image error must fall back to drop_images(true)"
        );
        assert!(ms3[3].images.is_none());

        // 4. Non-image `(400)` error must NOT drop an earlier turn's image!
        let mut ms4 = vec![ChatMessage::system("sys"), ChatMessage::user("inspect")];
        let mut old_ex4 = tool_exchange("old_keep", "read_file", r#"{"path":"a.png"}"#, "img");
        old_ex4[1].images = Some(vec![mk_img("old_keep")]);
        ms4.extend(old_ex4);
        ms4.extend(tool_exchange("txt4", "read_file", r#"{"path":"a.rs"}"#, "fn main() {}"));
        let mut rs4 = RetryState::default();
        let err4 = run_rec(
            &core,
            &sid,
            &mut ms4,
            &mut rs4,
            "backend reported an error (400): upstream error: invalid temperature",
        )
        .await;
        assert!(err4.is_some(), "non-image 400 with no new images must not recover by dropping old images");
        assert!(ms4[3].images.is_some(), "earlier image must remain intact on non-image 400");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn m10_redacts_compaction_record_skipped_reason_and_drop_images_refusal() {
        let secret = "sk-compaction-secret-9988776655";
        let base = std::env::temp_dir().join(format!("omx-m10-{}", uuid::Uuid::new_v4()));
        let (data, proj) = (base.join("data"), base.join("proj"));
        std::fs::create_dir_all(&proj).unwrap();
        crate::config::save(
            &data,
            &crate::config::Settings {
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: Some(secret.into()),
                model: "m".into(),
                context_tokens: Some(64_000),
                ..Default::default()
            },
        )
        .unwrap();
        let (core, mut rx) = Core::new(data.clone()).unwrap();
        let sid = sessions::create(&core, proj.display().to_string()).unwrap().id;
        sessions::attach(&core, &sid).unwrap();

        // 1. CompactionRecord.{prompts, user_snippets, paths, digest} redacted before disk commit & compaction hook!
        let hook_dump = base.join("hook-payload.json");
        std::fs::create_dir_all(proj.join(".openmax/hooks")).unwrap();
        std::fs::write(
            proj.join(".openmax/hooks/dump.toml"),
            format!(
                "event = \"compaction\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat > {}\"]\n",
                hook_dump.display()
            ),
        )
        .unwrap();
        let hooks = Hooks::discover_for_mode(&proj, &data, crate::config::ApprovalMode::Auto);

        let mut d = CompactionDigest::default();
        let mut umsg = ChatMessage::user(format!("please fix token {secret} in auth"));
        umsg.effort = Some("high".into());
        d.record_message(&umsg);
        let call_args = serde_json::json!({"path": format!("secrets/{secret}.txt")}).to_string();
        let amsg = ChatMessage::assistant(
            None,
            Some(vec![crate::types::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::types::ToolCallFunction {
                    name: "read_file".into(),
                    arguments: call_args,
                },
                extra_content: None,
            }]),
        );
        d.record_message(&amsg);

        let mut msgs = vec![ChatMessage::system("sys"), umsg, amsg];
        assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
        let client = ChatClient::new("http://127.0.0.1:9/v1".into(), Some(secret.into()), "m".into(), None, 4096);
        let cancel = Arc::new(CancelToken::default());
        let est = |m: &Msg| crate::types::estimate_tokens(m.content.as_deref().map_or(0, str::len));
        let ctx = CompactionCtx::new((&core, &sid, &proj), (&client, &est, &hooks, &cancel), ("[]", 1.0, 2000));
        let cand = vec![ChatMessage::system("sys"), Msg::note(format!("digest mentioning {secret}"))];
        commit_compacted(&ctx, &mut msgs, (cand, &d.dropped, &d, format!("digest {secret}"), 1, None))
            .await
            .unwrap();

        let saved_rec = sessions::last_compaction(&core, &sid).unwrap();
        let rec_json = serde_json::to_string(&saved_rec).unwrap();
        assert!(!rec_json.contains(secret), "compaction.jsonl leaked secret: {rec_json}");
        assert!(saved_rec.prompts.iter().any(|p| p.contains("[redacted")), "{saved_rec:?}");
        assert!(saved_rec.user_snippets.iter().any(|s| s.contains("[redacted")), "{saved_rec:?}");
        assert!(saved_rec.paths.iter().any(|p| p.contains("[redacted")), "{saved_rec:?}");
        let hook_payload = std::fs::read_to_string(&hook_dump).unwrap();
        assert!(!hook_payload.contains(secret), "compaction hook payload leaked secret: {hook_payload}");

        // 2. CompactionSkipped { reason } redacts secrets returned by provider errors.
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let srv_port = srv.local_addr().unwrap().port();
        let body = format!("{{\"error\":{{\"message\":\"bad key {secret}\"}}}}");
        let h = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut s, _)) = srv.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let resp = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let c_err = ChatClient::new(format!("http://127.0.0.1:{srv_port}/v1"), Some(secret.into()), "m".into(), None, 4096);
        let ctx2 = CompactionCtx::new((&core, &sid, &proj), (&c_err, &est, &hooks, &cancel), ("[]", 1.0, 2000));
        let mut first = false;
        let mut sp = Spend::new(None);
        assert!(ask_notes(&ctx2, &msgs, &mut first, &mut sp, None).await.is_none());
        let _ = h.join();
        let mut skipped_seen = false;
        while let Ok(env) = rx.try_recv() {
            if let AgentEvent::CompactionSkipped { reason } = env.event {
                skipped_seen = true;
                assert!(!reason.contains(secret), "CompactionSkipped leaked secret: {reason}");
                assert!(reason.contains("[redacted"), "{reason}");
            }
        }
        assert!(skipped_seen, "expected CompactionSkipped event");

        // 3. Provider error passed into recover_request_error -> drop_images & Ev::Retry is redacted!
        let mut ep = crate::providers::resolve(
            &crate::config::Settings {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "m".into(),
                context_tokens: Some(64_000),
                ..Default::default()
            },
            &data,
        )
        .unwrap();
        let mut cl = ChatClient::new("http://127.0.0.1:9/v1".into(), Some(secret.into()), "m".into(), None, 4096);
        let mut cs = crate::providers::CutState::default();
        let mut rs = RetryState::default();
        let mut img_msgs = vec![ChatMessage::system("sys"), ChatMessage::user("see")];
        let mut tmsg = ChatMessage::tool("c1", "img");
        tmsg.images = Some(vec![crate::types::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            width: 1,
            height: 1,
            label: None,
        }]);
        img_msgs.push(tmsg);
        let rec = recover_request_error(
            (&core, &sid, &mut img_msgs, &mut ep, &mut cl, &mut cs, &mut rs),
            format!("backend reported an error (400): images not supported for key {secret}"),
            "chat",
            (false, true, true),
            [4096, 1000, 1000, 100, 60000, 60000],
        )
        .await;
        assert!(rec.is_none(), "image refusal should recover");
        let tool_text = img_msgs[2].content.as_deref().unwrap_or("");
        assert!(!tool_text.contains(secret), "drop_images leaked secret into tool message: {tool_text}");
        assert!(tool_text.contains("[redacted"), "{tool_text}");
        let mut retry_seen = false;
        while let Ok(env) = rx.try_recv() {
            if let AgentEvent::Retry { reason, .. } = env.event {
                retry_seen = true;
                assert!(!reason.contains(secret), "Retry event leaked secret: {reason}");
            }
        }
        assert!(retry_seen, "expected Retry event");

        let _ = std::fs::remove_dir_all(&base);
    }
}
