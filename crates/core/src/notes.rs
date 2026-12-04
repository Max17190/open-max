use crate::config::ApprovalMode;
use crate::{hooks::*, permissions::TurnPermissions, state::Core, types::*};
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
pub(crate) const SPEC_AUDIT_NOTE: &str = "[harness: before finishing, re-read the original request line by line and run one independent check verifying: (1) every exact format, naming, boundary, API/exception, and domain constraint verbatim; (2) outputs against an independent reference or perturbed/unseen test input (never solely your own helper/inverse script); (3) any previously failing tests. Fix any gap and re-verify before replying.]";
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
fn has_tok(list: &str, w: &str) -> bool {
    list.split('|').any(|k| k == w)
}
fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn clean_seg(raw: &str) -> &str {
    raw.trim().trim_matches(['(', '{', ')', '}', ' ', '\t'])
}
fn has_ext(p: &Path, exts: &str) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.split('|').any(|x| e.eq_ignore_ascii_case(x)))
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
    has_tok(".openmax|.agents|.git|__pycache__|.pytest_cache|.mypy_cache|.ruff_cache|.coverage", c)
}
pub(crate) fn is_meta(rel: &str) -> bool {
    rel.split('/').any(|c| is_shared_meta_dir(c) || has_tok(".venv|venv|target|node_modules|build|dist", c))
        || is_ephemeral_ext(Path::new(rel))
}
fn is_scratch(p: &str) -> bool {
    let (path, td) = (Path::new(p), std::env::temp_dir());
    [Path::new("/tmp/openmax-scratch"), Path::new("/tmp/openmax-check"), &td.join("openmax-scratch"), &td.join("openmax-check")]
        .iter()
        .any(|d| path.starts_with(d))
}
fn is_outside_meta(p: &Path) -> bool {
    is_scratch(&p.to_string_lossy())
        || p.components().any(|c| c.as_os_str().to_str().is_some_and(is_shared_meta_dir))
        || is_ephemeral_ext(p)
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
fn strip_spill_log_paths(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains("; bounded output log saved to ") { return std::borrow::Cow::Borrowed(s); }
    let mut out = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        if let Some((head, rest)) = line.split_once("; bounded output log saved to ") {
            if let Some((_, tail)) = rest.split_once("; tail or grep it with bash]") {
                out.push_str(head);
                out.push(']');
                out.push_str(tail);
                continue;
            }
        }
        out.push_str(line);
    }
    std::borrow::Cow::Owned(out)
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
    while let Some((delim, strip)) = heredocs.pop_front() {
        while *i < cmd.len() {
            let nl = cmd[*i..].find('\n').map_or(cmd.len(), |n| *i + n);
            let mut line = cmd[*i..nl].trim_end_matches('\r');
            *i = (nl + 1).min(cmd.len());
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
    let assign = |w: &str| w.split_once('=').is_some_and(|(k, _)| is_ident(k));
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
    let mut it = segs.iter().map(|(s, _)| clean_seg(s)).filter(|s| !s.is_empty());
    let ok = |s: &str| {
        let w = cmd_head(s).0;
        let git_ro = w == "git" && crate::compaction::git_subcommand(&seg_args(s, w)).is_some_and(|sub| has_tok("status|diff|log|show|grep", sub));
        let grep_ro = matches!(w, "grep" | "egrep" | "fgrep" | "rg") && (s.contains('>') || !crate::compaction::is_quiet_grep(&seg_args(s, w)));
        w.is_empty() || w.starts_with('>') || git_ro || grep_ro || has_tok(WR, w)
    };
    it.next().is_some_and(ok) && it.all(ok)
}
fn is_inline_python_edit(raw: &str, w: &str) -> bool {
    if raw.contains("<<") { return true; }
    let mut skip_val = false;
    for a in seg_args(raw, w) {
        if skip_val { skip_val = false; continue; }
        if a == "-" { return true; }
        if a == "-m" || a == "-W" || a == "-X" { skip_val = true; continue; }
        if a == "--" || !a.starts_with('-') { return false; }
        if !a.starts_with("--") && a[1..].contains('c') { return true; }
    }
    false
}
fn is_bash_file_edit(cmd: &str) -> bool {
    split_shell_segments(cmd).into_iter().any(|(raw, _)| {
        let w = cmd_head(raw).0;
        (matches!(w, "python" | "python3") && is_inline_python_edit(raw, w))
            || (w == "cat" && (raw.contains('>') || raw.contains("<<")))
            || (matches!(w, "sed" | "perl") && seg_args(raw, w).iter().any(|f| f.starts_with("--in-place") || (f.starts_with('-') && !f.starts_with("--") && f.contains('i'))))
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
    w == "sed" && ws.iter().any(|t| {
        let Some((a, b)) = t.trim_matches(['\'', '"']).strip_suffix('p').and_then(|x| x.split_once(',')) else { return false };
        n(a).zip(n(b)).is_some_and(|(a, b)| b.saturating_sub(a) >= 150)
    })
}
fn bash_slice_target(cmd: &str) -> Opt<String> {
    if !is_single_chain_ro_bash(cmd) { return None; }
    let segs = split_shell_segments(cmd);
    let stages: Vec<_> = segs.into_iter().map(|(s, _)| s.trim()).filter(|s| !s.is_empty()).collect();
    if !stages.iter().any(|s| {
        let w = cmd_head(s).0;
        matches!(w, "head" | "tail") || (w == "sed" && shell_words(s).iter().any(|t| matches!(*t, "-n" | "--quiet" | "--silent")))
    }) { return None; }
    let mut found = None;
    for seg in stages {
        let (ws, w) = (shell_words(seg), cmd_head(seg).0);
        if is_wide_slice(&ws, w) { return None; }
        if found.is_some() || !matches!(w, "sed" | "head" | "tail" | "cat" | "nl") { continue; }
        let pos = ws.iter().position(|t| t.rsplit('/').next() == Some(w)).unwrap_or(0);
        let (r, mut i, mut skip, mut has_e) = (&ws[pos + 1..], 0, w == "sed", false);
        while let Some(&t) = r.get(i) {
            let ht = matches!(w, "head" | "tail") && matches!(t, "-n" | "-c" | "--lines" | "--bytes");
            if w == "sed" && (t.starts_with("-e") || t.starts_with("-f")) { (has_e, i) = (true, i + 1 + usize::from(t.len() == 2)); }
            else if ht || (w == "nl" && has_tok("-b|-d|-f|-h|-i|-l|-n|-s|-v|-w", t)) { i += 2; }
            else if t.starts_with('-') || (skip && !has_e) { (skip, i) = (skip && t.starts_with('-'), i + 1); }
            else { let f = t.trim_matches(['\'', '"']); found = (!f.is_empty() && !f.starts_with('-')).then(|| f.into()); break; }
        }
    }
    found
}
fn read_slice_target(args: &serde_json::Value) -> Opt<String> {
    let (fs, paths) = (args["files"].as_array(), crate::tools::read_target_paths(args));
    if fs.is_some_and(|a| a.len() >= 2) || paths.len() != 1 { return None; }
    let e = fs.filter(|a| a.len() == 1).map_or(args, |a| &a[0]);
    let lim = e["limit"].as_u64().is_some_and(|l| l > 0 && l <= 150);
    let rng = e["ranges"].as_array().filter(|a| a.len() == 1).is_some_and(|a| {
        let (s, end) = a[0].as_array().map_or((a[0]["start"].as_u64(), a[0]["end"].as_u64()), |p| (p.first().and_then(|v| v.as_u64()), p.get(1).and_then(|v| v.as_u64())));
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
    let triv = crate::compaction::is_trivial_inspect_bash;
    let ex0 = |w: &str, a: Opt<&str>| w == "exit" && a.is_some_and(|x| x.trim_end_matches([')', '}']) == "0");
    let segs = split_shell_segments(cmd);
    let is_test_head = |raw: &str| {
        let c = clean_seg(raw);
        has_tok(TESTS, cmd_head(c).0) || c.split_whitespace().skip(1).any(|x| has_tok(TSUBS, x)) || c.contains("pytest") || c.contains("unittest")
    };
    let real_gate = |raw: &str| {
        let c = clean_seg(raw);
        let w = cmd_head(c).0;
        let local = c.split_whitespace().find(|t| !matches!(*t, "builtin" | "command" | "env") && !t.contains('=')).is_some_and(|t| t.starts_with("./"));
        !triv(c) && (has_tok(TESTS, w) || has_tok(RUNNERS, w) || local)
    };
    let and_has_gate = |start: usize| {
        for &(s, o) in &segs[start..] {
            if real_gate(s) { return true; }
            if !matches!(o, ShellOp::And | ShellOp::Pipe) { break; }
        }
        false
    };
    let pipe_head = |mut p: usize| { while p > 0 && segs[p - 1].1 == ShellOp::Pipe { p -= 1; } p };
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
            if let Some((k, v)) = core.split_once('=').filter(|(k, _)| is_ident(k)) {
                if v.trim() == "$?" && semi && saved_rc.is_none() { (saved_rc, cap) = (Some(k), true); }
                else if saved_rc == Some(k) { saved_rc = None; }
            }
            let (w, a) = cmd_head(core);
            if !cap && !w.is_empty() && !w.starts_with('#') && !has_tok(KWS, w) {
                let exit_rc = w == "exit" && saved_rc.zip(a).is_some_and(|(rc, x)| {
                    let x = x.trim_matches(['"', '\'']).trim_end_matches(')');
                    x == format!("${rc}") || x == format!("${{{rc}}}")
                });
                if semi && exit_rc { (semi, saved_rc, work) = (false, None, false); }
                else if semi && !(saved_rc.is_some() && triv(core)) { return true; }
                else if !semi { work |= !triv(core) && !has_tok(SETUP, w); }
            }
        }
        match op {
            ShellOp::Bg => return true,
            ShellOp::Pipe if !pf => {
                if seg.contains('<') || !matches!(cmd_head(seg).0, "echo" | "printf") {
                    let down = segs[idx + 1..].iter().find(|(s, _)| !s.trim().is_empty()).map_or("", |(s, _)| cmd_head(s).0);
                    if (discards_stderr(seg) || has_tok(SINKS, down) || (is_test_head(segs[pipe_head(idx)].0) && has_tok(FILTER_SINKS, down))) && !and_gated(idx) {
                        return true;
                    }
                }
            }
            ShellOp::Semi | ShellOp::Newline if !ee && work => semi = true,
            ShellOp::Or => if let Some((r, rop)) = segs.get(idx + 1) {
                let (rt, (w, a)) = (r.trim(), cmd_head(r.trim()));
                let ok_next = !is_test_head(seg) && *rop == ShellOp::And && and_has_gate(idx + 2);
                let masks = matches!(w, "true" | ":" | "echo" | "printf") || has_tok(SINKS, w) || triv(rt) || is_pure_file_write_cmd(rt);
                if ex0(w, a) || (masks && !ok_next) { return true; }
            },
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
    unverified_asked_cycle: Option<u32>,
    asked_failure: bool,
    asked_daemon: bool,
    asked_zero_edit: bool,
    emitted_count: u8,
    nudge_counts: [u8; 7],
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
    spec_audited: bool,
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
    fn rel_path(&self, raw: &str) -> Opt<String> {
        normalize_rel(self.project_root, raw).or_else(|| normalize_rel(&self.root_canon, raw))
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
        let parse = |c: &ToolCall| serde_json::from_str::<serde_json::Value>(&c.function.arguments).unwrap_or_default();
        let cmd = |a: &serde_json::Value| crate::tools::bash_commands_for_notes(a).join(" && ");
        let first_arg = (calls.len() == 1).then(|| parse(&calls[0]));
        let ro = |c: &ToolCall| match c.function.name.as_str() {
            "read_file" | "grep" | "glob" | "list_dir" => true,
            "bash" => crate::compaction::is_trivial_inspect_bash(&cmd(&parse(c))),
            _ => false,
        };
        let all_ro = !mut_flag && !calls.is_empty() && calls.iter().all(ro);
        let one = first_arg.as_ref().filter(|_| all_ro).map(|a| (calls[0].function.name.as_str(), a));
        let micro = one.is_some_and(|(n, a)| match n {
            "read_file" => {
                let fs = a["files"].as_array();
                let r = fs.filter(|v| v.len() == 1).map_or(a, |v| &v[0])["ranges"].as_array();
                fs.is_none_or(|v| v.len() < 2) && r.is_none_or(|v| v.len() < 2)
            }
            "bash" => is_single_chain_ro_bash(&cmd(a)),
            _ => true,
        });
        let slice = one.and_then(|(n, a)| match n {
            "read_file" => read_slice_target(a),
            "bash" => bash_slice_target(&cmd(a)),
            _ => None,
        }).map(|r| self.rel_path(&r).unwrap_or_else(|| r.trim_start_matches("./").into()));
        let first_name = calls.first().map(|c| c.function.name.as_str());
        let bcmd = first_arg.as_ref().filter(|_| !mut_flag && first_name == Some("bash")).map(cmd);
        let bhd = bcmd.as_deref().map(str::trim).filter(|c| c.len() <= 180 && !c.contains('\n') && !c.contains("<<")).and_then(|c| {
            let mut hs = split_shell_segments(c).into_iter().filter_map(|(x, _)| {
                let w = cmd_head(x).0;
                (!w.is_empty() && !matches!(w, "cd" | "export" | "set" | "unset" | "sleep")).then_some(w)
            });
            let first = hs.next()?;
            hs.next().is_none().then(|| (first.to_owned(), c.to_owned()))
        });
        let insp_step = bhd.as_ref().is_some_and(|(h, c)| {
            !c.contains("&&") && !c.contains(';') && has_tok("sed|cat|head|tail|ls|find|rg|grep|nm|objdump|strings|file|readelf|wc|stat|which", h)
        });
        let unverified_edit = first_arg.as_ref().is_some_and(|a| first_name == Some("edit_file") && crate::tools::verify_command(a).is_none());
        let single_edit = unverified_edit && first_arg.as_ref().is_some_and(|a| a.get("files").is_none());
        let single_bash = first_arg.is_some() && first_name == Some("bash");
        let post = all_ro && self.has_ws_edit() && self.st.edit_cycle > 0 && self.st.had_passing_bash && !self.st.last_bash_failed && !self.is_dirty();
        let s = &mut self.st;
        s.single_ro_streak = u8::from(micro) * s.single_ro_streak.saturating_add(1);
        s.insp_streak = u8::from(insp_step) * s.insp_streak.saturating_add(1);
        s.single_edit_streak = u8::from(single_edit) * s.single_edit_streak.saturating_add(1);
        s.post_verify_ro = u8::from(post) * s.post_verify_ro.saturating_add(1);
        if unverified_edit {
            if s.edit_bash_wait { s.edit_bash_pairs = 0; }
            s.edit_bash_wait = true;
        } else if single_bash && s.edit_bash_wait {
            (s.edit_bash_wait, s.edit_bash_pairs) = (false, s.edit_bash_pairs.saturating_add(1));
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
        const CAP: u8 = 3;
        let (r, s) = (self.st.executed_rounds, &mut self.st);
        let [c0, c1, c2, c3, c4, c5, c6] = &mut s.nudge_counts;
        let f = |st: &mut u8, nx: &mut usize, (m, k), c: &mut u8| {
            let ok = *st >= m && r >= *nx && *c < CAP;
            if ok { (*st, *nx, *c) = (0, r + k, *c + 1); }
            ok
        };
        if s.bash_ms_since_edit >= 180_000 && s.bash_timeouts_since_edit >= 2 && s.long_bash_nudged_cycle != Some(s.edit_cycle) {
            s.long_bash_nudged_cycle = Some(s.edit_cycle);
            return Some(LONG_BASH_PACE_NOTE.into());
        }
        if f(&mut s.bash_edit_streak, &mut s.bash_edit_next, (3, 8), c6) { return Some(BASH_EDIT_BYPASS_NOTE.into()); }
        if f(&mut s.edit_bash_pairs, &mut s.edit_bash_next, (2, 8), c0) { return Some(EDIT_BASH_VERIFY_NOTE.into()); }
        if s.post_verify_ro >= 6 && s.converge_nudged != Some(s.edit_cycle) {
            (s.converge_nudged, s.post_verify_ro, s.single_ro_streak, s.insp_streak) = (Some(s.edit_cycle), 0, 0, 0);
            return Some(CLEAN_PASS_CONVERGE_NOTE.into());
        }
        if s.slice_target.as_ref().is_some_and(|(_, n)| *n >= 3) && r >= s.slice_next && *c1 < CAP {
            (s.slice_target, s.slice_next, s.single_ro_streak, s.insp_streak, *c1) = (None, r + 5, 0, 0, *c1 + 1);
            s.single_ro_next = s.single_ro_next.max(r + 5);
            return Some(SLICE_SPIN_NOTE.into());
        }
        if r >= s.cmd_streak_next {
            let note = |n, w: &str| format!("[harness: {n} consecutive single-command {w} calls. Batch or script the full inspection/check in one shell command instead of stepping one call per turn.]");
            if s.cmd_streak.as_ref().is_some_and(|(_, _, n)| *n >= 5) && *c2 < CAP {
                let (h, _, n) = s.cmd_streak.take().unwrap();
                (s.cmd_streak_next, s.single_ro_streak, s.insp_streak, *c2) = (r + 6, 0, 0, *c2 + 1);
                return Some(note(n, &format!("`{h}`")));
            }
            if s.insp_streak >= 4 && *c3 < CAP {
                let n = s.insp_streak;
                (s.cmd_streak_next, s.insp_streak, s.single_ro_streak, s.cmd_streak, *c3) = (r + 6, 0, 0, None, *c3 + 1);
                return Some(note(n, "bash inspection"));
            }
        }
        if f(&mut s.single_edit_streak, &mut s.single_edit_next, (3, 8), c4) { return Some(SINGLE_EDIT_BATCH_NOTE.into()); }
        if f(&mut s.single_ro_streak, &mut s.single_ro_next, (3, 6), c5) { s.insp_streak = 0; return Some(MICRO_STEP_NOTE.into()); }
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
    fn advance_edit_cycle(&mut self, reset_bash_streak: bool) {
        let s = &mut self.st;
        (s.edit_cycle, s.edited_after_bash, s.post_verify_ro) = (s.edit_cycle.saturating_add(1), true, 0);
        (s.bash_ms_since_edit, s.bash_timeouts_since_edit) = (0, 0);
        if reset_bash_streak { s.bash_edit_streak = 0; }
        s.thought_cut_iters.clear();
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
                let tracked = match self.rel_path(raw) {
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
                self.st.round_mutated = true;
                self.advance_edit_cycle(true);
            }
            if let Some((vcmd, (_, rest))) = crate::tools::verify_command(args).zip(output.rsplit_once("\n[verify ")) {
                if let Some(body) = rest.strip_prefix("exit 0]") {
                    if !is_masked_verify_cmd(vcmd)
                        && !crate::compaction::is_trivial_inspect_bash(vcmd)
                        && !is_pure_file_write_cmd(vcmd)
                        && !is_recall_only_cmd(vcmd)
                        && !has_unhandled_crash_output(body)
                    {
                        self.mark_verified();
                    }
                } else if !rest.starts_with("skipped:") {
                    self.mark_bash_fail(true);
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
            changed_paths.extend(after.iter().filter(|(p, st)| snap.files.get(*p) != Some(st)).map(|(p, _)| p.clone()));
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
        let (was_dirty, changed, triv) = (self.is_dirty(), deleted_any || !changed_paths.is_empty(), crate::compaction::is_trivial_inspect_bash);
        let clean_pass = ok && !is_masked_verify_cmd(&cmd) && !has_unhandled_crash_output(output);
        let redir = cmd.contains('>') || cmd.contains("<<");
        let artifact_only = clean_pass && !deleted_any && !changed_paths.is_empty() && !triv(&cmd)
            && !is_pure_file_write_cmd(&cmd) && !(was_dirty && redir) && changed_paths.iter().all(|p| is_artifact_path(p));
        let ws_code_edit = !artifact_only && changed_paths.iter().any(|p| p.starts_with(&self.root_canon) && !is_artifact_path(p));
        for p in changed_paths {
            let st = file_stamp(&p, true);
            if artifact_only { self.st.mutated.insert(p, st); } else { self.bump_edit(p, st); }
        }
        if changed {
            self.st.round_mutated = true;
            if !artifact_only && (deleted_tracked || ws_code_edit || self.is_dirty()) { self.advance_edit_cycle(false); }
            if ws_code_edit && is_bash_file_edit(&cmd) { self.st.bash_edit_streak = self.st.bash_edit_streak.saturating_add(1); }
            (self.st.bash_repeat, self.st.bash_repeat_ws) = (None, None);
        } else if !cmd.trim().is_empty() {
            let norm_out = strip_spill_log_paths(output);
            let sig = (ws_digest(&cmd, true), ws_digest(&norm_out, false), ok);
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
                && rest.iter().any(|(s, _)| { let s = s.trim(); !s.is_empty() && !triv(s) && !is_pure_file_write_cmd(s) && !is_recall_only_cmd(s) })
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
        } else if clean_pass && ((artifact_only && !was_dirty) || (changed && trailing_v) || (!changed && !triv(&cmd) && !is_pure_file_write_cmd(&cmd) && !is_recall_only_cmd(&cmd))) {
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
        if ro || chk || self.st.executed_rounds < 3 || i + 1 >= n || self.st.emitted_count >= 2 { return None; }
        let (dirty, has_ws_edit) = (self.is_dirty(), self.has_ws_edit());
        let zero_edit_due = !self.st.asked_zero_edit && self.st.executed_rounds >= 5 && self.st.mutated.is_empty() && looks_incomplete_reply(reply) && !self.has_workspace_changes();
        let s = &mut self.st;
        let unverified = dirty && s.unverified_asked_cycle != Some(s.edit_cycle);
        let failed_bash = !s.mutated.is_empty() && s.last_bash_failed && !s.asked_failure;
        let spec_audit_due = !dirty && has_ws_edit && !s.last_bash_failed && !s.spec_audited && s.executed_rounds >= 5;
        let note = if unverified && (s.edited_after_bash || !failed_bash) {
            s.unverified_asked_cycle = Some(s.edit_cycle);
            Some(UNVERIFIED_EDIT_NOTE.into())
        } else if failed_bash {
            s.unverified_asked_cycle = Some(s.edit_cycle);
            Some(FAILING_BASH_NOTE.into())
        } else if !s.asked_daemon {
            let ds: Vec<_> = s.daemons.iter().filter(|d| proc_watch::alive_start(d.0) != Some(d.1)).map(|d| format!("{} (pid {})", d.2, d.0)).collect();
            (!ds.is_empty()).then(|| format!("[harness: background process(es) started in this session are no longer running: {}. Check whether the service crashed or should be restarted before finishing.]", ds.join(", ")))
        } else { None };
        let note = note
            .or_else(|| zero_edit_due.then(|| { s.asked_zero_edit = true; ZERO_EDIT_STOP_NOTE.into() }))
            .or_else(|| spec_audit_due.then(|| { s.spec_audited = true; SPEC_AUDIT_NOTE.into() }));
        if note.is_some() {
            (s.asked_failure, s.asked_daemon, s.emitted_count) = (true, true, s.emitted_count.saturating_add(1));
        }
        note
    }
}
fn is_recall_only_cmd(cmd: &str) -> bool {
    let mut saw = false;
    for (raw, _) in split_shell_segments(cmd) {
        let t = raw.trim();
        if t.is_empty() || crate::compaction::is_trivial_inspect_bash(t) { continue; }
        let ws = shell_words(clean_seg(t));
        let mut it = ws.into_iter().skip_while(|w| matches!(*w, "env" | "command" | "exec") || w.contains('='));
        let h = it.next().map_or("", |w| w.trim_matches(['\'', '"']));
        let bin = matches!(h, "openmax" | "$OPENMAX_BIN" | "${OPENMAX_BIN}") || h.ends_with("/openmax");
        if !bin || !it.any(|a| a == "--recall" || a.starts_with("--recall=")) { return false; }
        saw = true;
    }
    saw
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
pub(crate) fn iter_wrapup_note(max: usize, used: usize, noted: &mut usize) -> Opt<String> {
    let rem = max.saturating_sub(used);
    if max < 20 || rem == 0 { return None; }
    let (u, m) = (used.saturating_mul(100), max);
    let (st, msg) = if u >= m.saturating_mul(95) || rem <= 3 {
        (95, "Finish final verification now and give your closing answer so the run exits cleanly.")
    } else if u >= m.saturating_mul(85) {
        (85, "Converge on your solution, verify on disk, and prepare to finish.")
    } else { return None };
    if st <= *noted { return None; }
    *noted = st;
    Some(format!("[harness: {used} of {max} iterations used ({rem} left before hard stop). {msg}]"))
}
#[inline(never)]
pub(crate) fn round_budget_note(b: &mut OU, p: Opt<f64>, u: usize, max_iters: usize, n: &mut usize) -> Opt<String> {
    if let Some(c) = p.filter(|_| b.is_none()) {
        let set = ((c * u as f64).ceil() as usize).max(u + 1);
        *b = Some(set);
        *n = 0;
        return Some(request_budget_start_note(set, u, n));
    }
    match *b {
        Some(budget) => request_budget_note(budget, u, n).or_else(|| {
            let urgent = budget > max_iters && (u.saturating_mul(100) >= max_iters.saturating_mul(95) || max_iters.saturating_sub(u) <= 3);
            urgent.then(|| iter_wrapup_note(max_iters, u, n)).flatten()
        }),
        None => iter_wrapup_note(max_iters, u, n),
    }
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
}
impl ChangeWatch {
    pub(crate) fn new(core: &Core, root: &Path) -> Self {
        Self {
            providers: crate::providers::providers_status(&core.data_dir).content_hash,
            hooks: crate::hooks::hooks_fingerprint(&core.data_dir, root),
        }
    }
    pub(crate) fn after_mutation(
        &mut self, core: &AC, sid: &str, root: &Path, canon: &Path, msgs: &mut [ChatMessage],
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
        let h = crate::hooks::hooks_fingerprint(&core.data_dir, root);
        if h != self.hooks {
            self.hooks = h;
            let mode = core.approval_mode_canonical(canon);
            let d = Hooks::discover_for_mode(root, &core.data_dir, mode);
            let mut n = d.fail_closed_reason().map_or_else(
                || "[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt); a run started now from bash (openmax -p ...) runs them too.".into(),
                |r| format!("[hook files changed. Invalid or unavailable hooks block tools from the next turn until repaired: {r}"),
            );
            let notices: Vec<_> = d.notices().iter().map(|f| hook_clause(f, "")).collect();
            if !notices.is_empty() {
                n.push_str(&format!("{} Not running: {}", if n.ends_with('.') { "" } else { "." }, notices.join(" | ")));
            }
            let bad = d.cannot_start(root);
            if !bad.is_empty() {
                n.push_str(&format!("{} These cannot start as written: {}", if n.ends_with('.') { "" } else { "." }, bad.join(" | ")));
            }
            emit(&(n + "]"));
        }
        if let Some(note) = settings_drift_note(core) { emit(&note); }
    }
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
    const KEEP: &str = "[harness: |[execution policy: |[policy notice: |[permission notice: |[settings.json |[providers.json |[hook files ";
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
    use crate::registry::Registry;
    use crate::types::ToolCall;

    fn mk_tc(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::types::ToolCallFunction { name: name.into(), arguments: args.to_string() },
            extra_content: None,
        }
    }

    fn temp_ws(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-cc-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rec_edit(cc: &mut ClosingCheck<'_>, tool: &str, path: &str, verify: Option<&str>, out: &str) -> bool {
        let args = match verify {
            Some(v) => serde_json::json!({"path": path, "verify": v}),
            None => serde_json::json!({"path": path}),
        };
        cc.record(tool, &args, true, true, out, None)
    }

    fn rec_bash(cc: &mut ClosingCheck<'_>, cmd: &str, ok: bool, out: &str, run: impl FnOnce()) -> bool {
        let args = serde_json::json!({"command": cmd});
        let pre = cc.before_bash("bash", &args);
        run();
        cc.record("bash", &args, true, ok, out, pre)
    }

    #[test]
    fn written_call_recovery_and_tagged_call_boundaries() {
        let reg = Registry::builtin_only();
        let call = r#"{"name":"bash","arguments":{"command":"echo hi"}}"#;
        let wrapped = format!("<tool_call>\n{call}\n</tool_call>");
        let broken = "<tool_call>\n{\"name\":\"bash\",\"arguments\":{bad <x>}}\n</tool_call>";
        let kv = "<tool_call>\nbash\n<arg_key>command</arg_key><arg_value>ls</arg_value>\n</tool_call>";
        for (reply, want) in [
            (format!("  {call} \n"), Some(true)),
            (format!("```json\r\n{call}\r\n```"), Some(true)),
            (r#"{"parameters":{},"name":"bash"}"#.into(), Some(true)),
            (format!("First, inspect:\n{wrapped}"), Some(true)),
            (r#"<tool_call>{"na\u006de":"b\u0061sh","arguments":{}}</tool_call>"#.into(), Some(true)),
            (broken.into(), Some(false)),
            (kv.into(), Some(false)),
            (format!("{wrapped}\n{wrapped}"), Some(false)),
            (format!("Example:\n{wrapped}"), None),
            (format!("Example:\n```xml\n{wrapped}"), None),
            (format!("{wrapped} done"), None),
            (format!("```JSON\n{call}\n```"), None),
            (r#"{"name":"bash","arguments":{},"extra":1}"#.into(), None),
            (r#"{"name":"bash","arguments":{},}"#.into(), None),
            ("<tool_call>\nunknown_tool\n<arg_key>x</arg_key><arg_value>1</arg_value>\n</tool_call>".into(), None),
        ] {
            assert_eq!(written_call_recovery(&reply, reg.tool_schemas_json()), want.map(written_call_note), "{reply:?}");
        }
    }

    #[test]
    fn cut_kind_budget_store_note_and_malformed_snippet() {
        use crate::client::{CompletionResult, Usage};
        let u = |o, r| Some(Usage { output_tokens: o, reasoning_tokens: r, ..Default::default() });
        let enc = || Some(serde_json::value::RawValue::from_string(format!(r#"[{{"type":"reasoning.encrypted","data":"{}"}}]"#, "e".repeat(40_000))).unwrap());
        let rep = |c: &str, t: Option<&str>, usage| CompletionResult { content: c.into(), reasoning: t.map(Into::into), finish_reason: "length".into(), usage, ..Default::default() };
        for (r, want) in [
            (rep("", None, u(4096, Some(1))), CutKind::Lost),
            (rep("", Some(&"t".repeat(16_000)), u(4096, Some(4096))), CutKind::Thought),
            (rep(&"x".repeat(12_288), None, u(4096, Some(0))), CutKind::Text),
            (rep(&"x".repeat(2000), None, u(4096, Some(0))), CutKind::Lost),
            (CompletionResult { reasoning_details: enc(), ..rep("", None, u(4096, Some(20))) }, CutKind::Lost),
            (CompletionResult { reasoning_details: enc(), ..rep("", None, u(4096, None)) }, CutKind::Thought),
            (rep("", None, u(4096, None)), CutKind::Unseen),
            (rep(&"x".repeat(1536), Some(&"t".repeat(1020)), u(4096, None)), CutKind::Lost),
            (rep(&"x".repeat(1536), Some(&"t".repeat(1024)), u(4096, None)), CutKind::Thought),
        ] {
            assert_eq!(cut_kind(4096, &r), want);
        }
        assert!(reply_cut_note(4096, CutKind::Lost, Some(16_384), true).ends_with("again now, whole.]"));
        assert!(reply_cut_note(16_384, CutKind::Thought, Some(32_768), false).contains("was not retained"));
        let mut asked = false;
        let lp = continuation_note(true, &mut asked, 16_384, CutKind::Thought, Some(32_768), false, true, false);
        assert_eq!(lp, thought_loop_note(16_384));
        assert!(!lp.contains("32768"));

        let mut noted = 0;
        let marks: Vec<usize> = (1..=25).filter_map(|i| request_budget_note(20, i, &mut noted).map(|_| i)).collect();
        assert_eq!(marks, [10, 15, 18, 20]);
        let mut noted2 = 0;
        assert_eq!((1..=5).filter_map(|i| request_budget_note(2, i, &mut noted2)).count(), 2);

        let (n1, n2) = (format!("{NOTE_HEADER}\n\n- a"), format!("{NOTE_HEADER}\n\n- b"));
        let mut msgs = vec![ChatMessage::system("p"), ChatMessage::user("hi"), ChatMessage::assistant(None, Some(vec![mk_tc("write_file", serde_json::json!({}))])), ChatMessage::tool("c1", "ok")];
        store_note(&mut msgs, Some(&n1));
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[3].content.as_deref(), Some(format!("ok{NOTE_SEPARATOR}{n1}").as_str()));
        let snap = serde_json::to_string(&msgs).unwrap();
        store_note(&mut msgs, Some(&n1));
        assert_eq!(serde_json::to_string(&msgs).unwrap(), snap);
        msgs.push(ChatMessage::assistant(Some(format!("quoting {n2}")), None));
        msgs.push(ChatMessage::user("next"));
        store_note(&mut msgs, Some(&n2));
        store_note(&mut msgs, None);
        assert!(msgs[5].content.as_deref().unwrap().ends_with(&format!("{n2}{NOTE_SEPARATOR}{NOTE_HEADER}")));
        let mut after_asst = vec![ChatMessage::user("hi"), ChatMessage::assistant(Some("done".into()), None)];
        store_note(&mut after_asst, Some(&n1));
        assert_eq!(after_asst.len(), 3);

        let utf8 = format!(r#"{{"c":"{}\q{}"}}"#, "é".repeat(120), "🎉".repeat(40));
        let err = serde_json::from_str::<serde_json::Value>(&utf8).unwrap_err();
        let sn = malformed_args_snippet(&utf8, Some(&err));
        assert!(sn.starts_with("...") && sn.contains(r"\q") && sn.len() <= 126);
    }

    #[test]
    fn drop_trailing_and_gc_recovered_cut_turns() {
        let th = |n: usize| { let mut m = ChatMessage::assistant(None, None); m.reasoning_content = Some("t".repeat(n)); m };
        let cut_note = ChatMessage::note(reply_cut_note(4096, CutKind::Thought, None, true));

        let mut with_budget = vec![ChatMessage::user("go"), th(8), cut_note.clone(), ChatMessage::note("[harness: request budget: 50% used.]")];
        assert!(drop_trailing_cut_thoughts(&mut with_budget) && with_budget.len() == 2);
        let mut evicted = vec![ChatMessage::user("go"), ChatMessage::note("[reply cut: circular thought was not retained]")];
        assert!(drop_trailing_cut_thoughts(&mut evicted) && evicted.len() == 1);
        let mut with_steer = vec![ChatMessage::user("go"), th(8), cut_note.clone(), ChatMessage::user("steer")];
        assert!(!drop_trailing_cut_thoughts(&mut with_steer));

        let mut active = vec![ChatMessage::system("s"), ChatMessage::user("go"), th(5000), cut_note];
        let n = active.len();
        assert!(!gc_recovered_cut_turns(&mut active, 2, n));

        let mut call_m = ChatMessage::assistant(None, Some(vec![mk_tc("write_file", serde_json::json!({}))]));
        call_m.reasoning_content = Some("r".repeat(4500));
        let err_out = format!("Error: {} Args...\n[harness: request budget: 75% used.]{NOTE_SEPARATOR}{NOTE_HEADER}\n\n- ok", cut_off_call_error(4096, Some(16_384)));
        let mut cut_call = vec![ChatMessage::system("s"), ChatMessage::user("go"), call_m, ChatMessage::tool("c1", err_out)];
        let n = cut_call.len();
        assert!(gc_recovered_cut_turns(&mut cut_call, 2, n) && cut_call.len() == 4);
        assert!(cut_call[2].harness_note && cut_call[3].content.as_deref().unwrap().starts_with(NOTE_HEADER));

        let mut mixed_m = ChatMessage::assistant(None, Some(vec![mk_tc("list_dir", serde_json::json!({})), ToolCall { id: "c2".into(), ..mk_tc("write_file", serde_json::json!({})) }]));
        mixed_m.reasoning_content = Some("x".repeat(6000));
        let mut mixed = vec![ChatMessage::system("s"), ChatMessage::user("go"), mixed_m, ChatMessage::tool("c1", "a.txt\n"), ChatMessage::tool("c2", format!("Error: {}", cut_off_call_error(4096, None)))];
        let n = mixed.len();
        assert!(!gc_recovered_cut_turns(&mut mixed, 2, n));
        let mut text_cut = vec![ChatMessage::system("s"), ChatMessage::user("go"), ChatMessage::assistant(Some("A".repeat(6000)), None), ChatMessage::note(reply_cut_note(4096, CutKind::Text, None, true))];
        let n = text_cut.len();
        assert!(!gc_recovered_cut_turns(&mut text_cut, 2, n));
    }

    #[test]
    fn closing_check_guards_spec_audit_once_and_inline_verify() {
        let dir = temp_ws("guards");
        fs::write(dir.join("a.txt"), "v1\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        rec_edit(&mut cc, "write_file", "a.txt", None, "ok");
        cc.end_round(true);
        cc.end_round(true);
        assert!(cc.note_if_due_with_env(2, 20, false, None).is_none());
        cc.end_round(true);
        assert!(cc.note_if_due_with_env(3, 20, true, None).is_none());
        assert!(cc.note_if_due_with_env(3, 20, false, Some("1")).is_none());
        assert!(cc.note_if_due_with_env(3, 20, false, Some("run-123-recovery")).is_none());
        assert!(cc.note_if_due_with_env(19, 20, false, None).is_none());
        assert_eq!(cc.note_if_due_with_env(3, 20, false, Some("run-123-author")).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
        assert!(cc.note_if_due_with_env(4, 20, false, None).is_none());

        let mut cc_spec = ClosingCheck::new(&dir);
        cc_spec.st.executed_rounds = 4;
        rec_edit(&mut cc_spec, "write_file", "a.txt", None, "ok");
        rec_bash(&mut cc_spec, "cargo test", true, "ok", || {});
        assert!(cc_spec.note_if_due_with_env(4, 20, false, None).is_none());
        cc_spec.st.executed_rounds = 5;
        assert_eq!(cc_spec.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        assert!(cc_spec.note_if_due_with_env(6, 20, false, None).is_none());
        // is_bash_file_edit flags inline patching (`python -c`, `-uc`, heredoc, `sed -i`) but not `.py` scripts (even with `-c` script args).
        assert!(!is_bash_file_edit("python3 eval_check.py && python scripts/gen.py -c config.yaml"));
        assert!(is_bash_file_edit("python3 -c \"open('a.txt','w').write('x')\""));
        assert!(is_bash_file_edit("python3 -uc \"open('a.txt','w').write('x')\""));
        assert!(is_bash_file_edit("python3 <<'EOF'\nopen('a.txt','w').write('x')\nEOF"));
        assert!(is_bash_file_edit("sed -i 's/a/b/' a.txt"));
        fs::write(dir.join("a.txt"), "v2\n").unwrap();
        rec_edit(&mut cc_spec, "edit_file", "a.txt", None, "ok");
        fs::write(dir.join("a.txt"), "v1\n").unwrap();
        rec_edit(&mut cc_spec, "edit_file", "a.txt", None, "ok");
        assert!(!cc_spec.is_dirty() && cc_spec.note_if_due_with_env(6, 20, false, None).is_none());

        cc.st.emitted_count = 0;
        fs::write(dir.join("a.txt"), "v2\n").unwrap();
        rec_edit(&mut cc, "edit_file", "a.txt", Some("false"), "edited\n[verify exit code 1]\nfail");
        assert_eq!(cc.note_if_due_with_env(7, 20, false, None).as_deref(), Some(FAILING_BASH_NOTE));
        fs::write(dir.join("a.txt"), "v3\n").unwrap();
        rec_edit(&mut cc, "edit_file", "a.txt", Some("cargo test"), "edited\n[verify skipped: denied]");
        assert_eq!(cc.note_if_due_with_env(8, 20, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
        fs::write(dir.join("a.txt"), "v4\n").unwrap();
        rec_edit(&mut cc, "edit_file", "a.txt", None, "ok");
        assert!(cc.note_if_due_with_env(9, 20, false, None).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn closing_check_daemon_pid_reuse_and_build_exclusion() {
        let dir = temp_ws("daemon");
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let st = proc_watch::alive_start(pid).unwrap();
        let mut cc = ClosingCheck::new(&dir);
        cc.st.executed_rounds = 3;
        let out = format!("ok\n[Processes they started outside the group are still running: sleep ({pid})]");
        rec_bash(&mut cc, "true", true, &out, || {});
        assert_eq!(cc.st.daemons.len(), 1);
        assert!(cc.note_if_due_with_env(3, 20, false, None).is_none());
        let _ = child.kill();
        let _ = child.wait();
        assert!(cc.note_if_due_with_env(4, 20, false, None).unwrap().contains(&format!("sleep (pid {pid})")));
        assert!(cc.note_if_due_with_env(5, 20, false, None).is_none());

        let mut cc2 = ClosingCheck::new(&dir);
        cc2.st.executed_rounds = 3;
        cc2.st.daemons.push((std::process::id(), st.wrapping_add(999_999), "reused".into()));
        assert!(cc2.note_if_due_with_env(3, 20, false, None).unwrap().contains("reused"));

        let mut cc3 = ClosingCheck::new(&dir);
        cc3.st.executed_rounds = 3;
        let mut bc = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let bpid = bc.id();
        for (cmd, lbl) in [("setsid make -j4 &", "make"), ("nohup cargo build --release &", "cargo"), ("setsid sh -c 'cd /app && cargo build' &", "sh")] {
            rec_bash(&mut cc3, cmd, true, &format!("ok\n[Processes they started outside the group are still running: {lbl} ({bpid})]"), || {});
        }
        assert!(cc3.st.daemons.is_empty());
        let _ = bc.kill();
        let _ = bc.wait();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_check_outside_root_git_subdir_and_nongit_caps() {
        let proj = temp_ws("out-proj");
        let outside = temp_ws("out-host");
        let target = outside.join("sol.py");
        fs::write(&target, "v=1\n").unwrap();
        let mut cc = ClosingCheck::new(&proj);
        cc.st.executed_rounds = 3;
        assert!(rec_edit(&mut cc, "write_file", &target.to_string_lossy(), None, "ok"));
        rec_bash(&mut cc, "python3 /app/test.py", true, "ok", || {});
        assert!(!cc.is_dirty());
        assert!(rec_bash(&mut cc, "echo v2 > out", true, "", || fs::write(&target, "v=2\n").unwrap()));
        assert!(cc.is_dirty());
        let _ = fs::remove_dir_all(&proj);
        let _ = fs::remove_dir_all(&outside);

        let top = temp_ws("subdir");
        let git = |a: &[&str]| std::process::Command::new("git").current_dir(&top).args(a).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(git(&["init", "-q"]).status.success());
        let sub = top.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.py"), "x=1\n").unwrap();
        assert!(git(&["add", "."]).status.success() && git(&["commit", "-q", "-m", "i"]).status.success());
        let mut gcc = ClosingCheck::new(&sub);
        assert!(rec_bash(&mut gcc, "echo x=2 > a.py", true, "", || fs::write(sub.join("a.py"), "x=2\n").unwrap()));
        let canon = fs::canonicalize(sub.join("a.py")).unwrap();
        assert!(gcc.st.mutated.contains_key(&canon) && gcc.has_workspace_changes());
        gcc.st.edit_counts.clear();
        gcc.record("write_file", &serde_json::json!({"files":[{"path":"./a.py","content":"3"},{"path":"a.py","content":"3"}]}), true, true, "ok", None);
        assert_eq!(gcc.st.edit_counts.get(&canon), Some(&1));
        assert!(git(&["add", "."]).status.success() && git(&["commit", "-q", "-m", "2"]).status.success());
        assert!(gcc.has_workspace_changes());
        let _ = fs::remove_dir_all(&top);

        let big = temp_ws("nongit");
        fs::create_dir_all(big.join("bigdir")).unwrap();
        fs::create_dir_all(big.join("out")).unwrap();
        for i in 0..140 {
            fs::write(big.join(format!("bigdir/f_{i:03}.txt")), format!("{i}\n")).unwrap();
            fs::write(big.join(format!("bigdir/i_{i:03}.png")), b"\x89PNG\r\n").unwrap();
        }
        fs::write(big.join("out/base.txt"), "b\n").unwrap();
        let mut ncc = ClosingCheck::new(&big);
        assert!(ncc.initial_truncated && ncc.initial_files.len() == 257 && ncc.initial_files.contains_key(&ncc.root_canon.join("out/base.txt")));
        fs::remove_file(big.join("bigdir/f_000.txt")).unwrap();
        assert!(!ncc.has_nongit_changes());
        fs::write(big.join("out/new.csv"), "k,v\n").unwrap();
        assert!(ncc.has_nongit_changes());
        assert!(rec_bash(&mut ncc, "mk", true, "", || {
            fs::create_dir_all(big.join("a/b/c/d")).unwrap();
            fs::write(big.join("a/b/c/ok.txt"), "1").unwrap();
            fs::write(big.join("a/b/c/d/deep.txt"), "1").unwrap();
        }));
        assert!(ncc.st.mutated.contains_key(&ncc.root_canon.join("a/b/c/ok.txt")) && !ncc.st.mutated.contains_key(&ncc.root_canon.join("a/b/c/d/deep.txt")));
        assert!(!rec_bash(&mut ncc, "gcov", true, "ok", || {
            for f in ["s.log", "main.c.gcov", "p.whl", "x.tmp"] { fs::write(big.join(f), "e").unwrap(); }
        }));
        assert!(rec_bash(&mut ncc, "rm", true, "", || { let _ = fs::remove_file(big.join("out/base.txt")); }));
        let _ = fs::remove_dir_all(&big);
    }

    #[test]
    fn closing_check_loops_verify_hygiene_and_fences() {
        let dir = temp_ws("loops");
        fs::write(dir.join("a.py"), "v0\n").unwrap();
        let mut cc = ClosingCheck::new(&dir);
        for i in 1..=6 {
            fs::write(dir.join("a.py"), format!("v{i}\n")).unwrap();
            rec_edit(&mut cc, "edit_file", "a.py", None, "ok");
            assert!(cc.take_loop_hint().is_none());
        }
        rec_bash(&mut cc, "pytest", false, "Error: exit code 1", || {});
        assert!(cc.take_loop_hint().unwrap().contains("a.py has been edited 6 times"));
        rec_bash(&mut cc, "pytest", true, "1 passed", || {});
        assert!(!cc.st.had_streak_failure && cc.st.edit_counts.is_empty());

        let q1 = serde_json::json!({"command": "grep \"a b\" a.py"});
        let q2 = serde_json::json!({"command": "grep \"a  b\" a.py"});
        for i in 1..=6 {
            let pre = cc.before_bash("bash", &q1);
            cc.record("bash", &q1, true, false, "exit code 1", pre);
            assert_eq!(cc.take_loop_hint().is_some(), i == 3);
        }
        assert_eq!(cc.bash_loop_block("bash", &q1), Some(BASH_LOOP_BLOCK_NOTE));
        assert!(cc.bash_loop_block("bash", &q2).is_none());
        fs::write(dir.join("a.py"), "ext\n").unwrap();
        assert!(cc.bash_loop_block("bash", &q1).is_none());

        let poll = serde_json::json!({"command": "sleep 2 && curl -sf http://127.0.0.1:8080/health"});
        let not_sleep = serde_json::json!({"command": "cat sleep.txt | grep ok"});
        for _ in 0..7 {
            let pre = cc.before_bash("bash", &poll);
            cc.record("bash", &poll, true, false, "exit code 1", pre);
            let _ = cc.take_loop_hint();
        }
        assert!(cc.bash_loop_block("bash", &poll).is_none());
        for _ in 0..6 {
            let pre = cc.before_bash("bash", &not_sleep);
            cc.record("bash", &not_sleep, true, false, "exit code 1", pre);
            let _ = cc.take_loop_hint();
        }
        assert_eq!(cc.bash_loop_block("bash", &not_sleep), Some(BASH_LOOP_BLOCK_NOTE));
        #[cfg(target_os = "linux")]
        {
            let pid = std::process::id();
            let st = proc_watch::alive_start(pid).unwrap();
            cc.st.daemons.push((pid, st, "srv".into()));
            assert!(cc.bash_loop_block("bash", &not_sleep).is_none());
            cc.st.daemons[0].1 = st.wrapping_add(1);
            assert_eq!(cc.bash_loop_block("bash", &not_sleep), Some(BASH_LOOP_BLOCK_NOTE));
        }

        assert!(cc.before_bash("bash", &serde_json::json!({"command": "ls -la"})).is_none());
        assert!(cc.before_bash("bash", &serde_json::json!({"command": "cat <(cp a b)"})).is_some());
        assert!(cc.before_bash("bash", &serde_json::json!({"command": "sed -n '1w pwn.txt' a.py"})).is_some());

        for m in ["pytest | tail -1", "pytest || echo ok", "cargo check\ncargo test", "pytest; rc=$?; rc=0; exit $rc", "pytest &", "make | tail -25 && sleep 1", "cargo +nightly test | tail -25 && pytest -q"] {
            assert!(is_masked_verify_cmd(m), "masked: {m}");
        }
        for c in ["pytest -q", "pytest; rc=$?; exit $rc", "set -o pipefail; pytest | tail -1", "set -e; pytest; echo done", "make | tail -25 && pytest -q", "chmod +x s.sh\npytest -q", "find . -exec py_compile {} \\;"] {
            assert!(!is_masked_verify_cmd(c), "clean: {c}");
        }
        assert!(has_unhandled_crash_output("Traceback (most recent call last):\nAssertionError: boom\n1 failed, 4 passed"));
        assert!(!has_unhandled_crash_output("Traceback (most recent call last):\nAssertionError: ok\ntest result: ok. 3 passed; 0 failed"));
        assert!(!looks_incomplete_reply("````md\n```rs\nfn a(){}\n```\n````") && !looks_incomplete_reply("~~~rs\nfn a(){}\n~~~~"));
        assert!(looks_incomplete_reply("```py\nx=1") && looks_incomplete_reply("~~~py\nx=1\n```") && looks_incomplete_reply("~~~~py\nx=1\n~~~"));
        assert!(!is_artifact_path(Path::new("Cargo.toml")) && !is_artifact_path(Path::new("CMakeLists.txt")) && is_artifact_path(Path::new("w.npy")));
        assert!(is_pure_file_write_cmd("git diff > d.txt") && !is_pure_file_write_cmd("python3 steal.py"));
        assert_eq!(bash_slice_target("nl -b a f1.py | head -n 20").as_deref(), Some("f1.py"));
        assert_eq!(bash_slice_target("sed -n '1,400p' a.py"), None);

        let mut ec = ClosingCheck::new(&dir);
        for i in 1..=4 {
            ec.end_round(true);
            ec.observe_round(&[mk_tc("edit_file", serde_json::json!({"path": format!("f{i}.rs")}))]);
            assert_eq!(ec.take_loop_hint().as_deref(), (i == 3).then_some(SINGLE_EDIT_BATCH_NOTE));
        }
        let mut sc = ClosingCheck::new(&dir);
        for cmd in ["ls -la", "grep x a.py", "objdump -d app", "strings app"] {
            sc.end_round(true);
            sc.observe_round(&[mk_tc("bash", serde_json::json!({"command": cmd}))]);
        }
        assert!(sc.take_loop_hint().unwrap().contains("4 consecutive single-command bash inspection calls"));
        let mut rc = ClosingCheck::new(&dir);
        let rep_args = serde_json::json!({"command": "cat big.txt"});
        for i in 1..=6 {
            let out = format!(
                "[middle of output truncated; bounded output log saved to /tmp/cmd-logs/cmd-ok-uuid-{i}.log; tail or grep it with bash]\nsame body"
            );
            rc.record("bash", &rep_args, true, true, &out, None);
            if i == 3 {
                assert!(rc.take_loop_hint().unwrap().contains("repeated 3 times in a row"));
            }
        }
        assert_eq!(rc.bash_loop_block("bash", &rep_args), Some(BASH_LOOP_BLOCK_NOTE));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apex_v10_spec_audit_recall_nudge_caps_and_iter_wrapup() {
        let dir = std::env::temp_dir().join(format!("omx-v10-notes-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let app = dir.join("app.py");
        fs::write(&app, "print(1)\n").unwrap();
        let mk_tc = |n: &str, a: serde_json::Value| ToolCall { id: "c".into(), kind: "function".into(), function: ToolCallFunction { name: n.into(), arguments: a.to_string() }, extra_content: None };

        // 1. UNVERIFIED_EDIT_NOTE never suppresses SPEC_AUDIT_NOTE on the next clean stop!
        let mut cc = ClosingCheck::new(&dir);
        fs::write(&app, "print(2)\n").unwrap();
        cc.record("write_file", &serde_json::json!({"path": "app.py", "content": "print(2)\n"}), true, true, "ok", None);
        for _ in 0..4 { cc.end_round(true); }
        // openmax --recall MUST NOT clear dirty!
        for recall_cmd in ["openmax --recall foo", "$OPENMAX_BIN --recall=bar", "openmax --recall 'baz' | head -5"] {
            assert!(is_recall_only_cmd(recall_cmd), "should be recall-only: {recall_cmd}");
            cc.record("bash", &serde_json::json!({"command": recall_cmd}), true, true, "hit 1", None);
            assert!(cc.is_dirty(), "recall must not clear dirty: {recall_cmd}");
        }
        assert!(!is_recall_only_cmd("openmax --recall foo && pytest -q"));
        assert_eq!(cc.note_if_due_with_env(4, 30, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
        // Now run a real passing verification -> next clean stop MUST emit SPEC_AUDIT_NOTE!
        cc.record("bash", &serde_json::json!({"command": "python3 app.py"}), true, true, "2\n", None);
        cc.end_round(true);
        assert!(!cc.is_dirty());
        assert_eq!(cc.note_if_due_with_env(6, 30, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        assert_eq!(cc.note_if_due_with_env(7, 30, false, None), None);

        // 2. CLEAN_PASS_CONVERGE_NOTE never suppresses SPEC_AUDIT_NOTE!
        let mut cc2 = ClosingCheck::new(&dir);
        fs::write(&app, "print(3)\n").unwrap();
        cc2.record("write_file", &serde_json::json!({"path": "app.py", "content": "print(3)\n"}), true, true, "ok", None);
        cc2.end_round(true);
        cc2.observe_round(&[mk_tc("write_file", serde_json::json!({"path": "app.py"}))]);
        cc2.record("bash", &serde_json::json!({"command": "python3 app.py"}), true, true, "3\n", None);
        cc2.end_round(true);
        cc2.observe_round(&[mk_tc("bash", serde_json::json!({"command": "python3 app.py"}))]);
        for _ in 0..6 {
            cc2.end_round(true);
            cc2.observe_round(&[mk_tc("read_file", serde_json::json!({"path": "app.py"}))]);
        }
        assert_eq!(cc2.take_loop_hint().as_deref(), Some(CLEAN_PASS_CONVERGE_NOTE));
        assert_eq!(cc2.note_if_due_with_env(8, 30, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));

        // 3. All 6 coaching nudges cap strictly at 3 per category per turn, while LONG_BASH_PACE_NOTE stays uncapped across cycles.
        let mut nc = ClosingCheck::new(&dir);
        let mut micro = 0;
        for _ in 0..40 {
            nc.end_round(true);
            nc.observe_round(&[mk_tc("read_file", serde_json::json!({"path": "app.py"}))]);
            if nc.take_loop_hint().as_deref() == Some(MICRO_STEP_NOTE) { micro += 1; }
        }
        assert_eq!(micro, 3);
        let mut sc = ClosingCheck::new(&dir);
        let mut slice_n = 0;
        for _ in 0..40 {
            sc.end_round(true);
            sc.observe_round(&[mk_tc("read_file", serde_json::json!({"path": "app.py", "offset": 1, "limit": 20}))]);
            if sc.take_loop_hint().as_deref() == Some(SLICE_SPIN_NOTE) { slice_n += 1; }
        }
        assert_eq!(slice_n, 3);
        let mut eb = ClosingCheck::new(&dir);
        let mut eb_n = 0;
        for i in 0..60 {
            eb.end_round(true);
            let call = if i % 2 == 0 { mk_tc("edit_file", serde_json::json!({"path": "app.py"})) } else { mk_tc("bash", serde_json::json!({"command": "pytest"})) };
            eb.observe_round(&[call]);
            if eb.take_loop_hint().as_deref() == Some(EDIT_BASH_VERIFY_NOTE) { eb_n += 1; }
        }
        assert_eq!(eb_n, 3);
        let mut se = ClosingCheck::new(&dir);
        let mut se_n = 0;
        for _ in 0..50 {
            se.end_round(true);
            se.observe_round(&[mk_tc("edit_file", serde_json::json!({"path": "app.py"}))]);
            if se.take_loop_hint().as_deref() == Some(SINGLE_EDIT_BATCH_NOTE) { se_n += 1; }
        }
        assert_eq!(se_n, 3);
        let mut cs = ClosingCheck::new(&dir);
        let mut cmd_n = 0;
        for i in 0..60 {
            cs.end_round(true);
            cs.observe_round(&[mk_tc("bash", serde_json::json!({"command": format!("pytest -k test_{i}")}))]);
            if cs.take_loop_hint().is_some_and(|h| h.contains("`pytest`")) { cmd_n += 1; }
        }
        assert_eq!(cmd_n, 3);
        let mut ins = ClosingCheck::new(&dir);
        let mut ins_n = 0;
        let cmds = ["ls -la", "grep x app.py", "wc -l app.py", "stat app.py"];
        for i in 0..60 {
            ins.end_round(true);
            ins.observe_round(&[mk_tc("bash", serde_json::json!({"command": cmds[i % 4]}))]);
            if ins.take_loop_hint().is_some_and(|h| h.contains("bash inspection")) { ins_n += 1; }
        }
        assert_eq!(ins_n, 3);
        // LONG_BASH_PACE_NOTE stays uncapped across edit cycles (fires 4 times across 4 cycles).
        let mut lb = ClosingCheck::new(&dir);
        let mut lb_n = 0;
        for i in 0..4 {
            fs::write(&app, format!("print({i})\n")).unwrap();
            lb.record("write_file", &serde_json::json!({"path": "app.py", "content": format!("print({i})\n")}), true, true, "ok", None);
            lb.observe_bash_time(std::time::Duration::from_secs(100), "timed out after 100s");
            lb.observe_bash_time(std::time::Duration::from_secs(100), "timed out after 100s");
            if lb.take_loop_hint().as_deref() == Some(LONG_BASH_PACE_NOTE) { lb_n += 1; }
        }
        assert_eq!(lb_n, 4);

        // 4. iter_wrapup_note countdown at 85% and 95%/rem<=3 when max>=20 and request_budget is None.
        let mut noted = 0usize;
        assert_eq!(iter_wrapup_note(19, 17, &mut noted), None);
        assert_eq!(iter_wrapup_note(300, 254, &mut noted), None);
        let n85 = iter_wrapup_note(300, 255, &mut noted).unwrap();
        assert!(n85.contains("255 of 300") && n85.contains("45 left"));
        assert_eq!(iter_wrapup_note(300, 260, &mut noted), None);
        let n95 = iter_wrapup_note(300, 285, &mut noted).unwrap();
        assert!(n95.contains("285 of 300") && n95.contains("Finish final verification"));
        assert_eq!(iter_wrapup_note(300, 299, &mut noted), None);
        let mut noted_small = 0usize;
        let n_rem3 = iter_wrapup_note(40, 34, &mut noted_small).unwrap();
        assert!(n_rem3.contains("34 of 40"));
        let n_rem3_b = iter_wrapup_note(40, 37, &mut noted_small).unwrap();
        assert!(n_rem3_b.contains("3 left"));
        // Silent when request_budget <= max_iters, but still fires 95%/rem<=3 wrap-up when request_budget > max_iters!
        let (mut rb_in, mut rn_in) = (Some(30), 100usize);
        assert_eq!(round_budget_note(&mut rb_in, None, 37, 40, &mut rn_in), None);
        let (mut rb_over, mut rn_over) = (Some(100), 0usize);
        let over_note = round_budget_note(&mut rb_over, None, 37, 40, &mut rn_over).unwrap();
        assert!(over_note.contains("37 of 40") && over_note.contains("3 left"));
        // BASH_EDIT_BYPASS_NOTE caps cleanly at 3 per turn.
        let mut be = ClosingCheck::new(&dir);
        let mut be_n = 0;
        for _ in 0..50 {
            be.end_round(true);
            be.st.bash_edit_streak = 3;
            if be.take_loop_hint().as_deref() == Some(BASH_EDIT_BYPASS_NOTE) { be_n += 1; }
        }
        assert_eq!(be_n, 3);
        // Firing SPEC_AUDIT_NOTE must NOT stamp unverified_asked_cycle.
        assert_eq!(cc2.st.unverified_asked_cycle, None);

        let _ = fs::remove_dir_all(&dir);
    }
}
