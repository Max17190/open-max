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
pub(crate) const SPEC_AUDIT_NOTE: &str = "[harness: final 1-turn audit: re-read the request verbatim for exact naming, format, and edge cases; run ONE non-destructive check only if untested. Edit only for a real gap; otherwise reply concisely now.]";
pub(crate) const EDIT_BASH_VERIFY_NOTE: &str = "[harness: alternating edit_file and bash turns. Pass verify=\"<cmd>\" on edit_file to edit and check in one turn.]";
pub(crate) const BASH_EDIT_BYPASS_NOTE: &str = "[harness: 3+ workspace file edits via bash. Prefer edit_file (with edits[] / files[] and verify=\"<cmd>\") for safer, cleaner edits.]";
pub(crate) const LONG_BASH_PACE_NOTE: &str = "[harness: long bash exploration or timeout since the last workspace edit. Apply your best validated finding to disk and run a concise end-to-end check.]";
pub(crate) const BUDGET_NOTE_MARK: &str = "[harness: request budget:";
const BUDGET_MARKS: [usize; 4] = [50, 75, 90, 100];
pub(crate) const SPLIT_ADVICE: &str = "Send large content in parts: for a file, write_file the first part, then append the rest with edit_file (old_string is the last few lines you wrote, enough to be unique; new_string is those lines followed by the next part).";
type AC = Arc<Core>;
type Msgs = Vec<ChatMessage>;
type Opt<T> = Option<T>;
type OU = Opt<usize>;
type Os = Opt<String>;
type Val = serde_json::Value;
type Snap = Opt<BashSnapshot>;
type Mode = ApprovalMode;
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
            let s = crate::lock(&core.settings);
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
pub(crate) async fn narrate_startup_notices(
    core: &Arc<Core>, sid: &str, root: &Path, policy: &crate::permissions::Permissions,
    hooks: &Hooks, unchecked: &[HookFailure], msgs: &mut Msgs,
) {
    let mut notices: Vec<String> = policy.notices().to_vec();
    let hk = |f: &HookFailure, s: &str| format!("hook {}", hook_clause(f, s));
    notices.extend(hooks.notices().iter().map(|f| hk(f, " did not load")));
    notices.extend(unchecked.iter().map(|f| hk(f, "")));
    let unv = " cannot start, so no turn's end is verified until it is repaired";
    notices.extend(hooks.completion_gates_that_cannot_start(root).iter().map(|f| hk(f, unv)));
    notices.extend(hooks.fail_closed_reason().map(|r| format!("no turn's end is verified until this is repaired: {r}")));
    let novel = novel_policy_notices(core, sid, notices).await;
    if !novel.is_empty() { insert_startup_note(core, sid, msgs, format!("{POLICY_NOTE_PREFIX}{}]", novel.join(NOTICE_JOINER))); }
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
pub(crate) async fn narrate_approval_policy(c: &AC, s: &str, a: Mode, m: &mut Msgs, n: usize) {
    let role = m.last().map(|m| m.role.as_str());
    let Some(last) = role.filter(|&r| r == "tool" || r == "user") else { return };
    let (len, mut saved) = (m.len(), false);
    let changed = c.sessions.lock().await.get_mut(s).is_some_and(|s| {
        if s.reported_approval_mode == Some(a) { return false; }
        (s.reported_approval_mode, saved) = (Some(a), s.persisted_count == len);
        true
    });
    if !changed { return; }
    let text = execution_policy_note(a);
    let frozen = saved || n >= len;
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
pub(crate) fn resolve_git_dirs(root: &Path) -> Opt<(PathBuf, PathBuf, PathBuf)> {
    let top = root.ancestors().find(|d| d.join(".git").exists())?;
    let dot = top.join(".git");
    let gitdir = if dot.is_dir() {
        dot
    } else {
        let raw = fs::read_to_string(&dot).ok()?;
        let rel = raw.trim().strip_prefix("gitdir:")?.trim();
        let p = Path::new(rel);
        if p.is_absolute() { p.to_path_buf() } else { top.join(p) }
    };
    let commondir = fs::read_to_string(gitdir.join("commondir")).ok().map_or_else(
        || gitdir.clone(),
        |c| { let p = Path::new(c.trim()); if p.is_absolute() { p.to_path_buf() } else { gitdir.join(p) } },
    );
    Some((fs::canonicalize(top).unwrap_or_else(|_| top.to_path_buf()), gitdir, commondir))
}
pub(crate) fn git_head(root: &Path) -> Opt<String> {
    let is_hex = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some((_, gd, cd)) = resolve_git_dirs(root) {
        if let Ok(head) = fs::read_to_string(gd.join("HEAD")) {
            let mut cur = head.trim().to_string();
            for _ in 0..8 {
                if is_hex(&cur) { return Some(cur); }
                let Some(rf) = cur.strip_prefix("ref:").map(str::trim) else { break };
                let mut next = None;
                for base in [&gd, &cd] {
                    if let Ok(v) = fs::read_to_string(base.join(rf)) {
                        next = Some(v.trim().to_string());
                        break;
                    }
                }
                if let Some(v) = next {
                    cur = v;
                    continue;
                }
                if let Ok(packed) = fs::read_to_string(cd.join("packed-refs")) {
                    for line in packed.lines() {
                        if let Some((sha, name)) = line.split_once(' ') {
                            if name.trim() == rf && is_hex(sha) { return Some(sha.to_string()); }
                        }
                    }
                }
                if !gd.join("reftable").exists() && !cd.join("reftable").exists() { return None; }
                break;
            }
        }
    }
    let h = git_out(root, &["rev-parse", "--verify", "HEAD"]);
    (!h.trim().is_empty()).then(|| h.trim().to_string())
}
pub(crate) fn git_top(root: &Path) -> Opt<PathBuf> {
    if let Some((top, _, _)) = resolve_git_dirs(root) { return Some(top); }
    let s = git_out(root, &["rev-parse", "--show-toplevel"]);
    let t = s.trim();
    (!t.is_empty()).then(|| fs::canonicalize(t).unwrap_or_else(|_| PathBuf::from(t)))
}
fn parse_porcelain_z(raw: &str, top: &Path) -> (Vec<PathBuf>, bool) {
    let (mut out, mut staged, mut it) = (Vec::new(), false, raw.split('\0'));
    while let Some(e) = it.next() {
        let b = e.as_bytes();
        if b.len() < 4 || b[2] != b' ' { continue; }
        staged |= b[0] != b' ' && b[0] != b'?';
        if matches!(b[0], b'R' | b'C') || matches!(b[1], b'R' | b'C') { let _ = it.next(); }
        if !e[3..].is_empty() { out.push(top.join(&e[3..])); }
    }
    (out, staged)
}
fn stamp_lim(p: &Path, lim: u64) -> Stamp {
    let m = fs::metadata(p).ok().filter(|m| m.is_file())?;
    let (len, mut out) = (m.len(), [0u8; 32]);
    if lim > 0 && len <= lim {
        if let Some(sha) = crate::tools::cached_file_sha256(p, &m) { return Some(sha); }
        if let Ok(bytes) = fs::read(p) {
            out.copy_from_slice(digest(&SHA256, &bytes).as_ref());
            return Some(out);
        }
    }
    let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    out[..8].copy_from_slice(&mt.to_le_bytes());
    out[8..16].copy_from_slice(&len.to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ct = (m.ctime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.ctime_nsec() as u64);
        out[16..24].copy_from_slice(&ct.to_le_bytes());
        out[24..32].copy_from_slice(&m.ino().to_le_bytes());
    }
    Some(out)
}
pub(crate) fn file_stamp(p: &Path, force_hash: bool) -> Stamp {
    stamp_lim(p, if force_hash { 8 << 20 } else { 128 << 10 })
}
fn snap_stamp(p: &Path) -> Stamp {
    stamp_lim(p, if is_bin_ext(p) { 0 } else { 128 << 10 })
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
pub(crate) fn has_tok(list: &str, w: &str) -> bool {
    list.split('|').any(|k| k == w)
}
pub(crate) fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub(crate) fn clean_seg(raw: &str) -> &str {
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
fn is_compiled_binary(p: &Path) -> bool {
    use std::io::Read;
    if p.extension().is_some() { return false; }
    let mut b = [0u8; 4];
    fs::File::open(p).ok().and_then(|mut f| f.read_exact(&mut b).ok()).is_some()
        && (b == *b"\x7fELF" || matches!(b, [0xcf, 0xfa, 0xed, 0xfe] | [0xfe, 0xed, 0xfa, 0xcf] | [0xca, 0xfe, 0xba, 0xbe]))
}
fn is_build_artifact_path(p: &Path) -> bool {
    has_ext(p, "o|a|so|dylib|dll") || is_compiled_binary(p)
}
fn is_artifact_path(p: &Path) -> bool {
    const EXTS: &str = "npy|npz|pt|pth|onnx|bin|dat|csv|tsv|parquet|png|jpg|jpeg|gif|webp|bmp|ppm|pgm|pbm|pdf|txt|log|out|o|a|so|dylib|dll|pyc|pyo|gcda|gcno|gcov|h5|hdf5|pkl|pickle|wav|mp3|mp4|fasta|comp";
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let man = n.eq_ignore_ascii_case("cmakelists.txt") || n.starts_with("requirements") || n.starts_with("constraints");
    !man && (has_ext(p, EXTS) || p.components().any(|c| c.as_os_str() == "__pycache__") || is_compiled_binary(p))
}
fn is_verify_artifact_path(p: &Path) -> bool {
    const EXTRA: &str = "json|jsonl|ndjson|xml|html|htm|svg|md|rst|err|trace|prof|lcov|cov|coverage|junit|tap|db|sqlite|sqlite3|wal|shm|cache|bak|zip|tar|gz|tgz|bz2|xz|7z";
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let cfg = n.eq_ignore_ascii_case("package.json")
        || n.eq_ignore_ascii_case("tsconfig.json")
        || n.eq_ignore_ascii_case("jsconfig.json")
        || n.eq_ignore_ascii_case("pom.xml")
        || n.eq_ignore_ascii_case("build.xml")
        || n.eq_ignore_ascii_case("settings.json")
        || n.eq_ignore_ascii_case("providers.json");
    is_artifact_path(p) || (!cfg && has_ext(p, EXTRA))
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
#[cfg(unix)]
fn fast_git_snap(root: &Path, tracked: &Stamps, snap: &mut Stamps) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some((top, gitdir, commondir)) = resolve_git_dirs(root) else { return false };
    if top.join(".gitmodules").exists()
        || gitdir.join("info/sparse-checkout").exists()
        || commondir.join("info/sparse-checkout").exists()
    {
        return false;
    }
    let Ok(prefix) = root.strip_prefix(&top) else { return false };
    let Some(prefix) = prefix.to_str() else { return false };
    let idx_path = gitdir.join("index");
    let Ok(idx_meta) = fs::metadata(&idx_path) else { return false };
    let idx_mt_s = idx_meta.mtime() as u32;
    let Ok(data) = fs::read(&idx_path) else { return false };
    if data.len() < 32 || &data[..4] != b"DIRC" { return false; }
    let u32_be = |o: usize| u32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
    let u16_be = |o: usize| u16::from_be_bytes([data[o], data[o + 1]]);
    let (ver, count) = (u32_be(4), u32_be(8) as usize);
    if !matches!(ver, 2 | 3) || count > 4_096 { return false; }
    let cap = tracked.len() + 64;
    let (mut indexed, mut off, mut dirty) = (HashSet::with_capacity(count), 12usize, Vec::new());
    for _ in 0..count {
        if off + 62 > data.len() { return false; }
        let (ct_s, ct_ns, mt_s, mt_ns) = (u32_be(off), u32_be(off + 4), u32_be(off + 8), u32_be(off + 12));
        let (dev, ino, mode, size) = (u32_be(off + 16), u32_be(off + 20), u32_be(off + 24), u32_be(off + 36));
        let flags = u16_be(off + 60);
        if (mode & 0o170000) == 0o160000 || (flags & 0xB000) != 0 { return false; }
        let ns = if (flags & 0x4000) != 0 {
            if ver < 3 || off + 64 > data.len() || (u16_be(off + 62) & 0x6000) != 0 { return false; }
            off + 64
        } else { off + 62 };
        let hint = (flags & 0x0FFF) as usize;
        let nul = if hint < 0x0FFF && data.get(ns + hint) == Some(&0) { ns + hint }
        else { let Some(r) = memchr::memchr(0, &data[ns..]) else { return false }; ns + r };
        let Ok(path_s) = std::str::from_utf8(&data[ns..nul]) else { return false };
        off += ((nul + 1 - off) + 7) & !7;
        let rel = if prefix.is_empty() { path_s }
        else if let Some(r) = path_s.strip_prefix(prefix).and_then(|s| s.strip_prefix('/')) { r }
        else { continue };
        indexed.insert(rel);
        if is_meta(rel) { continue; }
        let full = root.join(rel);
        if snap.contains_key(&full) { continue; }
        let clean = fs::symlink_metadata(&full).ok().is_some_and(|m| {
            let ty_ok = match mode & 0o170000 { 0o100000 => m.file_type().is_file(), 0o120000 => m.file_type().is_symlink(), _ => false };
            ty_ok && mt_s < idx_mt_s
                && m.ctime() as u32 == ct_s && (ct_ns == 0 || m.ctime_nsec() as u32 == ct_ns)
                && m.mtime() as u32 == mt_s && (mt_ns == 0 || m.mtime_nsec() as u32 == mt_ns)
                && (dev == 0 || m.dev() as u32 == dev) && (ino == 0 || m.ino() as u32 == ino)
                && m.len() == size as u64
        });
        if !clean {
            if snap.len() + dirty.len() >= cap { return false; }
            dirty.push(full);
        }
    }
    while off + 20 < data.len() {
        if off + 8 > data.len() { return false; }
        let sig = &data[off..off + 4];
        if !sig.iter().all(|b| b.is_ascii_alphabetic()) || sig == b"link" || sig == b"sdir" { return false; }
        off = match off.checked_add(8).and_then(|o| o.checked_add(u32_be(off + 4) as usize)) { Some(n) if n <= data.len() => n, _ => return false };
    }
    if off + 20 != data.len() { return false; }
    let mut wb = ignore::WalkBuilder::new(root);
    wb.standard_filters(false).git_ignore(true).git_global(true).git_exclude(true).parents(true).require_git(true);
    if commondir != gitdir {
        let ex = commondir.join("info/exclude");
        if ex.is_file() {
            if !prefix.is_empty() && fs::read_to_string(&ex).is_ok_and(|s| s.lines().any(|l| { let t = l.trim(); !t.is_empty() && !t.starts_with('#') })) {
                return false;
            }
            wb.add_ignore(ex);
        }
    }
    let nested_git = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ng = nested_git.clone();
    wb.filter_entry(move |e| {
        if e.depth() == 0 { return true; }
        if e.depth() >= 2 && e.file_name() == ".git" { ng.store(true, std::sync::atomic::Ordering::Relaxed); return false; }
        !is_meta(&e.file_name().to_string_lossy())
    });
    for ent in wb.build() {
        if nested_git.load(std::sync::atomic::Ordering::Relaxed) { return false; }
        let Ok(e) = ent else { continue };
        if e.depth() == 0 || !e.file_type().is_some_and(|ft| ft.is_file() || ft.is_symlink()) { continue; }
        let Ok(rel_p) = e.path().strip_prefix(root) else { continue };
        let Some(rel_s) = rel_p.to_str() else { return false };
        if !indexed.contains(rel_s) && !snap.contains_key(e.path()) {
            if snap.len() + dirty.len() >= cap { return false; }
            dirty.push(e.into_path());
        }
    }
    if nested_git.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    for p in dirty { snap.entry(p.clone()).or_insert_with(|| snap_stamp(&p)); }
    true
}
#[cfg(not(unix))]
fn fast_git_snap(_: &Path, _: &Stamps, _: &mut Stamps) -> bool { false }
#[cfg(unix)]
type GitIdxMeta = (u64, u64, u64, (i64, u32), (i64, u32));
#[cfg(not(unix))]
type GitIdxMeta = (u64,);
type GitIdxSig = (GitIdxMeta, Opt<String>, bool);
fn read_git_idx_sig(root: &Path) -> Opt<(GitIdxMeta, Opt<String>)> {
    let (_, gitdir, _) = resolve_git_dirs(root)?;
    let m = fs::metadata(gitdir.join("index")).ok()?;
    #[cfg(unix)]
    let im = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino(), m.len(), (m.mtime(), m.mtime_nsec() as u32), (m.ctime(), m.ctime_nsec() as u32))
    };
    #[cfg(not(unix))]
    let im = (m.len(),);
    Some((im, git_head(root)))
}
fn snapshot_ws(root: &Path, is_git: bool, top: Opt<&Path>, tracked: &Stamps, idx_sig: &std::sync::Mutex<Opt<GitIdxSig>>) -> Stamps {
    let mut snap: Stamps = tracked.keys().map(|p| (p.clone(), snap_stamp(p))).collect();
    if !is_git {
        for (p, st) in walk_nongit(root).0 { snap.entry(p).or_insert(st); }
        return snap;
    }
    let cur_sig = read_git_idx_sig(root);
    let can_fast = cur_sig.as_ref().is_some_and(|(im, hd)| {
        crate::lock(idx_sig).as_ref().is_some_and(|(pm, phd, clean_idx)| *clean_idx && pm == im && phd == hd)
    });
    if can_fast && fast_git_snap(root, tracked, &mut snap) { return snap; }
    let top = top.unwrap_or(root);
    let raw = git_out(root, &["--no-optional-locks", "status", "--porcelain=v1", "-z", "-unormal", "--", "."]);
    let (paths, has_staged) = parse_porcelain_z(&raw, top);
    if let Some((im, hd)) = cur_sig { *crate::lock(idx_sig) = Some((im, hd, !has_staged)); }
    for p in paths {
        if !is_meta(&p.strip_prefix(root).unwrap_or(&p).to_string_lossy()) {
            snap.entry(p.clone()).or_insert_with(|| snap_stamp(&p));
            if snap.len() >= tracked.len() + 64 { break; }
        }
    }
    snap
}
#[cfg(target_os = "linux")]
mod proc_watch {
    use super::{fs, Daemon, HashSet, Path};
    pub(super) use crate::execution::alive_start_time as alive_start;
    pub(super) fn pids() -> HashSet<u32> {
        fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
    }
    pub(super) fn new_daemons(before: &HashSet<u32>, root: &Path) -> Vec<Daemon> {
        let tag = format!("OPENMAX_CALL_ID={}-", std::process::id());
        let check = |pid: u32| {
            let st = alive_start(pid)?;
            let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
            let env = cwd.starts_with(root).then(|| fs::read(format!("/proc/{pid}/environ")).ok()).flatten()?;
            let has = env.split(|&b| b == 0).any(|e| e.starts_with(tag.as_bytes()));
            has.then(|| (pid, st, fs::read_to_string(format!("/proc/{pid}/comm")).map_or_else(|_| "process".into(), |s| s.trim().into())))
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
    split_shell_segments(s).into_iter().rev().find_map(|(x, _)| {
        let (w, a) = cmd_head(x);
        let w = if matches!(w, "setsid" | "nohup") { a.unwrap_or("") } else { w };
        (!w.is_empty() && !matches!(w, "echo" | "printf" | "true")).then_some(w)
    }).is_some_and(is_oneshot_build_name)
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
pub(crate) enum ShellOp {
    End,
    Pipe,
    Or,
    And,
    Semi,
    Newline,
    CaseSemi,
    Bg,
}
pub(crate) fn has_detach_primitive(cmd: &str) -> bool {
    const BG: &str = "setsid|nohup|disown|daemon|screen|tmux|start-stop-daemon|systemctl|supervisord";
    let b = cmd.as_bytes();
    let amp = b.iter().enumerate().any(|(i, &c)| {
        c == b'&'
            && !matches!(b.get(i.wrapping_sub(1)), Some(b'&' | b'>' | b'<'))
            && !matches!(b.get(i + 1), Some(b'&' | b'>'))
    });
    amp || BG.split('|').any(|k| cmd.contains(k))
}
pub(crate) fn is_inplace_flag(f: &str) -> bool {
    let ok = |r: &str| !r.starts_with('-') && r.chars().take_while(|&c| !"MmIefFdDVCxv".contains(c)).any(|c| c == 'i');
    f.starts_with("--in-place") || f.strip_prefix('-').is_some_and(ok)
}
fn file_redir_state(s: &str) -> (bool, bool) {
    let (b, mut i, mut q, mut any, mut art) = (s.as_bytes(), 0, 0u8, false, true);
    let end = |c: Opt<&u8>| c.is_none_or(|&x| b" \t;|&)\n'\"".contains(&x));
    while i < b.len() {
        match (q, b[i]) {
            (0 | b'"', b'\\') => i += 1,
            (0, b'\'' | b'"') => q = b[i],
            (0, b'>') => {
                let after = s[i + 1..].strip_prefix('|').or_else(|| s[i + 1..].strip_prefix('>')).unwrap_or(&s[i + 1..]);
                let raw = after.trim_start_matches([' ', '\t']);
                let r = raw.trim_start_matches(['\'', '"']);
                let fd = ["&1", "&2", "&-"].iter().any(|p| r.starts_with(p)) && end(r.as_bytes().get(2));
                if !fd && !(r.starts_with("/dev/null") && end(r.as_bytes().get(9))) {
                    any = true;
                    let w = shell_words(raw).into_iter().next().unwrap_or("");
                    let tok = w.split([';', '|', '&', '\n', ')']).next().unwrap_or("").trim_matches(['\'', '"']);
                    art &= !tok.is_empty() && !tok.starts_with(['&', '$', '(']) && is_artifact_path(Path::new(tok));
                }
            }
            (x, c) if x == c => q = 0,
            _ => {}
        }
        i += 1;
    }
    (any, any && art)
}
pub(crate) fn has_file_redir(s: &str) -> bool { file_redir_state(s).0 }
fn is_art_redir_v(t: &str) -> bool {
    const RO: &str = "less|more|file|which|du|df|readlink|realpath|strings|nm|objdump|readelf|tree|echo|printf";
    let ws = shell_words(clean_seg(t));
    let (w, a) = seg_cmd_slice(&ws);
    !t.contains("<<") && !is_pure_file_write_cmd(t) && !is_bash_file_edit(t)
        && !is_recall_only_cmd(t) && !has_tok(RO, w) && !a.iter().any(|&x| matches!(x, "-V" | "--version" | "--help" | "-h"))
        && file_redir_state(t).1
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
pub(crate) fn split_shell_segments(cmd: &str) -> Vec<(&str, ShellOp)> {
    let b = cmd.as_bytes();
    let (mut segs, mut heredocs) = (Vec::new(), VecDeque::<(String, bool)>::new());
    let (mut i, mut start, mut q) = (0usize, 0usize, 0u8);
    while i < b.len() {
        let c = b[i];
        if q != 0 {
            if q == b'"' && c == b'\\' { i += 2; continue; }
            q *= u8::from(c != q);
            i += 1;
            continue;
        }
        let prev = b.get(i.wrapping_sub(1));
        match c {
            b'\\' => i += 2,
            b'\'' | b'"' => (q, i) = (c, i + 1),
            b'#' if i == start || matches!(prev, Some(b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(')) => {
                let seg = &cmd[start..i];
                i += b[i..].iter().position(|&x| x == b'\n').unwrap_or(b.len() - i);
                let nl = i < b.len();
                i += usize::from(nl);
                segs.push((seg, if nl { ShellOp::Newline } else { ShellOp::End }));
                drain_heredocs(cmd, &mut i, &mut heredocs);
                start = i;
            }
            b'<' if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') => {
                let (delim, strip, next) = parse_heredoc_delim(cmd, i + 2);
                if !delim.is_empty() { heredocs.push_back((delim, strip)); }
                i = next;
            }
            b'<' if b.get(i + 1) == Some(&b'<') => i += 3,
            b'|' if prev == Some(&b'>') => i += 1,
            b'&' if matches!(prev, Some(b'>' | b'<')) || b.get(i + 1) == Some(&b'>') => i += 1,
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
            b'\n' => {
                segs.push((&cmd[start..i], ShellOp::Newline));
                i += 1;
                drain_heredocs(cmd, &mut i, &mut heredocs);
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() { segs.push((&cmd[start..], ShellOp::End)); }
    segs
}
fn update_shell_opts(seg: &str, pf: &mut bool, ee: &mut bool) {
    let mut ws = seg.split_whitespace();
    if ws.next() != Some("set") { return; }
    while let Some(w) = ws.next() {
        if matches!(w, "--" | "-") { break; }
        let pair = w.strip_prefix('-').map(|f| (true, f)).or_else(|| w.strip_prefix('+').map(|f| (false, f)));
        let Some((v, fl)) = pair else { continue };
        let (pre, opt) = fl.split_once('o').map_or((fl, None), |(p, o)| (p, Some(o)));
        if pre.contains('e') { *ee = v; }
        let name = if opt == Some("") { ws.next().unwrap_or("") } else { opt.unwrap_or("") };
        match name { "pipefail" => *pf = v, "errexit" => *ee = v, _ => {} }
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
pub(crate) fn seg_cmd_slice<'a>(ws: &'a [&'a str]) -> (&'a str, &'a [&'a str]) {
    let sk = |w: &&str| matches!(*w, "builtin" | "command" | "env") || w.split_once('=').is_some_and(|(k, _)| is_ident(k));
    let i = ws.iter().position(|w| !sk(w)).unwrap_or(ws.len());
    match ws.get(i) { Some(h) => (h.rsplit('/').next().unwrap_or(h), &ws[i + 1..]), None => ("", &[]) }
}
pub(crate) fn is_pure_file_write_cmd(cmd: &str) -> bool {
    const WR: &str = "cp|mv|rm|mkdir|rmdir|touch|chmod|chown|ln|dd|tee|truncate|install|echo|printf|cat|sed|cd|export|unset|set|shopt|local|readonly|true|:|patch|sort|uniq|cut|tr|ls|stat|head|tail|wc|pwd|find|nl";
    let ok = |s: &str| {
        let ws = shell_words(s);
        let (w, r) = seg_cmd_slice(&ws);
        match w {
            "" => true,
            _ if w.starts_with('>') => true,
            "git" => crate::compaction::git_subcommand(r).is_some_and(|sub| has_tok("status|diff|log|show|grep", sub)),
            "grep" | "egrep" | "fgrep" | "rg" => s.contains('>') || !crate::compaction::is_quiet_grep(r),
            "perl" | "awk" => has_file_redir(s) || r.iter().take_while(|&&a| a != "--").any(|a| is_inplace_flag(a)),
            _ => has_tok(WR, w),
        }
    };
    let segs = split_shell_segments(cmd);
    let mut it = segs.iter().map(|(s, _)| clean_seg(s)).filter(|s| !s.is_empty());
    it.next().is_some_and(ok) && it.all(ok)
}
fn is_inline_python_edit(raw: &str, r: &[&str]) -> bool {
    if raw.contains("<<") { return true; }
    let mut it = r.iter();
    while let Some(&a) = it.next() {
        if a == "-" { return true; }
        if matches!(a, "-m" | "-W" | "-X") { it.next(); continue; }
        if a == "--" || !a.starts_with('-') { return false; }
        if !a.starts_with("--") && a[1..].contains('c') { return true; }
    }
    false
}
fn is_bash_file_edit(cmd: &str) -> bool {
    split_shell_segments(cmd).into_iter().any(|(raw, _)| {
        let c = clean_seg(raw);
        let ws = shell_words(c);
        match seg_cmd_slice(&ws) {
            ("python" | "python3", r) => is_inline_python_edit(c, r),
            ("cat", _) => c.contains('>') || c.contains("<<"),
            ("sed" | "perl" | "awk", r) => r.iter().take_while(|&&a| a != "--").any(|a| is_inplace_flag(a)),
            _ => false,
        }
    })
}
fn is_single_chain_ro_bash(cmd: &str) -> bool {
    crate::compaction::is_trivial_inspect_bash(cmd)
        && split_shell_segments(cmd).into_iter().filter(|(s, _)| !s.trim().is_empty()).all(|(_, op)| matches!(op, ShellOp::End | ShellOp::Pipe))
}
pub(crate) fn shell_words(s: &str) -> Vec<&str> {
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
        let f = |t: &&str| t.strip_prefix("-n").or_else(|| t.strip_prefix('-')).and_then(n) > Some(150);
        return p || ws.iter().any(f);
    }
    let sed_w = |t: &&str| {
        let (a, b) = t.trim_matches(['\'', '"']).strip_suffix('p')?.split_once(',')?;
        Some(n(b)?.saturating_sub(n(a)?) >= 150)
    };
    w == "sed" && ws.iter().any(|t| sed_w(t) == Some(true))
}
fn bash_slice_target(cmd: &str) -> Opt<String> {
    if !is_single_chain_ro_bash(cmd) { return None; }
    let segs = split_shell_segments(cmd);
    let stages: Vec<_> = segs.into_iter().filter_map(|(s, _)| Some(s.trim()).filter(|t| !t.is_empty())).collect();
    let is_sl = |s: &&str| {
        let w = cmd_head(s).0;
        matches!(w, "head" | "tail") || (w == "sed" && shell_words(s).iter().any(|t| matches!(*t, "-n" | "--quiet" | "--silent")))
    };
    if !stages.iter().any(is_sl) { return None; }
    let mut found = None;
    for seg in stages {
        let ws = shell_words(seg);
        let (w, r) = seg_cmd_slice(&ws);
        if is_wide_slice(&ws, w) { return None; }
        if found.is_some() || !matches!(w, "sed" | "head" | "tail" | "cat" | "nl") { continue; }
        let (mut i, mut skip, mut has_e) = (0, w == "sed", false);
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
    let rs = crate::tools::parse_read_ranges(e).ok().flatten();
    let rng = rs.is_some_and(|r| r.len() == 1 && r[0].1.saturating_sub(r[0].0) <= 150);
    (lim || rng).then(|| paths[0].clone())
}
pub(crate) fn is_masked_verify_cmd(cmd: &str) -> bool {
    const SINKS: &str = "tail|head|cat|wc|tee|cut|tr|true|:|awk|sed";
    const FILTER_SINKS: &str = "grep|rg|egrep|fgrep|sort|uniq";
    const KWS: &str = "cd|set|shopt|export|unset|local|readonly|if|elif|else|then|fi|for|while|until|do|done|case|esac";
    const SETUP: &str = "chmod|mkdir|rm|touch|ln|sleep|pkill|kill|killall|service|systemctl|nginx";
    const TESTS: &str = "pytest|ctest|vitest|jest|mocha|ava|tap|rspec|phpunit|unittest|tox|nox|mypy|ruff|flake8|eslint|tsc|pyright|shellcheck";
    const RUNNERS: &str = "diff|cmp|test|[|[[|python|python3|node|ruby|bash|sh|zsh|go|cargo|npm|pnpm|yarn|bun|deno|dotnet|swift|zig|mvn|gradle|gradlew|rake|bundle|dune|bazel|make|cmake|ninja|gcc|g++|clang|clang++|rustc";
    const TSUBS: &str = "test|tests|check|clippy|vet|lint|verify|runtest";
    let triv = crate::compaction::is_trivial_inspect_bash;
    let segs = split_shell_segments(cmd);
    let is_test = |raw: &str| {
        let c = clean_seg(raw);
        has_tok(TESTS, cmd_head(c).0)
            || c.split_whitespace().skip(1).any(|x| has_tok(TSUBS, x))
            || c.contains("pytest") || c.contains("unittest")
    };
    let gate = |raw: &str| {
        let c = clean_seg(raw);
        let w = cmd_head(c).0;
        let loc = c.split_whitespace().find(|t| !matches!(*t, "builtin" | "command" | "env") && !t.contains('='));
        !triv(c) && (has_tok(TESTS, w) || has_tok(RUNNERS, w) || loc.is_some_and(|t| t.starts_with("./")))
    };
    let and_has_gate = |s: usize| {
        let mut r = false;
        for &(x, o) in &segs[s..] {
            if gate(x) { r = true; break; }
            if !matches!(o, ShellOp::And | ShellOp::Pipe) { break; }
        }
        r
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
                let x = a.map_or("", |x| x.trim_matches(['"', '\'']).trim_end_matches(')'));
                let exit_rc = w == "exit" && saved_rc.is_some_and(|rc| x == format!("${rc}") || x == format!("${{{rc}}}"));
                if semi && exit_rc { (semi, saved_rc, work) = (false, None, false); }
                else if semi && !(saved_rc.is_some() && triv(core)) { return true; }
                else if !semi { work |= !triv(core) && !has_tok(SETUP, w); }
            }
        }
        match op {
            ShellOp::Bg => return true,
            ShellOp::Pipe if !pf && (seg.contains('<') || !matches!(cmd_head(seg).0, "echo" | "printf")) => {
                let (mut p, mut j) = (idx, idx);
                while p > 0 && segs[p - 1].1 == ShellOp::Pipe { p -= 1; }
                while j < segs.len() && segs[j].1 == ShellOp::Pipe { j += 1; }
                let down = segs[idx + 1..].iter().find(|(s, _)| !s.trim().is_empty()).map_or("", |(s, _)| cmd_head(s).0);
                let src_p = segs[p].0;
                let bad = discards_stderr(seg) || (!triv(src_p) && !has_tok(SETUP, cmd_head(src_p).0) && (has_tok(SINKS, down) || (is_test(src_p) && has_tok(FILTER_SINKS, down))));
                let gated = !is_test(segs[p].0) && segs.get(j).is_some_and(|(_, o)| *o == ShellOp::And) && and_has_gate(j + 1);
                if bad && !gated { return true; }
            }
            ShellOp::Semi | ShellOp::Newline if !ee && work => semi = true,
            ShellOp::Or => if let Some((r, rop)) = segs.get(idx + 1) {
                let (rt, (w, a)) = (r.trim(), cmd_head(r.trim()));
                let ex0 = w == "exit" && a.is_some_and(|x| x.trim_end_matches([')', '}']) == "0");
                let ok_next = !is_test(seg) && *rop == ShellOp::And && and_has_gate(idx + 2);
                let masks = matches!(w, "true" | ":" | "echo" | "printf") || has_tok(SINKS, w) || triv(rt) || is_pure_file_write_cmd(rt);
                if ex0 || (masks && !ok_next) { return true; }
            },
            _ => {}
        }
    }
    saved_rc.is_some()
}
fn output_is_truncated(o: &str) -> bool {
    ["[middle of output truncated", "[start of output truncated", "[output truncated", "[openmax: output truncated]", " bytes omitted …]"].iter().any(|m| o.contains(m))
}
fn extract_probe_tag(seg: &str, saved_rc: Opt<&str>, pipe_only: bool) -> Opt<String> {
    let mvar = |s: &str| -> Opt<usize> {
        if let Some(rc) = saved_rc {
            return s.strip_prefix("${").and_then(|x| x.strip_prefix(rc)).and_then(|x| x.strip_prefix('}')).map(|r| s.len() - r.len())
                .or_else(|| s.strip_prefix('$').and_then(|x| x.strip_prefix(rc)).filter(|r| r.as_bytes().first().is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')).map(|r| s.len() - r.len()));
        }
        if s.starts_with("${PIPESTATUS[0]}") { Some(16) } else if !pipe_only && s.starts_with("$?") { Some(2) } else if !pipe_only && s.starts_with("${?}") { Some(4) } else { None }
    };
    let dec = |arg: &str| -> Opt<(String, bool, bool)> {
        let (b, mut i, mut q, mut out) = (arg.as_bytes(), 0, 0u8, Vec::new());
        while i < b.len() {
            let c = b[i];
            if q == b'\'' { if c == b'\'' { q = 0; } else { out.push(c); } i += 1; continue; }
            if c == b'\\' && i + 1 < b.len() {
                if q == b'"' && !matches!(b[i + 1], b'"' | b'\\' | b'$' | b'`' | b'\n') { out.push(b'\\'); i += 1; } else { out.push(b[i + 1]); i += 2; }
                continue;
            }
            if (q == 0 && matches!(c, b'\'' | b'"')) || (q == b'"' && c == b'"') { (q, i) = (if q == 0 { c } else { 0 }, i + 1); continue; }
            if c == b'$' { let n = mvar(&arg[i..])?; return Some((String::from_utf8(out).ok()?, true, arg[i + n..].trim_matches(['"', '\'']).is_empty())); }
            if c == b'`' { return None; }
            out.push(c); i += 1;
        }
        Some((String::from_utf8(out).ok()?, false, true))
    };
    let ws = shell_words(seg.trim());
    let (w, mut r) = seg_cmd_slice(&ws);
    let (raw_tag, unesc) = match w {
        "echo" => {
            let mut ef = false;
            while let Some(&a) = r.first().filter(|a| a.starts_with('-') && a.len() >= 2 && a.as_bytes()[1..].iter().all(|b| matches!(b, b'n' | b'e' | b'E'))) { (ef, r) = (ef | a.contains('e'), &r[1..]); }
            let (mut prev, mut found) = (None::<String>, None);
            for &a in r {
                let (lit, hit, _) = dec(a)?;
                if hit { found = if !lit.is_empty() { Some(lit) } else { prev.map(|p| format!("{p} ")) }; break; }
                prev = Some(lit);
            }
            (found?, ef)
        }
        "printf" => {
            if r.first() == Some(&"--") { r = &r[1..]; }
            let (lit, hit, _) = dec(r.first()?)?;
            if hit { (lit, true) } else {
                let (vl, vh, vt) = dec(r.get(1)?)?;
                if !vh || !vl.is_empty() || !vt { return None; }
                let (mut pre, mut cs, mut ok) = (String::new(), lit.chars().peekable(), false);
                while let Some(c) = cs.next() {
                    if c == '%' { if cs.peek() == Some(&'%') { cs.next(); pre.push('%'); continue; } ok = matches!(cs.peek(), Some('d' | 'i' | 'u' | 's')); break; }
                    pre.push(c);
                }
                if !ok { return None; }
                (pre, true)
            }
        }
        _ => return None,
    };
    let tag = if unesc { raw_tag.rsplit_once("\\n").map_or(raw_tag.as_str(), |(_, t)| t) } else { raw_tag.as_str() };
    let tag = tag.rsplit_once('\n').map_or(tag, |(_, t)| t);
    (!tag.trim().is_empty()).then(|| tag.to_owned())
}
pub(crate) fn verify_exit_probe(cmd: &str, output: &str, truncated: bool) -> Opt<bool> {
    const SINKS: &str = "tail|head|cat|wc|tee|cut|tr|true|:|sort|uniq";
    const KWS: &str = "cd|set|shopt|export|unset|local|readonly|if|elif|else|then|fi|for|while|until|do|done|case|esac";
    const SETUP: &str = "chmod|mkdir|rm|touch|ln|sleep|pkill|kill|killall|service|systemctl|nginx";
    let (triv, segs) = (crate::compaction::is_trivial_inspect_bash, split_shell_segments(cmd));
    if segs.iter().any(|(_, op)| *op == ShellOp::Bg) { return None; }
    let last = segs.iter().rposition(|(s, _)| !s.trim().is_empty())?;
    let prev = (last > 0 && !has_file_redir(segs[last].0) && !segs[last].0.contains("<<")).then(|| segs[..last].iter().rposition(|(s, _)| !s.trim().is_empty())).flatten()?;
    if !matches!(segs[prev].1, ShellOp::Semi | ShellOp::Newline) { return None; }
    let (mut pf, mut ee, mut work, mut semi, mut saved_rc, mut pipe_m, mut idx) = (false, false, false, false, None::<&str>, false, 0);
    while idx < last {
        let (op, seg) = (segs[idx].1, segs[idx].0.trim());
        let core = seg.trim_start_matches(['(', '{', ' ', '\t']);
        update_shell_opts(seg, &mut pf, &mut ee);
        if !core.is_empty() && !core.starts_with('#') {
            let mut cap = false;
            if let Some((k, v)) = core.split_once('=').filter(|(k, _)| is_ident(k)) {
                let vt = v.trim().trim_matches('"');
                if semi && saved_rc.is_none() && ((vt == "$?" && !pipe_m) || vt == "${PIPESTATUS[0]}") { (saved_rc, cap, pipe_m) = (Some(k), true, false); }
                else if saved_rc == Some(k) || (semi && saved_rc.is_none()) { return None; }
            }
            if !cap {
                let w = cmd_head(core).0;
                if semi { if !(saved_rc.is_some() && !w.is_empty() && !has_tok(KWS, w) && triv(core)) { return None; } }
                else if !w.is_empty() && !has_tok(KWS, w) && !triv(core) && !has_tok(SETUP, w) { if discards_stderr(seg) { return None; } work = true; }
            }
        }
        match op {
            ShellOp::Or => return None,
            ShellOp::Pipe if !pf => {
                if semi || pipe_m || discards_stderr(seg) { return None; }
                if !core.is_empty() && !triv(core) && !has_tok(SETUP, cmd_head(core).0) {
                    if idx > 0 && segs[idx - 1].1 == ShellOp::Pipe { return None; }
                    let mut j = idx; while j + 1 < last && segs[j].1 == ShellOp::Pipe { j += 1; }
                    let sinks = segs[idx + 1..=j].iter().all(|(s, _)| { let c = clean_seg(s); !c.is_empty() && has_tok(SINKS, cmd_head(c).0) });
                    if !sinks || !matches!(segs[j].1, ShellOp::Semi | ShellOp::Newline) { return None; }
                    (work, semi, pipe_m, idx) = (true, true, true, j + 1); continue;
                }
            }
            ShellOp::Semi | ShellOp::Newline if !ee && work => semi = true,
            _ => {}
        }
        idx += 1;
    }
    let tag = (work && semi).then(|| extract_probe_tag(segs[last].0, saved_rc, pipe_m)).flatten()?;
    let tail_line = output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    let (ob, id0, mut found, mut all0, mut pos) = (tail_line.as_bytes(), tag.as_bytes()[0].is_ascii_alphanumeric() || tag.as_bytes()[0] == b'_', false, true, 0);
    while let Some(off) = tail_line[pos..].find(&tag) {
        let i = pos + off; pos = i + tag.len();
        if id0 && i > 0 && (ob[i - 1].is_ascii_alphanumeric() || ob[i - 1] == b'_') { continue; }
        let rest = &tail_line[pos..];
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 || rest.as_bytes().get(n).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') { continue; }
        found = true; all0 &= &rest[..n] == "0";
    }
    if !found { None } else if !all0 { Some(false) } else { (!truncated && !has_unhandled_crash_output(output)).then_some(true) }
}
fn parse_test_runner_seg(c: &str) -> Opt<(&'static str, bool)> {
    const CVAL: &str = "--features|--target|--target-dir|--manifest-path|--profile|--jobs|-j|--color|--format|--test-threads";
    const CFLG: &str = "--test|--lib|--bin|--doc|-p|--package|--filter";
    const GVAL: &str = "-timeout|-count|-p|-parallel|-tags|-cpu|-bench|-coverprofile|-coverpkg|-covermode|-ldflags|-gcflags";
    const PVAL: &str = "--timeout|--maxfail|--tb|--durations|--durations-min|--junitxml|--rootdir|--basetemp|-c|-o|-p|--confcutdir|--cov|--cov-report|-n|--numprocesses|--dist|--log-level|--capture|-W|--ignore|--deselect|--reruns";
    const UVAL: &str = "-s|--start-directory|-p|--pattern|-t|--top-level-directory";
    const JSVAL: &str = "--timeout|--testTimeout|--reporter|--reporters|--config|-c|--maxWorkers|-w|--root|--require|-r";
    const MVAL: &str = "-t|--timeout|--reporter|--reporters|--config|-c|--require|-r|--extension";
    let hit = |a: &str, f: &str| {
        a == f
            || (f.starts_with("--") && a.starts_with(f) && a.as_bytes().get(f.len()) == Some(&b'='))
            || (f.len() == 2 && !a.starts_with("--") && a.starts_with(f))
    };
    let flag = |xs: &[&str], p: &str| xs.iter().any(|&a| p.split('|').any(|f| hit(a, f)));
    let pos_v = |xs: &[&str], vals: &str, ok: fn(&str) -> bool| {
        xs.iter().enumerate().any(|(j, &x)| !x.starts_with('-') && ok(x) && (j == 0 || !has_tok(vals, xs[j - 1])))
    };
    let js_f = |a: &[&str]| flag(a, "-t|-k|--filter|--testNamePattern|-g|--grep|-m|--match");
    let py_p = |x: &str| x != ".";
    let go_p = |x: &str| !matches!(x, "./..." | ".");
    let mk_nr = |x: &&str| x.starts_with("TEST") || x.starts_with("FILTER") || x.contains("-k");
    let ws = shell_words(c);
    let (mut w, mut r) = seg_cmd_slice(&ws);
    while matches!(w, "npx" | "pnpx" | "bunx" | "timeout" | "uv" | "bundle" | "pnpm" | "npm" | "yarn" | "bun") {
        let next = match w {
            "npx" | "pnpx" | "bunx" => {
                let i = r.iter().position(|x| !x.starts_with('-')).unwrap_or(r.len());
                &r[i..]
            }
            "timeout" => {
                let mut i = 0;
                while let Some(&a) = r.get(i) {
                    if matches!(a, "-k" | "-s" | "--kill-after" | "--signal") { i += 2; }
                    else if a.starts_with('-') { i += 1; }
                    else { i += 1; break; }
                }
                &r[i.min(r.len())..]
            }
            "uv" if r.first() == Some(&"run") => &r[1..],
            "bundle" | "pnpm" | "npm" | "yarn" | "bun" if r.first() == Some(&"exec") => {
                let rest = &r[1..];
                if rest.first() == Some(&"--") { &rest[1..] } else { rest }
            }
            _ => break,
        };
        (w, r) = seg_cmd_slice(next);
    }
    if w == "python" || w.starts_with("python3") {
        let m = r.windows(2).position(|p| p[0] == "-m" && matches!(p[1], "pytest" | "unittest"));
        if let Some(p) = m { (w, r) = (r[p + 1], &r[p + 2..]); }
    }
    match w {
        "pytest" if !flag(r, "--collect-only|--co") => Some(("pytest", flag(r, "-k|-m|--filter|--lf|--last-failed") || pos_v(r, PVAL, py_p))),
        "unittest" => Some(("unittest", flag(r, "-k") || pos_v(r, UVAL, |x| x != "discover"))),
        "cargo" => {
            let p = r.iter().position(|a| !a.starts_with(['-', '+']))?;
            let a = &r[p + 1..];
            if r[p] != "test" || flag(a, "--no-run|--list") { return None; }
            let ok_p = |(j, &x): (usize, &&str)| x != "--" && !x.starts_with('-') && (j == 0 || !has_tok(CVAL, a[j - 1]));
            Some(("cargo test", flag(a, CFLG) || a.iter().enumerate().any(ok_p)))
        }
        "go" if r.first() == Some(&"test") && !r[1..].iter().any(|&x| x == "-c" || x == "-list" || x.starts_with("-list=")) => {
            let a = &r[1..];
            let ok_g = |(j, &x): (usize, &&str)| !x.starts_with('-') && go_p(x) && (j == 0 || !has_tok(GVAL, a[j - 1]));
            Some(("go test", flag(a, "-run|--run") || a.iter().enumerate().any(ok_g)))
        }
        "npm" | "pnpm" | "yarn" | "bun" => match r {
            ["test" | "t", a @ ..] | ["run", "test", a @ ..] if !flag(a, "--listTests") => {
                let mut sp = a.split(|&x| x == "--");
                let head = sp.next().unwrap_or(&[]);
                let tail = sp.next().unwrap_or(&[]);
                let head_narrow = w != "npm" && pos_v(head, JSVAL, |_| true);
                Some(("npm test", js_f(a) || head_narrow || pos_v(tail, JSVAL, |_| true)))
            }
            _ => None,
        },
        "jest" | "vitest" if !flag(r, "--listTests") => Some((if w == "jest" { "jest" } else { "vitest" }, js_f(r) || pos_v(r, JSVAL, |x| x != "run"))),
        "mocha" => Some(("mocha", flag(r, "-g|--grep|-f|--fgrep") || pos_v(r, MVAL, |x| x != "spec" && x != "test"))),
        "ava" | "tap" | "rspec" => Some((
            match w { "ava" => "ava", "tap" => "tap", _ => "rspec" },
            js_f(r) || pos_v(r, JSVAL, |x| x != "spec" && x != "test"),
        )),
        "ctest" if !flag(r, "-N|--show-only") => Some(("ctest", flag(r, "-R|--tests-regex|-I|-L|-E"))),
        "dotnet" if r.first() == Some(&"test") && !flag(&r[1..], "--list-tests|--no-build") => Some(("dotnet test", flag(&r[1..], "--filter"))),
        "dune" if matches!(r.first().copied(), Some("runtest" | "test")) => Some(("dune test", pos_v(&r[1..], "", |_| true))),
        "mix" if r.first() == Some(&"test") => Some(("mix test", pos_v(&r[1..], "", |_| true))),
        "make" if r.iter().any(|&a| matches!(a, "test" | "check")) => Some(("make test", r.iter().any(mk_nr))),
        "openmax" | "$OPENMAX_BIN" | "${OPENMAX_BIN}" if r.contains(&"--check") && !r.contains(&"--stdio") => Some(("openmax --check", false)),
        _ => None,
    }
}
fn is_nonmut_tail_check(c: &str) -> bool {
    if c.is_empty() || crate::compaction::is_trivial_inspect_bash(c) || parse_test_runner_seg(c).is_some() {
        return true;
    }
    if has_file_redir(c) || c.contains("<<") || is_bash_file_edit(c) { return false; }
    let ws = shell_words(c);
    let (w, r) = seg_cmd_slice(&ws);
    let has_mut_flag = |args: &[&str]| args.iter().any(|&a| matches!(a, "--fix" | "--write" | "-w" | "format" | "fmt") || a.starts_with("--fix=") || a.starts_with("--write="));
    match w {
        "true" | ":" | "mypy" | "flake8" | "tsc" | "pyright" | "shellcheck" | "hadolint" => true,
        "ruff" | "eslint" | "prettier" | "biome" => !has_mut_flag(r),
        "cargo" => r.iter().find(|a| !a.starts_with(['-', '+'])).is_some_and(|&s| matches!(s, "check" | "clippy" | "doc")),
        "go" => matches!(r.first().copied(), Some("vet" | "build")),
        "npm" | "pnpm" | "yarn" | "bun" => matches!(r, ["run", "lint" | "typecheck" | "check" | "build", ..] | ["lint" | "typecheck" | "check", ..]),
        "npx" | "pnpx" | "bunx" => r.first().is_some_and(|&a| matches!(a, "tsc" | "eslint" | "prettier" | "biome")) && !has_mut_flag(&r[1..]),
        _ => false,
    }
}
fn test_runner_segments(cmd: &str) -> Vec<(&'static str, bool, bool)> {
    let segs = split_shell_segments(cmd);
    let cleaned: Vec<&str> = segs.iter().map(|(raw, _)| clean_seg(raw)).collect();
    let last_mut = cleaned.iter().enumerate().rev().find_map(|(i, c)| (!is_nonmut_tail_check(c)).then_some(i));
    cleaned.iter().enumerate().filter_map(|(idx, c)| {
        if idx > 0 && segs[idx - 1].1 == ShellOp::Or { return None; }
        let (rn, nr) = parse_test_runner_seg(c)?;
        Some((rn, nr, last_mut.is_none_or(|m| idx >= m)))
    }).collect()
}
#[cfg(test)]
fn test_runner_kind(cmd: &str) -> Opt<(&'static str, bool)> {
    test_runner_segments(cmd).last().map(|&(k, nr, _)| (k, nr))
}
pub(crate) fn has_unhandled_crash_output(output: &str) -> bool {
    const ERRS: &str = "AssertionError|NameError|SyntaxError|ImportError|ModuleNotFoundError|TypeError|ValueError|AttributeError|KeyError|RuntimeError|ZeroDivisionError|IndexError|FileNotFoundError|ReferenceError";
    const SUB: &str = "panicked at|AddressSanitizer|Aborted (core dumped)|Floating point exception";
    let last = output.lines().rev().find(|l| !l.trim().is_empty()).map_or("", str::trim);
    let pt = (output.contains("==== test session starts ====") || output.contains("collected ")) && last.contains(" passed in ");
    let go = last.starts_with("ok\t") || last.starts_with("ok  ");
    let rs = last.contains("test result: ok.") && last.contains("0 failed") && !output.contains("test result: FAILED");
    let js = last.contains("Tests:") && last.contains("passed");
    let clean_tail = !last.contains("failed") && !last.contains("error") && !output.contains("FAILED (");
    let ok = last == "OK" || last.starts_with("OK (") || rs || ((pt || go || js) && clean_tail);
    !ok && output.lines().map(str::trim).any(|l| {
        let segv = l.split_once("Segmentation fault").is_some_and(|(a, b)| {
            let pid = a.trim_end().rsplit_once(": ").is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()));
            a.is_empty() || a.ends_with(": ") || b.contains("(core dumped)") || pid
        });
        let err = ERRS.split('|').any(|e| l.strip_prefix(e).is_some_and(|r| r.is_empty() || r.starts_with(':')));
        segv || err || l.starts_with("Traceback (most recent call last):") || l.starts_with("panic:")
            || l.starts_with("Uncaught ") || SUB.split('|').any(|k| l.contains(k))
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
    live_daemons: Vec<u32>,
}
type RepeatSig = ([u8; 32], [u8; 32], bool);
#[derive(Default)]
pub(crate) struct ClosingState {
    pub(crate) mutated: BTreeMap<PathBuf, Stamp>,
    verified: BTreeMap<PathBuf, Stamp>,
    tool_edited: HashSet<PathBuf>,
    bash_created: HashSet<PathBuf>,
    edit_counts: HashMap<PathBuf, usize>,
    loop_nudged: HashSet<PathBuf>,
    daemons: Vec<Daemon>,
    pub(crate) executed_rounds: usize,
    round_executed: bool,
    edit_cycle: u32,
    unverified_asked_cycle: Option<u32>,
    asked: [bool; 5],
    emitted_count: u8,
    nudge_counts: [u8; 7],
    edited_after_bash: bool,
    pub(crate) last_bash_failed: bool,
    had_passing_bash: bool,
    had_non_triv_bash: bool,
    had_streak_failure: bool,
    had_full_suite_pass: bool,
    clean_verify_digests: HashSet<u64>,
    pub(crate) failed_test_cmds: Vec<(&'static str, bool, String)>,
    bash_repeat: Opt<(RepeatSig, usize, bool)>,
    last_ws: Opt<Stamps>,
    git_idx_sig: std::sync::Mutex<Opt<GitIdxSig>>,
    dirty_cache: std::sync::atomic::AtomicU8,
    single_ro: (u8, usize),
    slice: (Opt<(String, u8)>, usize),
    pub(crate) cmd_streak: Opt<(String, String, u8)>,
    insp: (u8, usize),
    single_edit: (u8, usize),
    post_verify_ro: u8,
    audit_turns: (Opt<u32>, u8, Opt<u32>, Opt<u32>),
    round_mutated: bool,
    pub(crate) spec_audited: bool,
    edit_bash: (bool, u8, usize),
    bash_edit: (u8, usize),
    bash_pace: (u64, u8, Opt<u32>),
    thought_cut_iters: Vec<usize>,
}
pub(crate) struct ClosingCheck<'a> {
    project_root: &'a Path,
    pub(crate) root_canon: PathBuf,
    pub(crate) is_git: bool,
    git_top: Option<PathBuf>,
    pub(crate) initial_head: Option<String>,
    pub(crate) initial_files: BTreeMap<PathBuf, Stamp>,
    pub(crate) initial_truncated: bool,
    pub(crate) st: ClosingState,
}
impl<'a> ClosingCheck<'a> {
    pub(crate) fn new(project_root: &'a Path) -> Self {
        let rc = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let is_git = rc.ancestors().any(|d| d.join(".git").exists());
        let git_top = is_git.then(|| git_top(&rc)).flatten();
        let initial_head = is_git.then(|| git_head(&rc)).flatten();
        let (initial_files, initial_truncated) = if is_git { (Stamps::new(), false) } else { walk_nongit(&rc) };
        let mut st = ClosingState::default();
        if !is_git { st.last_ws = Some(initial_files.clone()); }
        Self { project_root, root_canon: rc, is_git, git_top, initial_head, initial_files, initial_truncated, st }
    }
    pub(crate) fn has_nongit_changes(&self) -> bool {
        if self.is_git { return false; }
        let (cur, tr) = walk_nongit(&self.root_canon);
        if !self.initial_truncated && !tr { return cur != self.initial_files; }
        let mut dn: HashMap<(&Path, bool), usize> = HashMap::new();
        for p in self.initial_files.keys() {
            if let Some(d) = p.parent() { *dn.entry((d, is_bin_ext(p))).or_default() += 1; }
        }
        let ok = |p: &Path| p.parent().is_none_or(|d| dn.get(&(d, is_bin_ext(p))).is_none_or(|&n| n < 128));
        cur.iter().any(|(p, s)| self.initial_files.get(p).map_or_else(|| ok(p), |i| i != s))
    }
    pub(crate) fn has_workspace_changes(&self) -> bool {
        if !self.is_git { return self.has_nongit_changes(); }
        self.initial_head != git_head(&self.root_canon)
            || !git_out(&self.root_canon, &["status", "--porcelain=v1", "--", "."]).trim().is_empty()
    }
    pub(crate) fn is_dirty(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.st.daemons.is_empty() {
            match self.st.dirty_cache.load(Relaxed) {
                1 => return false,
                2 => return true,
                _ => {}
            }
        }
        let ver = &self.st.verified;
        let d = self.st.mutated.iter().any(|(p, rec)| {
            let (cur, v) = (file_stamp(p, true), ver.get(p).copied());
            v.map_or(cur.is_some() || rec.is_none(), |v| cur != v)
        });
        if self.st.daemons.is_empty() { self.st.dirty_cache.store(if d { 2 } else { 1 }, Relaxed); }
        d
    }
    pub(crate) fn is_clean_verified(&self) -> bool {
        self.st.had_passing_bash && !self.is_dirty() && !self.st.last_bash_failed
    }
    pub(crate) fn is_spec_audited(&self) -> bool {
        let s = &self.st;
        !self.is_dirty() && s.spec_audited && s.audit_turns.0 == Some(s.edit_cycle)
    }
    pub(crate) fn observe_bash_time(&mut self, elapsed: std::time::Duration, output: &str) {
        let b = &mut self.st.bash_pace;
        let to = output.lines().next().unwrap_or("").contains("timed out after ");
        b.0 = b.0.saturating_add(elapsed.as_millis() as u64);
        b.1 = b.1.saturating_add(to as u8);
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
        self.st.mutated.keys().any(|p| !is_scratch(&p.to_string_lossy()))
    }
    fn snap(&self) -> Stamps {
        let local_git = self.root_canon.join(".git").exists();
        let top = if local_git { Some(self.root_canon.as_path()) } else { self.git_top.as_deref() };
        snapshot_ws(&self.root_canon, self.is_git || local_git, top, &self.st.mutated, &self.st.git_idx_sig)
    }
    pub(crate) fn mark_par_wave_dirty(&mut self) {
        self.st.verified.clear();
        self.st.had_full_suite_pass = false;
        self.st.clean_verify_digests.clear();
        self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    pub(crate) fn bash_loop_block(&self, name: &str, args: &Val) -> Opt<&'static str> {
        let ((prev_cmd, _, _), streak, _) = self.st.bash_repeat?;
        let live = self.st.daemons.iter().any(|d| proc_watch::alive_start(d.0) == Some(d.1));
        if name != "bash" || streak < 6 || live { return None; }
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        let sep = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
        let poll = cmd.split(sep).any(|w| w == "sleep");
        let same = || self.st.last_ws.as_ref().is_none_or(|ws| self.snap() == *ws);
        (!cmd.trim().is_empty() && !poll && ws_digest(&cmd, true) == prev_cmd && same()).then_some(BASH_LOOP_BLOCK_NOTE)
    }
    pub(crate) fn observe_round(&mut self, calls: &[ToolCall]) {
        let mut_flag = std::mem::take(&mut self.st.round_mutated);
        let parse = |c: &ToolCall| serde_json::from_str::<serde_json::Value>(&c.function.arguments).unwrap_or_default();
        let cmd = |a: &serde_json::Value| crate::tools::bash_commands_for_notes(a).join(" && ");
        let first_arg = (calls.len() == 1).then(|| parse(&calls[0]));
        let fname = calls.first().map(|c| c.function.name.as_str());
        let ro = |c: &ToolCall| match c.function.name.as_str() {
            "read_file" | "grep" | "glob" | "list_dir" => true,
            "bash" => crate::compaction::is_trivial_inspect_bash(&cmd(&parse(c))),
            _ => false,
        };
        let all_ro = !mut_flag && !calls.is_empty() && calls.iter().all(ro);
        let one = first_arg.as_ref().filter(|_| all_ro).map(|a| (fname.unwrap(), a));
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
        });
        let slice = slice.map(|r| self.rel_path(&r).unwrap_or_else(|| r.trim_start_matches("./").into()));
        let bcmd = first_arg.as_ref().filter(|_| !mut_flag && fname == Some("bash")).map(cmd);
        let bhd = bcmd.as_deref().map(str::trim).and_then(|c| {
            let mut hs = split_shell_segments(c).into_iter().map(|(x, _)| cmd_head(x).0)
                .filter(|&w| !w.is_empty() && !matches!(w, "cd" | "export" | "set" | "unset" | "sleep"));
            let first = hs.next()?;
            let single = hs.next().is_none() && c.len() <= 180 && !c.contains('\n') && !c.contains("<<");
            let probe = !single && matches!(first, "python" | "python3" | "node" | "ruby" | "perl" | "awk" | "curl");
            (single || probe).then(|| (first.to_owned(), c.to_owned()))
        });
        let insp = bhd.as_ref().is_some_and(|(h, c)| {
            !c.contains("&&") && !c.contains(';') && c.len() <= 180 && !c.contains('\n') && has_tok("sed|cat|head|tail|ls|find|rg|grep|nm|objdump|strings|file|readelf|wc|stat|which", h)
        });
        let unv_ed = first_arg.as_ref().is_some_and(|a| fname == Some("edit_file") && crate::tools::verify_command(a).is_none());
        let one_ed = unv_ed && first_arg.as_ref().is_some_and(|a| a.get("files").is_none());
        let (clean, ws_ed) = (!self.is_dirty(), self.has_ws_edit());
        let s = &mut self.st;
        let (rf, cyc) = (std::mem::take(&mut s.asked[4]), Some(s.edit_cycle));
        let ok_r = !rf && s.failed_test_cmds.is_empty() && s.had_passing_bash && !s.last_bash_failed;
        let post = all_ro && clean && ws_ed && s.edit_cycle > 0 && ok_r;
        let post_aud = !mut_flag && !calls.is_empty() && s.audit_turns.0 == cyc && ok_r;
        s.single_ro.0 = u8::from(micro) * s.single_ro.0.saturating_add(1);
        s.insp.0 = u8::from(insp) * s.insp.0.saturating_add(1);
        s.single_edit.0 = u8::from(one_ed) * s.single_edit.0.saturating_add(1);
        s.post_verify_ro = u8::from(post) * s.post_verify_ro.saturating_add(1);
        if post_aud { s.audit_turns.1 = s.audit_turns.1.saturating_add(1); } else if !ok_r || s.audit_turns.0 != cyc { s.audit_turns.1 = 0; }
        let eb = &mut s.edit_bash;
        eb.1 = if unv_ed { if eb.0 { 0 } else { eb.1 } }
            else if first_arg.is_some() && fname == Some("bash") && eb.0 { eb.1.saturating_add(1) } else { 0 };
        eb.0 = unv_ed;
        match (slice, &mut s.slice.0) {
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
    pub(crate) fn invalidate_ws_cache(&mut self) {
        self.st.last_ws = None;
        self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    pub(crate) fn take_loop_hint(&mut self) -> Opt<String> {
        let clean_conv = !self.is_dirty() && !self.st.last_bash_failed && self.st.failed_test_cmds.is_empty() && self.st.had_passing_bash;
        let s = &mut self.st;
        if let Some((_, n, nudged)) = s.bash_repeat.as_mut().filter(|(_, n, d)| *n >= 3 && !*d) {
            *nudged = true;
            return Some(format!("[harness: the same bash command repeated {n} times in a row with identical output and an unchanged workspace. Stop repeating it; change strategy, inspect the target differently, or verify your assumptions before retrying.]"));
        }
        if s.had_streak_failure {
            let (nudged, ec) = (&s.loop_nudged, &s.edit_counts);
            let top = ec.iter().filter(|(p, &c)| c >= 5 && !nudged.contains(*p))
                .max_by(|(a, ca), (b, cb)| ca.cmp(cb).then_with(|| b.cmp(a)));
            if let Some((p, &count)) = top {
                let path = p.clone();
                s.loop_nudged.insert(path.clone());
                let rel = path.strip_prefix(&self.root_canon).or_else(|_| path.strip_prefix(self.project_root)).unwrap_or(&path);
                return Some(format!("[harness: {} has been edited {count} times without a passing verification. Step back, re-check your root assumptions, or isolate a minimal reproducer before editing again.]", rel.display()));
            }
        }
        const CAP: u8 = 3;
        let r = s.executed_rounds;
        let [c0, c1, c2, c3, c4, c5, c6] = &mut s.nudge_counts;
        let f = |st: &mut u8, nx: &mut usize, (m, k), c: &mut u8| {
            let ok = *st >= m && r >= *nx && *c < CAP;
            if ok { (*st, *nx, *c) = (0, r + k, *c + 1); }
            ok
        };
        let (ms, to, cyc) = s.bash_pace;
        if !s.spec_audited && (ms >= 240_000 || to >= 3 || (to >= 2 && ms >= 120_000)) && cyc != Some(s.edit_cycle) {
            s.bash_pace.2 = Some(s.edit_cycle);
            return Some(LONG_BASH_PACE_NOTE.into());
        }
        if f(&mut s.bash_edit.0, &mut s.bash_edit.1, (3, 8), c6) { return Some(BASH_EDIT_BYPASS_NOTE.into()); }
        if f(&mut s.edit_bash.1, &mut s.edit_bash.2, (2, 8), c0) { return Some(EDIT_BASH_VERIFY_NOTE.into()); }
        if (s.post_verify_ro >= 6 || (clean_conv && s.audit_turns.1 >= 1)) && s.audit_turns.2 != Some(s.edit_cycle) {
            (s.audit_turns.2, s.audit_turns.1, s.post_verify_ro) = (Some(s.edit_cycle), 0, 0);
            (s.single_ro.0, s.insp.0) = (0, 0);
            return Some(CLEAN_PASS_CONVERGE_NOTE.into());
        }
        if s.slice.0.as_ref().is_some_and(|(_, n)| *n >= 3) && r >= s.slice.1 && *c1 < CAP {
            (s.slice, s.single_ro.0, s.insp.0, *c1) = ((None, r + 5), 0, 0, *c1 + 1);
            s.single_ro.1 = s.single_ro.1.max(r + 5);
            return Some(SLICE_SPIN_NOTE.into());
        }
        if r >= s.insp.1 {
            let note = |n, w: &str| format!("[harness: {n} consecutive single-command {w} calls. Batch or script the full inspection/check in one shell command instead of stepping one call per turn.]");
            if s.cmd_streak.as_ref().is_some_and(|(_, _, n)| *n >= 4) && *c2 < CAP {
                let (h, _, n) = s.cmd_streak.take().unwrap();
                (s.insp, s.single_ro.0, *c2) = ((0, r + 6), 0, *c2 + 1);
                return Some(note(n, &format!("`{h}`")));
            }
            if s.insp.0 >= 3 && *c3 < CAP {
                let n = s.insp.0;
                (s.insp, s.single_ro.0, s.cmd_streak, *c3) = ((0, r + 6), 0, None, *c3 + 1);
                return Some(note(n, "bash inspection"));
            }
        }
        if f(&mut s.single_edit.0, &mut s.single_edit.1, (3, 8), c4) { return Some(SINGLE_EDIT_BATCH_NOTE.into()); }
        if r >= 3 && f(&mut s.single_ro.0, &mut s.single_ro.1, (3, 6), c5) {
            s.insp.0 = 0;
            return Some(MICRO_STEP_NOTE.into());
        }
        None
    }
    pub(crate) fn before_bash(&self, name: &str, args: &serde_json::Value) -> Opt<BashSnapshot> {
        if name != "bash" { return None; }
        let (s, cmd) = (&self.st, crate::tools::bash_commands_for_notes(args).join(" && "));
        let may = has_detach_primitive(&cmd);
        let pager = cmd.split_whitespace().any(|w| matches!(w.rsplit('/').next(), Some("less" | "more")));
        let rep = s.bash_repeat.is_some_and(|((p, _, _), n, _)| n >= 2 && ws_digest(&cmd, true) == p);
        if !may && !pager && !rep && crate::compaction::is_trivial_inspect_bash(&cmd) { return None; }
        let files = if s.daemons.is_empty() { s.last_ws.clone() } else { None }.unwrap_or_else(|| self.snap());
        let live_daemons = s.daemons.iter().filter(|d| proc_watch::alive_start(d.0) == Some(d.1)).map(|d| d.0).collect();
        Some(BashSnapshot { files, before_pids: may.then(proc_watch::pids), live_daemons })
    }
    fn mark_verified(&mut self) {
        let s = &mut self.st;
        s.mutated.iter_mut().for_each(|(p, st)| *st = file_stamp(p, true));
        s.verified = s.mutated.clone();
        s.dirty_cache.store(if s.daemons.is_empty() { 1 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
        s.edit_counts.clear();
        s.loop_nudged.clear();
        (s.had_passing_bash, s.last_bash_failed, s.asked[0]) = (true, false, false);
        (s.edited_after_bash, s.had_streak_failure, s.post_verify_ro) = (false, false, 0);
    }
    fn mark_bash_fail(&mut self, clear_edited: bool) {
        let s = &mut self.st;
        (s.had_streak_failure, s.last_bash_failed, s.asked[0]) = (true, true, false);
        (s.post_verify_ro, s.audit_turns.1) = (0, 0);
        s.edited_after_bash &= !clear_edited;
    }
    fn observe_test_cmd(&mut self, cmd: &str, ok: bool, clean_pass: bool, verified_ok: bool) {
        let runs = test_runner_segments(cmd);
        if runs.is_empty() { return; }
        let (fs, dig) = (&mut self.st.failed_test_cmds, ws_digest(cmd, true));
        if !ok {
            let &(rn, nr, _) = runs.last().unwrap();
            let hit = |e: &(&str, bool, String)| e.0 == rn && (!e.1 || ws_digest(&e.2, true) == dig);
            self.st.had_full_suite_pass = false;
            if !nr { fs.retain(|e| e.0 != rn); }
            if !fs.iter().any(hit) && fs.len() < 8 { fs.push((rn, nr, cmd.trim().into())); }
            self.st.asked[3] = false;
        } else if clean_pass {
            let mut any_full = false;
            for &(rn, nr, no_mut_after) in &runs {
                let n = fs.len();
                fs.retain(|e| e.0 != rn || (nr && (!e.1 || ws_digest(&e.2, true) != dig)));
                if fs.len() != n { self.st.asked[3] = false; }
                if !nr && verified_ok && no_mut_after { any_full = true; }
            }
            if any_full && fs.is_empty() { self.st.had_full_suite_pass = true; }
        }
    }
    fn add_daemons(&mut self, found: Vec<Daemon>, cmd: &str) {
        let sh = shell_wraps_oneshot_build(cmd);
        let skip = |n: &str| is_oneshot_build_name(n) || (sh && matches!(n, "sh" | "bash" | "dash" | "zsh"));
        for d in found.into_iter().filter(|d| !skip(&d.2)) {
            if !self.st.daemons.iter().any(|x| x.0 == d.0 && x.1 == d.1) {
                self.st.daemons.push(d);
                self.st.asked[1] = false;
            }
        }
    }
    fn advance_edit_cycle(&mut self, reset_bash_streak: bool) {
        let s = &mut self.st;
        (s.edit_cycle, s.edited_after_bash, s.post_verify_ro, s.had_full_suite_pass) = (s.edit_cycle.saturating_add(1), true, 0, false);
        (s.audit_turns.1, s.bash_pace.0, s.bash_pace.1) = (0, 0, 0);
        if reset_bash_streak { s.bash_edit.0 = 0; }
        s.thought_cut_iters.clear();
        s.clean_verify_digests.clear();
    }
    fn bump_edit(&mut self, p: PathBuf, st: Stamp) {
        self.st.mutated.insert(p.clone(), st);
        *self.st.edit_counts.entry(p).or_insert(0) += 1;
        self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    pub(crate) fn record(&mut self, n: &str, a: &Val, r: bool, ok: bool, o: &str, p: Snap) -> bool {
        if !r { return false; }
        let (name, args, output, pre) = (n, a, o, p);
        self.st.round_executed = true;
        if !ok { (self.st.asked[4], self.st.audit_turns.3) = (true, None); }
        let triv = crate::compaction::is_trivial_inspect_bash;
        if matches!(name, "edit_file" | "write_file") && ok {
            self.st.bash_repeat = None;
            self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed);
            if !self.st.daemons.is_empty() { self.st.last_ws = None; }
            let targets = crate::tools::edit_target_paths(args);
            let mut seen = HashSet::new();
            for raw in targets.iter().filter(|p| !is_scratch(p)) {
                let p = match self.rel_path(raw) {
                    Some(r) if !is_meta(&r) => {
                        let f = self.root_canon.join(&r);
                        Some(fs::canonicalize(&f).unwrap_or(f))
                    }
                    None if Path::new(raw).is_absolute() => {
                        let rp = Path::new(raw);
                        let c = fs::canonicalize(rp).unwrap_or_else(|_| rp.to_path_buf());
                        (!is_outside_meta(rp) && !is_outside_meta(&c)).then_some(c)
                    }
                    _ => None,
                };
                if let Some(p) = p.filter(|p| seen.insert(p.clone())) {
                    let st = file_stamp(&p, true);
                    if let Some(ref mut ws) = self.st.last_ws {
                        let w_st = if is_bin_ext(&p) || fs::metadata(&p).is_ok_and(|m| m.len() > (128 << 10)) { snap_stamp(&p) } else { st };
                        ws.insert(p.clone(), w_st);
                    }
                    self.st.tool_edited.insert(p.clone());
                    self.bump_edit(p, st);
                }
            }
            let mutated = !seen.is_empty();
            if mutated { self.st.round_mutated = true; self.advance_edit_cycle(true); }
            let ver = crate::tools::verify_command(args).zip(output.rsplit_once("\n[verify "));
            if let Some((vc, (_, rest))) = ver {
                if !rest.starts_with("skipped:") { self.st.last_ws = None; }
                if let Some(body) = rest.strip_prefix("exit 0]") {
                    let masked = is_masked_verify_cmd(vc);
                    let probe = masked.then(|| verify_exit_probe(vc, body, output_is_truncated(body))).flatten();
                    let (clean, eff_ok) = ((!masked || probe == Some(true)) && !has_unhandled_crash_output(body), probe != Some(false));
                    self.observe_test_cmd(vc, eff_ok, clean, eff_ok);
                    if !eff_ok { self.mark_bash_fail(true); }
                    else if clean && !triv(vc) && !is_pure_file_write_cmd(vc) && !is_recall_only_cmd(vc) {
                        if self.st.clean_verify_digests.len() < 8 {
                            self.st.clean_verify_digests.insert(u64::from_le_bytes(ws_digest(vc, false)[..8].try_into().unwrap()));
                        }
                        self.mark_verified();
                    }
                } else if !rest.starts_with("skipped:") {
                    self.observe_test_cmd(vc, false, false, false);
                    self.mark_bash_fail(true);
                }
            }
            return mutated || targets.iter().any(|p| !is_scratch(p));
        }
        if name != "bash" {
            if !matches!(name, "read_file" | "grep" | "glob" | "list_dir") { self.invalidate_ws_cache(); }
            return false;
        }
        self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed);
        let cmd = crate::tools::bash_commands_for_notes(args).join(" && ");
        if !self.st.daemons.is_empty() && split_shell_segments(&cmd).iter().any(|(s, _)| matches!(seg_cmd_slice(&shell_words(clean_seg(s))).0, "kill" | "pkill" | "killall")) {
            let pre_live = pre.as_ref().map(|s| s.live_daemons.as_slice()).unwrap_or(&[]);
            self.st.daemons.retain(|d| !(pre_live.contains(&d.0) && proc_watch::alive_start(d.0) != Some(d.1)));
        }
        self.add_daemons(detached_from_output(output), &cmd);
        if let Some(b) = pre.as_ref().and_then(|s| s.before_pids.as_ref()) { self.add_daemons(proc_watch::new_daemons(b, &self.root_canon), &cmd); }
        let (mut chg, mut del, mut del_tr, mut post_ws) = (Vec::new(), false, false, None);
        if let Some(snap) = pre {
            let (mut after, mut rm_bash, mut add_created) = (self.snap(), Vec::new(), Vec::new());
            let bash_tmp = |p: &Path| !self.st.tool_edited.contains(p) && self.st.bash_created.contains(p);
            for (p, &st) in &after {
                if snap.files.get(p) == Some(&st) || is_scratch(&p.to_string_lossy()) { continue; }
                if st.is_none() && !p.exists() {
                    if bash_tmp(p) { rm_bash.push(p.clone()); } else { chg.push((p.clone(), None)); (del, del_tr) = (true, true); }
                } else {
                    if !snap.files.contains_key(p) && !self.st.mutated.contains_key(p) && !self.st.tool_edited.contains(p) {
                        let is_new = if self.is_git {
                            p.strip_prefix(&self.root_canon).ok().and_then(|r| r.to_str()).is_some_and(|rel| git_out(&self.root_canon, &["ls-files", "--", rel]).trim().is_empty())
                        } else {
                            !self.initial_truncated && !self.initial_files.contains_key(p)
                        };
                        if is_new { add_created.push(p.clone()); }
                    }
                    chg.push((p.clone(), st));
                }
            }
            for p in snap.files.keys().filter(|p| !after.contains_key(*p) && !p.exists()) {
                if is_scratch(&p.to_string_lossy()) { continue; }
                if bash_tmp(p) { rm_bash.push(p.clone()); } else { chg.push((p.clone(), None)); (del, del_tr) = (true, true); }
            }
            for p in add_created { self.st.bash_created.insert(p); }
            for p in rm_bash {
                self.st.bash_created.remove(&p); self.st.mutated.remove(&p); self.st.verified.remove(&p); self.st.edit_counts.remove(&p); after.remove(&p);
            }
            post_ws = Some(after);
        }
        let (segs, was_dirty, changed) = (split_shell_segments(&cmd), self.is_dirty(), del || !chg.is_empty());
        let (crash, masked) = (has_unhandled_crash_output(output), is_masked_verify_cmd(&cmd));
        let probe = (ok && masked).then(|| verify_exit_probe(&cmd, output, output_is_truncated(output))).flatten();
        let (clean_pass, eff_ok) = (ok && (!masked || probe == Some(true)) && !crash, ok && probe != Some(false));
        let pa_seg = |(s, _): &(&str, ShellOp)| {
            let c = clean_seg(s);
            c.is_empty() || matches!(cmd_head(c).0, "perl" | "awk") || is_pure_file_write_cmd(c)
        };
        let pure_wr = is_pure_file_write_cmd(&cmd) || (changed && segs.iter().all(pa_seg));
        let (trv, rec) = (triv(&cmd), is_recall_only_cmd(&cmd));
        let all_art = chg.iter().all(|(p, _)| is_artifact_path(p) && !self.st.tool_edited.contains(p));
        let build_only = was_dirty && (chg.iter().any(|(p, _)| is_build_artifact_path(p))
            || segs.iter().all(|(s, _)| { let w = cmd_head(clean_seg(s)).0; w.is_empty() || has_tok("gcc|g++|clang|clang++|cc|c++|rustc|ar|ld|as|cd|export|set|mkdir", w) }));
        let pure_redir = cmd.contains("<<") || segs.iter().any(|(s, _)| has_file_redir(s) && !is_art_redir_v(s.trim()));
        let art = clean_pass && !del && !chg.is_empty() && all_art && !build_only && !trv && !pure_wr && !rec && !(was_dirty && pure_redir);
        let already_asked = self.st.unverified_asked_cycle == Some(self.st.edit_cycle);
        let verify_art_only = already_asked && !trv && !pure_wr && !rec && !del_tr && !chg.is_empty()
            && chg.iter().all(|(p, _)| is_verify_artifact_path(p) && !self.st.tool_edited.contains(p));
        let art_like = art || verify_art_only;
        let ws_code = !art_like && chg.iter().any(|(p, _)| !is_scratch(&p.to_string_lossy()) && !is_artifact_path(p));
        let prev_mut = self.st.mutated.len();
        for (p, st) in chg { if art_like { self.st.mutated.insert(p, st); self.st.audit_turns.3 = None; } else { self.bump_edit(p, st); } }
        if changed { self.st.dirty_cache.store(0, std::sync::atomic::Ordering::Relaxed); }
        let ws_cap = (self.is_git || self.root_canon.join(".git").exists()) && post_ws.as_ref().is_some_and(|w| w.len() >= prev_mut + 64);
        if del_tr || ws_cap { self.st.last_ws = None; }
        else if post_ws.is_some() { self.st.last_ws = post_ws; }
        if changed {
            self.st.round_mutated = true;
            if !art_like && (del_tr || ws_code) { self.advance_edit_cycle(false); }
            if ws_code && is_bash_file_edit(&cmd) { self.st.bash_edit.0 = self.st.bash_edit.0.saturating_add(1); }
            self.st.bash_repeat = None;
        } else if !cmd.trim().is_empty() {
            let sig = (ws_digest(&cmd, true), ws_digest(&strip_spill_log_paths(output), false), ok);
            match &mut self.st.bash_repeat {
                Some((s, n, _)) if *s == sig => *n = n.saturating_add(1),
                slot => *slot = Some((sig, 1, false)),
            }
        }
        let is_ro_tail = |raw: &str| {
            let t = clean_seg(raw);
            if t.is_empty() { return true; }
            if has_file_redir(raw) || ["$(", "`", "<<", "<("].iter().any(|p| raw.contains(p)) { return false; }
            if triv(t) { return true; }
            let ws = shell_words(t);
            let (w, a) = seg_cmd_slice(&ws);
            has_tok("echo|printf|ls|wc|cat|head|tail|stat|file", w)
                || (has_tok("sha256sum|md5sum|sha1sum|cksum", w) && !a.iter().any(|&x| matches!(x, "-c" | "--check")))
        };
        let mut eff_end = segs.len();
        while eff_end > 0 && segs[eff_end - 1].0.trim().is_empty() { eff_end -= 1; }
        while eff_end > 1 {
            let mut k = eff_end - 1;
            while k > 0 && segs[k - 1].1 == ShellOp::Pipe { k -= 1; }
            if k > 0 && segs[k - 1].1 == ShellOp::And && segs[k..eff_end].iter().all(|(s, _)| is_ro_tail(s)) { eff_end = k; } else { break; }
        }
        let trailing_v = (eff_end > 1).then(|| segs[..eff_end - 1].iter().rposition(|(_, op)| *op == ShellOp::And)).flatten().is_some_and(|i| {
            let has_work = segs[..=i].iter().any(|(s, _)| {
                let w = cmd_head(clean_seg(s)).0;
                !w.is_empty() && !has_tok("cd|export|set|unset|shopt|umask|local|readonly|true|:|mkdir|rm|chmod|touch|ln", w)
            });
            let r = &segs[i + 1..eff_end];
            let is_mut_tail = |t: &str| {
                let ws = shell_words(clean_seg(t));
                match seg_cmd_slice(&ws) {
                    ("cargo", a) => a.first() == Some(&"fmt"),
                    ("git", a) => matches!(a.first().copied(), Some("checkout" | "restore" | "reset" | "apply" | "stash")),
                    _ => is_bash_file_edit(t),
                }
            };
            let v = |t: &str| !t.is_empty() && !triv(t) && !is_pure_file_write_cmd(t) && !is_recall_only_cmd(t) && !is_mut_tail(t);
            has_work && !r.is_empty()
                && r.iter().all(|(s, _)| (!has_file_redir(s) || is_art_redir_v(s.trim())) && !s.contains("<<") && !is_mut_tail(s.trim()))
                && r.iter().any(|(s, _)| v(s.trim()))
        });
        let q_assert = segs.iter().any(|(s, _)| {
            let ws = shell_words(s);
            match seg_cmd_slice(&ws) {
                ("cmp" | "diff" | "test" | "[" | "[[", _) => true,
                ("grep" | "egrep" | "fgrep" | "rg", r) => crate::compaction::is_quiet_grep(r),
                _ => false,
            }
        });
        let t = output.trim();
        let e1 = matches!(t.strip_prefix("Error: ").unwrap_or(t), "exit code 1" | "exit code 1\n(no output)");
        let non_triv = !trv && !pure_wr && !rec;
        if crash || probe == Some(false) { (self.st.asked[4], self.st.audit_turns.3) = (true, None); }
        self.observe_test_cmd(&cmd, eff_ok, clean_pass, !changed || art_like || trailing_v);
        if !eff_ok {
            let ro_triv = self.st.mutated.is_empty() && !changed && trv;
            if !ro_triv && !(self.st.had_passing_bash && !changed && e1 && !q_assert) {
                self.st.had_non_triv_bash |= !trv && !rec && (!e1 || q_assert);
                self.mark_bash_fail(!changed);
            }
        } else {
            self.st.had_non_triv_bash |= non_triv;
            let unb = !changed && non_triv && !crash && !self.st.last_bash_failed;
            let verified = art || verify_art_only || (changed && trailing_v) || (!changed && non_triv);
            if clean_pass {
                if verified && non_triv && self.st.clean_verify_digests.len() < 8 {
                    self.st.clean_verify_digests.insert(u64::from_le_bytes(ws_digest(&cmd, false)[..8].try_into().unwrap()));
                }
                if verified { self.mark_verified(); }
                else if self.st.mutated.is_empty() && !trv && !rec { self.st.last_bash_failed = false; }
            } else if unb && self.st.unverified_asked_cycle == Some(self.st.edit_cycle) { self.st.audit_turns.3 = Some(self.st.edit_cycle); }
        }
        changed
    }
    pub(crate) fn end_round(&mut self, batch_executed: bool) -> bool {
        let ran = batch_executed || std::mem::take(&mut self.st.round_executed);
        if ran { self.st.executed_rounds += 1; }
        ran
    }
    pub(crate) fn note_if_due(&mut self, i: usize, n: usize, ro: bool, r: &str) -> Opt<String> {
        let e = std::env::var("OPENMAX_CHECK").ok();
        self.note_if_due_full(i, n, ro, r, e.as_deref())
    }
    #[cfg(test)]
    fn note_if_due_with_env(&mut self, i: usize, n: usize, ro: bool, e: Opt<&str>) -> Opt<String> {
        self.note_if_due_full(i, n, ro, "Completed.", e)
    }
    pub(crate) fn note_if_due_full(&mut self, i: usize, n: usize, ro: bool, reply: &str, e: Opt<&str>) -> Opt<String> {
        let chk = e.is_some_and(|v| !v.is_empty() && !v.ends_with("-author"));
        if ro || chk || self.st.executed_rounds < 2 || i + 1 >= n || self.st.emitted_count >= 3 { return None; }
        let (dirty, ws_ed) = (self.is_dirty(), self.has_ws_edit());
        let zero_ed = !self.st.asked[2] && self.st.executed_rounds >= 5
            && self.st.mutated.is_empty() && looks_incomplete_reply(reply) && !self.has_workspace_changes();
        let s = &mut self.st;
        let (r, cyc) = (s.executed_rounds, Some(s.edit_cycle));
        let pre = s.emitted_count.saturating_sub(u8::from(s.spec_audited)) < 2;
        let unv = pre && r >= 3 && dirty && s.unverified_asked_cycle != cyc;
        let fail = pre && (!s.mutated.is_empty() || s.had_non_triv_bash) && s.last_bash_failed && !s.edited_after_bash && !s.asked[0];
        let debt = pre && !s.asked[3] && !s.failed_test_cmds.is_empty();
        let audit = ((!dirty && s.unverified_asked_cycle != cyc) || s.audit_turns.3 == cyc)
            && ws_ed && !s.last_bash_failed && !s.spec_audited && !s.had_full_suite_pass && s.clean_verify_digests.is_empty() && r >= 5;
        let mut note = if unv && (s.edited_after_bash || !fail) {
            s.unverified_asked_cycle = cyc;
            Some(UNVERIFIED_EDIT_NOTE.into())
        } else if fail {
            (s.asked[0], s.unverified_asked_cycle) = (true, cyc);
            Some(FAILING_BASH_NOTE.into())
        } else if debt {
            s.asked[3] = true;
            let c = crate::text::one_line(s.failed_test_cmds.first().map_or("", |e| e.2.as_str()));
            Some(format!("[harness: earlier failing test suite (`{}`) has not been re-run to green yet; run the full failing test command before finishing.]", crate::compaction::take_note_bytes(&c, 120)))
        } else if pre && r >= 3 && !s.asked[1] {
            let dead = |d: &Daemon| (proc_watch::alive_start(d.0) != Some(d.1)).then(|| format!("{} (pid {})", d.2, d.0));
            let ds: Vec<_> = s.daemons.iter().filter_map(dead).collect();
            (!ds.is_empty()).then(|| { s.asked[1] = true; format!("[harness: background process(es) started in this session are no longer running: {}. Check whether the service crashed or should be restarted before finishing.]", ds.join(", ")) })
        } else { None };
        if note.is_none() && pre && zero_ed {
            s.asked[2] = true;
            note = Some(ZERO_EDIT_STOP_NOTE.into());
        } else if note.is_none() && audit {
            (s.spec_audited, s.audit_turns, s.round_mutated) = (true, (Some(s.edit_cycle), 0, None, None), false);
            note = Some(SPEC_AUDIT_NOTE.into());
        }
        if note.is_some() { s.emitted_count = s.emitted_count.saturating_add(1); }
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
pub(crate) fn round_budget_note(b: &mut OU, p: Opt<f64>, u: usize, m: usize, n: &mut usize) -> Os {
    if let Some(c) = p.filter(|_| b.is_none()) {
        let set = ((c * u as f64).ceil() as usize).max(u + 1);
        (*b, *n) = (Some(set), 0);
        return Some(request_budget_start_note(set, u, n));
    }
    match *b {
        Some(budget) => request_budget_note(budget, u, n).or_else(|| {
            (budget > m && (u.saturating_mul(100) >= m.saturating_mul(95) || m.saturating_sub(u) <= 3))
                .then(|| iter_wrapup_note(m, u, n)).flatten()
        }),
        None => iter_wrapup_note(m, u, n),
    }
}
pub(crate) fn request_budget_note(budget: usize, used: usize, noted: &mut usize) -> Option<String> {
    Some(format!("{BUDGET_NOTE_MARK} {} Prioritize finishing and verifying the task.]", budget_used(budget, used, noted)?))
}
fn budget_used(budget: usize, used: usize, noted: &mut usize) -> Opt<String> {
    let u = used.saturating_mul(100);
    *noted = BUDGET_MARKS.into_iter().rev().find(|&m| u >= m.saturating_mul(budget) && m > *noted)?;
    Some(format!("{used} of {budget} requests used ({}%), {} left.", u / budget.max(1), budget.saturating_sub(used)))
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
        let joined = novel.join(NOTICE_JOINER);
        append_and_emit_note(core, sid, msgs, &format!("{PERMISSION_NOTE_PREFIX_CLEAN}{joined}]"));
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
            let d = Hooks::discover_for_mode(root, &core.data_dir, core.approval_mode_canonical(canon));
            let mut n = d.fail_closed_reason().map_or_else(
                || "[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt); a run started now from bash (openmax -p ...) runs them too.".into(),
                |r| format!("[hook files changed. Invalid or unavailable hooks block tools from the next turn until repaired: {r}"),
            );
            let notices: Vec<_> = d.notices().iter().map(|f| hook_clause(f, "")).collect();
            for (lbl, xs) in [("Not running", notices), ("These cannot start as written", d.cannot_start(root))] {
                if !xs.is_empty() {
                    let dot = if n.ends_with('.') { "" } else { "." };
                    n.push_str(&format!("{dot} {lbl}: {}", xs.join(" | ")));
                }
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
    let (a, b) = (r.reasoning_content.as_deref().unwrap_or(""), r.reasoning.as_deref().unwrap_or(""));
    let th = if b.len() > a.len() { b } else { a };
    let rd = r.reasoning_details.as_deref();
    let margin = (max as u64 / 8).max(256);
    let (txt, th_t) = (estimate_tokens(r.content.len()) as u64, estimate_tokens(th.len()) as u64);
    let arr = |rn: u64| rn.max(th_t).saturating_add(2 * txt);
    let has_text = !th.is_empty() || !r.content.is_empty();
    let no_un = || rd.is_none_or(|raw| crate::client::details_repeat_plaintext(raw, th, false));
    match r.usage.map(|u| (u.output_tokens, u.reasoning_tokens)) {
        Some((out, Some(rn))) if out.saturating_sub(arr(rn)) > margin => CutKind::Lost,
        Some((out, None)) if has_text && arr(0) * 4 < out && out - arr(0) > margin && no_un() => CutKind::Lost,
        None | Some((_, None)) if !has_text && rd.is_none() => CutKind::Unseen,
        _ if txt > margin => CutKind::Text,
        _ => CutKind::Thought,
    }
}
pub(crate) fn classify_cut(
    ep: &crate::providers::ActiveEndpoint, r: &crate::client::CompletionResult, content: &str,
    limit: usize, rounds: usize, stops: &mut Vec<u64>, cs: &mut crate::providers::CutState,
) -> (bool, bool, CutKind, bool, bool, bool) {
    let (trim, empty_tc) = (content.trim(), r.tool_calls.is_empty());
    let (silent, rep) = (trim.is_empty() && empty_tc, r.repeats_a_stop(stops, limit));
    let hit = r.hit_output_cap(if ep.reports_cuts { usize::MAX } else { limit });
    let fr = r.finish_reason.as_str();
    let short_ok = !(fr == "stop" && !trim.is_empty() && (rounds > 0 || trim.len() >= 128));
    let cap_u = (limit.min(crate::providers::THOUGHT_MAX_ASK) as u64).saturating_mul(7);
    let est_txt = 2 * estimate_tokens(content.len()) as u64;
    let hi_r = r.usage.is_some_and(|u| u.reasoning_tokens.unwrap_or_else(|| u.completion_tokens.saturating_sub(est_txt)).saturating_mul(10) >= cap_u);
    let near = !ep.reports_cuts && ep.chatgpt.is_none() && empty_tc && !hit && trim.len() < 256
        && short_ok && !matches!(fr, "cancelled" | crate::client::TRUNCATED) && hi_r;
    let capped = fr != "refusal" && (hit || (silent && rep) || near);
    let kind = if near { CutKind::Thought } else { cut_kind(limit, r) };
    let has_r = r.reasoning_content.is_some() || r.reasoning.is_some() || r.reasoning_details.is_some();
    let (ct, is_th) = (capped && has_r, kind == CutKind::Thought);
    let tl = cs.note_thought_cut((ct || r.dropped_cut_thinking) && silent && is_th, limit, ep.reply_ceiling);
    (silent, capped, kind, ct, tl, !tl && (ct || !trim.is_empty()))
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
            if names.clone().any(|o| o == n) { return Some(written_call_note(serde_json::from_str::<Value>(body).is_ok())); }
            let list = names.collect::<Vec<_>>().join(", ");
            return Some(format!("[tool call written as text: nothing ran; that tool was not offered, and the available tools are {list}. Use the API if the task requires a tool.]"));
        }
        let head = body.split(|c: char| c.is_whitespace() || c == '<').next().unwrap_or_default();
        return (body.contains(['<', '\n']) && names.any(|o| o == head)).then(|| written_call_note(false));
    }
    let json = if let Some(f) = text.strip_prefix("```") {
        let (info, b) = f.split_once('\n')?;
        let b = b.strip_suffix("\n```")?;
        matches!(info.trim(), "" | "json").then(|| b.trim())?
    } else {
        text.starts_with('{').then_some(text)?
    };
    let v: Value = serde_json::from_str(json).ok()?;
    let m = v.as_object()?;
    let args = m.get("arguments").or_else(|| m.get("parameters"));
    let nm = m.get("name").and_then(Value::as_str)?;
    let ok = m.len() == 2 && args.is_some_and(Value::is_object) && names.any(|o| o == nm);
    ok.then(|| written_call_note(true))
}
#[cold]
fn written_call_note(valid: bool) -> String {
    let issue = [" The arguments were not valid JSON.", ""][usize::from(valid)];
    format!("[tool call written as text: nothing ran.{issue} Only call the tool through the API with valid JSON arguments if the user's task requires running it. Otherwise return the requested answer without running anything.]")
}
pub(crate) fn reply_cut_note(max: usize, kind: CutKind, room: OU, kept: bool) -> String {
    let next = |r| format!("The next reply alone may be up to {r} tokens:");
    let b = match kind {
        CutKind::Call | CutKind::Lost => format!(
            "while writing something that did not arrive here, most likely one tool call larger than the limit; nothing of it ran{}",
            room.map_or_else(|| format!(", and written again whole it will be cut the same way. {SPLIT_ADVICE}"), |r| format!(". {} send that call again now, whole.", next(r)))
        ),
        CutKind::Unseen => format!(
            "and nothing of the reply arrived here: either thinking that is not shown, or a tool call larger than the limit, which did not run. {}",
            room.map_or_else(|| format!("If it was a call, written again whole it will be cut the same way. {SPLIT_ADVICE}"), |r| format!("{} if it was a call, send it again now, whole.", next(r)))
        ),
        CutKind::Text => format!(
            "while writing text. {}",
            room.map_or_else(|| "Continue the text from exactly where it stopped, without repeating any of it.".into(), |r| format!("{} continue the text from exactly where it stopped, without repeating any of it.", next(r)))
        ),
        CutKind::Thought => {
            let (m, e) = if kept { ("", "emit your tool call now with minimal extra reasoning.") } else { (" and was not retained", "skip long deliberation and emit your tool call now.") };
            format!("in reasoning before any tool call{m}; {e}")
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
    fn txt(m: &ChatMessage) -> &str { m.content.as_deref().unwrap_or("") }
    let is_cut = |m: &ChatMessage| m.harness_note && m.role == "user" && txt(m).starts_with("[reply cut:");
    let is_th = |m: &ChatMessage| m.role == "assistant" && txt(m).trim().is_empty() && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty);
    let (mut i, mut cut) = (msgs.len(), None);
    while i > 0 {
        let m = &msgs[i - 1];
        if is_th(m) || (is_cut(m) && txt(m).contains("circular thought")) { (i, cut) = (i - 1, Some(i - 1)); }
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
            if !run.is_empty() && run.iter().all(cut_t) && calls.iter().all(|c| hit(&c.id)) { drop[i - start..j - start].fill(true); }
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
            let (c, hdr) = (msg.content.as_deref().unwrap_or(""), crate::prompt::NOTE_HEADER);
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
        rec_bash(&mut cc_spec, "python3 check.py", true, "ok", || {});
        assert!(cc_spec.note_if_due_with_env(4, 20, false, None).is_none());
        cc_spec.st.executed_rounds = 5;
        // 1 clean verification suppresses redundant SPEC_AUDIT_NOTE; zero-clean-verify revert triggers it once.
        assert!(cc_spec.note_if_due_with_env(5, 20, false, None).is_none());
        fs::write(dir.join("a.txt"), "v2\n").unwrap();
        rec_edit(&mut cc_spec, "edit_file", "a.txt", None, "ok");
        fs::write(dir.join("a.txt"), "v1\n").unwrap();
        rec_edit(&mut cc_spec, "edit_file", "a.txt", None, "ok");
        assert!(!cc_spec.is_dirty() && cc_spec.st.clean_verify_digests.is_empty());
        assert_eq!(cc_spec.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        assert!(cc_spec.note_if_due_with_env(6, 20, false, None).is_none());
        // is_bash_file_edit flags inline patching (`python -c`, `-uc`, heredoc, `sed -i`) but not `.py` scripts (even with `-c` script args).
        assert!(!is_bash_file_edit("python3 eval_check.py && python scripts/gen.py -c config.yaml"));
        assert!(is_bash_file_edit("python3 -c \"open('a.txt','w').write('x')\""));
        assert!(is_bash_file_edit("python3 -uc \"open('a.txt','w').write('x')\""));
        assert!(is_bash_file_edit("python3 <<'EOF'\nopen('a.txt','w').write('x')\nEOF"));
        assert!(is_bash_file_edit("sed -i 's/a/b/' a.txt"));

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

        // 1. UNVERIFIED_EDIT_NOTE followed by a clean verification does NOT cascade SPEC_AUDIT_NOTE!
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
        // Now run a real passing verification -> next clean stop exits immediately with ZERO redundant SPEC_AUDIT_NOTE!
        cc.record("bash", &serde_json::json!({"command": "python3 app.py"}), true, true, "2\n", None);
        cc.end_round(true);
        assert!(!cc.is_dirty());
        assert_eq!(cc.note_if_due_with_env(6, 30, false, None), None);

        // 2. CLEAN_PASS_CONVERGE_NOTE after 6 RO rounds; zero-clean-verify revert still triggers SPEC_AUDIT_NOTE without stamping unverified_asked_cycle!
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
        assert_eq!(cc2.note_if_due_with_env(8, 30, false, None), None);
        fs::write(&app, "print(4)\n").unwrap();
        cc2.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        fs::write(&app, "print(3)\n").unwrap();
        cc2.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
        assert_eq!(cc2.note_if_due_with_env(9, 30, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));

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
            be.st.bash_edit.0 = 3;
            if be.take_loop_hint().as_deref() == Some(BASH_EDIT_BYPASS_NOTE) { be_n += 1; }
        }
        assert_eq!(be_n, 3);
        // Firing SPEC_AUDIT_NOTE must NOT stamp unverified_asked_cycle.
        assert_eq!(cc2.st.unverified_asked_cycle, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apex_v11_closing_check_bugs_test_debt_crashes_and_audit_convergence() {
        let dir = temp_ws("v11");
        let app = dir.join("app.py");
        let helper = dir.join("helper.py");
        fs::write(&app, "x = 1\n").unwrap();
        fs::write(&helper, "y = 1\n").unwrap();

        // Bug 1: RO perl/awk clears dirty & unlocks SPEC_AUDIT_NOTE; -i / redirect / changed==true stays dirty.
        for ro in ["perl -e 'exit(1 > 0 ? 0 : 1)'", "perl -Mstrict -ne 'die if /bad/' app.py", "awk '$1 > 0 { ok=1 } END { exit !ok }' app.py"] {
            assert!(!is_pure_file_write_cmd(ro), "RO perl/awk misclassified as pure write: {ro}");
        }
        for wr in ["perl -pi -e 's/a/b/' app.py", "perl -i.bak -pe 's/a/b/' app.py", "awk -i inplace '{print}' app.py", "perl -ne 'print' app.py > out.txt", "awk '{print $1}' app.py >> out.txt"] {
            assert!(is_pure_file_write_cmd(wr), "mutating perl/awk missed: {wr}");
        }
        let mut cc1 = ClosingCheck::new(&dir);
        cc1.st.executed_rounds = 5;
        fs::write(&app, "x = 2\n").unwrap();
        rec_edit(&mut cc1, "edit_file", "app.py", None, "ok");
        assert!(cc1.is_dirty());
        // perl that mutates a file on disk (changed == true) must NOT mark verified.
        rec_bash(&mut cc1, "perl -e 'open F, \">\", \"app.py\"'", true, "", || fs::write(&app, "x = 3\n").unwrap());
        assert!(cc1.is_dirty());
        // Exit-0 read-only perl validation clears dirty & suppresses redundant SPEC_AUDIT_NOTE!
        rec_bash(&mut cc1, "perl -ne 'die unless /x/' app.py", true, "", || {});
        assert!(!cc1.is_dirty());
        assert_eq!(cc1.note_if_due_with_env(5, 20, false, None), None);
        assert!(SPEC_AUDIT_NOTE.contains("verbatim") && SPEC_AUDIT_NOTE.contains("non-destructive check") && !SPEC_AUDIT_NOTE.contains("perturbed/unseen") && !SPEC_AUDIT_NOTE.contains("independent reference") && SPEC_AUDIT_NOTE.contains("reply concisely"));

        // Bug 2: asked_failure & asked_daemon independence.
        #[cfg(target_os = "linux")]
        {
            let mut cc2 = ClosingCheck::new(&dir);
            cc2.st.executed_rounds = 3;
            fs::write(&app, "x = 4\n").unwrap();
            rec_edit(&mut cc2, "edit_file", "app.py", None, "ok");
            cc2.st.daemons.push((std::process::id(), 1, "deadsvc".into()));
            // Unverified fires first; neither asked_failure nor asked_daemon is clobbered!
            assert_eq!(cc2.note_if_due_with_env(3, 20, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
            assert!(!cc2.st.asked[0] && !cc2.st.asked[1]);
            // Failing bash fires next; asked_daemon still NOT clobbered!
            rec_bash(&mut cc2, "python3 app.py", false, "Error: exit code 1\nboom", || {});
            assert_eq!(cc2.note_if_due_with_env(4, 20, false, None).as_deref(), Some(FAILING_BASH_NOTE));
            assert!(cc2.st.asked[0] && !cc2.st.asked[1]);
            // Bug 3: Even after 2 pre-spec closing notes (emitted_count == 2), masked-verify stop STILL emits SPEC_AUDIT_NOTE (total 3),
            // whereas clean verify stops cleanly without cascading!
            rec_bash(&mut cc2, "python3 app.py", true, "ok", || {});
            cc2.st.executed_rounds = 5;
            assert_eq!(cc2.note_if_due_with_env(5, 20, false, None), None);
            fs::write(&app, "x = 41\n").unwrap();
            rec_edit(&mut cc2, "edit_file", "app.py", None, "ok");
            fs::write(&app, "x = 4\n").unwrap();
            rec_edit(&mut cc2, "edit_file", "app.py", None, "ok");
            assert_eq!(cc2.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
            assert_eq!(cc2.st.emitted_count, 3);
            assert!(cc2.note_if_due_with_env(6, 20, false, None).is_none());

            // Dead daemon fires independently after FAILING_BASH_NOTE when pre_ok still allows a 2nd pre-spec note.
            let mut cc2b = ClosingCheck::new(&dir);
            cc2b.st.executed_rounds = 3;
            fs::write(&app, "x = 5\n").unwrap();
            rec_edit(&mut cc2b, "edit_file", "app.py", None, "ok");
            rec_bash(&mut cc2b, "python3 app.py", false, "Error: exit code 1\nboom", || {});
            cc2b.st.daemons.push((std::process::id(), 1, "deadsvc".into()));
            assert_eq!(cc2b.note_if_due_with_env(3, 20, false, None).as_deref(), Some(FAILING_BASH_NOTE));
            assert!(cc2b.st.asked[0] && !cc2b.st.asked[1]);
            assert!(cc2b.note_if_due_with_env(4, 20, false, None).unwrap().contains("deadsvc"));
            assert!(cc2b.st.asked[1]);
        }

        // Bug 3: FAILING_BASH_NOTE at executed_rounds == 2 and non-file mutating bash failure; short multi-file tasks (< 5 rounds) skip early SPEC_AUDIT_NOTE.
        let mut cc3 = ClosingCheck::new(&dir);
        cc3.st.executed_rounds = 2;
        rec_bash(&mut cc3, "docker build .", false, "Error: exit code 1\nDockerfile missing", || {});
        assert_eq!(cc3.note_if_due_with_env(2, 20, false, None).as_deref(), Some(FAILING_BASH_NOTE));

        let mut cc3m = ClosingCheck::new(&dir);
        cc3m.st.executed_rounds = 3;
        rec_edit(&mut cc3m, "edit_file", "app.py", None, "ok");
        rec_edit(&mut cc3m, "edit_file", "helper.py", None, "ok");
        rec_bash(&mut cc3m, "python3 app.py", true, "ok", || {});
        assert_eq!(cc3m.note_if_due_with_env(3, 20, false, None), None);

        // Residual masked-verify dirty state after UNVERIFIED_EDIT_NOTE must not starve SPEC_AUDIT_NOTE,
        // while subsequent unhandled crash clears unblock and is_spec_audited stays false while dirty.
        let mut cc_unb = ClosingCheck::new(&dir);
        cc_unb.st.executed_rounds = 5;
        rec_edit(&mut cc_unb, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc_unb, "python3 app.py; echo done", true, "done", || {});
        assert_eq!(cc_unb.note_if_due_with_env(5, 20, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
        rec_bash(&mut cc_unb, "python3 app.py; echo exit=$?; cmp a b && echo OK", true, "OK", || {});
        rec_bash(&mut cc_unb, "python3 app.py | head -5", true, "Traceback (most recent call last):\nRuntimeError: x", || {});
        assert_eq!(cc_unb.note_if_due_with_env(6, 20, false, None), None);
        rec_bash(&mut cc_unb, "python3 app.py; echo exit=$?; cmp a b && echo OK", true, "OK", || {});
        assert_eq!(cc_unb.note_if_due_with_env(7, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        assert!(!cc_unb.is_spec_audited(), "dirty audit must not disable proactive EOQ compaction");

        // LONG_BASH_PACE_NOTE: single 60s timeout stays quiet; 2x60s, 3x30s, or 240s wait fires; line-2 stdout spoof stays quiet.
        let mut lb1 = ClosingCheck::new(&dir);
        lb1.observe_bash_time(std::time::Duration::from_secs(60), "command timed out after 60s");
        assert_eq!(lb1.take_loop_hint(), None);
        lb1.observe_bash_time(std::time::Duration::from_secs(60), "grep match\ntimed out after 60s");
        assert_eq!(lb1.take_loop_hint(), None);
        lb1.observe_bash_time(std::time::Duration::from_secs(60), "command timed out after 60s");
        assert_eq!(lb1.take_loop_hint().as_deref(), Some(LONG_BASH_PACE_NOTE));
        let mut lb3 = ClosingCheck::new(&dir);
        for _ in 0..3 { lb3.observe_bash_time(std::time::Duration::from_secs(20), "command timed out after 20s"); }
        assert_eq!(lb3.take_loop_hint().as_deref(), Some(LONG_BASH_PACE_NOTE));

        // Bug 4: failed_test_cmds debt survives narrow -k / single test path / python -c / other-suite failures, clears only matching suite on pass.
        let mut cc4 = ClosingCheck::new(&dir);
        cc4.st.executed_rounds = 4;
        rec_edit(&mut cc4, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc4, "pytest -q", false, "1 failed", || {});
        assert_eq!(cc4.st.failed_test_cmds.first().map(|e| e.2.as_str()), Some("pytest -q"));
        // Narrow filter / single file / python -c smoke / different runner MUST NOT clear debt!
        for narrow in ["pytest -k test_foo", "pytest tests/test_a.py", "python3 -c 'assert 1==1'", "cargo test"] {
            rec_bash(&mut cc4, narrow, true, "ok", || {});
            assert_eq!(cc4.st.failed_test_cmds.first().map(|e| e.2.as_str()), Some("pytest -q"), "debt falsely cleared by `{narrow}`");
        }
        // A failing second suite must NOT overwrite pytest debt, and passing it clears only go test.
        rec_bash(&mut cc4, "go test ./pkg", false, "FAIL", || {});
        assert_eq!(cc4.st.failed_test_cmds.len(), 2);
        rec_bash(&mut cc4, "go test ./pkg", true, "ok  \tpkg\t0.1s", || {});
        assert_eq!(cc4.st.failed_test_cmds.len(), 1);
        assert_eq!(cc4.st.failed_test_cmds[0].2, "pytest -q");
        let debt_note = cc4.note_if_due_with_env(4, 20, false, None).unwrap();
        assert!(debt_note.contains("pytest -q") && debt_note.contains("not been re-run to green"));
        // Full suite pass clears debt!
        rec_bash(&mut cc4, "pytest -q", true, "5 passed", || {});
        assert!(cc4.st.failed_test_cmds.is_empty());
        // Original narrow failing command clears on narrow pass of same runner.
        rec_bash(&mut cc4, "pytest -k test_edge", false, "1 failed", || {});
        assert_eq!(cc4.st.failed_test_cmds.first().map(|e| e.2.as_str()), Some("pytest -k test_edge"));
        rec_bash(&mut cc4, "pytest -k test_edge", true, "1 passed", || {});
        assert!(cc4.st.failed_test_cmds.is_empty());

        // Bug 5: broadened crash signatures + no trailing `passed` short-circuit.
        for crash in [
            "TypeError: bad\n3 passed",
            "ValueError: invalid\n=== 1 passed in 0.01s ===",
            "AttributeError: none",
            "KeyError: 'k'",
            "RuntimeError: boom",
            "ZeroDivisionError: div",
            "IndexError: oob",
            "FileNotFoundError: nope",
            "thread 'main' panicked at src/lib.rs:9:1:\n1 passed",
            "panic: runtime error: nil pointer",
            "ReferenceError: x is not defined\n2 passed",
            "Uncaught Error: bad",
            "==42==ERROR: AddressSanitizer: heap-use-after-free",
            "Aborted (core dumped)",
            "Floating point exception (core dumped)",
        ] {
            assert!(has_unhandled_crash_output(crash), "crash missed: {crash:?}");
        }

        // Bug 6: outside-root real edit counts in has_ws_edit; clean verify skips SPEC_AUDIT_NOTE, zero-clean-verify revert triggers it.
        let outside = temp_ws("v11-out");
        let out_py = outside.join("sol.py");
        fs::write(&out_py, "print(1)\n").unwrap();
        let mut cc6 = ClosingCheck::new(&dir);
        cc6.st.executed_rounds = 5;
        rec_edit(&mut cc6, "write_file", &out_py.to_string_lossy(), None, "ok");
        rec_bash(&mut cc6, "python3 /app/check.py", true, "ok", || {});
        assert!(cc6.has_ws_edit());
        assert_eq!(cc6.note_if_due_with_env(5, 20, false, None), None);
        fs::write(&out_py, "print(2)\n").unwrap();
        rec_edit(&mut cc6, "edit_file", &out_py.to_string_lossy(), None, "ok");
        fs::write(&out_py, "print(1)\n").unwrap();
        rec_edit(&mut cc6, "edit_file", &out_py.to_string_lossy(), None, "ok");
        assert_eq!(cc6.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        let _ = fs::remove_dir_all(&outside);

        // Bug 7: post_spec_audit_turns >= 1 triggers CLEAN_PASS_CONVERGE_NOTE immediately after the 1 audit check passes with no edits.
        let mut cc7 = ClosingCheck::new(&dir);
        cc7.st.executed_rounds = 5;
        fs::write(&app, "x = 7\n").unwrap();
        rec_edit(&mut cc7, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc7, "python3 app.py", true, "ok", || {});
        fs::write(&app, "x = 8\n").unwrap();
        rec_edit(&mut cc7, "edit_file", "app.py", None, "ok");
        fs::write(&app, "x = 7\n").unwrap();
        rec_edit(&mut cc7, "edit_file", "app.py", None, "ok");
        assert_eq!(cc7.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        cc7.end_round(true);
        cc7.observe_round(&[mk_tc("bash", serde_json::json!({"command": "python3 -c 'print(1)'"}))]);
        assert_eq!(cc7.take_loop_hint().as_deref(), Some(CLEAN_PASS_CONVERGE_NOTE));
        cc7.end_round(true);
        cc7.observe_round(&[mk_tc("bash", serde_json::json!({"command": "python3 -c 'print(2)'"}))]);
        assert_ne!(cc7.take_loop_hint().as_deref(), Some(CLEAN_PASS_CONVERGE_NOTE));
        // MICRO_STEP_NOTE and insp_streak both align at 3 (preserving 2-step read/bash recon).
        let mut ms = ClosingCheck::new(&dir);
        ms.st.executed_rounds = 3;
        for (i, tc) in [
            mk_tc("list_dir", serde_json::json!({"path": "."})),
            mk_tc("read_file", serde_json::json!({"path": "app.py"})),
            mk_tc("grep", serde_json::json!({"pattern": "x"})),
        ].into_iter().enumerate() {
            ms.end_round(true);
            ms.observe_round(&[tc]);
            let h = ms.take_loop_hint();
            if i < 2 { assert!(h.is_none()); } else { assert_eq!(h.as_deref(), Some(MICRO_STEP_NOTE)); }
        }

        // Post-audit failure (silent exit-1, failed edit, masked crash, or unpaid test debt) suppresses CLEAN_PASS_CONVERGE_NOTE.
        let mut cc7f = ClosingCheck::new(&dir);
        cc7f.st.executed_rounds = 5;
        fs::write(&app, "x = 9\n").unwrap();
        rec_edit(&mut cc7f, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc7f, "python3 app.py", true, "ok", || {});
        fs::write(&app, "x = 10\n").unwrap();
        rec_edit(&mut cc7f, "edit_file", "app.py", None, "ok");
        fs::write(&app, "x = 9\n").unwrap();
        rec_edit(&mut cc7f, "edit_file", "app.py", None, "ok");
        assert_eq!(cc7f.note_if_due_with_env(5, 20, false, None).as_deref(), Some(SPEC_AUDIT_NOTE));
        for _ in 0..2 {
            cc7f.end_round(true);
            cc7f.observe_round(&[mk_tc("bash", serde_json::json!({"command": "python3 -c 'print(1)'"}))]);
        }
        rec_bash(&mut cc7f, "pip install pkg", false, "Error: exit code 1", || {});
        cc7f.end_round(true);
        cc7f.observe_round(&[mk_tc("bash", serde_json::json!({"command": "pip install pkg"}))]);
        assert_ne!(cc7f.take_loop_hint().as_deref(), Some(CLEAN_PASS_CONVERGE_NOTE));

        let mut ins2 = ClosingCheck::new(&dir);
        ins2.st.executed_rounds = 3;
        for (i, cmd) in ["ls -la", "wc -l app.py", "stat app.py"].into_iter().enumerate() {
            ins2.end_round(true);
            ins2.observe_round(&[mk_tc("bash", serde_json::json!({"command": cmd}))]);
            let h = ins2.take_loop_hint();
            if i < 2 { assert!(h.is_none()); }
            else { assert!(h.unwrap().contains("3 consecutive single-command bash inspection calls")); }
        }

        // Blind-Challenger H7 / M3.3 / M3.4 / L2 regressions:
        assert!(!is_pure_file_write_cmd("awk -vi=1 '$1==i' app.py"));
        assert!(!has_unhandled_crash_output("==== test session starts ====\ncollected 12 items\nValueError: expected in test\n=== 12 passed in 0.42s ==="));
        assert!(!has_unhandled_crash_output("panic: recovered\nok  \tpkg/foo\t0.12s"));
        assert_eq!(test_runner_kind("cargo test -- --test-threads 1"), Some(("cargo test", false)));
        assert_eq!(test_runner_kind("go test -timeout 60s -count 1 ./..."), Some(("go test", false)));
        assert_eq!(test_runner_kind("timeout 120 pytest"), Some(("pytest", false)));
        assert_eq!(test_runner_kind("uv run pytest tests/unit/"), Some(("pytest", true)));
        let mut debt_cc = ClosingCheck::new(&dir);
        debt_cc.observe_test_cmd("pytest tests/test_a.py", false, false, false);
        debt_cc.observe_test_cmd("pytest tests/test_b.py", true, true, true);
        assert!(!debt_cc.st.failed_test_cmds.is_empty(), "unrelated narrow pass must not wipe test_a debt");
        assert!(!debt_cc.st.had_full_suite_pass, "narrow test pass must not skip SPEC_AUDIT_NOTE");
        debt_cc.observe_test_cmd("pytest tests/test_a.py", true, true, true);
        assert!(debt_cc.st.failed_test_cmds.is_empty() && !debt_cc.st.had_full_suite_pass);
        // Compile-only / list-only runs must NOT clear unpaid test failures or set had_full_suite_pass.
        debt_cc.observe_test_cmd("cargo test", false, false, false);
        for dry in ["cargo test --no-run", "cargo test -- --list", "pytest --collect-only", "go test -c ./...", "ctest -N"] {
            assert_eq!(test_runner_kind(dry), None, "compile/list-only must not match runner: {dry}");
            debt_cc.observe_test_cmd(dry, true, true, true);
            assert!(!debt_cc.st.failed_test_cmds.is_empty() && !debt_cc.st.had_full_suite_pass, "compile/list-only `{dry}` falsely cleared debt");
        }
        debt_cc.observe_test_cmd("cargo test", true, true, false);
        assert!(!debt_cc.st.had_full_suite_pass, "unverified edit during test must not set had_full_suite_pass");
        debt_cc.observe_test_cmd("cargo test", true, true, true);
        assert!(debt_cc.st.failed_test_cmds.is_empty() && debt_cc.st.had_full_suite_pass);
        // Full repo suite pass skips SPEC_AUDIT_NOTE; subsequent edit + 1 clean ad-hoc verify also skips SPEC_AUDIT_NOTE,
        // while a zero-clean-verify revert triggers it once.
        let suite_f = dir.join("suite.rs");
        fs::write(&suite_f, "fn v1() {}\n").unwrap();
        let mut scc = ClosingCheck::new(&dir);
        scc.record("edit_file", &serde_json::json!({"path": "suite.rs"}), true, true, "ok", None);
        scc.record("bash", &serde_json::json!({"command": "cargo test"}), true, true, "test result: ok.", None);
        scc.st.executed_rounds = 6;
        assert!(scc.note_if_due_with_env(6, 20, false, None).is_none(), "clean full suite pass must skip SPEC_AUDIT_NOTE");
        scc.record("edit_file", &serde_json::json!({"path": "suite.rs"}), true, true, "ok", None);
        scc.record("bash", &serde_json::json!({"command": "python3 check.py"}), true, true, "ok", None);
        assert_eq!(scc.note_if_due_with_env(8, 20, false, None), None, "1 clean verify must suppress redundant SPEC_AUDIT_NOTE");
        // L2: is_spec_audited resets on subsequent workspace edit cycle.
        assert!(cc7.is_spec_audited());
        cc7.advance_edit_cycle(true);
        assert!(!cc7.is_spec_audited());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apex_v12_fast_git_snap_dirty_cache_and_turn_tax_reform() {
        // 1. Non-git ClosingCheck seeds last_ws from initial_files, updates incrementally on edit_file/write_file,
        //    and caches is_dirty() until record/mark_verified/invalidate_ws_cache.
        let dir = temp_ws("v12-nongit");
        let app = dir.join("app.py");
        fs::write(&app, "x = 1\n").unwrap();
        let mut ncc = ClosingCheck::new(&dir);
        assert!(ncc.st.last_ws.is_some(), "non-git ClosingCheck must seed last_ws from initial_files");
        fs::write(&app, "x = 2\n").unwrap();
        rec_edit(&mut ncc, "edit_file", "app.py", None, "ok");
        assert!(ncc.st.last_ws.is_some(), "edit_file must incrementally update last_ws instead of wiping it");
        assert!(ncc.is_dirty());
        assert_eq!(ncc.st.dirty_cache.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(ncc.is_dirty(), "memoized dirty read");
        rec_bash(&mut ncc, "python3 app.py", true, "ok", || {});
        assert!(!ncc.is_dirty());
        assert_eq!(ncc.st.dirty_cache.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(ncc.st.last_ws.is_some(), "post_ws retained after bash when not capped");
        ncc.invalidate_ws_cache();
        assert!(ncc.st.last_ws.is_none());
        assert_eq!(ncc.st.dirty_cache.load(std::sync::atomic::Ordering::Relaxed), 0);

        // 2. UNVERIFIED_EDIT_NOTE never double-fires on verification artifacts (.json, .xml, .log, .txt) or scratch writes.
        let mut vcc = ClosingCheck::new(&dir);
        vcc.st.executed_rounds = 4;
        fs::write(&app, "x = 3\n").unwrap();
        rec_edit(&mut vcc, "edit_file", "app.py", None, "ok");
        assert_eq!(vcc.note_if_due_with_env(4, 20, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));
        let cyc_before = vcc.st.edit_cycle;
        // Verification bash writes non-code report.json + junit.xml -> must NOT bump edit_cycle or double-fire UNVERIFIED_EDIT_NOTE.
        rec_bash(&mut vcc, "python3 -m pytest --junitxml=junit.xml", true, "2 passed", || {
            fs::write(dir.join("report.json"), "{\"ok\":true}\n").unwrap();
            fs::write(dir.join("junit.xml"), "<testsuite/>\n").unwrap();
        });
        assert_eq!(vcc.st.edit_cycle, cyc_before, "verification artifacts must not re-bump edit_cycle");
        assert!(!vcc.is_dirty(), "clean verification producing only artifacts must mark verified");
        assert!(vcc.st.had_full_suite_pass, "full pytest pass with artifacts must set had_full_suite_pass");
        assert_eq!(vcc.note_if_due_with_env(5, 20, false, None), None, "must not re-fire UNVERIFIED_EDIT_NOTE or SPEC_AUDIT_NOTE");

        // 3. Broadened had_full_suite_pass skips SPEC_AUDIT_NOTE for all common full-suite runners & && chains.
        for full_cmd in [
            "python -m pytest",
            "python -m pytest -q --timeout 30",
            "python3 -m unittest",
            "python3 -m unittest discover -s tests",
            "pnpm exec mocha",
            "pnpm exec mocha --timeout 5000",
            "pnpm exec vitest run",
            "pnpm exec jest --runInBand",
            "npm test",
            "cargo test -q",
            "cargo test && cargo clippy",
            "go test -timeout 60s ./...",
            "make test",
            "make check",
            "openmax --check",
            "openmax --check --run-examples",
            "python -m pytest -q && openmax --check",
        ] {
            let mut scc = ClosingCheck::new(&dir);
            scc.st.executed_rounds = 6;
            fs::write(&app, format!("x = '{}'\n", full_cmd)).unwrap();
            rec_edit(&mut scc, "edit_file", "app.py", None, "ok");
            rec_bash(&mut scc, full_cmd, true, "ok", || {});
            assert!(scc.st.had_full_suite_pass, "expected had_full_suite_pass for `{full_cmd}`");
            assert_eq!(scc.note_if_due_with_env(6, 20, false, None), None, "SPEC_AUDIT_NOTE should skip after `{full_cmd}`");
        }
        // Negative: narrow runs or post-test mutations must NOT set had_full_suite_pass.
        for narrow_cmd in [
            "python -m pytest -k test_one",
            "python3 -m unittest tests.test_mod",
            "pnpm exec vitest run src/foo.test.ts",
            "pnpm exec jest src/foo.test.ts",
            "pnpm exec mocha test/foo.spec.js",
            "openmax --check --stdio",
        ] {
            let mut scc = ClosingCheck::new(&dir);
            scc.observe_test_cmd(narrow_cmd, true, true, true);
            assert!(!scc.st.had_full_suite_pass, "must NOT set had_full_suite_pass for `{narrow_cmd}`");
        }

        // 4. LONG_BASH_PACE_NOTE is suppressed once s.spec_audited is true.
        let mut lcc = ClosingCheck::new(&dir);
        lcc.st.spec_audited = true;
        lcc.observe_bash_time(std::time::Duration::from_secs(300), "timed out after 300s");
        lcc.observe_bash_time(std::time::Duration::from_secs(300), "timed out after 300s");
        assert_eq!(lcc.take_loop_hint(), None, "LONG_BASH_PACE_NOTE must be suppressed after spec_audited");

        // 5. Pure-Rust .git/index v2/v3 fast-path parity & fallback tests.
        #[cfg(unix)]
        {
            let repo = temp_ws("v12-gitfast");
            let git = |a: &[&str]| {
                std::process::Command::new("git")
                    .current_dir(&repo)
                    .args(a)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .output()
                    .unwrap()
            };
            assert!(git(&["init", "-q"]).status.success());
            fs::write(repo.join(".gitignore"), "*.ignored\n").unwrap();
            fs::write(repo.join("tracked.py"), "v = 1\n").unwrap();
            assert!(git(&["add", "."]).status.success() && git(&["commit", "-q", "-m", "init"]).status.success());
            let canon = fs::canonicalize(&repo).unwrap();
            let tracked = Stamps::new();
            let mut fast = Stamps::new();
            assert!(fast_git_snap(&canon, &tracked, &mut fast), "v2 git repo must use pure-Rust fast-path");
            // Create untracked + ignored + modify tracked.
            fs::write(repo.join("new.py"), "n = 1\n").unwrap();
            fs::write(repo.join("skip.ignored"), "ignored\n").unwrap();
            fs::write(repo.join("tracked.py"), "v = 22222\n").unwrap();
            let mut fast2 = Stamps::new();
            assert!(fast_git_snap(&canon, &tracked, &mut fast2));
            assert!(fast2.contains_key(&canon.join("tracked.py")), "modified tracked file must be detected");
            assert!(fast2.contains_key(&canon.join("new.py")), "untracked file must be detected");
            assert!(!fast2.contains_key(&canon.join("skip.ignored")), "gitignored file must be excluded");
            // Submodules (.gitmodules) triggers clean fallback (returns false).
            fs::write(repo.join(".gitmodules"), "").unwrap();
            let mut fb = Stamps::new();
            assert!(!fast_git_snap(&canon, &tracked, &mut fb), ".gitmodules must fall back to git status");
            fs::remove_file(repo.join(".gitmodules")).unwrap();
            // Sparse checkout triggers clean fallback.
            let sp = repo.join(".git/info/sparse-checkout");
            fs::write(&sp, "tracked.py\n").unwrap();
            assert!(!fast_git_snap(&canon, &tracked, &mut fb), "sparse-checkout must fall back to git status");
            fs::remove_file(&sp).unwrap();
            // Index v4 triggers clean fallback.
            assert!(git(&["update-index", "--index-version", "4"]).status.success());
            assert!(!fast_git_snap(&canon, &tracked, &mut fb), "index v4 must fall back to git status");
            let _ = fs::remove_dir_all(&repo);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apex_v12_2_closing_check_four_bug_fixes() {
        let dir = temp_ws("v12-2-cc");
        let app = dir.join("app.py");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::create_dir_all(dir.join("notes")).unwrap();
        fs::write(&app, "x = 1\n").unwrap();
        fs::write(dir.join("out/base.txt"), "base\n").unwrap();

        // Bug 1: bash-created temp file deleted later by bash does NOT dirty, bump edit_cycle, or leave stale post_ws;
        // pre-existing files (rm out/base.txt) and write_file/edit_file targets ARE still flagged!
        let mut cc1 = ClosingCheck::new(&dir);
        cc1.st.executed_rounds = 4;
        fs::write(&app, "x = 2\n").unwrap();
        rec_edit(&mut cc1, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc1, "python3 app.py", true, "ok", || {});
        assert!(!cc1.is_dirty());
        let tmp_f = dir.join("notes/hello.txt");
        assert!(rec_bash(&mut cc1, "echo hi > notes/hello.txt", true, "", || fs::write(&tmp_f, "hi\n").unwrap()));
        let cyc_before = cc1.st.edit_cycle;
        let tmp_canon = fs::canonicalize(&tmp_f).unwrap();
        assert!(cc1.st.mutated.contains_key(&tmp_canon) && !cc1.st.tool_edited.contains(&tmp_canon));
        let rm_chg = rec_bash(&mut cc1, "rm notes/hello.txt", true, "", || fs::remove_file(&tmp_f).unwrap());
        assert!(!rm_chg, "deleting bash-created temp file must not report changed");
        assert_eq!(cc1.st.edit_cycle, cyc_before, "deleting bash-created temp file must not bump edit_cycle");
        assert!(!cc1.st.mutated.contains_key(&tmp_canon) && !cc1.st.verified.contains_key(&tmp_canon));
        assert!(cc1.st.last_ws.as_ref().is_some_and(|w| !w.contains_key(&tmp_canon)));
        assert!(!cc1.is_dirty(), "deleting bash-created temp file must leave workspace clean");
        // Deleting a pre-existing file (out/base.txt) MUST still be flagged!
        let pre_rm = rec_bash(&mut cc1, "rm out/base.txt", true, "", || fs::remove_file(dir.join("out/base.txt")).unwrap());
        assert!(pre_rm && cc1.is_dirty() && cc1.st.edit_cycle > cyc_before, "rm out/base.txt must still be flagged");
        rec_bash(&mut cc1, "python3 app.py", true, "ok", || {});
        assert!(!cc1.is_dirty());
        // Deleting a write_file target MUST still be flagged!
        let wf = dir.join("notes/written.txt");
        fs::write(&wf, "saved\n").unwrap();
        rec_edit(&mut cc1, "write_file", "notes/written.txt", None, "ok");
        rec_bash(&mut cc1, "python3 app.py", true, "ok", || {});
        assert!(!cc1.is_dirty());
        let cyc_wf = cc1.st.edit_cycle;
        let wf_rm = rec_bash(&mut cc1, "rm notes/written.txt", true, "", || fs::remove_file(&wf).unwrap());
        assert!(wf_rm && cc1.is_dirty() && cc1.st.edit_cycle > cyc_wf, "deleting write_file target must still be flagged");

        // Bug 2: verify_exit_probe unmasks output-verified probes, rejects unsafe/masked probes,
        // and converts non-zero probe matches into explicit test failures!
        assert!(is_masked_verify_cmd("pytest; echo EXIT=$?"), "is_masked_verify_cmd must remain untouched");
        assert_eq!(verify_exit_probe("pytest; echo EXIT=$?", "2 passed\nEXIT=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; echo \"EXIT: $?\"", "EXIT: 0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; echo EXIT: $?", "EXIT: 0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; printf 'EXIT=%d\\n' $?", "EXIT=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest | tail -20; echo EXIT=${PIPESTATUS[0]}", "ok\nEXIT=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest | tail -20; rc=${PIPESTATUS[0]}; echo RC=${rc}", "RC=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; rc=$?; ls -la; echo RC=$rc", "RC=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; echo rc=$?", "src=1\nrc=0\n", false), Some(true));
        assert_eq!(verify_exit_probe("pytest; echo EXIT=$?", "1 failed\nEXIT=1\n", false), Some(false));
        assert_eq!(verify_exit_probe("pytest; echo EXIT=$?", "EXIT=0\nEXIT=1\n", false), Some(false));
        assert_eq!(verify_exit_probe("pytest | tail -20; echo EXIT=${PIPESTATUS[0]}", "EXIT=2\n", false), Some(false));
        assert_eq!(verify_exit_probe("pytest; printf 'EXIT=%d\\n' $?", "EXIT=1\n", false), Some(false));
        for (cmd, out, tr) in [
            ("pytest; echo ok", "ok\n", false),
            ("pytest; echo $?", "0\n", false),
            ("pytest; echo 'EXIT=$?'", "EXIT=0\n", false),
            ("pytest; echo EXIT=$?", "EXIT=0\n", true),
            ("pytest; echo EXIT=$?", "Traceback (most recent call last):\nRuntimeError: x\nEXIT=0\n", false),
            ("pytest || true; echo EXIT=$?", "EXIT=0\n", false),
            ("pytest || :; echo EXIT=$?", "EXIT=0\n", false),
            ("pytest & echo EXIT=$?", "EXIT=0\n", false),
            ("pytest 2>/dev/null; echo EXIT=$?", "EXIT=0\n", false),
            ("pytest | tail -20; echo EXIT=$?", "EXIT=0\n", false),
            ("pytest; rc=$?; rc=0; echo RC=$rc", "RC=0\n", false),
            ("cargo check; pytest; echo EXIT=$?", "EXIT=0\n", false),
        ] {
            assert_eq!(verify_exit_probe(cmd, out, tr), None, "must stay masked: {cmd} (tr={tr})");
        }
        let mut cc2 = ClosingCheck::new(&dir);
        cc2.st.executed_rounds = 5;
        fs::write(&app, "x = 3\n").unwrap();
        rec_edit(&mut cc2, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc2, "pytest; echo ok", true, "ok\n", || {});
        assert!(cc2.is_dirty(), "pytest; echo ok must stay masked/dirty");
        rec_bash(&mut cc2, "pytest; echo EXIT=$?", true, "1 failed\nEXIT=1\n", || {});
        assert!(cc2.is_dirty() && cc2.st.last_bash_failed && !cc2.st.failed_test_cmds.is_empty(), "EXIT=1 probe must record explicit test failure");
        rec_bash(&mut cc2, "pytest; echo EXIT=$?", true, "[middle of output truncated]\nEXIT=0\n", || {});
        assert!(cc2.is_dirty() && !cc2.st.failed_test_cmds.is_empty(), "truncated EXIT=0 output must stay masked");
        rec_bash(&mut cc2, "pytest; echo EXIT=$?", true, "3 passed\nEXIT=0\n", || {});
        assert!(!cc2.is_dirty() && !cc2.st.last_bash_failed && cc2.st.failed_test_cmds.is_empty() && cc2.st.had_full_suite_pass, "clean EXIT=0 probe must verify and clear test debt");

        // Bug 3: trailing read-only inspection stripping in trailing_v + non-setup prefix guard.
        for (cmd, want_clean) in [
            ("build && ./test && ls -l out", true),
            ("build && ./test && echo ok && sha256sum out/res.bin", true),
            ("build && ./test && cat out/res.bin | head -5", true),
            ("build && echo ok", false),
            ("build && ls -l out", false),
            ("cd /app && python3 gen.py", false),
            ("cd /app && export FOO=1 && set -e && python3 gen.py && ls -l out", false),
            ("build && ./test && echo ok > out/log.txt", false),
            ("build && ./test && echo $(touch out/x)", false),
        ] {
            let mut cc3 = ClosingCheck::new(&dir);
            cc3.st.executed_rounds = 4;
            let gen = dir.join("gen.py");
            rec_bash(&mut cc3, cmd, true, "ok", || fs::write(&gen, format!("# {cmd}\n")).unwrap());
            assert_eq!(!cc3.is_dirty(), want_clean, "trailing_v mismatch for `{cmd}`");
        }

        // Bug 4 (updated in Apex v13): >=1 clean non-trivial verify suppresses SPEC_AUDIT_NOTE; edit_cycle clears digests.
        let mut cc4 = ClosingCheck::new(&dir);
        cc4.st.executed_rounds = 6;
        fs::write(&app, "x = 4\n").unwrap();
        rec_edit(&mut cc4, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc4, "python3 check_a.py", true, "ok", || {});
        rec_bash(&mut cc4, "python3  check_a.py", true, "ok", || {});
        assert_eq!(cc4.st.clean_verify_digests.len(), 1, "whitespace-identical verify must dedup");
        assert_eq!(cc4.note_if_due_with_env(6, 20, false, None), None, "1 clean verify must suppress SPEC_AUDIT_NOTE");

        let mut cc4b = ClosingCheck::new(&dir);
        cc4b.st.executed_rounds = 6;
        fs::write(&app, "x = 5\n").unwrap();
        rec_edit(&mut cc4b, "edit_file", "app.py", None, "ok");
        rec_bash(&mut cc4b, "python3 check_a.py", true, "ok", || {});
        rec_bash(&mut cc4b, "python3 check_b.py", true, "ok", || {});
        assert_eq!(cc4b.st.clean_verify_digests.len(), 2);
        assert_eq!(cc4b.note_if_due_with_env(6, 20, false, None), None);
        // New edit clears clean_verify_digests; 1 clean verify suppresses SPEC_AUDIT_NOTE again!
        fs::write(&app, "x = 6\n").unwrap();
        rec_edit(&mut cc4b, "edit_file", "app.py", None, "ok");
        assert!(cc4b.st.clean_verify_digests.is_empty());
        rec_bash(&mut cc4b, "python3 check_a.py", true, "ok", || {});
        assert_eq!(cc4b.note_if_due_with_env(7, 20, false, None), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apex_v13_zero_fp_closing_check_regressions() {
        let dir = temp_ws("v13-zero-fp");

        // Bug A.1: write_file("steal.py") -> bash("python3 steal.py") creating stolen_A1.npy
        // MUST mark verified (even though was_dirty==true!) and record clean_verify_digests (no SPEC_AUDIT_NOTE).
        let steal_py = dir.join("steal.py");
        fs::write(&steal_py, "print('stealing')\n").unwrap();
        let mut cc_a = ClosingCheck::new(&dir);
        cc_a.st.executed_rounds = 6;
        rec_edit(&mut cc_a, "write_file", "steal.py", None, "wrote steal.py");
        assert!(cc_a.is_dirty());
        rec_bash(&mut cc_a, "python3 steal.py", true, "done", || {
            fs::write(dir.join("stolen_A1.npy"), b"\x93NUMPY").unwrap();
        });
        assert!(!cc_a.is_dirty(), "steal.py creating stolen_A1.npy must mark verified");
        assert_eq!(cc_a.st.clean_verify_digests.len(), 1, "artifact-emitting clean verify must record digest");
        assert_eq!(cc_a.note_if_due_with_env(6, 20, false, None), None);

        // Bug A.2: sqlite3 creating/updating .gcda coverage data right after write_file MUST mark verified!
        let sql_c = dir.join("query.c");
        fs::write(&sql_c, "int main(){return 0;}\n").unwrap();
        let mut cc_gcda = ClosingCheck::new(&dir);
        cc_gcda.st.executed_rounds = 6;
        rec_edit(&mut cc_gcda, "write_file", "query.c", None, "wrote query.c");
        assert!(cc_gcda.is_dirty());
        // Tracked/existing .gcda updated in chg + new untracked .gcda both clear dirty cleanly!
        let gcda = dir.join("sqlite3.gcda");
        fs::write(&gcda, b"old").unwrap();
        cc_gcda.st.mutated.insert(fs::canonicalize(&gcda).unwrap(), file_stamp(&gcda, true));
        rec_bash(&mut cc_gcda, "sqlite3 :memory: 'SELECT 1;'", true, "1\n", || {
            fs::write(&gcda, b"updated-gcda").unwrap();
            fs::write(dir.join("new.gcda"), b"new-gcda").unwrap();
        });
        assert!(!cc_gcda.is_dirty(), "sqlite3 updating .gcda must mark verified");
        assert_eq!(cc_gcda.st.clean_verify_digests.len(), 1);
        assert_eq!(cc_gcda.note_if_due_with_env(6, 20, false, None), None);

        // Bug A.3: pure redirect write (`echo ok > result.txt`) right after write_file MUST stay dirty!
        let mut cc_pr = ClosingCheck::new(&dir);
        cc_pr.st.executed_rounds = 6;
        fs::write(&steal_py, "print('v2')\n").unwrap();
        rec_edit(&mut cc_pr, "write_file", "steal.py", None, "wrote steal.py");
        rec_bash(&mut cc_pr, "echo ok > result.txt", true, "", || {
            fs::write(dir.join("result.txt"), "ok\n").unwrap();
        });
        assert!(cc_pr.is_dirty(), "echo ok > result.txt must NOT mark code verified");
        assert_eq!(cc_pr.note_if_due_with_env(6, 20, false, None).as_deref(), Some(UNVERIFIED_EDIT_NOTE));

        // Bug A.4: mutating a tool_edited artifact (e.g. write_file("notes.txt") then bash overwrites notes.txt) stays dirty!
        let notes = dir.join("notes.txt");
        fs::write(&notes, "v1\n").unwrap();
        let mut cc_te = ClosingCheck::new(&dir);
        cc_te.st.executed_rounds = 6;
        rec_edit(&mut cc_te, "write_file", "notes.txt", None, "wrote notes.txt");
        rec_bash(&mut cc_te, "python3 steal.py", true, "ok", || {
            fs::write(&notes, "v2\n").unwrap();
        });
        assert!(cc_te.is_dirty(), "bash modifying a tool_edited .txt file must NOT auto-verify as artifact");

        // Bug B.1: `cat > s.py && python3 s.py > out.txt && cat out.txt` (write + run > artifact + inspect) MUST verify!
        let mut cc_b1 = ClosingCheck::new(&dir);
        cc_b1.st.executed_rounds = 6;
        rec_bash(&mut cc_b1, "cat > s.py && python3 s.py > out.txt && cat out.txt", true, "42\n", || {
            fs::write(dir.join("s.py"), "print(42)\n").unwrap();
            fs::write(dir.join("out.txt"), "42\n").unwrap();
        });
        assert!(!cc_b1.is_dirty(), "cat > s.py && python3 s.py > out.txt && cat out.txt must count as verified");
        assert_eq!(cc_b1.st.clean_verify_digests.len(), 1);
        assert_eq!(cc_b1.note_if_due_with_env(6, 20, false, None), None);

        // Bug B.2: write_file("solution.py") then `python3 solution.py > output.txt && cat output.txt` MUST verify!
        let sol = dir.join("solution.py");
        fs::write(&sol, "print(99)\n").unwrap();
        let mut cc_b2 = ClosingCheck::new(&dir);
        cc_b2.st.executed_rounds = 6;
        rec_edit(&mut cc_b2, "write_file", "solution.py", None, "wrote solution.py");
        rec_bash(&mut cc_b2, "python3 solution.py > output.txt && cat output.txt", true, "99\n", || {
            fs::write(dir.join("output.txt"), "99\n").unwrap();
        });
        assert!(!cc_b2.is_dirty(), "python3 solution.py > output.txt && cat output.txt must count as verified");
        assert_eq!(cc_b2.st.clean_verify_digests.len(), 1);
        assert_eq!(cc_b2.note_if_due_with_env(6, 20, false, None), None);

        // Bug B.3 (negative): redirecting to CODE file (`s2.py`) or pure write (`echo ok > out.txt`) MUST stay dirty!
        let mut cc_b3 = ClosingCheck::new(&dir);
        cc_b3.st.executed_rounds = 6;
        rec_bash(&mut cc_b3, "cat > s.py && python3 s.py > s2.py && cat s2.py", true, "x=1\n", || {
            fs::write(dir.join("s.py"), "print('x=1')\n").unwrap();
            fs::write(dir.join("s2.py"), "x=1\n").unwrap();
        });
        assert!(cc_b3.is_dirty(), "redirecting to code file s2.py must stay dirty");

        // Bug C: 1 clean verify suppresses SPEC_AUDIT_NOTE; UNVERIFIED_EDIT_NOTE does not cascade SPEC_AUDIT_NOTE;
        // single-pass parse_porcelain_z reports staged vs untracked cleanly.
        let mut cc_c = ClosingCheck::new(&dir);
        cc_c.st.executed_rounds = 6;
        fs::write(&sol, "print(100)\n").unwrap();
        rec_edit(&mut cc_c, "write_file", "solution.py", None, "ok");
        rec_bash(&mut cc_c, "python3 solution.py", true, "100\n", || {});
        assert_eq!(cc_c.st.clean_verify_digests.len(), 1);
        assert_eq!(cc_c.note_if_due_with_env(6, 20, false, None), None, "1 clean verify must suppress SPEC_AUDIT_NOTE");

        // H6: compile-only command producing ELF/.o must stay dirty; `gcc && ./app` verifies; `echo > a && python3 -V > b` stays dirty.
        let main_c = dir.join("main.c");
        fs::write(&main_c, "int main(){return 0;}\n").unwrap();
        let mut cc_h6 = ClosingCheck::new(&dir);
        cc_h6.st.executed_rounds = 6;
        rec_edit(&mut cc_h6, "write_file", "main.c", None, "ok");
        rec_bash(&mut cc_h6, "gcc main.c -o app", true, "", || { fs::write(dir.join("app"), b"\x7fELF\x02\x01\x01\x00").unwrap(); });
        assert!(cc_h6.is_dirty(), "H6: compile-only gcc emitting ELF binary must stay dirty");
        rec_bash(&mut cc_h6, "echo fake > out.txt && python3 -V > ver.txt", true, "", || {
            fs::write(dir.join("out.txt"), "fake\n").unwrap();
            fs::write(dir.join("ver.txt"), "Python 3\n").unwrap();
        });
        assert!(cc_h6.is_dirty(), "H6: pure redirect segment chained with artifact redirect must stay dirty");
        rec_bash(&mut cc_h6, "gcc main.c -o app && ./app", true, "ok\n", || { fs::write(dir.join("app"), b"\x7fELF\x02\x01\x01\x01").unwrap(); });
        assert!(!cc_h6.is_dirty(), "H6: compile && run must mark verified");

        let (paths, staged) = parse_porcelain_z("M  staged.rs\0?? new.txt\0R  new_name.rs\0old_name.rs\0", &dir);
        assert!(staged && paths == vec![dir.join("staged.rs"), dir.join("new.txt"), dir.join("new_name.rs")]);
        let (paths2, staged2) = parse_porcelain_z(" M unstaged.rs\0?? u.txt\0", &dir);
        assert!(!staged2 && paths2 == vec![dir.join("unstaged.rs"), dir.join("u.txt")]);

        let _ = fs::remove_dir_all(&dir);
    }
}
