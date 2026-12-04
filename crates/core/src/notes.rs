//! Harness notes emitted into the transcript and on the wire for state the model did not produce.
use crate::agent::unapproved_capability;
use crate::config::ApprovalMode;
use crate::{hooks::*, permissions::TurnPermissions, registry::Registry, state::Core, types::*};
use ring::digest::{digest, SHA256};
use std::{collections::*, fs, path::*, sync::Arc};
pub(crate) const POLICY_NOTE_PREFIX: &str = "[policy notice: ";
const PERMISSION_NOTE_PREFIX: &str = "\n[permission notice: ";
pub(crate) const PERMISSION_NOTE_PREFIX_CLEAN: &str = "[permission notice: ";
pub(crate) const NOTICE_JOINER: &str = " | ";
pub(crate) const EDIT_FAIL_SKIP_BASH: &str = "Skipped: an earlier file edit in this turn failed; fix the edit before running verification.";
pub(crate) const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";
pub(crate) const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
pub(crate) const ZERO_EDIT_STOP_NOTE: &str = "[harness: no workspace files were modified yet after extensive exploration and this stop looks incomplete. If the task requires editing or creating files, continue now with tool calls; if this is a read-only question, give your complete final answer.]";
pub(crate) const BASH_LOOP_BLOCK_NOTE: &str = "[harness: blocked repeated bash command (6x identical output with unchanged workspace). Change strategy, inspect the target differently, or verify assumptions before retrying.]";
pub(crate) const MICRO_STEP_NOTE: &str = "[harness: 3+ single-call inspection turns in a row. Batch parallel reads/searches (or read_file files[]) and chain bash checks in one turn.]";
pub(crate) const SLICE_SPIN_NOTE: &str = "[harness: repeated small slices on the same file. Read the full needed section in one read_file/ranges call or one bash command.]";
pub(crate) const CLEAN_PASS_CONVERGE_NOTE: &str = "[harness: verification already passed with no new edits. If requirements are satisfied, stop tool calls and give a brief final summary.]";
pub(crate) const SINGLE_EDIT_BATCH_NOTE: &str = "[harness: 3+ consecutive single-file edit_file calls. Batch multi-file edits with edit_file.files[] and pass verify=\"<cmd>\" to check in the same turn.]";
pub(crate) const SPEC_AUDIT_NOTE: &str = "[harness: before finishing, re-read the original request line by line and run one check verifying: (1) every exact format, syntax, naming, and domain requirement on your deliverables; (2) edge cases beyond any single example; (3) any previously failing tests. Fix any gap and re-verify before replying.]";
pub(crate) const EDIT_BASH_VERIFY_NOTE: &str = "[harness: alternating edit_file and bash turns. Pass verify=\"<cmd>\" on edit_file to edit and check in one turn.]";
pub(crate) const BASH_EDIT_BYPASS_NOTE: &str = "[harness: 3+ workspace file edits via bash. Prefer edit_file (with edits[] / files[] and verify=\"<cmd>\") for safer, cleaner edits.]";
pub(crate) const LONG_BASH_PACE_NOTE: &str = "[harness: long bash exploration with repeated timeouts since the last workspace edit. Apply your best validated finding to disk and run a concise end-to-end check.]";
pub(crate) const BUDGET_NOTE_MARK: &str = "[harness: request budget:";
const BUDGET_MARKS: [usize; 4] = [50, 75, 90, 100];
pub(crate) const SPLIT_ADVICE: &str = "Send large content in parts: for a file, write_file the first part, then append the rest with edit_file (old_string is the last few lines you wrote, enough to be unique; new_string is those lines followed by the next part).";
type AC = Arc<Core>;
type Msgs = Vec<ChatMessage>;
type Opt<T> = Option<T>;
type OU = Opt<usize>;
type Stamps = BTreeMap<PathBuf, Stamp>;
type Approvals = HashMap<String, Opt<String>>;
pub(crate) fn report_hook_failures(core: &Arc<Core>, sid: &str, fs: Vec<HookFailure>) {
    for f in fs {
        core.send_agent(sid, AgentEvent::HookFailed { hook: f.hook, event: f.event.to_string(), detail: f.detail });
    }
}
pub(crate) fn hook_clause(f: &HookFailure, what: &str) -> String {
    let ol = crate::text::one_line;
    format!("'{}' on {}{what}: {}", ol(&f.hook), f.event, ol(&f.detail))
}
pub(crate) fn insert_startup_note(core: &Arc<Core>, sid: &str, m: &mut Msgs, text: String) {
    insert_note(core, sid, m, m.len().saturating_sub(1), text);
}
pub(crate) fn emit_note(core: &Arc<Core>, sid: &str, text: String) {
    let call_id = String::new();
    core.send_agent(sid, AgentEvent::HarnessNote { call_id, text });
}
pub(crate) fn insert_note(core: &Arc<Core>, sid: &str, m: &mut Msgs, at: usize, text: String) {
    let text = crate::text::one_line(&text);
    m.insert(at, ChatMessage::note(text.clone()));
    emit_note(core, sid, text);
}
pub(crate) fn append_and_emit_note(core: &Arc<Core>, sid: &str, m: &mut [ChatMessage], note: &str) {
    let text = crate::prompt::defuse_note_header(&crate::text::one_line(note)).into_owned();
    let mut call_id = String::new();
    if let Some(last) = m.iter_mut().rev().find(|m| m.role == "tool") {
        call_id = last.tool_call_id.clone().unwrap_or_default();
        let c = last.content.get_or_insert_default();
        if !c.is_empty() { c.push('\n'); }
        c.push_str(&text);
    }
    core.send_agent(sid, AgentEvent::HarnessNote { call_id, text });
}
pub(crate) fn store_note(msgs: &mut Msgs, note: Option<&str>) {
    let (hdr, sep) = (crate::prompt::NOTE_HEADER, crate::prompt::NOTE_SEPARATOR);
    let note = note.unwrap_or(hdr);
    let ok = |m: &&ChatMessage| m.role == "user" || m.role == "tool";
    let mut it = msgs.iter().rev().filter(ok);
    let prev = it.find_map(|m| m.content.as_deref().filter(|t| t.contains(hdr)));
    if prev.map_or(note == hdr, |t| t.ends_with(note)) { return; }
    match msgs.last_mut().filter(|m| ok(&&**m)) {
        Some(l) => l.content.get_or_insert_default().push_str(&format!("{sep}{note}")),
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
    let mut add = |b: &str| seen.extend(b.split(NOTICE_JOINER).map(policy_notice_hash));
    for m in msgs {
        let Some(c) = m.content.as_deref() else { continue };
        if m.role == "user" {
            let b = c.strip_prefix(POLICY_NOTE_PREFIX).and_then(|s| s.strip_suffix(']'));
            b.into_iter().for_each(&mut add);
        } else if m.role == "tool" {
            let bs = c.split(PERMISSION_NOTE_PREFIX).skip(1);
            bs.filter_map(|t| t.split(']').next()).for_each(&mut add);
        }
    }
    seen
}
pub(crate) async fn novel_policy_notices(c: &Arc<Core>, sid: &str, ns: Vec<String>) -> Vec<String> {
    if ns.is_empty() { return Vec::new(); }
    let mut map = c.sessions.lock().await;
    let Some(d) = map.get_mut(sid) else { return Vec::new() };
    let keep = |n: &String| d.reported_policy_notices.insert(policy_notice_hash(n));
    ns.into_iter().map(|n| canonical_notice(&n)).filter(keep).collect()
}
pub(crate) fn outside_approval_note(fresh: &[String]) -> String {
    format!("[approval activity this session did not perform: {}. Either a human acted at another terminal, or an agent process stepped around the session marker; surface this to the user and confirm it was theirs before relying on it. A capability whose exact bytes were approved now runs without a card; a retired one asks again. Verify what is live with bash: openmax --check.]", fresh.join("; "))
}
pub(crate) async fn narrate_outside_approvals(c: &Arc<Core>, sid: &str, root: &Path, m: &mut Msgs) {
    if c.approval_mode(root) == ApprovalMode::Auto { return; }
    let Ok(events) = crate::ledger::approval_events(&c.data_dir, root) else { return };
    let mut map = c.sessions.lock().await;
    let Some(d) = map.get_mut(sid) else { return };
    let Some(seen) = d.seen_ledger_events.as_mut() else {
        d.seen_ledger_events = Some(events.iter().map(|e| e.id).collect());
        return;
    };
    let mut fresh = Vec::new();
    for e in events.iter().filter(|e| seen.insert(e.id) && e.session_id.as_deref() != Some(sid)) {
        let v = if e.granted { "approved" } else { "approval retired for" };
        fresh.push(format!("{v} {}", e.path.strip_prefix(root).unwrap_or(&e.path).display()));
    }
    drop(map);
    if !fresh.is_empty() { insert_startup_note(c, sid, m, outside_approval_note(&fresh)); }
}
pub(crate) async fn report_schemas_over_budget(c: &AC, s: &str, m: &mut Msgs, st: usize, b: usize) {
    let dup = |d: &mut crate::state::SessionData| std::mem::replace(&mut d.schemas_over_budget_reported, true);
    if c.sessions.lock().await.get_mut(s).is_some_and(dup) { return; }
    let (schema_tokens, budget_tokens) = (st, b);
    c.send_agent(s, AgentEvent::SchemasOverBudget { schema_tokens, budget_tokens });
    let text = format!("[tool schemas cost ~{st} tokens of the ~{b} this context window can spend on a request. They are resent whole every request, so history compacts early and a long turn may not fit at all. Price each tool with bash: openmax --spec usage, retire one you are not using (delete its .toml; the tools array drops it at /reload or in a new session), or raise context_tokens for this model.]");
    m.push(ChatMessage::note(crate::text::one_line(&text)));
}
pub(crate) fn execution_policy_note(mode: ApprovalMode) -> String {
    let d = match mode {
        ApprovalMode::Auto => "run authorized work & extensions; deny/validation apply; r/w /tmp/openmax-scratch",
        ApprovalMode::Ask => "mutating calls need approval unless allowed; r/w /tmp/openmax-scratch",
        ApprovalMode::Readonly => "mutating calls and calls needing approval are disabled",
    };
    format!("[execution policy: {}; {d}.]", mode.as_str())
}
pub(crate) fn rehydrate_approval_mode(msgs: &[ChatMessage]) -> Opt<ApprovalMode> {
    use ApprovalMode::*;
    let ns = [Auto, Ask, Readonly].map(|m| (m, execution_policy_note(m)));
    let ok = |m: &&ChatMessage| m.role == "user" || m.role == "tool";
    let rev = msgs.iter().rev().filter(ok).filter_map(|m| m.content.as_deref());
    let mut ls = rev.flat_map(|c| c.lines().rev());
    ls.find_map(|l| ns.iter().find(|(_, t)| l == t).map(|(m, _)| *m))
}
pub(crate) async fn narrate_approval_policy(c: &AC, s: &str, cur: ApprovalMode, m: &mut Msgs, sent: usize) {
    let role = m.last().map(|m| m.role.as_str());
    let Some(last) = role.filter(|&r| r == "tool" || r == "user") else { return };
    let (len, mut saved) = (m.len(), false);
    let changed = c.sessions.lock().await.get_mut(s).is_some_and(|s| {
        if s.reported_approval_mode == Some(cur) { return false; }
        (s.reported_approval_mode, saved) = (Some(cur), s.persisted_count == len);
        true
    });
    if !changed { return; }
    let text = execution_policy_note(cur);
    let frozen = saved || sent >= len;
    if last == "tool" && !frozen { append_and_emit_note(c, s, m, &text); } else { insert_note(c, s, m, if frozen { len } else { len - 1 }, text); }
}
pub(crate) type Stamp = Option<[u8; 32]>;
type Daemon = (u32, u64, String);
pub(crate) fn git_out(root: &Path, args: &[&str]) -> String {
    match crate::compaction::git_cmd(root, args).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}
pub(crate) fn git_head(root: &Path) -> Opt<String> {
    let h = git_out(root, &["rev-parse", "--verify", "HEAD"]);
    (!h.trim().is_empty()).then(|| h.trim().to_string())
}
pub(crate) fn git_top(root: &Path) -> Opt<PathBuf> {
    let s = git_out(root, &["rev-parse", "--show-toplevel"]);
    let t = s.trim();
    (!t.is_empty()).then(|| fs::canonicalize(t).unwrap_or_else(|_| PathBuf::from(t)))
}
pub(crate) fn parse_porcelain_z(raw: &str, top: &Path) -> Vec<(bool, PathBuf)> {
    let (mut out, mut it) = (Vec::new(), raw.split('\0'));
    while let Some(e) = it.next() {
        let b = e.as_bytes();
        if b.len() < 4 || b[2] != b' ' { continue; }
        if matches!(b[0], b'R' | b'C') || matches!(b[1], b'R' | b'C') { let _ = it.next(); }
        if !e[3..].is_empty() { out.push((&b[..2] != b"??", top.join(&e[3..]))); }
    }
    out
}
fn stamp_lim(p: &Path, lim: u64) -> Stamp {
    let m = fs::metadata(p).ok().filter(|m| m.is_file())?;
    let (len, mut out) = (m.len(), [0u8; 32]);
    if lim > 0 && len <= lim {
        if let Ok(bytes) = fs::read(p) {
            out.copy_from_slice(digest(&SHA256, &bytes).as_ref());
            return Some(out);
        }
    }
    let dur = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let mt = dur.map_or(0, |d| d.as_nanos() as u64);
    out[..8].copy_from_slice(&mt.to_le_bytes());
    out[8..16].copy_from_slice(&len.to_le_bytes());
    Some(out)
}
pub(crate) fn file_stamp(p: &Path, force_hash: bool) -> Stamp {
    stamp_lim(p, if force_hash { 8 << 20 } else { 128 << 10 })
}
fn normalize_rel(root: &Path, path: &str) -> Opt<String> {
    use std::path::Component::*;
    let p = Path::new(path);
    let rel = if p.is_absolute() { p.strip_prefix(root).ok()? } else { p };
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            CurDir => {}
            ParentDir => _ = parts.pop()?,
            Normal(s) => parts.push(s.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}
fn has_ext(p: &Path, exts: &str) -> bool {
    let Some(e) = p.extension().and_then(|e| e.to_str()) else { return false };
    exts.split('|').any(|x| e.eq_ignore_ascii_case(x))
}
fn is_ephemeral_ext(p: &Path) -> bool {
    has_ext(p, "pyc|pyo|log|out|pid|lock|tmp|whl|gcda|gcov")
}
pub(crate) fn is_bin_ext(p: &Path) -> bool {
    has_ext(p, "png|jpg|jpeg|gif|webp|bmp|ico|pdf|zip|tar|gz|tgz|bz2|xz|7z|so|dylib|dll|exe|o|a|wasm|bin|db|sqlite|sqlite3|parquet|npy|npz|pt|pth|onnx|h5|hdf5|pkl|pickle|woff|woff2|ttf|otf|mp3|mp4|wav")
}
fn is_artifact_path(p: &Path) -> bool {
    const EXTS: &str = "npy|npz|pt|pth|onnx|bin|dat|csv|tsv|parquet|png|jpg|jpeg|gif|webp|bmp|ppm|pgm|pbm|pdf|txt|log|out|o|a|so|dylib|dll|pyc|pyo|gcda|gcno|gcov|h5|hdf5|pkl|pickle|wav|mp3|mp4|fasta|comp";
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let man = n.eq_ignore_ascii_case("cmakelists.txt") || n.starts_with("requirements") || n.starts_with("constraints");
    !man && (has_ext(p, EXTS) || p.components().any(|c| c.as_os_str() == "__pycache__"))
}
fn is_shared_meta_dir(c: &str) -> bool {
    const DIRS: &str = ".openmax|.agents|.git|__pycache__|.pytest_cache|.mypy_cache|.ruff_cache|.coverage";
    DIRS.split('|').any(|d| d == c)
}
pub(crate) fn is_meta(rel: &str) -> bool {
    const PROJ: &str = ".venv|venv|target|node_modules|build|dist";
    let dir = |c: &str| is_shared_meta_dir(c) || PROJ.split('|').any(|d| d == c);
    rel.split('/').any(dir) || is_ephemeral_ext(Path::new(rel))
}
fn is_scratch(p: &str) -> bool {
    let path = Path::new(p);
    let td = std::env::temp_dir();
    p.starts_with("/tmp/openmax-scratch/")
        || p == "/tmp/openmax-scratch"
        || p.starts_with("/tmp/openmax-check/")
        || p == "/tmp/openmax-check"
        || path.starts_with(td.join("openmax-scratch"))
        || path.starts_with(td.join("openmax-check"))
}
fn is_outside_meta(p: &Path) -> bool {
    let dir = p.components().any(|c| c.as_os_str().to_str().is_some_and(is_shared_meta_dir));
    is_scratch(&p.to_string_lossy()) || dir || is_ephemeral_ext(p)
}
pub(crate) fn walk_nongit(root: &Path) -> (Stamps, bool) {
    let (mut out, mut q) = (BTreeMap::new(), VecDeque::from([(root.to_path_buf(), 0u8)]));
    let (mut nt, mut nb, mut tr) = (0usize, 0usize, false);
    while let Some((dir, d)) = q.pop_front() {
        let mut es: Vec<_> = fs::read_dir(&dir).into_iter().flatten().flatten().collect();
        es.sort_by_key(|e| e.file_name());
        let (mut dt, mut db) = (0usize, 0usize);
        for e in es {
            let Ok(ft) = e.file_type() else { continue };
            if is_meta(&e.file_name().to_string_lossy()) { continue; }
            let p = e.path();
            if ft.is_file() {
                let b = is_bin_ext(&p);
                let (dc, gc) = if b { (&mut db, &mut nb) } else { (&mut dt, &mut nt) };
                if *dc >= 128 || *gc >= 1_024 {
                    tr = true;
                    if nt >= 1_024 && nb >= 1_024 { return (out, true); }
                } else {
                    (*dc, *gc) = (*dc + 1, *gc + 1);
                    out.insert(p.clone(), stamp_lim(&p, if b { 0 } else { 128 << 10 }));
                }
            } else if ft.is_dir() && d < 3 {
                q.push_back((p, d + 1));
            }
        }
    }
    (out, tr)
}
fn snapshot_ws(root: &Path, is_git: bool, tracked: &Stamps) -> Stamps {
    let mut snap: Stamps = tracked.keys().map(|p| (p.clone(), file_stamp(p, true))).collect();
    if !is_git {
        for (p, st) in walk_nongit(root).0 { snap.entry(p).or_insert(st); }
        return snap;
    }
    let top = git_top(root).unwrap_or_else(|| root.to_path_buf());
    let raw = git_out(root, &["status", "--porcelain=v1", "-z", "-unormal", "--", "."]);
    for (_, p) in parse_porcelain_z(&raw, &top) {
        if !is_meta(&p.strip_prefix(root).unwrap_or(&p).to_string_lossy()) {
            snap.entry(p.clone()).or_insert_with(|| file_stamp(&p, false));
            if snap.len() >= tracked.len() + 64 { break; }
        }
    }
    snap
}
#[cfg(target_os = "linux")]
mod proc_watch {
    use super::{fs, Daemon, HashSet, Path};
    pub(super) fn alive_start(pid: u32) -> Option<u64> {
        let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut f = s.rsplit_once(')')?.1.split_whitespace();
        (!matches!(f.next()?, "Z" | "X" | "x")).then(|| f.nth(18)?.parse().ok()).flatten()
    }
    pub(super) fn pids() -> HashSet<u32> {
        let rd = fs::read_dir("/proc").into_iter().flatten().flatten();
        rd.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
    }
    pub(super) fn new_daemons(before: &HashSet<u32>, root: &Path) -> Vec<Daemon> {
        let tag = format!("OPENMAX_CALL_ID={}-", std::process::id());
        let check = |pid: u32| {
            let st = alive_start(pid)?;
            let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
            let env = cwd.starts_with(root).then(|| fs::read(format!("/proc/{pid}/environ")).ok()).flatten()?;
            let has = env.split(|&b| b == 0).any(|e| e.starts_with(tag.as_bytes()));
            has.then(|| {
                let n = fs::read_to_string(format!("/proc/{pid}/comm")).map_or_else(|_| "process".into(), |s| s.trim().into());
                (pid, st, n)
            })
        };
        pids().into_iter().filter(|p| !before.contains(p)).filter_map(check).collect()
    }
}
#[cfg(not(target_os = "linux"))]
mod proc_watch {
    use super::{Daemon, HashSet, Path};
    pub(super) fn alive_start(_: u32) -> Option<u64> { None }
    pub(super) fn pids() -> HashSet<u32> { HashSet::new() }
    pub(super) fn new_daemons(_: &HashSet<u32>, _: &Path) -> Vec<Daemon> { Vec::new() }
}
fn is_oneshot_build_name(name: &str) -> bool {
    const B: &str = "make|cmake|cargo|ninja|configure|apt|apt-get|pip|npm|yarn|pnpm|go|gcc|g++|rustc|opam|dune|tar|git|curl|wget";
    let base = name.rsplit('/').next().unwrap_or(name).trim_matches(['\'', '"']);
    B.split('|').any(|b| base.eq_ignore_ascii_case(b))
}
fn shell_wraps_oneshot_build(cmd: &str) -> bool {
    let mut s = cmd.split_once("-c").map_or(cmd, |(_, r)| r).trim();
    if let Some(q) = s.bytes().next().filter(|&b| b == b'\'' || b == b'"') {
        s = s[1..].split(q as char).next().unwrap_or(s);
    }
    let last = split_shell_segments(s).into_iter().rev().find_map(|(x, _)| {
        let (w, a) = cmd_head(x);
        let w = if matches!(w, "setsid" | "nohup") { a.unwrap_or("") } else { w };
        (!w.is_empty() && !matches!(w, "echo" | "printf" | "true")).then_some(w)
    });
    last.is_some_and(is_oneshot_build_name)
}
fn detached_from_output(output: &str) -> Vec<Daemon> {
    let Some((_, rest)) = output.rsplit_once("outside the group are still running: ") else {
        return Vec::new();
    };
    let part = rest.split(']').next().unwrap_or(rest);
    part.split(',')
        .filter_map(|item| {
            let (name, ps) = item.trim().rsplit_once(" (")?;
            let pid: u32 = ps.strip_suffix(')')?.parse().ok()?;
            Some((pid, proc_watch::alive_start(pid)?, name.trim().into()))
        })
        .collect()
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellOp {
    End,
    Pipe,
    Or,
    And,
    Semi,
    Newline,
    CaseSemi,
    Bg,
}
fn ws_digest(s: &str, exact: bool) -> [u8; 32] {
    let norm;
    let bytes = if exact { s.trim().as_bytes() } else { norm = s.split_whitespace().collect::<Vec<_>>().join(" "); norm.as_bytes() };
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, bytes).as_ref());
    out
}
fn parse_heredoc_delim(cmd: &str, start: usize) -> (String, bool, usize) {
    let b = cmd.as_bytes();
    let strip = b.get(start) == Some(&b'-');
    let mut j = start + usize::from(strip);
    while matches!(b.get(j), Some(b' ' | b'\t')) { j += 1; }
    let (mut delim, mut q) = (Vec::new(), 0u8);
    while let Some(&c) = b.get(j) {
        if q == 0 && matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')') {
            break;
        }
        if (q == 0 && matches!(c, b'\'' | b'"')) || (q != 0 && c == q) {
            q = if q == 0 { c } else { 0 };
        } else {
            if q != b'\'' && c == b'\\' && j + 1 < b.len() { j += 1; }
            delim.push(b[j]);
        }
        j += 1;
    }
    (String::from_utf8_lossy(&delim).into_owned(), strip, j)
}
fn drain_heredocs(cmd: &str, i: &mut usize, heredocs: &mut VecDeque<(String, bool)>) {
    let b = cmd.as_bytes();
    while let Some((delim, strip)) = heredocs.pop_front() {
        while *i < b.len() {
            let ls = *i;
            while *i < b.len() && b[*i] != b'\n' { *i += 1; }
            let mut line = cmd[ls..*i].strip_suffix('\r').unwrap_or(&cmd[ls..*i]);
            *i += usize::from(*i < b.len());
            if strip { line = line.trim_start_matches('\t'); }
            if line == delim { break; }
        }
    }
}
fn split_shell_segments(cmd: &str) -> Vec<(&str, ShellOp)> {
    let b = cmd.as_bytes();
    let (mut segs, mut heredocs) = (Vec::new(), VecDeque::<(String, bool)>::new());
    let (mut i, mut start, mut q) = (0usize, 0usize, 0u8);
    while i < b.len() {
        let c = b[i];
        if q != 0 {
            if q == b'"' && c == b'\\' && i + 1 < b.len() { i += 2; continue; }
            if c == q { q = 0; }
            i += 1;
            continue;
        }
        match c {
            b'\\' => i += 1 + usize::from(i + 1 < b.len()),
            b'\'' | b'"' => { q = c; i += 1; }
            b'#' if i == start || matches!(b[i - 1], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(') => {
                let seg = &cmd[start..i];
                while i < b.len() && b[i] != b'\n' { i += 1; }
                let op = if i < b.len() { i += 1; ShellOp::Newline } else { ShellOp::End };
                segs.push((seg, op));
                drain_heredocs(cmd, &mut i, &mut heredocs);
                start = i;
            }
            b'<' if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') => {
                let (delim, strip, next) = parse_heredoc_delim(cmd, i + 2);
                if !delim.is_empty() { heredocs.push_back((delim, strip)); }
                i = next;
            }
            b'<' if b.get(i + 1) == Some(&b'<') => i += 3,
            b'|' if i > 0 && b[i - 1] == b'>' => i += 1,
            b'&' if matches!(b.get(i.wrapping_sub(1)), Some(b'>' | b'<')) || b.get(i + 1) == Some(&b'>') => i += 1,
            b'|' | b';' | b'&' => {
                let (op, adv) = match (c, b.get(i + 1), b.get(i + 2)) {
                    (b'|', Some(b'|'), _) => (ShellOp::Or, 2),
                    (b'|', Some(b'&'), _) => (ShellOp::Pipe, 2),
                    (b'|', _, _) => (ShellOp::Pipe, 1),
                    (b';', Some(b';'), Some(b'&')) => (ShellOp::CaseSemi, 3),
                    (b';', Some(b';' | b'&'), _) => (ShellOp::CaseSemi, 2),
                    (b';', _, _) => (ShellOp::Semi, 1),
                    (b'&', Some(b'&'), _) => (ShellOp::And, 2),
                    _ => (ShellOp::Bg, 1),
                };
                segs.push((&cmd[start..i], op));
                i += adv;
                start = i;
            }
            b'\n' => { segs.push((&cmd[start..i], ShellOp::Newline)); i += 1; drain_heredocs(cmd, &mut i, &mut heredocs); start = i; }
            _ => i += 1,
        }
    }
    if start < b.len() { segs.push((&cmd[start..], ShellOp::End)); }
    segs
}
fn update_shell_opts(seg: &str, pf: &mut bool, ee: &mut bool) {
    let mut ws = seg.split_whitespace();
    if ws.next() != Some("set") { return; }
    let mut ov: Opt<bool> = None;
    for w in ws {
        if let Some(v) = ov.take() {
            *pf = if w == "pipefail" { v } else { *pf };
            *ee = if w == "errexit" { v } else { *ee };
        } else if matches!(w, "--" | "-") {
            break;
        } else if let Some((v, fl)) = w.strip_prefix('-').map(|f| (true, f)).or_else(|| w.strip_prefix('+').map(|f| (false, f))) {
            let (pre, opt) = fl.split_once('o').map_or((fl, None), |(p, o)| (p, Some(o)));
            if pre.contains('e') { *ee = v; }
            match opt { Some("") => ov = Some(v), Some("pipefail") => *pf = v, Some("errexit") => *ee = v, _ => {} }
        }
    }
}
pub(crate) fn cmd_head(seg: &str) -> (&str, Opt<&str>) {
    let assign = |w: &str| w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    let mut ws = seg.trim().trim_start_matches(['(', '{', ' ', '\t']).split_whitespace().skip_while(|w| matches!(*w, "builtin" | "command" | "env") || assign(w));
    let w = ws.next().unwrap_or("").trim_end_matches([')', '}']);
    (w.rsplit('/').next().unwrap_or(w), ws.next())
}
fn discards_stderr(s: &str) -> bool {
    let b = s.as_bytes();
    let nd = |x: &[u8], k: usize| x.get(k).is_none_or(|c| !c.is_ascii_digit());
    s.match_indices('>').any(|(i, _)| {
        let p = b.get(i.wrapping_sub(1));
        let r = s[i + 1..].trim_start_matches(['>', ' ', '\t', '\'', '"']).strip_prefix("/dev/null");
        let err = p == Some(&b'&') || (p == Some(&b'2') && nd(b, i.wrapping_sub(2)));
        let out = p != Some(&b'>') && (nd(b, i.wrapping_sub(1)) || (p == Some(&b'1') && nd(b, i.wrapping_sub(2))));
        r.is_some_and(|t| err || (out && t.match_indices("2>&1").any(|(j, _)| nd(t.as_bytes(), j.wrapping_sub(1)) && nd(t.as_bytes(), j + 4))))
    })
}
fn seg_args<'a>(s: &'a str, w: &str) -> Vec<&'a str> {
    let ws: Vec<&str> = s.split_whitespace().collect();
    let pos = ws.iter().position(|t| t.rsplit('/').next() == Some(w)).unwrap_or(0);
    ws[pos.saturating_add(1).min(ws.len())..].to_vec()
}
pub(crate) fn is_pure_file_write_cmd(cmd: &str) -> bool {
    const WR: &str = "cp|mv|rm|mkdir|rmdir|touch|chmod|chown|ln|dd|tee|truncate|install|echo|printf|cat|sed|cd|export|unset|set|shopt|local|readonly|true|:|perl|patch|awk|sort|uniq|cut|tr|ls|stat|head|tail|wc|pwd|find|nl";
    let segs = split_shell_segments(cmd);
    let mut it = segs.iter().map(|(s, _)| s.trim().trim_matches(['(', '{', ')', '}', ' ', '\t'])).filter(|s| !s.is_empty());
    let ok = |s: &str| {
        let w = cmd_head(s).0;
        let git_ro = w == "git" && crate::compaction::git_subcommand(&seg_args(s, w))
            .is_some_and(|sub| "status|diff|log|show|grep".split('|').any(|k| k == sub));
        let grep_ro = matches!(w, "grep" | "egrep" | "fgrep" | "rg")
            && (s.contains('>') || !crate::compaction::is_quiet_grep(&seg_args(s, w)));
        w.is_empty() || w.starts_with('>') || git_ro || grep_ro || WR.split('|').any(|k| k == w)
    };
    it.next().is_some_and(ok) && it.all(ok)
}
fn is_bash_file_edit(cmd: &str) -> bool {
    split_shell_segments(cmd).into_iter().any(|(raw, _)| {
        let w = cmd_head(raw).0;
        matches!(w, "python" | "python3")
            || (w == "cat" && (raw.contains('>') || raw.contains("<<")))
            || (matches!(w, "sed" | "perl")
                && seg_args(raw, w).iter().any(|f| f.starts_with("--in-place") || (f.starts_with('-') && !f.starts_with("--") && f.contains('i'))))
    })
}
fn is_single_chain_ro_bash(cmd: &str) -> bool {
    crate::compaction::is_trivial_inspect_bash(cmd)
        && split_shell_segments(cmd).into_iter().filter(|(s, _)| !s.trim().is_empty()).all(|(_, op)| matches!(op, ShellOp::End | ShellOp::Pipe))
}
fn shell_words(s: &str) -> Vec<&str> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while let Some(off) = b[i..].iter().position(|c| !c.is_ascii_whitespace()) {
        let (start, mut q) = (i + off, 0u8);
        i = start;
        while i < b.len() && (q != 0 || !b[i].is_ascii_whitespace()) {
            let c = b[i];
            if matches!(q, 0 | b'"') && c == b'\\' && i + 1 < b.len() { i += 2; continue; }
            q = if q == 0 && matches!(c, b'\'' | b'"') { c } else if q == c { 0 } else { q };
            i += 1;
        }
        out.push(&s[start..i]);
    }
    out
}
fn is_wide_slice(ws: &[&str], w: &str) -> bool {
    let n = |s: &str| s.trim_start_matches('+').parse::<u64>().ok();
    if matches!(w, "head" | "tail") {
        let p = ws.windows(2).any(|x| matches!(x[0], "-n" | "--lines") && n(x[1]) > Some(150));
        return p || ws.iter().any(|t| t.strip_prefix("-n").or_else(|| t.strip_prefix('-')).and_then(n) > Some(150));
    }
    let sed_w = |t: &&str| {
        let (a, b) = t.trim_matches(['\'', '"']).strip_suffix('p')?.split_once(',')?;
        Some(n(b)?.saturating_sub(n(a)?) >= 150)
    };
    w == "sed" && ws.iter().any(|t| sed_w(t) == Some(true))
}
fn bash_slice_target(cmd: &str) -> Opt<String> {
    const NL_F: &str = "-b|-d|-f|-h|-i|-l|-n|-s|-v|-w";
    if !is_single_chain_ro_bash(cmd) { return None; }
    let segs = split_shell_segments(cmd);
    let stages: Vec<_> = segs.into_iter().map(|(s, _)| s.trim()).filter(|s| !s.is_empty()).collect();
    let sl = |s: &&str| {
        let w = cmd_head(s).0;
        matches!(w, "head" | "tail") || (w == "sed" && shell_words(s).iter().any(|t| matches!(*t, "-n" | "--quiet" | "--silent")))
    };
    if !stages.iter().any(sl) { return None; }
    let mut found = None;
    for seg in stages {
        let (ws, w) = (shell_words(seg), cmd_head(seg).0);
        if is_wide_slice(&ws, w) { return None; }
        if found.is_some() || !matches!(w, "sed" | "head" | "tail" | "cat" | "nl") { continue; }
        let pos = ws.iter().position(|t| t.rsplit('/').next() == Some(w)).unwrap_or(0);
        let (r, mut i, mut skip, mut has_e) = (&ws[pos + 1..], 0, w == "sed", false);
        while let Some(&t) = r.get(i) {
            let ht = matches!(w, "head" | "tail") && matches!(t, "-n" | "-c" | "--lines" | "--bytes");
            if w == "sed" && (t.starts_with("-e") || t.starts_with("-f")) {
                (has_e, i) = (true, i + 1 + usize::from(t.len() == 2));
            } else if ht || (w == "nl" && NL_F.split('|').any(|f| f == t)) {
                i += 2;
            } else if t.starts_with('-') || (skip && !has_e) {
                (skip, i) = (skip && t.starts_with('-'), i + 1);
            } else {
                let f = t.trim_matches(['\'', '"']);
                found = (!f.is_empty() && !f.starts_with('-')).then(|| f.into());
                break;
            }
        }
    }
    found
}
fn read_slice_target(args: &serde_json::Value) -> Opt<String> {
    let fs = args["files"].as_array();
    let paths = crate::tools::read_target_paths(args);
    if fs.is_some_and(|a| a.len() >= 2) || paths.len() != 1 { return None; }
    let e = fs.filter(|a| a.len() == 1).map_or(args, |a| &a[0]);
    let lim = e["limit"].as_u64().is_some_and(|l| l <= 150);
    let rng = e["ranges"].as_array().filter(|a| a.len() == 1).is_some_and(|a| {
        let (s, end) = a[0].as_array().map_or((a[0]["start"].as_u64(), a[0]["end"].as_u64()), |p| {
            (p.first().and_then(serde_json::Value::as_u64), p.get(1).and_then(serde_json::Value::as_u64))
        });
        s.zip(end).is_some_and(|(s, end)| end.saturating_sub(s) <= 150)
    });
    (lim || rng).then(|| paths[0].clone())
}
pub(crate) fn is_masked_verify_cmd(cmd: &str) -> bool {
    const SINKS: &str = "tail|head|cat|wc|tee|cut|tr|true|:|awk|sed";
    const FILTER_SINKS: &str = "grep|rg|egrep|fgrep|sort|uniq";
    const KWS: &str = "cd|set|shopt|export|unset|local|readonly|if|elif|else|then|fi|for|while|until|do|done|case|esac";
    const SETUP: &str = "chmod|mkdir|rm|touch|ln";
    const TESTS: &str = "pytest|ctest|vitest|jest|mocha|rspec|phpunit|unittest|tox|nox|mypy|ruff|flake8|eslint|tsc|pyright|shellcheck";
    const RUNNERS: &str = "diff|cmp|test|[|[[|python|python3|node|ruby|bash|sh|zsh|go|cargo|npm|pnpm|yarn|bun|deno|dotnet|swift|zig|mvn|gradle|gradlew|rake|bundle|dune|bazel|make|cmake|ninja|gcc|g++|clang|clang++|rustc";
    const TSUBS: &str = "test|tests|check|clippy|vet|lint|verify|runtest";
    let (triv, has) = (crate::compaction::is_trivial_inspect_bash, |l: &str, w: &str| l.split('|').any(|k| k == w));
    let ex0 = |w: &str, a: Opt<&str>| w == "exit" && a.is_some_and(|x| x.trim_end_matches([')', '}']) == "0");
    let segs = split_shell_segments(cmd);
    fn clean_seg(raw: &str) -> &str { raw.trim().trim_matches(['(', '{', ')', '}', ' ', '\t']) }
    let is_test_head = |raw: &str| {
        let c = clean_seg(raw);
        has(TESTS, cmd_head(c).0)
            || c.split_whitespace().skip(1).any(|x| has(TSUBS, x))
            || c.contains("pytest") || c.contains("unittest")
    };
    let real_gate = |raw: &str| {
        let c = clean_seg(raw);
        let w = cmd_head(c).0;
        let local = c.split_whitespace().find(|t| !matches!(*t, "builtin" | "command" | "env") && !t.contains('=')).is_some_and(|t| t.starts_with("./"));
        !triv(c) && (has(TESTS, w) || has(RUNNERS, w) || local)
    };
    let and_has_gate = |start: usize| {
        for &(s, o) in &segs[start..] {
            if real_gate(s) { return true; }
            if !matches!(o, ShellOp::And | ShellOp::Pipe) { break; }
        }
        false
    };
    let pipe_head = |mut p: usize| {
        while p > 0 && segs[p - 1].1 == ShellOp::Pipe { p -= 1; }
        p
    };
    let and_gated = |from: usize| {
        let (p, mut j) = (pipe_head(from), from);
        while j < segs.len() && segs[j].1 == ShellOp::Pipe { j += 1; }
        !is_test_head(segs[p].0) && segs.get(j).is_some_and(|(_, o)| *o == ShellOp::And) && and_has_gate(j + 1)
    };
    let (mut pf, mut ee, mut work, mut semi, mut saved_rc) = (false, false, false, false, None::<&str>);
    for (idx, &(raw, op)) in segs.iter().enumerate() {
        let seg = raw.trim();
        update_shell_opts(seg, &mut pf, &mut ee);
        let core = seg.trim_start_matches(['(', '{', ' ', '\t']).trim_end_matches([' ', '\t']);
        if !core.is_empty() {
            let mut cap = false;
            if let Some((k, v)) = core.split_once('=').filter(|(k, _)| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
                if v.trim() == "$?" && semi && saved_rc.is_none() { (saved_rc, cap) = (Some(k), true); }
                else if saved_rc == Some(k) { saved_rc = None; }
            }
            let (w, a) = cmd_head(core);
            if !cap && !w.is_empty() && !w.starts_with('#') && !has(KWS, w) {
                let exit_rc = w == "exit" && saved_rc.is_some_and(|rc| a.is_some_and(|x| {
                    let x = x.trim_matches(['"', '\'']).trim_end_matches(')');
                    x == format!("${rc}") || x == format!("${{{rc}}}")
                }));
                if semi && exit_rc { (semi, saved_rc, work) = (false, None, false); }
                else if semi && !(saved_rc.is_some() && triv(core)) { return true; }
                else if !semi { work |= !triv(core) && !has(SETUP, w); }
            }
        }
        match op {
            ShellOp::Bg => return true,
            ShellOp::Pipe if !pf => {
                let (up, _) = cmd_head(seg);
                if seg.contains('<') || !matches!(up, "echo" | "printf") {
                    let down = segs[idx + 1..].iter().find(|(s, _)| !s.trim().is_empty()).map_or("", |(s, _)| cmd_head(s).0);
                    let test_filter = is_test_head(segs[pipe_head(idx)].0) && has(FILTER_SINKS, down);
                    if (discards_stderr(seg) || has(SINKS, down) || test_filter) && !and_gated(idx) { return true; }
                }
            }
            ShellOp::Semi | ShellOp::Newline if !ee && work => semi = true,
            ShellOp::Or => {
                if let Some((r, rop)) = segs.get(idx + 1) {
                    let rt = r.trim();
                    let (w, a) = cmd_head(rt);
                    let ok_next = !is_test_head(seg) && *rop == ShellOp::And && and_has_gate(idx + 2);
                    let masks = ex0(w, a)
                        || matches!(w, "true" | ":" | "echo" | "printf")
                        || has(SINKS, w)
                        || triv(rt)
                        || is_pure_file_write_cmd(rt);
                    if ex0(w, a) || (masks && !ok_next) { return true; }
                }
            }
            _ => {}
        }
    }
    saved_rc.is_some()
}
pub(crate) fn has_unhandled_crash_output(output: &str) -> bool {
    let last = output.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let pass = last == "OK"
        || last.starts_with("OK (")
        || (last.contains("test result: ok.") && last.contains("0 failed"))
        || (last.split_once(" passed").is_some_and(|(p, _)| p.ends_with(|c: char| c.is_ascii_digit()))
            && !last.contains(" failed")
            && !last.contains(" error"));
    if pass && !output.contains("test result: FAILED") { return false; }
    const PY: &str = "AssertionError|NameError|SyntaxError|ImportError|ModuleNotFoundError";
    output.lines().any(|raw| {
        let line = raw.trim();
        line.starts_with("Traceback (most recent call last):")
            || PY.split('|').any(|e| line.strip_prefix(e).is_some_and(|r| r.is_empty() || r.starts_with(':')))
            || line.split_once("Segmentation fault").is_some_and(|(pre, post)| {
                pre.is_empty()
                    || pre.ends_with(": ")
                    || post.contains("(core dumped)")
                    || pre.trim_end().rsplit_once(": ").is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            })
    })
}
fn looks_incomplete_reply(reply: &str) -> bool {
    let t = reply.trim();
    let mut open: Opt<(u8, usize)> = None;
    for l in t.lines() {
        let s = l.trim_start();
        let ch = s.as_bytes().first().copied().unwrap_or(0);
        let n = usize::from(matches!(ch, b'`' | b'~')) * s.bytes().take_while(|&b| b == ch).count();
        if n >= 3 {
            match open {
                None if ch == b'~' || !s[n..].contains('`') => open = Some((ch, n)),
                Some((oc, m)) if ch == oc && n >= m && s[n..].trim().is_empty() => open = None,
                _ => {}
            }
        }
    }
    t.is_empty() || open.is_some()
}
pub(crate) struct BashSnapshot {
    files: BTreeMap<PathBuf, Stamp>,
    before_pids: Option<HashSet<u32>>,
}
type RepeatSig = ([u8; 32], [u8; 32], bool);
#[derive(Default)]
pub(crate) struct ClosingState {
    pub(crate) mutated: BTreeMap<PathBuf, Stamp>,
    verified: HashMap<PathBuf, Stamp>,
    tool_edited: HashSet<PathBuf>,
    edit_counts: HashMap<PathBuf, usize>,
    loop_nudged: HashSet<PathBuf>,
    daemons: Vec<Daemon>,
    pub(crate) executed_rounds: usize,
    round_executed: bool,
    edit_cycle: u32,
    asked_cycle: Option<u32>,
    asked_failure: bool,
    asked_daemon: bool,
    asked_zero_edit: bool,
    emitted_count: u8,
    edited_after_bash: bool,
    pub(crate) last_bash_failed: bool,
    had_passing_bash: bool,
    had_streak_failure: bool,
    bash_repeat: Opt<(RepeatSig, usize, bool)>,
    bash_repeat_ws: Opt<Stamps>,
    single_ro_streak: u8,
    single_ro_next: usize,
    slice_target: Opt<(String, u8)>,
    slice_next: usize,
    pub(crate) cmd_streak: Opt<(String, String, u8)>,
    cmd_streak_next: usize,
    insp_streak: u8,
    single_edit_streak: u8,
    single_edit_next: usize,
    post_verify_ro: u8,
    converge_nudged: Opt<u32>,
    round_mutated: bool,
    spec_audited_cycle: Opt<u32>,
    edit_bash_wait: bool,
    edit_bash_pairs: u8,
    edit_bash_next: usize,
    bash_edit_streak: u8,
    bash_edit_next: usize,
    bash_ms_since_edit: u64,
    bash_timeouts_since_edit: u8,
    long_bash_nudged_cycle: Opt<u32>,
    thought_cut_iters: Vec<usize>,
}
pub(crate) struct ClosingCheck<'a> {
    project_root: &'a Path,
    pub(crate) root_canon: PathBuf,
    pub(crate) is_git: bool,
    pub(crate) initial_head: Option<String>,
    pub(crate) initial_files: BTreeMap<PathBuf, Stamp>,
    pub(crate) initial_truncated: bool,
    pub(crate) st: ClosingState,
}
impl<'a> ClosingCheck<'a> {
    pub(crate) fn new(project_root: &'a Path) -> Self {
        let rc = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let is_git = rc.ancestors().any(|d| d.join(".git").exists());
        let initial_head = is_git.then(|| git_head(&rc)).flatten();
        let (initial_files, initial_truncated) = if is_git { (Stamps::new(), false) } else { walk_nongit(&rc) };
        let st = ClosingState::default();
        Self { project_root, root_canon: rc, is_git, initial_head, initial_files, initial_truncated, st }
    }
    pub(crate) fn has_nongit_changes(&self) -> bool {
        let (cur, tr) = if self.is_git { return false; } else { walk_nongit(&self.root_canon) };
        if !self.initial_truncated && !tr { return cur != self.initial_files; }
        let mut dn: HashMap<(&Path, bool), usize> = HashMap::new();
        for p in self.initial_files.keys() {
            if let Some(d) = p.parent() { *dn.entry((d, is_bin_ext(p))).or_default() += 1; }
        }
        let ok = |p: &Path| p.parent().is_none_or(|d| dn.get(&(d, is_bin_ext(p))).is_none_or(|&n| n < 128));
        cur.iter().any(|(p, s)| self.initial_files.get(p).map_or_else(|| ok(p), |i| i != s))
    }
    pub(crate) fn has_workspace_changes(&self) -> bool {
        if self.is_git {
            self.initial_head != git_head(&self.root_canon)
                || !git_out(&self.root_canon, &["status", "--porcelain=v1", "--", "."]).trim().is_empty()
        } else {
            self.has_nongit_changes()
        }
    }
    pub(crate) fn is_dirty(&self) -> bool {
        let ver = &self.st.verified;
        self.st.mutated.iter().any(|(p, rec)| {
            let (cur, v) = (file_stamp(p, true), ver.get(p).copied());
            v.map_or(cur.is_some() || rec.is_none(), |v| cur != v)
        })
    }
    pub(crate) fn is_clean_verified(&self) -> bool {
        self.st.had_passing_bash && !self.is_dirty() && !self.st.last_bash_failed
    }
    pub(crate) fn observe_bash_time(&mut self, elapsed: std::time::Duration, output: &str) {
        self.st.bash_ms_since_edit = self.st.bash_ms_since_edit.saturating_add(elapsed.as_millis() as u64);
        if output.contains("timed out after ") {
            self.st.bash_timeouts_since_edit = self.st.bash_timeouts_since_edit.saturating_add(1);
        }
    }
    pub(crate) fn note_thought_cut(&mut self, iter: usize) -> bool {
        self.st.thought_cut_iters.retain(|&at| iter.saturating_sub(at) < 15);
        self.st.thought_cut_iters.push(iter);
        self.st.thought_cut_iters.len() >= 2
    }
    fn has_ws_edit(&self) -> bool {
        self.st.mutated.keys().any(|p| p.starts_with(&self.root_canon))
    }
    pub(crate) fn bash_loop_block(&self, name: &str, args: &serde_json::Value) -> Opt<&'static str> {
        let ((prev_cmd, _, _), streak, _) = self.st.bash_repeat?;
        if name != "bash"
            || streak < 6
            || self.st.daemons.iter().any(|d| proc_watch::alive_start(d.0) == Some(d.1))
        {
            return None;
        }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        let polling = cmd.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))).any(|w| w == "sleep");
        let same_ws = || self.st.bash_repeat_ws.as_ref().is_none_or(|ws| snapshot_ws(&self.root_canon, self.is_git, &self.st.mutated) == *ws);
        (!cmd.trim().is_empty() && !polling && ws_digest(&cmd, true) == prev_cmd && same_ws()).then_some(BASH_LOOP_BLOCK_NOTE)
    }
    pub(crate) fn observe_round(&mut self, calls: &[ToolCall]) {
        let mut_flag = std::mem::take(&mut self.st.round_mutated);
        let arg = |c: &ToolCall| serde_json::from_str::<serde_json::Value>(&c.function.arguments).unwrap_or_default();
        let cmd = |a: &serde_json::Value| crate::tools::bash_commands_for_notes(a).join(" && ");
        let ro = |c: &ToolCall| match c.function.name.as_str() {
            "read_file" | "grep" | "glob" | "list_dir" => true,
            "bash" => crate::compaction::is_trivial_inspect_bash(&cmd(&arg(c))),
            _ => false,
        };
        let all_ro = !mut_flag && !calls.is_empty() && calls.iter().all(ro);
        let one = (all_ro && calls.len() == 1).then(|| (calls[0].function.name.as_str(), arg(&calls[0])));
        let micro = one.as_ref().is_some_and(|(n, a)| match *n {
            "read_file" => {
                let fs = a["files"].as_array();
                let r = fs.filter(|v| v.len() == 1).map_or(a, |v| &v[0])["ranges"].as_array();
                fs.is_none_or(|v| v.len() < 2) && r.is_none_or(|v| v.len() < 2)
            }
            "bash" => is_single_chain_ro_bash(&cmd(a)),
            _ => true,
        });
        let raw = one.and_then(|(n, a)| match n {
            "read_file" => read_slice_target(&a),
            "bash" => bash_slice_target(&cmd(&a)),
            _ => None,
        });
        let (pr, rc) = (self.project_root, &self.root_canon);
        let slice = raw.map(|r| normalize_rel(pr, &r).or_else(|| normalize_rel(rc, &r)).unwrap_or_else(|| r.trim_start_matches("./").into()));
        const INSP_BINS: &str = "sed|cat|head|tail|ls|find|rg|grep|nm|objdump|strings|file|readelf|wc|stat|which";
        let skip = |w: &str| w.is_empty() || matches!(w, "cd" | "export" | "set" | "unset" | "sleep");
        let bcmd = (!mut_flag && calls.len() == 1 && calls[0].function.name == "bash").then(|| cmd(&arg(&calls[0])));
        let bhd = bcmd.as_deref().map(str::trim).filter(|c| c.len() <= 180 && !c.contains('\n') && !c.contains("<<")).and_then(|c| {
            let mut hs = split_shell_segments(c).into_iter().filter_map(|(x, _)| { let w = cmd_head(x).0; (!skip(w)).then_some(w) });
            let first = hs.next()?;
            hs.next().is_none().then(|| (first.to_owned(), c.to_owned()))
        });
        let insp_step = bhd.as_ref().is_some_and(|(h, c)| !c.contains("&&") && !c.contains(';') && INSP_BINS.split('|').any(|b| b == h));
        let single_edit = calls.len() == 1 && calls[0].function.name == "edit_file" && {
            let a = arg(&calls[0]);
            a.get("files").is_none() && crate::tools::verify_command(&a).is_none()
        };
        let unverified_edit = calls.len() == 1 && calls[0].function.name == "edit_file"
            && crate::tools::verify_command(&arg(&calls[0])).is_none();
        let single_bash = calls.len() == 1 && calls[0].function.name == "bash";
        let has_ws_edit = self.has_ws_edit();
        let s = &mut self.st;
        s.single_ro_streak = u8::from(micro) * s.single_ro_streak.saturating_add(1);
        s.insp_streak = u8::from(insp_step) * s.insp_streak.saturating_add(1);
        s.single_edit_streak = u8::from(single_edit) * s.single_edit_streak.saturating_add(1);
        if unverified_edit {
            if s.edit_bash_wait { s.edit_bash_pairs = 0; }
            s.edit_bash_wait = true;
        } else if single_bash && s.edit_bash_wait {
            s.edit_bash_wait = false;
            s.edit_bash_pairs = s.edit_bash_pairs.saturating_add(1);
        } else {
            (s.edit_bash_wait, s.edit_bash_pairs) = (false, 0);
        }
        match (slice, &mut s.slice_target) {
            (Some(p), Some((prev, n))) if *prev == p => *n = n.saturating_add(1),
            (Some(p), slot) => *slot = Some((p, 1)),
            (None, slot) => *slot = None,
        }
        match (bhd, &mut s.cmd_streak) {
            (Some((h, c)), Some((ph, pc, n))) if *ph == h && *pc != c => (*pc, *n) = (c, n.saturating_add(1)),
            (Some((h, c)), slot) => *slot = Some((h, c, 1)),
            (None, slot) => *slot = None,
        }
        let post = all_ro && has_ws_edit && s.edit_cycle > 0 && s.had_passing_bash && !s.last_bash_failed && !self.is_dirty();
        self.st.post_verify_ro = u8::from(post) * self.st.post_verify_ro.saturating_add(1);
    }
    pub(crate) fn take_loop_hint(&mut self) -> Opt<String> {
        if let Some((_, n, nudged)) = self.st.bash_repeat.as_mut().filter(|(_, n, d)| *n >= 3 && !*d) {
            *nudged = true;
            return Some(format!(
                "[harness: the same bash command repeated {n} times in a row with identical output and an unchanged workspace. Stop repeating it; change strategy, inspect the target differently, or verify your assumptions before retrying.]"
            ));
        }
        if self.st.had_streak_failure {
            let (nudged, ec) = (&self.st.loop_nudged, &self.st.edit_counts);
            let top = ec.iter().filter(|(p, &c)| c >= 5 && !nudged.contains(*p)).max_by(|(a, ca), (b, cb)| ca.cmp(cb).then_with(|| b.cmp(a)));
            if let Some((p, &count)) = top {
                let path = p.clone();
                self.st.loop_nudged.insert(path.clone());
                let name = path.strip_prefix(&self.root_canon).or_else(|_| path.strip_prefix(self.project_root)).unwrap_or(&path).display();
                return Some(format!("[harness: {name} has been edited {count} times without a passing verification. Step back, re-check your root assumptions, or isolate a minimal reproducer before editing again.]"));
            }
        }
        let (r, s) = (self.st.executed_rounds, &mut self.st);
        if s.bash_ms_since_edit >= 180_000 && s.bash_timeouts_since_edit >= 2 && s.long_bash_nudged_cycle != Some(s.edit_cycle) {
            s.long_bash_nudged_cycle = Some(s.edit_cycle);
            return Some(LONG_BASH_PACE_NOTE.into());
        }
        if s.bash_edit_streak >= 3 && r >= s.bash_edit_next {
            (s.bash_edit_streak, s.bash_edit_next) = (0, r + 8);
            return Some(BASH_EDIT_BYPASS_NOTE.into());
        }
        if s.edit_bash_pairs >= 2 && r >= s.edit_bash_next {
            (s.edit_bash_pairs, s.edit_bash_next) = (0, r + 8);
            return Some(EDIT_BASH_VERIFY_NOTE.into());
        }
        if s.post_verify_ro >= 6 && s.converge_nudged != Some(s.edit_cycle) {
            (s.converge_nudged, s.post_verify_ro, s.single_ro_streak, s.insp_streak) = (Some(s.edit_cycle), 0, 0, 0);
            return Some(CLEAN_PASS_CONVERGE_NOTE.into());
        }
        if s.slice_target.as_ref().is_some_and(|(_, n)| *n >= 3) && r >= s.slice_next {
            (s.slice_target, s.slice_next, s.single_ro_streak, s.insp_streak) = (None, r + 5, 0, 0);
            s.single_ro_next = s.single_ro_next.max(r + 5);
            return Some(SLICE_SPIN_NOTE.into());
        }
        if r >= s.cmd_streak_next && s.cmd_streak.as_ref().is_some_and(|(_, _, n)| *n >= 5) {
            let (h, _, n) = s.cmd_streak.take().unwrap();
            (s.cmd_streak_next, s.single_ro_streak, s.insp_streak) = (r + 6, 0, 0);
            return Some(format!("[harness: {n} consecutive single-command `{h}` calls. Batch or script the full inspection/check in one shell command instead of stepping one call per turn.]"));
        }
        if r >= s.cmd_streak_next && s.insp_streak >= 4 {
            let n = s.insp_streak;
            (s.cmd_streak_next, s.insp_streak, s.single_ro_streak, s.cmd_streak) = (r + 6, 0, 0, None);
            return Some(format!("[harness: {n} consecutive single-command bash inspection calls. Batch or script the full inspection in one shell command instead of stepping one call per turn.]"));
        }
        if r >= s.single_edit_next && s.single_edit_streak >= 3 {
            (s.single_edit_streak, s.single_edit_next) = (0, r + 8);
            return Some(SINGLE_EDIT_BATCH_NOTE.into());
        }
        if s.single_ro_streak >= 3 && r >= s.single_ro_next {
            (s.single_ro_streak, s.single_ro_next, s.insp_streak) = (0, r + 6, 0);
            return Some(MICRO_STEP_NOTE.into());
        }
        None
    }
    pub(crate) fn before_bash(&self, name: &str, args: &serde_json::Value) -> Opt<BashSnapshot> {
        if name != "bash" { return None; }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        let b = cmd.as_bytes();
        let amp = b.iter().enumerate().any(|(i, &c)| {
            c == b'&' && !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<')) && !matches!(b.get(i + 1), Some(b'&' | b'>'))
        });
        let may = amp || "setsid|nohup|daemon".split('|').any(|k| cmd.contains(k));
        let safe_ro = !may
            && crate::compaction::is_trivial_inspect_bash(&cmd)
            && !cmd.split_whitespace().any(|w| {
                matches!(w.rsplit('/').next(), Some("sed" | "less" | "more"))
                    || (cmd.contains("git") && w.starts_with("-c"))
            });
        let rep = self.st.bash_repeat.is_some_and(|((p, _, _), n, _)| n >= 2 && ws_digest(&cmd, true) == p);
        if safe_ro && !rep { return None; }
        let files = snapshot_ws(&self.root_canon, self.is_git, &self.st.mutated);
        Some(BashSnapshot { files, before_pids: may.then(proc_watch::pids) })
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
        (s.had_passing_bash, s.last_bash_failed, s.asked_failure) = (true, false, false);
        (s.edited_after_bash, s.had_streak_failure, s.post_verify_ro) = (false, false, 0);
    }
    fn mark_bash_fail(&mut self, clear_edited: bool) {
        let s = &mut self.st;
        (s.had_streak_failure, s.last_bash_failed, s.asked_failure, s.post_verify_ro) = (true, true, false, 0);
        s.edited_after_bash &= !clear_edited;
    }
    fn add_daemons(&mut self, found: Vec<Daemon>, cmd: &str) {
        let sh = shell_wraps_oneshot_build(cmd);
        let skip = |n: &str| is_oneshot_build_name(n) || (sh && matches!(n, "sh" | "bash" | "dash" | "zsh"));
        for d in found.into_iter().filter(|d| !skip(&d.2)) {
            if !self.st.daemons.iter().any(|x| x.0 == d.0 && x.1 == d.1) {
                self.st.daemons.push(d);
                self.st.asked_daemon = false;
            }
        }
    }
    fn bump_edit(&mut self, p: PathBuf, st: Stamp) {
        self.st.mutated.insert(p.clone(), st);
        *self.st.edit_counts.entry(p).or_insert(0) += 1;
    }
    pub(crate) fn record(
        &mut self, name: &str, args: &serde_json::Value, ran: bool, ok: bool, output: &str, pre: Opt<BashSnapshot>,
    ) -> bool {
        if !ran { return false; }
        self.st.round_executed = true;
        if matches!(name, "edit_file" | "write_file") && ok {
            (self.st.bash_repeat, self.st.bash_repeat_ws) = (None, None);
            let targets = crate::tools::edit_target_paths(args);
            let mut seen = HashSet::new();
            for raw in targets.iter().filter(|p| !is_scratch(p)) {
                let tracked = match normalize_rel(self.project_root, raw).or_else(|| normalize_rel(&self.root_canon, raw)) {
                    Some(r) if !is_meta(&r) => Some(fs::canonicalize(self.root_canon.join(&r)).unwrap_or_else(|_| self.root_canon.join(r))),
                    None if Path::new(raw).is_absolute() => {
                        let rp = Path::new(raw);
                        let p = fs::canonicalize(rp).unwrap_or_else(|_| rp.to_path_buf());
                        (!is_outside_meta(rp) && !is_outside_meta(&p)).then_some(p)
                    }
                    _ => None,
                };
                if let Some(p) = tracked.filter(|p| seen.insert(p.clone())) {
                    self.st.tool_edited.insert(p.clone());
                    self.bump_edit(p.clone(), file_stamp(&p, true));
                }
            }
            let mutated = !seen.is_empty();
            if mutated {
                (self.st.edit_cycle, self.st.edited_after_bash, self.st.post_verify_ro, self.st.round_mutated) =
                    (self.st.edit_cycle.saturating_add(1), true, 0, true);
                (self.st.bash_edit_streak, self.st.bash_ms_since_edit, self.st.bash_timeouts_since_edit) = (0, 0, 0);
                self.st.thought_cut_iters.clear();
            }
            if let Some(vcmd) = crate::tools::verify_command(args) {
                if let Some((_, rest)) = output.rsplit_once("\n[verify ") {
                    if let Some(body) = rest.strip_prefix("exit 0]") {
                        if !is_masked_verify_cmd(vcmd)
                            && !crate::compaction::is_trivial_inspect_bash(vcmd)
                            && !is_pure_file_write_cmd(vcmd)
                            && !has_unhandled_crash_output(body)
                        {
                            self.mark_verified();
                        }
                    } else if !rest.starts_with("skipped:") {
                        self.mark_bash_fail(true);
                    }
                }
            }
            return mutated || targets.iter().any(|p| !is_scratch(p));
        }
        if name != "bash" { return false; }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        self.add_daemons(detached_from_output(output), &cmd);
        if let Some(before) = pre.as_ref().and_then(|s| s.before_pids.as_ref()) {
            self.add_daemons(proc_watch::new_daemons(before, &self.root_canon), &cmd);
        }
        let (mut changed_paths, mut deleted_any, mut deleted_tracked, mut post_ws) = (Vec::new(), false, false, None);
        if let Some(snap) = pre {
            let after = snapshot_ws(&self.root_canon, self.is_git, &self.st.mutated);
            for (p, st) in &after {
                if snap.files.get(p) != Some(st) { changed_paths.push(p.clone()); }
            }
            for p in snap.files.keys().filter(|p| !after.contains_key(*p) && !p.exists()) {
                if self.st.tool_edited.contains(p) {
                    self.bump_edit(p.clone(), None);
                    deleted_tracked = true;
                } else {
                    self.st.mutated.remove(p);
                    self.st.verified.remove(p);
                    self.st.edit_counts.remove(p);
                }
                deleted_any = true;
            }
            post_ws = Some(after);
        }
        let was_dirty = self.is_dirty();
        let changed = deleted_any || !changed_paths.is_empty();
        let triv = crate::compaction::is_trivial_inspect_bash;
        let clean_pass = ok && !is_masked_verify_cmd(&cmd) && !has_unhandled_crash_output(output);
        let redir = cmd.contains('>') || cmd.contains("<<");
        let artifact_only = clean_pass
            && !deleted_any
            && !changed_paths.is_empty()
            && !triv(&cmd)
            && !is_pure_file_write_cmd(&cmd)
            && !(was_dirty && redir)
            && changed_paths.iter().all(|p| is_artifact_path(p));
        let ws_code_edit = !artifact_only && changed_paths.iter().any(|p| p.starts_with(&self.root_canon) && !is_artifact_path(p));
        for p in changed_paths {
            let st = file_stamp(&p, true);
            if artifact_only { self.st.mutated.insert(p, st); } else { self.bump_edit(p, st); }
        }
        if changed {
            self.st.round_mutated = true;
            if !artifact_only && (deleted_tracked || ws_code_edit || self.is_dirty()) {
                (self.st.edit_cycle, self.st.edited_after_bash, self.st.post_verify_ro) =
                    (self.st.edit_cycle.saturating_add(1), true, 0);
                (self.st.bash_ms_since_edit, self.st.bash_timeouts_since_edit) = (0, 0);
                self.st.thought_cut_iters.clear();
            }
            if ws_code_edit && is_bash_file_edit(&cmd) {
                self.st.bash_edit_streak = self.st.bash_edit_streak.saturating_add(1);
            }
            (self.st.bash_repeat, self.st.bash_repeat_ws) = (None, None);
        } else if !cmd.trim().is_empty() {
            let sig = (ws_digest(&cmd, true), ws_digest(output, false), ok);
            match &mut self.st.bash_repeat {
                Some((s, n, _)) if *s == sig => *n = n.saturating_add(1),
                slot => *slot = Some((sig, 1, false)),
            }
            self.st.bash_repeat_ws = post_ws;
        }
        let segs = split_shell_segments(&cmd);
        let trailing_v = segs.iter().rposition(|(_, op)| *op == ShellOp::And).is_some_and(|idx| {
            let rest = &segs[idx + 1..];
            !rest.is_empty()
                && rest.iter().all(|(s, _)| !s.contains('>') && !s.contains("<<"))
                && rest.iter().any(|(s, _)| { let s = s.trim(); !s.is_empty() && !triv(s) && !is_pure_file_write_cmd(s) })
        });
        let quiet_assert = segs.iter().any(|(s, _)| {
            let w = cmd_head(s).0;
            matches!(w, "cmp" | "diff" | "test" | "[" | "[[")
                || (matches!(w, "grep" | "egrep" | "fgrep" | "rg") && crate::compaction::is_quiet_grep(&seg_args(s, w)))
        });
        let t = output.trim();
        let e1 = matches!(t.strip_prefix("Error: ").unwrap_or(t), "exit code 1" | "exit code 1\n(no output)");
        let ro_triv = self.st.mutated.is_empty() && !changed && triv(&cmd);
        if !ok {
            if !ro_triv && !(self.st.had_passing_bash && !changed && e1 && !quiet_assert) { self.mark_bash_fail(!changed); }
        } else if clean_pass && ((artifact_only && !was_dirty) || (changed && trailing_v) || (!changed && !triv(&cmd) && !is_pure_file_write_cmd(&cmd))) {
            self.mark_verified();
        }
        changed
    }
    pub(crate) fn end_round(&mut self, batch_executed: bool) -> bool {
        let ran = batch_executed || std::mem::take(&mut self.st.round_executed);
        if ran { self.st.executed_rounds += 1; }
        ran
    }
    pub(crate) fn note_if_due(&mut self, i: usize, max: usize, ro: bool, reply: &str) -> Opt<String> {
        let env = std::env::var("OPENMAX_CHECK").ok();
        self.note_if_due_full(i, max, ro, reply, env.as_deref())
    }
    #[cfg(test)]
    fn note_if_due_with_env(&mut self, i: usize, n: usize, ro: bool, e: Opt<&str>) -> Opt<String> {
        self.note_if_due_full(i, n, ro, "Completed.", e)
    }
    pub(crate) fn note_if_due_full(&mut self, i: usize, n: usize, ro: bool, reply: &str, e: Opt<&str>) -> Opt<String> {
        let chk = e.is_some_and(|v| !v.is_empty() && !v.ends_with("-author"));
        if ro || chk || self.st.executed_rounds < 3 || i + 1 >= n || self.st.emitted_count >= 2 {
            return None;
        }
        let dirty = self.is_dirty();
        let has_ws_edit = self.has_ws_edit();
        let zero_edit_due = !self.st.asked_zero_edit
            && self.st.executed_rounds >= 5
            && self.st.mutated.is_empty()
            && looks_incomplete_reply(reply)
            && !self.has_workspace_changes();
        let s = &mut self.st;
        let unverified = dirty && s.asked_cycle != Some(s.edit_cycle);
        let failed_bash = !s.mutated.is_empty() && s.last_bash_failed && !s.asked_failure;
        let spec_audit_due = !dirty
            && has_ws_edit
            && !s.last_bash_failed
            && s.spec_audited_cycle != Some(s.edit_cycle)
            && s.asked_cycle != Some(s.edit_cycle)
            && s.converge_nudged != Some(s.edit_cycle);
        let note = if unverified && (s.edited_after_bash || !failed_bash) {
            Some(UNVERIFIED_EDIT_NOTE.into())
        } else if failed_bash {
            Some(FAILING_BASH_NOTE.into())
        } else if !s.asked_daemon {
            let gone = |d: &&Daemon| proc_watch::alive_start(d.0) != Some(d.1);
            let fmt = |d: &Daemon| format!("{} (pid {})", d.2, d.0);
            let ds: Vec<_> = s.daemons.iter().filter(gone).map(fmt).collect();
            (!ds.is_empty()).then(|| format!("[harness: background process(es) started in this session are no longer running: {}. Check whether the service crashed or should be restarted before finishing.]", ds.join(", ")))
        } else {
            None
        };
        let note = note
            .or_else(|| zero_edit_due.then(|| { s.asked_zero_edit = true; ZERO_EDIT_STOP_NOTE.into() }))
            .or_else(|| spec_audit_due.then(|| { s.spec_audited_cycle = Some(s.edit_cycle); SPEC_AUDIT_NOTE.into() }));
        if note.is_some() {
            (s.asked_cycle, s.asked_failure, s.asked_daemon, s.emitted_count) = (Some(s.edit_cycle), true, true, s.emitted_count.saturating_add(1));
        }
        note
    }
}
pub(crate) async fn save_note(core: &AC, id: &str, m: &mut Msgs, note: String) {
    insert_note(core, id, m, m.len(), note);
    crate::transcript::save_messages(core, id, m, false).await;
}
pub(crate) async fn maybe_closing_check(c: &mut ClosingCheck<'_>, core: &AC, sid: &str, m: &mut Msgs, bounds: (usize, usize), ro: bool, reply: &str) -> bool {
    let Some(note) = c.note_if_due(bounds.0, bounds.1, ro, reply) else { return false };
    save_note(core, sid, m, note).await;
    true
}
#[inline(never)]
pub(crate) fn request_budget_start_note(budget: usize, used: usize, noted: &mut usize) -> String {
    let pace = if used == 0 { ".".into() } else {
        let extra = budget_used(budget, used, noted).map_or(String::new(), |m| format!(" {m}"));
        format!(", set from your own pace: {used} to your first file change and command.{extra}")
    };
    format!("{BUDGET_NOTE_MARK} this task has a soft budget of {budget} model requests{pace} It is guidance, not a limit: plan to finish and verify the task within it.]")
}
#[inline(never)]
pub(crate) fn round_budget_note(b: &mut OU, p: Opt<f64>, u: usize, n: &mut usize) -> Opt<String> {
    if let Some(c) = p.filter(|_| b.is_none()) {
        let set = ((c * u as f64).ceil() as usize).max(u + 1);
        *b = Some(set);
        return Some(request_budget_start_note(set, u, n));
    }
    request_budget_note((*b)?, u, n)
}
pub(crate) fn request_budget_note(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    Some(format!("{BUDGET_NOTE_MARK} {} Prioritize finishing and verifying the task.]", budget_used(budget, used, noted)?))
}
fn budget_used(budget: usize, used: usize, noted: &mut usize) -> Opt<String> {
    *noted = BUDGET_MARKS.into_iter().rev().find(|&m| used.saturating_mul(100) >= m.saturating_mul(budget)).filter(|&m| m > *noted)?;
    Some(format!("{used} of {budget} requests used ({}%), {} left.", used.saturating_mul(100) / budget.max(1), budget.saturating_sub(used)))
}
pub(crate) async fn say_owed_budget_mark(
    core: &AC, sid: &str, m: &mut Msgs, budget: Opt<usize>, used: usize, noted: &mut usize, paced: bool,
) {
    let text = budget.filter(|_| used > 0).and_then(|b| request_budget_note(b, used, noted));
    let Some(text) = text else { return };
    let rw = !paced && m.last().is_some_and(|msg| msg.role == "tool");
    if rw { append_and_emit_note(core, sid, m, &text); } else { insert_note(core, sid, m, m.len(), text); }
    crate::transcript::save_messages(core, sid, m, rw).await;
}

pub(crate) async fn narrate_permissions_reload(
    core: &AC, sid: &str, root: &Path, perms: &TurnPermissions, fail_closed: Opt<String>, inert: Vec<String>, msgs: &mut [ChatMessage],
) {
    if let Some(reason) = fail_closed {
        let notice = vec![format!("permissions fail-closed: {reason}")];
        if !novel_policy_notices(core, sid, notice).await.is_empty() {
            let rel = ".openmax/permissions.toml";
            let abs = root.join(rel).to_string_lossy().into_owned();
            let ps = [abs.as_str(), rel, "./.openmax/permissions.toml"];
            let deny = |t, p| {
                let d = perms.evaluate(t, &serde_json::json!({"path": p}));
                matches!(d, crate::permissions::PermissionDecision::Deny { .. })
            };
            let ok: Vec<_> = ["write_file", "edit_file"].into_iter().filter(|&t| !ps.iter().any(|&p| deny(t, p))).collect();
            let clause = if ok.is_empty() {
                "a rule earlier this turn denies write_file and edit_file on this file too, so even the repair waits for the START OF THE NEXT TURN; read_file is not allowed".into()
            } else {
                format!("{} on exactly this file is still allowed and takes effect at the START OF THE NEXT TURN, not this one; read_file is NOT, so rewrite it from what you intended", ok.join("/"))
            };
            let msg = format!("[permissions.toml is now malformed ({reason}). Every tool call is DENIED for the rest of THIS turn - policy snapshots only narrow within a turn, never widen - and your repair ({clause}). openmax --check cannot run until then (bash is denied too).]");
            append_and_emit_note(core, sid, msgs, &msg);
        }
    }
    let novel = novel_policy_notices(core, sid, inert).await;
    if !novel.is_empty() {
        let msg = format!("{PERMISSION_NOTE_PREFIX_CLEAN}{}]", novel.join(NOTICE_JOINER));
        append_and_emit_note(core, sid, msgs, &msg);
    }
}
pub(crate) struct ChangeWatch {
    providers: Option<u64>,
    hooks: u64,
    approvals: Approvals,
}
impl ChangeWatch {
    pub(crate) fn new(core: &Core, reg: &Registry, root: &Path, canon: &Path) -> Self {
        Self {
            providers: crate::providers::providers_status(&core.data_dir).content_hash,
            hooks: crate::hooks::hooks_fingerprint(&core.data_dir, root),
            approvals: approval_state(core, reg, root, canon),
        }
    }
    pub(crate) fn resync_approvals(&mut self, c: &Core, r: &Registry, root: &Path, canon: &Path) {
        self.approvals = approval_state(c, r, root, canon);
    }
    pub(crate) fn after_mutation(
        &mut self, core: &AC, sid: &str, root: &Path, canon: &Path, reg: &Registry, msgs: &mut [ChatMessage],
    ) {
        let mut emit = |n: &str| append_and_emit_note(core, sid, msgs, n);
        let st = crate::providers::providers_status(&core.data_dir);
        if st.content_hash != self.providers {
            self.providers = st.content_hash;
            emit(&match &st.parse_error {
                Some(e) => format!("[providers.json changed but is invalid JSON: {e}. The provider catalog is EMPTY until this parses; any turn using settings.provider will fail at its start.]"),
                None => format!("[providers.json changed: {} provider(s) ({}). Endpoint resolution happens at turn start, so a provider or model switch applies from the next turn; switching this session's model is /model, which the user runs.]", st.count, st.names.join(", ")),
            });
        }
        let now = approval_state(core, reg, root, canon);
        let q = |p: &String| crate::doctor::shell_quote(Path::new(p));
        let mut rev: Vec<_> = now.iter().filter_map(|(n, s)| matches!(self.approvals.get(n), Some(None)).then(|| s.as_ref().map(|p| format!("{n} (openmax --approve {})", q(p)))).flatten()).collect();
        self.approvals = now;
        if !rev.is_empty() {
            rev.sort();
            emit(&format!("[approval revoked: the code these tools run changed since a human approved it, so the next call of each stops for a card: {}. Re-approve the exact bytes, or prove them first with openmax --check --run-examples.]", rev.join(", ")));
        }
        let h = crate::hooks::hooks_fingerprint(&core.data_dir, root);
        if h != self.hooks {
            self.hooks = h;
            let mode = core.approval_mode_canonical(canon);
            let d = Hooks::discover_for_mode(root, &core.data_dir, mode);
            let inert: Vec<_> = d.notices().iter().map(|f| hook_clause(f, "")).collect();
            let note = if mode == ApprovalMode::Auto {
                let mut n = d.fail_closed_reason().map_or_else(
                    || "[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt) under auto without content approval; a run started now from bash (openmax -p ...) runs them too.".into(),
                    |r| format!("[hook files changed. Invalid or unavailable hooks block tools from the next turn until repaired: {r}"),
                );
                let bad = d.cannot_start(root);
                if !bad.is_empty() { n.push_str(&format!("{} These cannot start as written: {}", if n.ends_with('.') { "" } else { "." }, bad.join(" | "))); }
                n + "]"
            } else if let Some(b) = d.fail_closed_reason() {
                format!("[hook files changed. A live gate is now failing closed: {b}. From the next turn every tool call is BLOCKED until the file is restored to its approved bytes or a human re-approves it (openmax --approve <path>, at a terminal outside any session).]")
            } else if inert.is_empty() {
                "[hook files changed. Hooks are discovered at turn start; approved hooks apply from the next turn.]".into()
            } else {
                format!("[hook files changed. Not running: {}. Hooks activate only after a human runs openmax --approve <path> at a terminal outside any session; until then the guarantee is NOT in force - say so if asked, do not claim it.]", inert.join(" | "))
            };
            emit(&note);
        }
        if let Some(note) = settings_drift_note(core) { emit(&note); }
    }
}
fn approval_state(c: &Core, r: &Registry, root: &Path, canon: &Path) -> Approvals {
    if c.approval_mode_canonical(canon) == ApprovalMode::Auto { return HashMap::new(); }
    r.tools.iter().filter(|s| matches!(s.kind, crate::registry::ToolKind::External(_)))
        .map(|s| (s.name.clone(), unapproved_capability(r, &c.data_dir, root, &s.name).map(|u| u.path)))
        .collect()
}
pub(crate) fn cut_off_call_error(max: usize, room: OU) -> String {
    let adv = room.map_or(SPLIT_ADVICE.into(), |r| format!("Your next reply alone may be up to {r} tokens: send this call again now, whole."));
    format!("Not run: your reply reached the output limit (max_tokens = {max}) while writing this call, so its arguments were cut off. {adv}")
}
pub(crate) fn malformed_args_snippet(raw: &str, err: Opt<&serde_json::Error>) -> String {
    let off = err.map_or(0, |e| {
        let ls = raw.split_inclusive('\n').take(e.line().saturating_sub(1));
        let pre: usize = ls.map(str::len).sum();
        pre.saturating_add(e.column().saturating_sub(1)).min(raw.len())
    });
    let lo = off.saturating_sub(60).min(raw.len().saturating_sub(120));
    let start = if off < 80 || raw.len() <= 120 { 0 } else { crate::text::ceil_char_boundary(raw, lo) };
    let sl = crate::compaction::take_note_bytes(&raw[start..], 120);
    let (pre, suf) = (["", "..."][usize::from(start > 0)], ["", "..."][usize::from(start + sl.len() < raw.len())]);
    format!("{pre}{sl}{suf}")
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CutKind {
    Thought,
    Text,
    Call,
    Lost,
    Unseen,
}
pub(crate) fn cut_kind(max: usize, r: &crate::client::CompletionResult) -> CutKind {
    if r.dropped_cut_tool_use { return CutKind::Call; }
    if r.dropped_cut_thinking { return CutKind::Thought; }
    let a = r.reasoning_content.as_deref().unwrap_or("");
    let b = r.reasoning.as_deref().unwrap_or("");
    let th = if b.len() > a.len() { b } else { a };
    let rd = r.reasoning_details.as_deref();
    let no_un = || rd.is_none_or(|raw| crate::client::details_repeat_plaintext(raw, th, false));
    let margin = (max as u64 / 8).max(256);
    let txt = estimate_tokens(r.content.len()) as u64;
    let th_t = estimate_tokens(th.len()) as u64;
    let arr = |rn: u64| rn.max(th_t).saturating_add(2 * txt);
    let has_text = !th.is_empty() || !r.content.is_empty();
    match r.usage.map(|u| (u.output_tokens, u.reasoning_tokens)) {
        Some((out, Some(rn))) if out.saturating_sub(arr(rn)) > margin => CutKind::Lost,
        Some((out, None)) if has_text && arr(0) * 4 < out && out - arr(0) > margin && no_un() => CutKind::Lost,
        None | Some((_, None)) if !has_text && rd.is_none() => CutKind::Unseen,
        _ if txt > margin => CutKind::Text,
        _ => CutKind::Thought,
    }
}
#[cold]
pub(crate) fn written_call_recovery(text: &str, schemas: &serde_json::Value) -> Opt<String> {
    use serde_json::Value;
    let text = text.trim();
    let mut names = schemas.as_array()?.iter().map(crate::registry::entry_name);
    if let Some(tagged) = text.strip_suffix("</tool_call>") {
        let (p, body) = tagged.split_once("<tool_call>")?;
        let ex = p.split_whitespace().last().is_some_and(|w| w.eq_ignore_ascii_case("example:"));
        let lead = p.ends_with('\n') && p.starts_with(char::is_alphanumeric) && body.starts_with(['\n', '\r']);
        if !(p.is_empty() || (lead && !p.contains("```") && !p.contains("~~~") && !ex)) { return None; }
        static CALLEE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#"^\{\s*("(?:[^"\\]|\\.)*")\s*:\s*("(?:[^"\\]|\\.)*")"#).unwrap()
        });
        let body = body.trim();
        if let Some(caps) = CALLEE.captures(body) {
            let (_, [k, n]) = caps.extract();
            if serde_json::from_str::<String>(k).ok()? != "name" { return None; }
            let n: String = serde_json::from_str(n).ok()?;
            return Some(if names.clone().any(|o| o == n) {
                written_call_note(serde_json::from_str::<Value>(body).is_ok())
            } else {
                format!("[tool call written as text: nothing ran; that tool was not offered, and the available tools are {}. Use the API if the task requires a tool.]", names.collect::<Vec<_>>().join(", "))
            });
        }
        let sep = |c: char| c.is_whitespace() || c == '<';
        let head = body.split(sep).next().unwrap_or_default();
        return (body.contains(['<', '\n']) && names.any(|o| o == head)).then(|| written_call_note(false));
    }
    let json = if let Some(f) = text.strip_prefix("```") {
        let (info, b) = f.split_once('\n')?;
        matches!(info.trim(), "" | "json").then(|| b.strip_suffix("\n```"))??.trim()
    } else {
        text.starts_with('{').then_some(text)?
    };
    let v: Value = serde_json::from_str(json).ok()?;
    let m = v.as_object()?;
    let args = m.get("arguments").or_else(|| m.get("parameters"))?;
    let name = m.get("name")?.as_str()?;
    (m.len() == 2 && args.is_object() && names.any(|o| o == name)).then(|| written_call_note(true))
}
#[cold]
fn written_call_note(valid: bool) -> String {
    let issue = [" The arguments were not valid JSON.", ""][usize::from(valid)];
    format!("[tool call written as text: nothing ran.{issue} Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]")
}
pub(crate) fn reply_cut_note(max: usize, kind: CutKind, room: OU, kept: bool) -> String {
    let b = match kind {
        CutKind::Call | CutKind::Lost => {
            let t = room.map_or_else(|| format!(", and written again whole it will be cut the same way. {SPLIT_ADVICE}"), |r| format!(". The next reply alone may be up to {r} tokens: send that call again now, whole."));
            format!("while writing something that did not arrive here, most likely one tool call larger than the limit; nothing of it ran{t}")
        }
        CutKind::Unseen => {
            let t = room.map_or_else(|| format!("If it was a call, written again whole it will be cut the same way. {SPLIT_ADVICE}"), |r| format!("The next reply alone may be up to {r} tokens: if it was a call, send it again now, whole."));
            format!("and nothing of the reply arrived here: either thinking that is not shown, or a tool call larger than the limit, which did not run. {t}")
        }
        CutKind::Text => {
            let t = room.map_or_else(|| "Continue the text from exactly where it stopped, without repeating any of it.".into(), |r| format!("The next reply alone may be up to {r} tokens: continue the text from exactly where it stopped, without repeating any of it."));
            format!("while writing text. {t}")
        }
        CutKind::Thought => {
            let (mid, end) = if kept {
                ("", "emit your tool call now with minimal extra reasoning.")
            } else {
                (" and was not retained", "skip long deliberation and emit your tool call now.")
            };
            format!("in reasoning before any tool call{mid}; {end}")
        }
    };
    format!("[reply cut: it reached max_tokens ({max}) {b}]")
}
pub(crate) fn thought_loop_note(max: usize) -> String {
    const ACT: &str = "run a short script or tool call to inspect, compute, or edit instead of deriving in thought, or give your final answer now.";
    format!("[reply cut: it reached max_tokens ({max}) in reasoning repeatedly without emitting a tool call, so the circular thought was not retained. Immediately {ACT}]")
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn continuation_note(cap: bool, ask: &mut bool, lim: usize, k: CutKind, r: OU, kept: bool, lp: bool, rep_th: bool) -> String {
    if cap && lp && k == CutKind::Thought {
        thought_loop_note(lim)
    } else if cap && rep_th && k == CutKind::Thought {
        let mid = if kept { "" } else { " and was not retained" };
        format!("[reply cut: it reached max_tokens ({lim}) in reasoning before any tool call{mid}; write a short script to compute or test directly instead of deriving in prose, or emit your tool call now.]")
    } else if cap {
        reply_cut_note(lim, k, r, kept)
    } else {
        *ask = true;
        "[empty reply: it had no text and no tool call. Continue the task: call a tool, or give the final answer.]".into()
    }
}
pub(crate) fn drop_trailing_cut_thoughts(msgs: &mut Msgs) -> bool {
    let is_cut = |m: &ChatMessage| m.harness_note && m.role == "user" && m.content.as_deref().is_some_and(|c| c.starts_with("[reply cut:"));
    let is_ev = |m: &ChatMessage| is_cut(m) && m.content.as_deref().is_some_and(|c| c.contains("circular thought"));
    let is_th = |m: &ChatMessage| {
        let empty = m.content.as_deref().is_none_or(|c| c.trim().is_empty());
        m.role == "assistant" && empty && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
    };
    let (mut i, mut cut) = (msgs.len(), None);
    while i > 0 {
        let m = &msgs[i - 1];
        if is_th(m) || is_ev(m) { (i, cut) = (i - 1, Some(i - 1)); }
        else if is_cut(m) || (m.harness_note && m.role == "user") { i -= 1; }
        else { break; }
    }
    let Some(start) = cut else { return false };
    let tail = msgs.split_off(start);
    msgs.extend(tail.into_iter().filter(|m| !is_th(m) && !is_cut(m)));
    true
}
pub(crate) fn gc_recovered_cut_turns(msgs: &mut Msgs, start: usize, end: usize) -> bool {
    const ERR: &str = "Not run: your reply reached the output limit";
    const KEEP: &str = "[harness: |[execution policy: |[policy notice: |[permission notice: |[settings.json |[providers.json |[hook files |[approval ";
    let end = end.min(msgs.len());
    if start >= end { return false; }
    let (mut drop, mut i) = (vec![false; end - start], start);
    let cut_t = |m: &ChatMessage| {
        let s = m.content.as_deref().unwrap_or("");
        m.role == "tool" && s.strip_prefix("Error: ").unwrap_or(s).starts_with(ERR)
    };
    while i < end {
        let m = &msgs[i];
        let empty = m.content.as_deref().is_none_or(|c| c.trim().is_empty());
        let calls = m.tool_calls.as_deref().unwrap_or(&[]);
        if m.role == "assistant" && empty && !calls.is_empty() {
            let mut j = i + 1;
            while j < end && msgs[j].role == "tool" { j += 1; }
            let run = &msgs[i + 1..j];
            let hit = |id: &str| run.iter().any(|r| r.tool_call_id.as_deref() == Some(id));
            if !run.is_empty() && run.iter().all(cut_t) && calls.iter().all(|c| hit(&c.id)) {
                drop[i - start..j - start].fill(true);
            }
            i = j;
        } else {
            let c = m.content.as_deref().unwrap_or("");
            drop[i - start] = m.harness_note && m.role == "user" && c.starts_with("[reply cut:") && c.contains("did not arrive");
            i += 1;
        }
    }
    let sl = |o: &Opt<String>| o.as_deref().map_or(0, str::len);
    let (mut toks, mut bytes) = (0usize, 0usize);
    for (o, _) in drop.iter().enumerate().filter(|(_, d)| **d) {
        let m = &msgs[start + o];
        toks += m.estimated_tokens();
        let rd = m.reasoning_details.as_deref().map_or(0, |r| r.get().len());
        bytes += sl(&m.content) + sl(&m.reasoning_content) + sl(&m.reasoning) + rd;
        for c in m.tool_calls.iter().flatten() {
            let ex = c.extra_content.as_deref().map_or(0, |e| e.get().len());
            bytes += c.function.name.len() + c.function.arguments.len() + ex;
        }
    }
    if toks < 1_024 && bytes < 4_000 { return false; }
    let mut kept = Vec::with_capacity(end - start);
    for (off, msg) in msgs.drain(start..end).enumerate() {
        if !drop[off] {
            kept.push(msg);
        } else if msg.role == "tool" {
            let c = msg.content.as_deref().unwrap_or("");
            let hdr = crate::prompt::NOTE_HEADER;
            let (head, trail) = c.split_once(hdr).map_or((c, None), |(h, r)| (h, Some(format!("{hdr}{r}"))));
            for l in head.lines().skip(1).filter(|l| KEEP.split('|').any(|p| l.starts_with(p))) {
                kept.push(ChatMessage::note(l));
            }
            kept.extend(trail.map(ChatMessage::note));
        }
    }
    msgs.splice(start..start, kept);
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
        let before = "[reply cut: it reached max_tokens (4096) in reasoning before any tool call; emit your tool call now with minimal extra reasoning.]";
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
            // With room, a cut thought gets non-anchoring action guidance (no token ceiling anchor),
            // and anything else is asked for whole, not in parts.
            let roomy = reply_cut_note(4_096, kind, Some(16_384), true);
            match kind {
                CutKind::Thought => assert_eq!(roomy, before, "{case}"),
                CutKind::Text => assert_eq!(roomy, "[reply cut: it reached max_tokens (4096) while writing text. The next reply alone may be up to 16384 tokens: continue the text from exactly where it stopped, without repeating any of it.]", "{case}"),
                CutKind::Call | CutKind::Lost | CutKind::Unseen => assert!(roomy.contains("The next reply alone may be up to 16384 tokens") && roomy.ends_with("again now, whole.]") && !roomy.contains("in parts"), "{case}: {roomy}"),
            }
            assert_eq!(kind == CutKind::Text, want == "text", "{case}");
        }
        assert_eq!(
            reply_cut_note(16_384, CutKind::Thought, Some(32_768), false),
            "[reply cut: it reached max_tokens (16384) in reasoning before any tool call and was not retained; skip long deliberation and emit your tool call now.]"
        );
        assert_eq!(
            reply_cut_note(16_384, CutKind::Thought, None, false),
            "[reply cut: it reached max_tokens (16384) in reasoning before any tool call and was not retained; skip long deliberation and emit your tool call now.]"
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
            false,
        );
        assert_eq!(loop_with_room, thought_loop_note(16_384));
        assert!(
            loop_with_room.contains("circular thought was not retained")
                && !loop_with_room.contains("32768")
                && loop_with_room.contains("Immediately run a short script or tool call"),
            "{loop_with_room}"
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
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE)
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
            !cc.is_dirty(),
            "reverted file matches verified SHA-256"
        );
        assert_eq!(
            cc.note_if_due_with_env(4, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE),
            "reverted edit cycle stays clean (only warm 1-shot spec audit, never UNVERIFIED_EDIT_NOTE)"
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());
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

        // Compound write + real verify clears dirty state!
        let pre2 = cc.before_bash(
            "bash",
            &serde_json::json!({"command": "echo c > f.txt && test -s f.txt"}),
        );
        std::fs::write(dir.join("f.txt"), "c\n").unwrap();
        assert!(cc.record(
            "bash",
            &serde_json::json!({"command": "echo c > f.txt && test -s f.txt"}),
            true,
            true,
            "",
            pre2
        ));
        assert!(!cc.is_dirty());
        assert_eq!(
            cc.note_if_due_with_env(4, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE)
        );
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
            &serde_json::json!({"path": "a.txt", "verify": "test -s a.txt"}),
            true,
            true,
            "wrote\n[verify exit 0]\nok",
            None,
        );
        assert!(!cc.is_dirty());
        assert_eq!(
            cc.note_if_due_with_env(3, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE)
        );
        cc.st.emitted_count = 0;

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
        let pre2 = cc.before_bash("bash", &serde_json::json!({"command": "test -s a.txt"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "test -s a.txt"}),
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

        // PID reuse protection: live process with mismatched start_time is ALWAYS caught regardless of poll delay.
        let mut cc2 = ClosingCheck::new(&dir);
        bump_rounds(&mut cc2, 3);
        cc2.st.daemons.push((
            std::process::id(),
            st.wrapping_add(999_999),
            "reused".into(),
        ));
        let reused_note = cc2
            .note_if_due_with_env(3, 20, false, None)
            .expect("mismatched start_time must always detect dead original");
        assert!(reused_note.contains("reused"), "{reused_note}");

        // One-shot background builds (`make`, `cargo`, `setsid sh -c 'cargo build' &`) are NEVER tracked as persistent daemons!
        let mut cc3 = ClosingCheck::new(&dir);
        bump_rounds(&mut cc3, 3);
        let mut build_child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let bpid = build_child.id();
        for (cmd, label) in [
            ("setsid make -j4 &", "make"),
            ("nohup cargo build --release &", "cargo"),
            ("setsid sh -c 'cd /app && cargo build' >/dev/null 2>&1 &", "sh"),
        ] {
            let b_out = format!("ok\n[Processes they started outside the group are still running: {label} ({bpid})]");
            let pre_b = cc3.before_bash("bash", &serde_json::json!({"command": cmd}));
            cc3.record("bash", &serde_json::json!({"command": cmd}), true, true, &b_out, pre_b);
        }
        assert!(cc3.st.daemons.is_empty(), "one-shot builds must not be tracked as daemons: {:?}", cc3.st.daemons);
        let _ = build_child.kill();
        let _ = build_child.wait();
        assert!(
            cc3.note_if_due_with_env(4, 20, false, None).is_none(),
            "finished background build must never false-alarm daemon_gone"
        );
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
    fn closing_check_edit_doom_loop_breaker_requires_streak_failure_and_resets_on_verify() {
        let proj = temp_ws("loop-proj");
        let outside = temp_ws("loop-out");
        std::fs::write(proj.join("a.py"), "v0\n").unwrap();
        std::fs::write(proj.join("b.py"), "v0\n").unwrap();
        let ext_file = outside.join("ext.py");
        std::fs::write(&ext_file, "v0\n").unwrap();

        // 5 clean consecutive edits with NO failing bash/verify must NEVER trigger loop hint.
        let mut cc = ClosingCheck::new(&proj);
        for i in 1..=6 {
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
                "clean edits without failure must never fire loop hint (at {i})"
            );
        }

        // Once a failing bash occurs in this streak, take_loop_hint fires once for a.py.
        let pre_fail = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            false,
            "Error: exit code 1\n1 failed",
            pre_fail,
        );
        let hint = cc
            .take_loop_hint()
            .expect("5+ edits after failing bash must trigger loop hint");
        assert!(hint.contains("a.py has been edited 6 times"), "{hint}");
        // Further edits in same streak do not re-fire for the same file.
        std::fs::write(proj.join("a.py"), "v7\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.py"}),
            true,
            true,
            "ok",
            None,
        );
        assert!(cc.take_loop_hint().is_none());

        // Passing bash verification resets edit_counts, loop_nudged, AND had_streak_failure!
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
        assert!(!cc.st.had_streak_failure);

        // Next 5 clean consecutive edits after verify must NOT fire because had_streak_failure reset.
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
            assert!(cc.take_loop_hint().is_none());
        }

        // Inline failing verify sets had_streak_failure and triggers loop hint on 5+ edits.
        std::fs::write(proj.join("a.py"), "r6\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "a.py", "verify": "pytest"}),
            true,
            true,
            "edited\n[verify exit code 1]\nboom",
            None,
        );
        let hint2 = cc
            .take_loop_hint()
            .expect("failing inline verify must enable loop hint");
        assert!(hint2.contains("a.py has been edited 6 times"), "{hint2}");

        // Outside-root file displays its full path once failing streak is active.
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
            .expect("outside-root 5 edits during failing streak must trigger loop hint");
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
    fn closing_check_excludes_ephemeral_logs_wheels_and_untracked_bash_deletes() {
        let dir = temp_ws("ephemeral-cleanup");
        std::fs::write(dir.join("app.py"), "print(1)\n").unwrap();
        std::fs::write(dir.join("old_archive.tar"), "raw\n").unwrap();

        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 4);

        // Daemon logs, pid/lock/tmp/out/whl files written during bash must NOT count as workspace edits.
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        for name in [
            "service.log",
            "nohup.out",
            "server.pid",
            "app.lock",
            "scratch.tmp",
            "pillow-10.0.0-cp312-linux_x86_64.whl",
        ] {
            std::fs::write(dir.join(name), "ephemeral\n").unwrap();
        }
        let changed = cc.record(
            "bash",
            &serde_json::json!({"command": "pytest"}),
            true,
            true,
            "ok",
            pre,
        );
        assert!(!changed, "ephemeral log/out/pid/lock/tmp/whl writes must be excluded");
        assert!(cc.st.mutated.is_empty());

        // Edit app.py and verify cleanly.
        std::fs::write(dir.join("app.py"), "print(2)\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "app.py"}),
            true,
            true,
            "ok",
            None,
        );
        let pre_v = cc.before_bash("bash", &serde_json::json!({"command": "python3 app.py"}));
        cc.record(
            "bash",
            &serde_json::json!({"command": "python3 app.py"}),
            true,
            true,
            "2",
            pre_v,
        );
        assert!(!cc.is_dirty());

        // Deleting a pre-existing file never edited by edit_file/write_file (e.g. cleanup `rm -f`)
        // must NOT mark it as an unverified edit!
        let pre_rm = cc.before_bash(
            "bash",
            &serde_json::json!({"command": "rm -f old_archive.tar pillow-*.whl"}),
        );
        let _ = std::fs::remove_file(dir.join("old_archive.tar"));
        let _ = std::fs::remove_file(dir.join("pillow-10.0.0-cp312-linux_x86_64.whl"));
        let rm_changed = cc.record(
            "bash",
            &serde_json::json!({"command": "rm -f old_archive.tar pillow-*.whl"}),
            true,
            true,
            "",
            pre_rm,
        );
        assert!(rm_changed, "CE-4c: non-git rm of untracked file reports changed=true without dirtying clean state");
        assert!(!cc.is_dirty());
        assert_eq!(
            cc.note_if_due_with_env(4, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE)
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());

        // Deleting a file that WAS edited via edit_file/write_file in this session DOES dirty ClosingCheck.
        let pre_del_app = cc.before_bash("bash", &serde_json::json!({"command": "rm -f app.py"}));
        let _ = std::fs::remove_file(dir.join("app.py"));
        let del_app_changed = cc.record(
            "bash",
            &serde_json::json!({"command": "rm -f app.py"}),
            true,
            true,
            "",
            pre_del_app,
        );
        assert!(del_app_changed);
        assert!(cc.is_dirty());
        assert_eq!(
            cc.note_if_due_with_env(5, 20, false, None).as_deref(),
            Some(UNVERIFIED_EDIT_NOTE)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_tracks_initial_head_and_git_workspace_changes() {
        let dir = temp_ws("git-ws-state");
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
        std::fs::write(dir.join("lib.py"), "x = 1\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());

        let mut cc = ClosingCheck::new(&dir);
        assert!(cc.is_git);
        assert!(cc.initial_head.as_deref().is_some_and(|h| h.len() >= 40));
        assert_eq!(cc.st.executed_rounds, 0);
        assert!(cc.st.mutated.is_empty());
        assert!(!cc.has_workspace_changes());

        std::fs::write(dir.join("lib.py"), "x = 2\n").unwrap();
        assert!(cc.has_workspace_changes(), "uncommitted git change detected");
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "second"]).status.success());
        assert!(cc.has_workspace_changes(), "HEAD advance detected even when working tree is clean");

        cc.record(
            "edit_file",
            &serde_json::json!({"path": "lib.py", "verify": "pytest -q"}),
            true,
            true,
            "edited\n[verify exit 0]\n1 passed",
            None,
        );
        assert!(!cc.st.mutated.is_empty());
        assert!(!cc.is_dirty());
        assert!(!cc.st.last_bash_failed);
        assert_eq!(cc.st.mutated.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn masked_verify_cmd_and_crash_output_hygiene_reject_false_verifications() {
        for masked in [
            "python3 convert_masks.py 2>/dev/null | tail -1",
            "python3 convert_masks.py 2>/dev/null | grep ok",
            "python3 convert_masks.py 2> /dev/null | python3 check.py",
            "python3 convert_masks.py 2>>/dev/null | grep ok",
            "python3 convert_masks.py >/dev/null 2>&1 | grep ok",
            "cargo test 2>&1 | head -n 20",
            "pytest |& tee /tmp/out.log",
            "pytest | cat",
            "pytest | wc -l",
            "pytest | cut -d: -f1",
            "pytest | tr a-z A-Z",
            "pytest | awk '{print}'",
            "pytest | sed -n '1,5p'",
            "pytest | true",
            "pytest | :",
            "python3 test.py || true",
            "python3 test.py || :",
            "python3 test.py || true && echo ok",
            "python3 test.py || echo failed",
            "pytest || echo ok",
            "pytest || { echo ok; }",
            "pytest || { exit 0; }",
            "python3 test.py || printf 'failed\\n'",
            "python3 test.py || exit 0",
            "python3 test.py || (exit 0)",
            "cargo test; echo done",
            "cargo test\necho done",
            "pytest; echo done",
            "pytest tests/\necho done",
            "pytest -q; true",
            "pytest -q; :",
            "pytest -q; exit 0",
            "set +e; pytest; echo done",
            "python3 - <<'EOF'\nassert 1 == 1\nEOF\necho done",
            "set +o pipefail; pytest | tail -1",
            "set -- -o pipefail; pytest | tail -1",
            "python3 - <<'EOF' | tail -1\nprint(1)\nEOF",
            "pytest &",
            "pytest & echo done",
            "echo 'hi' < missing.txt | tail -1",
            "echo 'input' | python3 solve.py | tail -1",
            "cargo check\ncargo test",
            "cargo check; cargo test",
            "vim -es -u NONE -c 'q' ; echo \"exit=$?\" ; cmp a b",
            "pytest; rc=$?; echo done",
            "pytest; rc=$?; rc=0; exit $rc",
            "cargo check; rc=$?; cargo test; exit $rc",
            "pytest 2>&1 >/dev/null | grep ok",
        ] {
            assert!(is_masked_verify_cmd(masked), "expected masked: {masked}");
        }
        for clean in [
            "pytest -q",
            "pytest; rc=$?; exit $rc",
            "pytest; rc=$?; echo done; exit \"$rc\"",
            "pytest; status=$?; exit ${status}",
            "cargo test --workspace",
            "set -o pipefail; python3 convert_masks.py | tail -1",
            "set -opipefail; python3 convert_masks.py | tail -1",
            "set -euo pipefail; python3 convert_masks.py | tail -1; echo done",
            "echo \"=== verify ===\"\npytest",
            "echo check\ncargo test",
            "vim -es -u NONE -c 'q' && cmp a b",
            "cd /app; pytest",
            "cd /app; pytest && echo done",
            "curl -s http://localhost:8000 | sort | uniq -c",
            "python3 test.py | python3 validator.py",
            "set -e; pytest; echo done",
            "set -e\npytest tests/\necho done",
            "set -e\npython3 - <<'EOF'\nassert 1 == 1\nEOF\necho done",
            "export FOO=1; pytest -q",
            "export FOO=1\npytest -q",
            "FOO=1 BAR=2; pytest -q",
            "python3 -c 'import sys; assert 1 == 1'",
            r#"python3 -c "import sys; print('a | b')""#,
            "grep -E 'foo|bar' out.txt",
            "python3 - <<'EOF'\nimport sys; assert 1 == 1\nprint('a | b')\nEOF",
            "grep -q foo <<< 'a | b; c'",
            "find . -name '*.py' -exec python3 -m py_compile {} \\;",
            "if grep -q ok out.txt; then echo pass; fi",
            "if grep -q ok out.txt\nthen\n  echo pass\nfi",
            "for x in a b; do\n  pytest \"$x\"\ndone",
            "{\n  pytest -q\n}",
            "pytest -q || exit 1",
            "pytest -q || exit",
            "pytest -q >| /tmp/out.log",
            "pytest -q 2>&1",
            "pytest -q &>/tmp/out.log",
            "echo \"input\" | python3 solve.py",
            "printf '1\\n2\\n' | python3 solve.py",
            "pkill -f server || true && pytest -q",
            "echo c > f.txt && true",
            "pytest -q; # trailing comment",
            "pytest -q\n\n",
        ] {
            assert!(!is_masked_verify_cmd(clean), "expected clean: {clean}");
        }

        for crash in [
            "Traceback (most recent call last):\n  File \"a.py\", line 1\nValueError: bad",
            "NameError: name 'foo' is not defined",
            "  AssertionError: expected 42",
            "SyntaxError: invalid syntax",
            "ImportError: cannot import name 'x'",
            "ModuleNotFoundError: No module named 'foo'",
            "AssertionError",
            "Segmentation fault (core dumped)",
            "bash: line 1: 4219 Segmentation fault ./a.out",
            "sh: 1: ./a.out: Segmentation fault",
            "Traceback (most recent call last):\nAssertionError: boom\n1 failed, 4 passed in 0.2s",
            "Traceback (most recent call last):\nAssertionError: boom\ntest result: FAILED. 0 passed; 1 failed\ntest result: ok. 2 passed; 0 failed",
        ] {
            assert!(has_unhandled_crash_output(crash), "expected crash: {crash}");
        }
        for ok_out in [
            "12 passed in 0.42s",
            "test errors::test_syntax_error ... ok\ntest errors::test_name_error ... ok",
            "PASSED tests/test_parser.py::test_assertion_error_handling",
            "Checking ImportError fallback paths... all green",
            "Checking Segmentation fault handling... all green",
            "test_segfault: expected Segmentation fault message",
            "Traceback (most recent call last):\n  File \"app.py\", line 5\nValueError: expected\n=== 5 passed in 0.12s ===",
            "Traceback (most recent call last):\nAssertionError: expected\ntest result: ok. 3 passed; 0 failed; 0 ignored",
            "Traceback (most recent call last):\nNameError: expected\n----------------------------------------------------------------------\nRan 2 tests in 0.001s\n\nOK",
            "",
        ] {
            assert!(!has_unhandled_crash_output(ok_out), "expected ok output: {ok_out}");
        }

        // End-to-end ClosingCheck::record: masked pipe, fallback & exit-0 crash output must NOT verify edits!
        let dir = temp_ws("hygiene");
        std::fs::write(dir.join("app.py"), "x = 1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);
        cc.record("write_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        assert!(cc.is_dirty());

        // Masked pipeline exits 0 -> still dirty!
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "python3 app.py 2>/dev/null | tail -1"}));
        cc.record("bash", &serde_json::json!({"command": "python3 app.py 2>/dev/null | tail -1"}), true, true, "", pre);
        assert!(cc.is_dirty(), "unmasked pipe without pipefail must not verify edits");

        // Exit-0 multi-line output containing NameError traceback -> still dirty!
        let pre2 = cc.before_bash("bash", &serde_json::json!({"command": "echo verify\npython3 run.py"}));
        cc.record("bash", &serde_json::json!({"command": "echo verify\npython3 run.py"}), true, true, "verify\nTraceback (most recent call last):\nNameError: bad", pre2);
        assert!(cc.is_dirty(), "unhandled crash output must not verify edits even on exit 0");

        // Inline verify with masked fallback -> still dirty!
        std::fs::write(dir.join("app.py"), "x = 2\n").unwrap();
        cc.record(
            "edit_file",
            &serde_json::json!({"path": "app.py", "verify": "python3 app.py || echo ok"}),
            true,
            true,
            "edited\n[verify exit 0]\nok",
            None,
        );
        assert!(cc.is_dirty(), "masked inline verify must not verify edits");

        // Clean multi-line `\n` verification script -> verifies!
        let pre_ml = cc.before_bash("bash", &serde_json::json!({"command": "echo '=== verify ==='\npython3 app.py"}));
        cc.record("bash", &serde_json::json!({"command": "echo '=== verify ==='\npython3 app.py"}), true, true, "=== verify ===\nok", pre_ml);
        assert!(!cc.is_dirty(), "normal multi-line verification script must verify edits");

        // Neither `| head` nor `| tail` without `pipefail` preserves upstream exit status, so both stay masked even on passing tail lines.
        std::fs::write(dir.join("app.py"), "x = 3\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        assert!(cc.is_dirty());
        let pre_head = cc.before_bash("bash", &serde_json::json!({"command": "pytest | head -n 5"}));
        cc.record("bash", &serde_json::json!({"command": "pytest | head -n 5"}), true, true, "3 passed in 0.1s", pre_head);
        assert!(cc.is_dirty(), "| head must ALWAYS stay masked even with pass text");
        let pre_tail_ok = cc.before_bash("bash", &serde_json::json!({"command": "pytest | tail -n 5"}));
        cc.record("bash", &serde_json::json!({"command": "pytest | tail -n 5"}), true, true, "3 passed in 0.42s\nok", pre_tail_ok);
        assert!(cc.is_dirty(), "| tail without pipefail must stay masked even when tail lines say ok/passed");

        // Clean `set -o pipefail` pipeline with clean output -> verifies!
        std::fs::write(dir.join("app.py"), "x = 4\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        assert!(cc.is_dirty());
        let pre3 = cc.before_bash("bash", &serde_json::json!({"command": "set -o pipefail; python3 app.py | tail -1"}));
        cc.record("bash", &serde_json::json!({"command": "set -o pipefail; python3 app.py | tail -1"}), true, true, "ok", pre3);
        assert!(!cc.is_dirty(), "set -o pipefail clean run must verify edits");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_trivial_inspect_hygiene_and_commonmark_fence_matching() {
        let dir = temp_ws("ro-qa-hygiene");
        std::fs::write(dir.join("src.rs"), "pub fn main() {}\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 5);

        // Read-only exit-1 `rg` no-match or `ls` missing path must NOT latch `last_bash_failed`.
        for (cmd, out) in [
            ("rg nonexistent src.rs", "exit code 1\n(no output)"),
            ("rg -i branch src.rs", "exit code 1\n(no output)"),
            ("ls missing_file.rs", "Error: exit code 2\nls: cannot access 'missing_file.rs'"),
        ] {
            let pre = cc.before_bash("bash", &serde_json::json!({"command": cmd}));
            cc.record("bash", &serde_json::json!({"command": cmd}), true, false, out, pre);
            assert!(!cc.st.last_bash_failed, "{cmd} must not latch last_bash_failed when read-only");
        }
        assert!(cc.note_if_due_full(5, 30, false, "Answer complete.", None).is_none());

        // Mutating / non-pure-RO commands (git branch, sed -i, git diff --output) MUST latch last_bash_failed!
        for cmd in ["git branch -D nope", "sed -n -i 's/a/b/' src.rs", "git diff --output=/nope/x"] {
            let mut cc_m = ClosingCheck::new(&dir);
            bump_rounds(&mut cc_m, 5);
            let pre = cc_m.before_bash("bash", &serde_json::json!({"command": cmd}));
            cc_m.record("bash", &serde_json::json!({"command": cmd}), true, false, "Error: exit code 1", pre);
            assert!(cc_m.st.last_bash_failed, "{cmd} must latch last_bash_failed on failure");
        }

        // Non-trivial read-only failure sets last_bash_failed, and a subsequent passing trivial inspect
        // must NEVER clear it (nor call mark_verified), BUT read-only Q&A (mutated.is_empty()) NEVER fires FAILING_BASH_NOTE!
        let pre_f = cc.before_bash("bash", &serde_json::json!({"command": "python3 -c 'raise SystemExit(2)'"}));
        cc.record("bash", &serde_json::json!({"command": "python3 -c 'raise SystemExit(2)'"}), true, false, "Error: exit code 2", pre_f);
        assert!(cc.st.last_bash_failed);
        let pre_ok = cc.before_bash("bash", &serde_json::json!({"command": "rg main src.rs"}));
        cc.record("bash", &serde_json::json!({"command": "rg main src.rs"}), true, true, "1:pub fn main() {}", pre_ok);
        assert!(cc.st.last_bash_failed, "trivial inspect must NOT clear prior last_bash_failed");
        assert!(!cc.st.had_passing_bash, "trivial inspect must not call mark_verified()");
        assert!(cc.note_if_due_full(6, 30, false, "Answer complete.", None).is_none(), "mutated.is_empty() must never fire FAILING_BASH_NOTE on read-only Q&A");

        // CommonMark fence matching in looks_incomplete_reply (both backticks and tildes):
        let nested_4 = "Here is how to open a fenced block:\n````markdown\nExample:\n```rust\n````";
        assert!(!looks_incomplete_reply(nested_4));
        assert!(cc.note_if_due_full(7, 30, false, nested_4, None).is_none());
        assert!(!looks_incomplete_reply("````md\n```rust\nfn a() {}\n```\n````"));
        assert!(!looks_incomplete_reply("```rust\nfn a() {}\n````"));
        assert!(!looks_incomplete_reply("```inline```"));
        assert!(!looks_incomplete_reply("~~~rust\nfn a() {}\n~~~"));
        assert!(!looks_incomplete_reply("~~~~md\n```rust\nfn a() {}\n```\n~~~~"));
        assert!(!looks_incomplete_reply("~~~rust\nfn a() {}\n~~~~"));
        // Genuinely unclosed backtick or tilde fences (or mismatched fence chars / too-short closers) ARE incomplete!
        assert!(looks_incomplete_reply("```python\nx = 1"));
        assert!(looks_incomplete_reply("````markdown\n```rust\nfn a() {}\n```"));
        assert!(looks_incomplete_reply("```python\nx = 1\n``` not a closing fence"));
        assert!(looks_incomplete_reply("~~~python\nx = 1"));
        assert!(looks_incomplete_reply("~~~python\nx = 1\n```"));
        assert!(looks_incomplete_reply("```python\nx = 1\n~~~"));
        assert!(looks_incomplete_reply("~~~~python\nx = 1\n~~~"));
        assert!(looks_incomplete_reply("~~~python\nx = 1\n~~~ not a closing fence"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_edit_premature_stop_guard_strictly_catches_empty_and_unclosed_fences_only() {
        let dir = temp_ws("zero-edit-guard");
        std::fs::write(dir.join("src.rs"), "fn main() {}\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 12);

        // Read-only Q&A answers — short, thorough, or ending in `:` / `...` — are NEVER intercepted!
        for ok_reply in [
            "done",
            "The entry point is `main()` in `src.rs`, which initializes the loop and exits cleanly.",
            "Looking at the disassembly, the next offset is 0x400:",
            "Wait...",
        ] {
            assert!(cc.note_if_due_full(12, 50, false, ok_reply, None).is_none(), "must not false-fire on {ok_reply:?}");
        }

        // Read-only mode (ro == true) -> NEVER intercepted even on empty/unclosed fence!
        assert!(cc.note_if_due_full(12, 50, true, "   ", None).is_none());
        assert!(cc.note_if_due_full(12, 50, true, "```python\nx = 1", None).is_none());

        // Empty / whitespace-only stop after >=5 rounds with 0 edits -> fires ZERO_EDIT_STOP_NOTE ONCE!
        assert_eq!(
            cc.note_if_due_full(12, 50, false, "   \n\t ", None).as_deref(),
            Some(ZERO_EDIT_STOP_NOTE)
        );
        // Strictly 1-shot: second empty attempt does NOT re-fire.
        assert!(cc.note_if_due_full(13, 50, false, "", None).is_none());

        // Unclosed code fence after >=5 rounds with 0 edits fires ONCE.
        let mut cc3 = ClosingCheck::new(&dir);
        bump_rounds(&mut cc3, 12);
        assert_eq!(
            cc3.note_if_due_full(12, 50, false, "```python\ndef solve():", None).as_deref(),
            Some(ZERO_EDIT_STOP_NOTE)
        );
        assert!(cc3.note_if_due_full(13, 50, false, "```python\ndef solve():", None).is_none());

        // Non-git workspace file change suppresses zero-edit guard even on empty reply.
        let mut cc5 = ClosingCheck::new(&dir);
        bump_rounds(&mut cc5, 6);
        std::fs::write(dir.join("deliverable.txt"), "done\n").unwrap();
        assert!(cc5.note_if_due_full(6, 50, false, "", None).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failing_bash_loop_breaker_hints_at_3x_blocks_at_6x_and_resets_on_edit_or_change() {
        let dir = temp_ws("bash-loop");
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        // Prior passing bash must NOT disable failing-bash loop detection on empty exit-1 probes!
        let pre_ok = cc.before_bash("bash", &serde_json::json!({"command": "true"}));
        cc.record("bash", &serde_json::json!({"command": "true"}), true, true, "", pre_ok);

        let args1 = serde_json::json!({"command": "objdump -d bin | grep foo"});
        let args_trim = serde_json::json!({"command": "  objdump -d bin | grep foo \n"});
        for i in 1..=6 {
            let args = if i % 2 == 0 { &args_trim } else { &args1 };
            assert!(cc.bash_loop_block("bash", args).is_none(), "must not block before 6 failures (at {i})");
            let pre = cc.before_bash("bash", args);
            cc.record("bash", args, true, false, "exit code 1\n(no output)", pre);
            let hint = cc.take_loop_hint();
            if i == 3 {
                assert!(hint.as_deref().is_some_and(|h| h.contains("repeated 3 times in a row")), "{hint:?}");
            } else {
                assert!(hint.is_none(), "hint should fire only at 3x (at {i}): {hint:?}");
            }
        }
        // After 6 identical failures with unchanged workspace, 7th attempt (even with outer trim whitespace) is blocked!
        assert_eq!(cc.bash_loop_block("bash", &args1), Some(BASH_LOOP_BLOCK_NOTE));
        assert_eq!(cc.bash_loop_block("bash", &args_trim), Some(BASH_LOOP_BLOCK_NOTE));
        // Different command is NOT blocked, and meaningful whitespace inside quotes or heredocs is preserved!
        assert!(cc.bash_loop_block("bash", &serde_json::json!({"command": "strings bin | head"})).is_none());
        let quoted_one = serde_json::json!({"command": "grep \"a b\" a.txt"});
        let quoted_two = serde_json::json!({"command": "grep \"a  b\" a.txt"});
        for _ in 1..=6 {
            let pre = cc.before_bash("bash", &quoted_one);
            cc.record("bash", &quoted_one, true, false, "exit code 1", pre);
            let _ = cc.take_loop_hint();
        }
        assert_eq!(cc.bash_loop_block("bash", &quoted_one), Some(BASH_LOOP_BLOCK_NOTE));
        assert!(cc.bash_loop_block("bash", &quoted_two).is_none(), "corrected whitespace inside quotes must not be blocked");

        // External file change on disk (outside tool calls) unblocks retry immediately!
        std::fs::write(dir.join("a.txt"), "external fix\n").unwrap();
        assert!(cc.bash_loop_block("bash", &quoted_one).is_none(), "external workspace change must release bash_loop_block");

        // Workspace edit via tool also resets streak and unblocks!
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "a.txt"}), true, true, "ok", None);
        assert!(cc.bash_loop_block("bash", &args1).is_none());

        // Different output resets streak!
        for i in 1..=5 {
            let pre = cc.before_bash("bash", &args1);
            cc.record("bash", &args1, true, false, "exit code 1\nerr A", pre);
            let _ = cc.take_loop_hint();
            assert!(cc.bash_loop_block("bash", &args1).is_none(), "at {i}");
        }
        let pre_diff = cc.before_bash("bash", &args1);
        cc.record("bash", &args1, true, false, "exit code 1\nerr B", pre_diff);
        assert_eq!(cc.st.bash_repeat.map(|(_, n, _)| n), Some(1));
        assert!(cc.bash_loop_block("bash", &args1).is_none());

        // Identical PASSING (ok == true) repeats with unchanged workspace ALSO nudge at 3x and block at 6x!
        let pass_args = serde_json::json!({"command": "./mips_run prog.bin"});
        for i in 1..=6 {
            let pre = cc.before_bash("bash", &pass_args);
            cc.record("bash", &pass_args, true, true, "pc=0x1000\n", pre);
            let hint = cc.take_loop_hint();
            if i == 3 {
                assert!(hint.as_deref().is_some_and(|h| h.contains("repeated 3 times in a row")), "{hint:?}");
            }
        }
        assert_eq!(cc.bash_loop_block("bash", &pass_args), Some(BASH_LOOP_BLOCK_NOTE));

        // Polling with `sleep` keeps the 3x hint but is NEVER hard-blocked at 6x!
        let poll_args = serde_json::json!({"command": "sleep 2 && curl -sf http://127.0.0.1:8080/health"});
        let mut saw_poll_hint = false;
        for _ in 1..=7 {
            assert!(cc.bash_loop_block("bash", &poll_args).is_none(), "sleep polling must not be hard-blocked");
            let pre = cc.before_bash("bash", &poll_args);
            cc.record("bash", &poll_args, true, false, "exit code 7\n(no output)", pre);
            if cc.take_loop_hint().as_deref().is_some_and(|h| h.contains("repeated 3 times in a row")) {
                saw_poll_hint = true;
            }
        }
        assert!(saw_poll_hint, "3x non-blocking hint still fires for polling commands");
        assert!(cc.bash_loop_block("bash", &poll_args).is_none(), "sleep polling stays unblocked past 6x");

        // Non-standalone `sleep` substring (e.g. `cat sleep.txt`) is NOT exempt!
        let not_sleep = serde_json::json!({"command": "cat sleep.txt | grep ready"});
        for _ in 1..=6 {
            let pre = cc.before_bash("bash", &not_sleep);
            cc.record("bash", &not_sleep, true, false, "exit code 1", pre);
            let _ = cc.take_loop_hint();
        }
        assert_eq!(cc.bash_loop_block("bash", &not_sleep), Some(BASH_LOOP_BLOCK_NOTE));

        // While any tracked session daemon is alive, 6x hard block is also exempted (resumes once dead).
        #[cfg(target_os = "linux")]
        {
            let self_pid = std::process::id();
            let self_start = proc_watch::alive_start(self_pid).expect("current pid alive");
            cc.st.daemons.push((self_pid, self_start, "server".into()));
            assert!(cc.bash_loop_block("bash", &not_sleep).is_none(), "live session daemon exempts 6x hard block");
            cc.st.daemons.clear();
            cc.st.daemons.push((self_pid, self_start.wrapping_add(1), "dead-server".into()));
            assert_eq!(cc.bash_loop_block("bash", &not_sleep), Some(BASH_LOOP_BLOCK_NOTE), "dead daemon does not exempt 6x block");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_resolves_git_subdir_snapshot_and_dedups_edit_counts() {
        let top = temp_ws("subdir-dedup");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&top)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.py"), "x = 1\n").unwrap();
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());

        let mut cc = ClosingCheck::new(&sub);
        // P1 #7: bash mutation inside git subdir resolves against toplevel (not sub/sub/a.py).
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "echo 'x = 2' > a.py"}));
        std::fs::write(sub.join("a.py"), "x = 2\n").unwrap();
        assert!(cc.record("bash", &serde_json::json!({"command": "echo 'x = 2' > a.py"}), true, true, "", pre));
        let canon_a = std::fs::canonicalize(sub.join("a.py")).unwrap();
        assert!(cc.st.mutated.contains_key(&canon_a), "mutated={:?}", cc.st.mutated);

        // P2 #14: single edit_file/write_file call mentioning ./a.py and a.py increments edit_counts once.
        cc.st.edit_counts.clear();
        let batch = serde_json::json!({
            "files": [
                {"path": "./a.py", "content": "x = 3\n"},
                {"path": "a.py", "content": "x = 3\n"}
            ]
        });
        assert!(cc.record("write_file", &batch, true, true, "ok", None));
        assert_eq!(cc.st.edit_counts.get(&canon_a), Some(&1));

        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn closing_check_nongit_tracks_text_and_binaries_independently_up_to_depth_3() {
        let dir = temp_ws("nongit-1024");
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        for i in 0..80 {
            fs::write(dir.join(format!("assets/img_{i:02}.png")), b"\x89PNG\r\n").unwrap();
        }
        for i in 0..70 {
            fs::write(dir.join(format!("data/f_{i:02}.txt")), format!("row {i}\n")).unwrap();
        }
        let mut cc = ClosingCheck::new(&dir);
        assert!(!cc.is_git);
        assert!(!cc.initial_truncated);
        assert_eq!(cc.initial_files.len(), 150, "70 txt + 80 png tracked independently");
        assert!(!cc.has_nongit_changes());

        let pre = cc.before_bash("bash", &serde_json::json!({"command": "mkdir -p a/b/c && echo ok > a/b/c/out.txt"}));
        fs::create_dir_all(dir.join("a/b/c/d")).unwrap();
        fs::write(dir.join("a/b/c/out.txt"), "ok\n").unwrap();
        fs::write(dir.join("a/b/c/d/too_deep.txt"), "deep\n").unwrap();
        let changed = cc.record("bash", &serde_json::json!({"command": "mkdir -p a/b/c && echo ok > a/b/c/out.txt"}), true, true, "", pre);
        assert!(changed, "depth-3 deliverable must be tracked even with >64 existing files");
        assert!(cc.has_nongit_changes());
        assert!(cc.st.mutated.contains_key(&cc.root_canon.join("a/b/c/out.txt")));
        assert!(!cc.st.mutated.contains_key(&cc.root_canon.join("a/b/c/d/too_deep.txt")), "depth 4 stays outside <4 walk");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_nongit_detects_bash_binary_deliverables_without_false_verifying_prior_edits() {
        let dir = temp_ws("nongit-bin");
        fs::write(dir.join("train.py"), "v = 1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 4);

        // Prior edit to train.py makes ClosingCheck dirty.
        fs::write(dir.join("train.py"), "v = 2\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "train.py"}), true, true, "ok", None);
        assert!(cc.is_dirty());

        // Bash generates binary deliverables (`stolen_A1.npy`, `output.db`) with no trailing verify:
        // must detect the binary outputs (`changed == true`) and NOT falsely verify `train.py`!
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "python3 train.py"}));
        fs::write(dir.join("stolen_A1.npy"), b"\x93NUMPY\x01\x00\x00").unwrap();
        fs::write(dir.join("output.db"), b"SQLite format 3\0").unwrap();
        let changed = cc.record("bash", &serde_json::json!({"command": "python3 train.py"}), true, true, "done", pre);
        assert!(changed, "bash-created binary deliverables must count as mutations");
        assert!(cc.is_dirty(), "creating binary deliverables must not false-verify prior edits");
        assert!(cc.has_nongit_changes());
        assert!(cc.st.mutated.contains_key(&cc.root_canon.join("stolen_A1.npy")));
        assert!(cc.st.mutated.contains_key(&cc.root_canon.join("output.db")));

        // Subsequent clean verification command verifies both train.py and the binary deliverables.
        let pre2 = cc.before_bash("bash", &serde_json::json!({"command": "python3 check.py"}));
        let changed2 = cc.record("bash", &serde_json::json!({"command": "python3 check.py"}), true, true, "ok", pre2);
        assert!(!changed2);
        assert!(!cc.is_dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_nongit_per_dir_cap_prevents_sibling_starvation_and_detects_pure_deletions() {
        // Part A: pure deletion in non-truncated workspace triggers has_nongit_changes().
        let clean = temp_ws("nongit-pure-del");
        fs::write(clean.join("keep.txt"), "stay\n").unwrap();
        fs::write(clean.join("obsolete.txt"), "bye\n").unwrap();
        let cc_clean = ClosingCheck::new(&clean);
        assert!(!cc_clean.initial_truncated);
        assert!(!cc_clean.has_nongit_changes());
        fs::remove_file(clean.join("obsolete.txt")).unwrap();
        assert!(cc_clean.has_nongit_changes(), "pure deletion must be detected when not truncated");
        let _ = fs::remove_dir_all(&clean);

        // Part B: 150 text + 150 binary files in bigdir/ cap at 128 each without starving sibling out/.
        let big = temp_ws("nongit-per-dir-cap");
        fs::create_dir_all(big.join("bigdir")).unwrap();
        fs::create_dir_all(big.join("out")).unwrap();
        for i in 0..150 {
            fs::write(big.join(format!("bigdir/f_{i:03}.txt")), format!("{i}\n")).unwrap();
            fs::write(big.join(format!("bigdir/img_{i:03}.png")), b"\x89PNG\r\n").unwrap();
        }
        fs::write(big.join("out/existing.txt"), "base\n").unwrap();
        let cc = ClosingCheck::new(&big);
        assert!(cc.initial_truncated, "overflowing 128 per-dir cap must set initial_truncated");
        assert_eq!(cc.initial_files.len(), 257, "128 txt + 128 png in bigdir + 1 sibling file");
        assert!(cc.initial_files.contains_key(&cc.root_canon.join("out/existing.txt")), "sibling dir must not be starved");
        assert!(!cc.has_nongit_changes());

        // Deleting bigdir/f_000.txt shifts pre-existing bigdir/f_128.txt into the saturated window:
        // must not trigger a false-new change for the shifted-in file.
        fs::remove_file(big.join("bigdir/f_000.txt")).unwrap();
        assert!(!cc.has_nongit_changes(), "shifted-in file in saturated dir must not false-trigger");

        // Creating a deliverable in non-saturated sibling dir `out/` IS detected even when truncated.
        fs::write(big.join("out/deliverable.csv"), "k,v\n1,2\n").unwrap();
        assert!(cc.has_nongit_changes(), "new file in non-saturated sibling dir must be detected");
        let _ = fs::remove_dir_all(&big);
    }

    #[test]
    fn gc_recovered_cut_turns_splices_large_ballast_and_preserves_prefix_steers_and_notes() {
        let mk_thought = |n: usize| {
            let mut m = ChatMessage::assistant(None, None);
            m.reasoning_content = Some("t".repeat(n));
            m
        };
        let mk_cut_call = |id: &str, rlen: usize| {
            let mut m = ChatMessage::assistant(
                None,
                Some(vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: crate::types::ToolCallFunction { name: "write_file".into(), arguments: "{}".into() },
                    extra_content: None,
                }]),
            );
            m.reasoning_content = Some("r".repeat(rlen));
            m
        };
        let cut_note = ChatMessage::note(reply_cut_note(4096, CutKind::Thought, None, true));

        // 1. Tiny cut (< 4000 bytes and < 1024 tokens) stays untouched.
        let mut tiny = vec![ChatMessage::system("sys"), ChatMessage::user("go"), mk_thought(64), cut_note.clone()];
        let tiny_end = tiny.len();
        assert!(!gc_recovered_cut_turns(&mut tiny, 2, tiny_end));
        assert_eq!(tiny.len(), 4);

        // 2. Active pure-thought cuts are NEVER spliced on Turn t+2 (preserving working plan & avoiding re-thinking cuts).
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            mk_thought(5_000),
            cut_note.clone(),
            ChatMessage::note("[harness: request budget: 50% used.]"),
            ChatMessage::user("steer mid-cut"),
        ];
        let end = msgs.len();
        assert!(!gc_recovered_cut_turns(&mut msgs, 2, end), "active pure-thought cut must stay intact");
        assert_eq!(msgs.len(), 6);

        // 3. Large truncated-call pair with appended budget note & trailing NOTE_HEADER: splices pair, preserves appended notices.
        let err_with_notes = format!(
            "Error: {} Arguments sent: {{...\n[harness: request budget: 75% used.]{NOTE_SEPARATOR}{NOTE_HEADER}\n\n- tool: ok",
            cut_off_call_error(4096, Some(16384))
        );
        let mut cut_call_msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            mk_cut_call("c_cut", 4_500),
            ChatMessage::tool("c_cut", err_with_notes),
        ];
        let end = cut_call_msgs.len();
        assert!(gc_recovered_cut_turns(&mut cut_call_msgs, 2, end));
        assert_eq!(cut_call_msgs.len(), 4, "prefix(2) + 2 preserved notes: {cut_call_msgs:?}");
        assert!(cut_call_msgs[2].harness_note && cut_call_msgs[2].content.as_deref() == Some("[harness: request budget: 75% used.]"));
        assert!(cut_call_msgs[3].harness_note && cut_call_msgs[3].content.as_deref().is_some_and(|c| c.starts_with(NOTE_HEADER)));

        // 4. Multi-call assistant where call #1 succeeded and call #2 was cut: NEVER drops the executed call!
        let mut mixed = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            {
                let mut m = ChatMessage::assistant(
                    None,
                    Some(vec![
                        ToolCall { id: "c_ok".into(), kind: "function".into(), function: crate::types::ToolCallFunction { name: "list_dir".into(), arguments: "{}".into() }, extra_content: None },
                        ToolCall { id: "c_cut".into(), kind: "function".into(), function: crate::types::ToolCallFunction { name: "write_file".into(), arguments: "{}".into() }, extra_content: None },
                    ]),
                );
                m.reasoning_content = Some("x".repeat(6_000));
                m
            },
            ChatMessage::tool("c_ok", "a.txt\n"),
            ChatMessage::tool("c_cut", format!("Error: {}", cut_off_call_error(4096, None))),
        ];
        let end = mixed.len();
        assert!(!gc_recovered_cut_turns(&mut mixed, 2, end), "mixed reply with executed sibling must stay intact");
        assert_eq!(mixed.len(), 5);

        // 5. CutKind::Text partial visible answer + text-cut note is NEVER dropped even if > 4000 bytes.
        let mut text_cut = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            ChatMessage::assistant(Some("A".repeat(6_000)), None),
            ChatMessage::note(reply_cut_note(4096, CutKind::Text, None, true)),
        ];
        let end = text_cut.len();
        assert!(!gc_recovered_cut_turns(&mut text_cut, 2, end));
        assert_eq!(text_cut.len(), 4);
    }

    #[test]
    fn closing_check_artifact_aware_bash_and_inline_pacing_nudges() {
        let dir = temp_ws("v5-artifact-pacing");
        fs::write(dir.join("steal.py"), "v = 1\n").unwrap();
        fs::write(dir.join("other.py"), "x = 1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        bump_rounds(&mut cc, 3);

        // 1. Edit steal.py -> dirty; writing an artifact `.npy`/`.csv` while prior source edits are unverified MUST NOT clear dirty!
        fs::write(dir.join("steal.py"), "v = 2\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "steal.py"}), true, true, "ok", None);
        assert!(cc.is_dirty());
        let pre = cc.before_bash("bash", &serde_json::json!({"command": "python3 steal.py"}));
        fs::write(dir.join("stolen_A1.npy"), b"\x93NUMPY\x01\x00").unwrap();
        cc.record("bash", &serde_json::json!({"command": "python3 steal.py"}), true, true, "saved", pre);
        assert!(cc.is_dirty(), "artifact write while prior source edit is dirty must NOT clear dirty");
        // Clean verification clears dirty!
        let pre_chk = cc.before_bash("bash", &serde_json::json!({"command": "python3 -m py_compile steal.py"}));
        cc.record("bash", &serde_json::json!({"command": "python3 -m py_compile steal.py"}), true, true, "ok", pre_chk);
        assert!(!cc.is_dirty());
        assert_eq!(
            cc.note_if_due_with_env(4, 20, false, None).as_deref(),
            Some(SPEC_AUDIT_NOTE)
        );
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());

        // 2. Already clean: `./cli_tool` writing `.png` / `.csv` / `.txt` stays clean and does NOT bump edit_cycle.
        let cycle_before = cc.st.edit_cycle;
        let pre_cli = cc.before_bash("bash", &serde_json::json!({"command": "./cli_tool"}));
        fs::write(dir.join("plot.png"), b"\x89PNG").unwrap();
        fs::write(dir.join("metrics.csv"), "a,b\n1,2\n").unwrap();
        fs::write(dir.join("summary.txt"), "ok\n").unwrap();
        cc.record("bash", &serde_json::json!({"command": "./cli_tool"}), true, true, "ok", pre_cli);
        assert!(!cc.is_dirty());
        assert_eq!(cc.st.edit_cycle, cycle_before);

        // 3. Pure file-write commands (`cp`, `echo >`, `cat >`) STILL dirty ClosingCheck even for artifact extensions.
        let pre_cp = cc.before_bash("bash", &serde_json::json!({"command": "cp stolen_A1.npy stolen_A2.npy"}));
        fs::write(dir.join("stolen_A2.npy"), b"\x93NUMPY\x01\x00").unwrap();
        cc.record("bash", &serde_json::json!({"command": "cp stolen_A1.npy stolen_A2.npy"}), true, true, "", pre_cp);
        assert!(cc.is_dirty(), "pure cp of artifact must still require verification");

        // Re-verify cleanly, then test codegen modifying a `.py` file -> STILL dirty!
        let pre_v = cc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        cc.record("bash", &serde_json::json!({"command": "pytest"}), true, true, "1 passed", pre_v);
        assert!(!cc.is_dirty());
        let pre_gen = cc.before_bash("bash", &serde_json::json!({"command": "python3 codegen.py"}));
        fs::write(dir.join("other.py"), "x = 2\n").unwrap();
        cc.record("bash", &serde_json::json!({"command": "python3 codegen.py"}), true, true, "ok", pre_gen);
        assert!(cc.is_dirty(), "modifying code file during bash must flip dirty");

        // 4. Pacing nudges: micro-step (3x, cooldown 6), slice-spin (3x, cooldown 5), clean-pass convergence (3x post-verify, 1x/cycle).
        let mk_tc = |name: &str, args: serde_json::Value| ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction { name: name.into(), arguments: args.to_string() },
            extra_content: None,
        };
        let mut pcc = ClosingCheck::new(&dir);
        let ro_rounds = [
            vec![mk_tc("list_dir", serde_json::json!({"path": "."}))],
            vec![mk_tc("read_file", serde_json::json!({"path": "steal.py"}))],
            vec![mk_tc("grep", serde_json::json!({"pattern": "v"}))],
            vec![mk_tc("bash", serde_json::json!({"command": "ls -la"}))],
        ];
        let mut got = Vec::new();
        for calls in &ro_rounds[..3] {
            pcc.end_round(true);
            pcc.observe_round(calls);
            got.push(pcc.take_loop_hint());
        }
        assert_eq!(got, vec![None, None, Some(MICRO_STEP_NOTE.into())]);
        // Cooldown 6: rounds 4..8 stay quiet; round 9 can fire again.
        for r in 4..=8 {
            pcc.end_round(true);
            pcc.observe_round(&ro_rounds[r % 4]);
            assert!(pcc.take_loop_hint().is_none(), "cooldown must suppress at round {r}");
        }
        pcc.end_round(true);
        pcc.observe_round(&ro_rounds[0]);
        assert_eq!(pcc.take_loop_hint().as_deref(), Some(MICRO_STEP_NOTE));

        // Multi-call parallel turn resets single-call streak.
        pcc.end_round(true);
        pcc.observe_round(&[mk_tc("read_file", serde_json::json!({"path": "steal.py"})), mk_tc("read_file", serde_json::json!({"path": "other.py"}))]);
        assert_eq!(pcc.st.single_ro_streak, 0);

        // Slice-pagination spin: mixing sed -n (with space in quotes), head, and narrow read_file on same file -> fires on 3rd!
        let slices = [
            vec![mk_tc("bash", serde_json::json!({"command": "nl -ba steal.py | sed -n '1, 20p'"}))],
            vec![mk_tc("bash", serde_json::json!({"command": "head -n 20 ./steal.py"}))],
            vec![mk_tc("read_file", serde_json::json!({"path": "steal.py", "offset": 21, "limit": 20}))],
        ];
        let mut sgot = Vec::new();
        for calls in &slices {
            pcc.end_round(true);
            pcc.observe_round(calls);
            sgot.push(pcc.take_loop_hint());
        }
        assert_eq!(sgot, vec![None, None, Some(SLICE_SPIN_NOTE.into())]);
        // Cooldown 5 suppresses immediate re-trigger.
        for calls in &slices {
            pcc.end_round(true);
            pcc.observe_round(calls);
            assert!(pcc.take_loop_hint().is_none());
        }

        // Clean-pass convergence: edit + passing verify + 6 read-only rounds (even batched!) -> fires ONCE per cycle.
        fs::write(dir.join("steal.py"), "v = 3\n").unwrap();
        pcc.record("edit_file", &serde_json::json!({"path": "steal.py"}), true, true, "ok", None);
        pcc.end_round(false);
        pcc.observe_round(&[mk_tc("edit_file", serde_json::json!({"path": "steal.py"}))]);
        let pre_ok = pcc.before_bash("bash", &serde_json::json!({"command": "pytest"}));
        pcc.record("bash", &serde_json::json!({"command": "pytest"}), true, true, "1 passed", pre_ok);
        pcc.end_round(false);
        pcc.observe_round(&[mk_tc("bash", serde_json::json!({"command": "pytest"}))]);
        let batch_ro = vec![mk_tc("read_file", serde_json::json!({"path": "steal.py"})), mk_tc("list_dir", serde_json::json!({"path": "."}))];
        for i in 1..=9 {
            pcc.end_round(true);
            pcc.observe_round(&batch_ro);
            let h = pcc.take_loop_hint();
            if i == 6 {
                assert_eq!(h.as_deref(), Some(CLEAN_PASS_CONVERGE_NOTE));
            } else {
                assert!(h.is_none(), "must fire once per verified edit cycle (at {i}): {h:?}");
            }
        }

        // Same-command non-mutating bash streak: 5 consecutive `objdump` calls fire edit-agnostic batch/script nudge, then cooldown suppresses.
        for i in 1..=7 {
            let cmd = format!("cd /app && mips-linux-gnu-objdump -d --start-address=0x{i:x}");
            pcc.end_round(true);
            pcc.observe_round(&[mk_tc("bash", serde_json::json!({"command": cmd}))]);
            let h = pcc.take_loop_hint();
            if i == 5 {
                assert!(
                    h.as_deref().is_some_and(|s| s.contains("5 consecutive single-command `mips-linux-gnu-objdump`") && !s.contains("without editing files")),
                    "{h:?}"
                );
            } else {
                assert!(h.is_none(), "unexpected hint at objdump #{i}: {h:?}");
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_regressions_slice_nl_wide_artifact_and_evicted_cut_dedup() {
        assert!(!is_artifact_path(Path::new("CMakeLists.txt")));
        assert!(!is_artifact_path(Path::new("requirements.txt")));
        assert!(!is_artifact_path(Path::new("constraints-dev.txt")));
        for cfg in ["Cargo.toml", "package.json", "pyproject.toml", ".github/workflows/ci.yml", "ci.yaml", "README.md"] {
            assert!(!is_artifact_path(Path::new(cfg)), "config/doc file must NOT be treated as artifact: {cfg}");
        }
        assert!(is_artifact_path(Path::new("weights.npy")));
        for ext in ["seq.fasta", "trace.comp", "plot.png", "metrics.csv"] {
            assert!(is_artifact_path(Path::new(ext)), "expected artifact: {ext}");
        }
        assert!(is_pure_file_write_cmd("git diff > diff.txt"));
        assert!(is_pure_file_write_cmd("ls > list.txt"));
        assert!(is_pure_file_write_cmd("grep foo a.py > hits.txt"));
        assert!(is_pure_file_write_cmd("perl -pi -e 's/a/b/' out.txt"));
        assert!(!is_pure_file_write_cmd("python3 steal.py"));
        assert_eq!(bash_slice_target("nl -b a f1.py | head -n 20").as_deref(), Some("f1.py"));
        assert_eq!(bash_slice_target("sed -n '1,400p' a.py"), None);
        assert_eq!(bash_slice_target("head -n 300 a.py"), None);
        let mut msgs = vec![
            ChatMessage::user("solve"),
            ChatMessage::note("[reply cut: circular thought was not retained]"),
        ];
        assert!(drop_trailing_cut_thoughts(&mut msgs), "consecutive evicted cut note must be replaced");
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn apex_v7_gcov_masked_verify_cmd_streak_insp_chain_and_single_edit_batch() {
        // 1. `.gcov` is ephemeral and artifact: running `gcov` never re-triggers UNVERIFIED_EDIT_NOTE.
        assert!(is_ephemeral_ext(Path::new("main.c.gcov")));
        assert!(is_meta("build/main.c.gcov"));
        assert!(is_artifact_path(Path::new("main.c.gcov")));
        let dir = temp_ws("v7-notes");
        fs::write(dir.join("main.c"), "int main() { return 0; }\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        fs::write(dir.join("main.c"), "int main() { return 1; }\n").unwrap();
        cc.record("edit_file", &serde_json::json!({"path": "main.c"}), true, true, "ok", None);
        let pre_test = cc.before_bash("bash", &serde_json::json!({"command": "pytest -q"}));
        cc.record("bash", &serde_json::json!({"command": "pytest -q"}), true, true, "1 passed", pre_test);
        assert!(!cc.is_dirty());
        let pre_gcov = cc.before_bash("bash", &serde_json::json!({"command": "gcov main.c"}));
        fs::write(dir.join("main.c.gcov"), "1: int main()\n").unwrap();
        cc.record("bash", &serde_json::json!({"command": "gcov main.c"}), true, true, "Lines executed:100%", pre_gcov);
        assert!(!cc.is_dirty(), "creating .gcov coverage output must not re-dirty verified state");

        // 2. `is_masked_verify_cmd`: pure setup prefixes + piped step followed by `&& real_verify` are clean,
        //    while genuine exit-code masking remains caught.
        for clean in [
            "chmod +x serve.sh\npip install -e .",
            "mkdir -p build; cmake --build build",
            "rm -f old.log\npytest -q",
            "touch .stamp; cargo test",
            "ln -sf a b\npytest -q",
            "make | tail -25 && pytest -q",
            "pip install -e . | tail -25 && python3 test.py",
            "chmod +x run.sh\n./run.sh | tail -25 && pytest -q",
            "make | tee build.log | tail -25 && ctest --output-on-failure",
            "make | tail -25 && echo ok && pytest -q",
            "make | tail -25 && ./run_checks.sh",
            "make | tail -25 && FOO=1 ./run_checks.sh",
        ] {
            assert!(!is_masked_verify_cmd(clean), "expected clean: {clean}");
        }
        for masked in [
            "cargo check\ncargo test",
            "pytest; echo done",
            "pytest\nrm -f tmp.log",
            "chmod +x run.sh\n./run.sh\necho done",
            "pytest | tail -1",
            "set +o pipefail; pytest | tail -1",
            "pytest | tail -25 && echo ok",
            "pytest | tail -25 && true",
            "pytest | tail -25 && exit 0",
            "pytest | tail -25 && chmod +x foo",
            "make | tail -25 && pytest | tail -1",
            "make | tail -25 && pytest; echo done",
            "make | tail -25; pytest -q",
            "cargo test | tail -25 && sleep 1",
            "cargo +nightly test | tail -25 && pytest -q",
            "cargo test | tail -25 && cargo clippy",
            "make | tail -25 && sleep 1",
            "make | tail -25 && /bin/sleep 1",
        ] {
            assert!(is_masked_verify_cmd(masked), "expected masked: {masked}");
        }
        assert!(!is_masked_verify_cmd("set -o pipefail; cargo test | tail -25 && sleep 1"));
        assert!(
            cc.before_bash("bash", &serde_json::json!({"command": "cat <(cp replacement.rs src/new.rs)"})).is_some(),
            "process substitution must not skip workspace snapshot in before_bash"
        );

        // 3. `cmd_streak` ignores multi-line heredocs, chained commands, and >180B scripts.
        let mk_tc = |name: &str, args: serde_json::Value| crate::types::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction { name: name.into(), arguments: args.to_string() },
            extra_content: None,
        };
        let mut sc = ClosingCheck::new(&dir);
        for i in 1..=6 {
            let heredoc = format!("python3 - <<'EOF'\nprint({i})\nEOF");
            sc.end_round(true);
            sc.observe_round(&[mk_tc("bash", serde_json::json!({"command": heredoc}))]);
            assert!(sc.st.cmd_streak.is_none(), "heredoc must not populate cmd_streak");
            assert!(sc.take_loop_hint().is_none(), "heredoc must never trigger single-command hint");
        }
        for i in 1..=6 {
            let chained = format!("python3 a_{i}.py && python3 b_{i}.py");
            sc.end_round(true);
            sc.observe_round(&[mk_tc("bash", serde_json::json!({"command": chained}))]);
            assert!(sc.st.cmd_streak.is_none(), "chained bash must not populate cmd_streak");
            assert!(sc.take_loop_hint().is_none());
        }
        for i in 1..=6 {
            let long_cmd = format!("python3 -c 'print({i}, \"{}\")'", "x".repeat(180));
            sc.end_round(true);
            sc.observe_round(&[mk_tc("bash", serde_json::json!({"command": long_cmd}))]);
            assert!(sc.st.cmd_streak.is_none(), ">180B bash must not populate cmd_streak");
            assert!(sc.take_loop_hint().is_none());
        }

        // 4. Generalized 4-turn short inspection chain (mixed binaries like ls -> grep -> objdump -> strings).
        let mut ic = ClosingCheck::new(&dir);
        let insp_seq = [
            "ls -la",
            "grep main main.c",
            "objdump -d app",
            "strings app",
            "nm app",
        ];
        for (idx, cmd) in insp_seq.iter().enumerate() {
            ic.end_round(true);
            ic.observe_round(&[mk_tc("bash", serde_json::json!({"command": cmd}))]);
            let h = ic.take_loop_hint();
            if idx == 3 {
                assert!(
                    h.as_deref().is_some_and(|s| s.contains("4 consecutive single-command bash inspection calls")),
                    "expected 4-turn inspection batch nudge: {h:?}"
                );
            } else {
                assert!(h.is_none(), "unexpected hint at insp #{idx}: {h:?}");
            }
        }

        // 5. 3 consecutive single-file `edit_file` calls without `files[]` or `verify` fire batch nudge (cooldown 8);
        //    passing `files[]` or `verify` resets the streak.
        let mut ec = ClosingCheck::new(&dir);
        for i in 1..=5 {
            ec.end_round(true);
            ec.observe_round(&[mk_tc("edit_file", serde_json::json!({"path": format!("f{i}.rs")}))]);
            let h = ec.take_loop_hint();
            if i == 3 {
                assert_eq!(h.as_deref(), Some(SINGLE_EDIT_BATCH_NOTE));
            } else {
                assert!(h.is_none(), "unexpected edit hint at #{i}: {h:?}");
            }
        }
        let mut ec2 = ClosingCheck::new(&dir);
        for i in 1..=4 {
            ec2.end_round(true);
            let args = if i == 3 {
                serde_json::json!({"files": [{"path": "a.rs"}, {"path": "b.rs"}]})
            } else {
                serde_json::json!({"path": format!("f{i}.rs")})
            };
            ec2.observe_round(&[mk_tc("edit_file", args)]);
            assert!(ec2.take_loop_hint().is_none(), "files[] batch must reset single-edit streak");
        }

        // 6. `before_bash` fast path skips workspace snapshot for provably pure-RO bash on non-repeating calls.
        assert!(ec.before_bash("bash", &serde_json::json!({"command": "ls -la"})).is_none());
        assert!(ec.before_bash("bash", &serde_json::json!({"command": "git status --short"})).is_none());
        assert!(ec.before_bash("bash", &serde_json::json!({"command": "sed -n '1w pwn.txt' a.txt"})).is_some());
        assert!(ec.before_bash("bash", &serde_json::json!({"command": "pytest -q"})).is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
