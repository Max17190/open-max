use crate::lock;
use crate::state::Core;
use crate::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
pub const UNTITLED: &str = "New session";
pub const PERSISTED_STALE: usize = usize::MAX;
const EVENTS_BATCH: usize = 64 * 1024;
const EVENTS_FORMAT: &str = "openmax-events/1";
const EVENTS_HEADER: &str = "{\"format\":\"openmax-events/1\"}\n";
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub project: String,
    pub title: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_points: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkedFrom>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_ends: Option<Vec<u64>>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkedFrom {
    pub parent_id: String,
    pub message_index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
}
fn root_of(m: &SessionMeta) -> &str {
    m.forked_from.as_ref().map_or(m.id.as_str(), |f| {
        f.root_id.as_deref().unwrap_or(&f.parent_id)
    })
}
pub(crate) struct SessionOwner {
    _file: FileLock,
    detach: bool,
}
pub fn attach(core: &Core, id: &str) -> Result<(), String> {
    claim_session(core, id, true, true)
}
pub(crate) fn ensure_owned(core: &Core, id: &str) -> Result<(), String> {
    claim_session(core, id, true, false)
}
fn require_owned(core: &Core, id: &str) -> bool {
    ensure_owned(core, id)
        .map_err(|message| core.send_agent(id, AgentEvent::Error { message }))
        .is_ok()
}
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}
fn check_session_id(id: &str) -> Result<(), String> {
    valid_session_id(id)
        .then_some(())
        .ok_or_else(|| format!("invalid session id: {}", crate::text::one_line(id)))
}
fn open_session_opts(opts: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    let _ = opts;
}
pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    open_session_opts(&mut opts);
    let f = opts.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(f)
}
fn read_session_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = open_regular_nofollow(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}
fn read_session_string(path: &Path) -> io::Result<String> {
    let bytes = read_session_bytes(path)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}
#[cfg(unix)]
fn tighten_dir_private(dir: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let Ok(meta) = fs::symlink_metadata(dir) else { return };
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || (meta.mode() & 0o077) == 0 || meta.uid() != euid {
        return;
    }
    let Ok(f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
    else {
        return;
    };
    if let Ok(fm) = f.metadata() {
        if fm.file_type().is_dir() && fm.uid() == euid && (fm.mode() & 0o077) != 0 {
            let _ = f.set_permissions(fs::Permissions::from_mode(fm.mode() & 0o700));
        }
    }
}
#[cfg(unix)]
fn tighten_file_private(file: &File, meta: &fs::Metadata) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if meta.is_file()
        && (meta.mode() & 0o077) != 0
        && meta.uid() == unsafe { libc::geteuid() }
    {
        let _ = file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o600));
    }
}
#[cfg(not(unix))]
fn tighten_file_private(_: &File, _: &fs::Metadata) {}
pub(crate) fn create_dir_private(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    #[cfg(unix)]
    tighten_dir_private(dir);
    Ok(())
}
fn open_lock_file(p: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    open_session_opts(&mut opts);
    let f = opts.open(p)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    tighten_file_private(&f, &meta);
    Ok(f)
}
fn lock_wait(p: &Path) -> Result<FileLock, String> {
    let f = open_lock_file(p).map_err(|e| format!("cannot open {}: {e}", p.display()))?;
    FileLock::wait(f).map_err(|e| format!("cannot lock {}: {e}", p.display()))
}
fn check_transcript(
    core: &Core,
    memo: &mut StoreMemo,
    id: &str,
    force: bool,
) -> Result<(), String> {
    let path = session_file(core, id, "messages.json");
    let seen = stamp(&path);
    if force || seen.is_none() || memo.transcripts.get(id).map(|t| t.stamp) != seen {
        let clean = scan_transcript(&path, false)?.is_some_and(|(_, nl)| nl);
        if let Some(stamp) = seen {
            memo.transcripts.insert(
                id.into(),
                TranscriptState {
                    stamp,
                    clean,
                    ours: false,
                    file: None,
                },
            );
        } else {
            memo.transcripts.remove(id);
        }
    }
    Ok(())
}
fn claim_session(core: &Core, id: &str, validate: bool, reactivate: bool) -> Result<(), String> {
    check_session_id(id)?;
    let mut owners = lock(&core.session_owners);
    if let Some(o) = owners.get_mut(id) {
        if reactivate {
            let (mut memo, _fl) = lock_store(core)?;
            check_transcript(core, &mut memo, id, false)?;
            o.detach = false;
        }
        return Ok(());
    }
    let (mut memo, _fl) = lock_store(core)?;
    if memo.removed.contains(id) {
        return if reactivate {
            Err(format!("session {id} was deleted"))
        } else {
            Ok(())
        };
    }
    let path = session_file(core, id, "lock");
    let f = open_lock_file(&path)
        .map_err(|e| format!("cannot open session lock {}: {e}", path.display()))?;
    let file = FileLock::try_take(f).map_err(|e| match e {
        fs::TryLockError::WouldBlock => format!("session {id} is already open in another process; close it there or start a new session"),
        fs::TryLockError::Error(e) => format!("cannot lock session {id}: {e}"),
    })?;
    if validate {
        check_transcript(core, &mut memo, id, true)?;
    }
    if let Some(m) = read_index(core)
        .ok()
        .flatten()
        .unwrap_or_default()
        .iter()
        .find(|m| m.id == id)
    {
        memo.listed.insert(id.into(), root_of(m).into());
        lock(&core.event_log).pending.entry(id.into()).or_default();
    }
    owners.insert(
        id.into(),
        SessionOwner {
            _file: file,
            detach: false,
        },
    );
    Ok(())
}
struct TranscriptState {
    stamp: Stamp,
    clean: bool,
    ours: bool,
    file: Option<File>,
}
#[derive(Default)]
pub(crate) struct StoreMemo {
    listed: HashMap<String, String>,
    removed: HashSet<String>,
    transcripts: HashMap<String, TranscriptState>,
    usage: HashMap<String, (Stamp, File)>,
    manifests: HashMap<String, Vec<u8>>,
}
impl StoreMemo {
    fn evict(&mut self, id: &str) {
        self.listed.remove(id);
        self.transcripts.remove(id);
        self.usage.remove(id);
    }
}
#[derive(Default)]
struct EventBuf {
    lines: Vec<u8>,
    stamp: Option<Stamp>,
    file: Option<File>,
}
#[derive(Default)]
pub(crate) struct EventLog {
    pending: HashMap<String, EventBuf>,
}
pub(crate) fn record_event(log: &mut EventLog, core: &Core, envelope: &AgentEventEnvelope) {
    let Some(buf) = log.pending.get_mut(&envelope.session_id) else {
        return;
    };
    push_event(&mut buf.lines, envelope);
    if buf.lines.len() >= EVENTS_BATCH {
        write_events(core, &envelope.session_id, buf);
    }
}
pub(crate) fn record_receipts(
    core: &Core,
    id: &str,
    events: Vec<AgentEvent>,
) -> Vec<AgentEventEnvelope> {
    let rs: Vec<_> = events
        .into_iter()
        .map(|event| AgentEventEnvelope {
            session_id: id.into(),
            event,
        })
        .collect();
    if let Some(buf) = lock(&core.event_log).pending.get_mut(id) {
        rs.iter().for_each(|r| push_event(&mut buf.lines, r));
        write_events(core, id, buf);
    }
    rs
}
fn push_event(lines: &mut Vec<u8>, env: &AgentEventEnvelope) {
    let start = lines.len();
    if env.write_json_line(lines).is_ok() {
        lines.push(b'\n');
    } else {
        lines.truncate(start);
    }
}
fn write_events(core: &Core, id: &str, buf: &mut EventBuf) {
    if buf.lines.is_empty() || !valid_session_id(id) {
        buf.lines.clear();
        return;
    }
    let path = session_file(core, id, "events.jsonl");
    let mut clean = buf
        .stamp
        .is_some_and(|p| stamp(&path).is_some_and(|s| s == p && s.2 > 0));
    if !clean {
        buf.file = None;
    } else if let (Some(f), Some(p)) = (buf.file.as_mut(), buf.stamp) {
        if let Ok(st) = write_append_rollback(f, p.2, &buf.lines) {
            buf.stamp = st;
            buf.lines.clear();
            return;
        }
        buf.file = None;
        clean = false;
    }
    let res = append_records_open(&path, EVENTS_HEADER, &buf.lines, false, clean).or_else(|e| {
        if clean {
            append_records_open(&path, EVENTS_HEADER, &buf.lines, false, false)
        } else {
            Err(e)
        }
    });
    buf.lines.clear();
    (buf.stamp, buf.file) = match res {
        Ok((s, f, _)) => (s, Some(f)),
        Err(_) => (None, None),
    };
}
#[inline(always)]
fn scan_json_str(b: &[u8], mut i: usize) -> Option<usize> {
    let (start, mut high) = (i, 0u64);
    let has = |w: u64| w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080;
    while i < b.len() {
        while i + 8 <= b.len() {
            let x = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
            high |= x;
            let ctrl = !x & x.wrapping_sub(0x2020_2020_2020_2020) & 0x8080_8080_8080_8080;
            let hit = ctrl | has(x ^ 0x2222_2222_2222_2222) | has(x ^ 0x5c5c_5c5c_5c5c_5c5c);
            if hit == 0 {
                i += 8;
                continue;
            }
            i += (hit.trailing_zeros() >> 3) as usize;
            break;
        }
        match *b.get(i)? {
            b'"' => {
                let ok =
                    high & 0x8080_8080_8080_8080 == 0 || std::str::from_utf8(&b[start..i]).is_ok();
                return ok.then_some(i + 1);
            }
            b'\\' => {
                if !matches!(
                    b.get(i + 1),
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't')
                ) {
                    return None;
                }
                i += 2;
            }
            0x20..=0x7F => i += 1,
            0x80..=0xFF => {
                high |= 0x80;
                i += 1;
            }
            _ => return None,
        }
    }
    None
}
fn fast_json(b: &[u8], mut i: usize, d: u8) -> Option<usize> {
    match *b.get(i)? {
        b'"' => scan_json_str(b, i + 1),
        b'{' | b'[' if d < 64 => {
            let (obj, close) = (b[i] == b'{', b[i] + 2);
            i += 1;
            if *b.get(i)? == close {
                return Some(i + 1);
            }
            loop {
                if obj {
                    if *b.get(i)? != b'"' {
                        return None;
                    }
                    i = scan_json_str(b, i + 1)?;
                    if *b.get(i)? != b':' {
                        return None;
                    }
                    i += 1;
                }
                i = fast_json(b, i, d + 1)?;
                match *b.get(i)? {
                    b',' => i += 1,
                    c if c == close => return Some(i + 1),
                    _ => return None,
                }
            }
        }
        b't' if b[i..].starts_with(b"true") => Some(i + 4),
        b'f' if b[i..].starts_with(b"false") => Some(i + 5),
        b'n' if b[i..].starts_with(b"null") => Some(i + 4),
        c @ (b'-' | b'0'..=b'9') => {
            i += usize::from(c == b'-');
            let s = i;
            let eat = |j: &mut usize| {
                while b.get(*j).is_some_and(u8::is_ascii_digit) {
                    *j += 1;
                }
            };
            if *b.get(i)? == b'0' {
                i += 1;
                if b.get(i).is_some_and(u8::is_ascii_digit) {
                    return None;
                }
            } else if b[i].is_ascii_digit() {
                eat(&mut i);
            } else {
                return None;
            }
            if b.get(i) == Some(&b'.') {
                i += 1;
                let f = i;
                eat(&mut i);
                if i == f {
                    return None;
                }
            }
            (i - s <= 18 && !matches!(b.get(i), Some(b'e' | b'E'))).then_some(i)
        }
        _ => None,
    }
}
pub fn replay_events(path: &Path, out: &mut impl Write) -> Result<(), String> {
    let p = path.display();
    let rd = |e: io::Error| format!("cannot read {p}: {e}");
    let wr = |e: io::Error| format!("cannot write the replay: {e}");
    let mut r = io::BufReader::with_capacity(65_536, File::open(path).map_err(rd)?);
    let mut line = Vec::new();
    if r.fill_buf()
        .map_err(rd)?
        .starts_with(EVENTS_HEADER.as_bytes())
    {
        r.consume(EVENTS_HEADER.len());
    } else {
        r.read_until(b'\n', &mut line).map_err(rd)?;
        let hdr =
            serde_json::from_slice::<serde_json::Value>(line.strip_suffix(b"\n").unwrap_or(&line))
                .ok();
        match hdr.as_ref().and_then(|h| h["format"].as_str()) {
            Some(EVENTS_FORMAT) => {}
            Some(f) if f.starts_with("openmax-events/") => {
                return Err(format!(
                    "{p} is an event log in {f}; this build replays {EVENTS_FORMAT}"
                ))
            }
            _ => return Err(format!("{p} is not an openmax event log")),
        }
    }
    let slow_ok = |rec: &[u8]| {
        let t = rec.trim_ascii_start();
        t.first() == Some(&b'{')
            && std::str::from_utf8(t)
                .is_ok_and(|s| serde_json::from_str::<serde::de::IgnoredAny>(s).is_ok())
    };
    let mut num = 2usize;
    loop {
        let chunk = r.fill_buf().map_err(rd)?;
        if chunk.is_empty() {
            break;
        }
        if let Some(last_nl) = memchr::memrchr(b'\n', chunk) {
            let (end, mut pos) = (last_nl + 1, 0);
            while pos < end {
                let fast = (chunk[pos] == b'{')
                    .then(|| fast_json(&chunk[..end], pos, 0))
                    .flatten();
                if let Some(n) = fast.filter(|&n| chunk.get(n) == Some(&b'\n')) {
                    num += 1;
                    pos = n + 1;
                    continue;
                }
                let nl = pos + memchr::memchr(b'\n', &chunk[pos..end]).unwrap();
                if !slow_ok(&chunk[pos..nl]) {
                    if pos > 0 {
                        out.write_all(&chunk[..pos]).map_err(wr)?;
                    }
                    return Err(format!("{p} is damaged at line {num}"));
                }
                num += 1;
                pos = nl + 1;
            }
            out.write_all(&chunk[..end]).map_err(wr)?;
            r.consume(end);
        } else {
            line.clear();
            if r.read_until(b'\n', &mut line).map_err(rd)? == 0 {
                break;
            }
            let rec = line.strip_suffix(b"\n");
            if rec.is_none() && is_torn(&line) {
                break;
            }
            let rec = rec.unwrap_or(&line);
            if !slow_ok(rec) {
                return Err(format!("{p} is damaged at line {num}"));
            }
            num += 1;
            out.write_all(rec)
                .and_then(|()| out.write_all(b"\n"))
                .map_err(wr)?;
        }
    }
    out.flush().map_err(wr)
}
pub(crate) type Stamp = (u64, u64, u64, SystemTime, (i64, i64));
fn stamp_meta(m: &fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    let (dev, ino, chg) = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino(), (m.ctime(), m.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let (dev, ino, chg) = (0, 0, (0, 0));
    Some((dev, ino, m.len(), m.modified().ok()?, chg))
}
pub(crate) fn stamp(p: &Path) -> Option<Stamp> {
    stamp_meta(&fs::metadata(p).ok()?)
}
pub fn detach(core: &Core, id: &str) -> Result<(), String> {
    check_session_id(id)?;
    let mut state = core
        .sessions
        .try_lock()
        .map_err(|_| "session state is busy; try again")?;
    let (running, mut owners) = (lock(&core.running), lock(&core.session_owners));
    if running.contains(id) {
        if let Some(o) = owners.get_mut(id) {
            o.detach = true;
        }
    } else {
        state.remove(id);
        release(core, &mut owners, id);
    }
    Ok(())
}
pub(crate) fn finish_detach(
    core: &Core,
    id: &str,
    state: &mut HashMap<String, crate::state::SessionData>,
) {
    let mut owners = lock(&core.session_owners);
    if owners.get(id).is_some_and(|o| o.detach) {
        state.remove(id);
        release(core, &mut owners, id);
    }
}
fn release(core: &Core, owners: &mut HashMap<String, SessionOwner>, id: &str) {
    let mut memo = lock(&core.sessions_lock);
    flush_manifest(&mut memo, core, id);
    memo.evict(id);
    let mut log = lock(&core.event_log);
    if let Some(mut buf) = log.pending.remove(id) {
        write_events(core, id, &mut buf);
    }
    drop((log, memo));
    owners.remove(id);
}
fn sessions_dir(core: &Core) -> PathBuf {
    let dir = core.data_dir.join("sessions");
    let _ = create_dir_private(&dir);
    dir
}
fn session_file(core: &Core, id: &str, ext: &str) -> PathBuf {
    sessions_dir(core).join(format!("{id}.{ext}"))
}
pub fn archive_display(core: &Core, id: &str) -> String {
    session_file(core, id, "archive.jsonl")
        .display()
        .to_string()
}
pub fn messages_display(core: &Core, id: &str) -> String {
    session_file(core, id, "messages.json")
        .display()
        .to_string()
}
pub fn compaction_display(core: &Core, id: &str) -> String {
    session_file(core, id, "compaction.jsonl")
        .display()
        .to_string()
}
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub ts: u64,
    pub message_count: usize,
    pub tools: Vec<String>,
    pub paths: Vec<String>,
    pub user_snippets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<String>,
    #[serde(default)]
    pub prompts_omitted: usize,
    pub digest: String,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub ts: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}
pub fn append_usage(core: &Core, id: &str, record: &TokenUsage) {
    if !require_owned(core, id) {
        return;
    }
    let mut memo = lock(&core.sessions_lock);
    if !still_indexed_locked(&memo, core, id) {
        return;
    }
    let Ok(mut buf) = serde_json::to_vec(record) else {
        return;
    };
    buf.push(b'\n');
    let path = session_file(core, id, "usage.jsonl");
    if let Some((prev, f)) = memo.usage.get_mut(id) {
        if stamp(&path) == Some(*prev) {
            if let Ok(st) = write_append_rollback(f, prev.2, &buf) {
                if let Some(s) = st {
                    *prev = s;
                } else {
                    memo.usage.remove(id);
                }
                return;
            }
        }
        memo.usage.remove(id);
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    open_session_opts(&mut opts);
    if let Ok(mut f) = opts.open(&path) {
        if let Ok(m) = f.metadata() {
            if m.is_file() {
                tighten_file_private(&f, &m);
                if let Ok(Some(s)) = write_append_rollback(&mut f, m.len(), &buf) {
                    memo.usage.insert(id.into(), (s, f));
                }
            }
        }
    }
}
pub fn load_usage(core: &Core, id: &str) -> Vec<TokenUsage> {
    if !valid_session_id(id) {
        return Vec::new();
    }
    let Ok(t) = read_session_string(&session_file(core, id, "usage.jsonl")) else {
        return Vec::new();
    };
    t.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}
pub fn cache_hit_totals(records: &[TokenUsage]) -> Option<(u64, u64)> {
    let (mut c, mut p, mut any) = (0u64, 0u64, false);
    for r in records {
        if let Some(x) = r.cached_tokens {
            any = true;
            c = c.saturating_add(x);
            p = p.saturating_add(r.prompt_tokens);
        }
    }
    any.then_some((c, p))
}
pub fn last_compaction(core: &Core, id: &str) -> Option<CompactionRecord> {
    if !valid_session_id(id) {
        return None;
    }
    let t = read_session_string(&session_file(core, id, "compaction.jsonl")).ok()?;
    t.lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .find_map(|l| serde_json::from_str(l).ok())
}
pub fn save_manifest(core: &Core, id: &str, m: &crate::registry::RegistryManifest) {
    defer_manifest(core, id, m);
    settle_manifest(core, id);
}
pub(crate) fn defer_manifest(core: &Core, id: &str, m: &crate::registry::RegistryManifest) {
    if require_owned(core, id) {
        if let Ok(json) = serde_json::to_vec_pretty(m) {
            lock(&core.sessions_lock).manifests.insert(id.into(), json);
        }
    }
}
fn flush_manifest(memo: &mut StoreMemo, core: &Core, id: &str) {
    let Some(json) = memo.manifests.remove(id) else {
        return;
    };
    if !valid_session_id(id) || !still_indexed_locked(memo, core, id) {
        return;
    }
    if let Err(e) = write_atomic_private(&session_file(core, id, "manifest.json"), json) {
        core.send_agent(
            id,
            AgentEvent::Error {
                message: format!("warning: failed to persist registry manifest: {e}"),
            },
        );
    }
}
pub(crate) fn settle_manifest(core: &Core, id: &str) {
    flush_manifest(&mut lock(&core.sessions_lock), core, id);
}
pub fn load_manifest(core: &Core, id: &str) -> Option<crate::registry::RegistryManifest> {
    if !valid_session_id(id) {
        return None;
    }
    let s = read_session_string(&session_file(core, id, "manifest.json")).ok()?;
    serde_json::from_str::<crate::registry::RegistryManifest>(&s)
        .ok()
        .filter(|m| m.version == crate::registry::MANIFEST_VERSION)
}
pub fn index_diagnostic(core: &Core) -> Option<String> {
    load_index_checked(core).err()
}
pub fn refusal_with_repair(core: &Core, reason: String) -> String {
    match read_index(core) {
        Err(d) if d == reason => format!("{reason}; run openmax --check for the repair"),
        _ => reason,
    }
}
pub(crate) fn index_damage(data_dir: &Path) -> Option<(PathBuf, String)> {
    let p = data_dir.join("sessions").join("index.json");
    read_index_at(&p).err().map(|r| (p, r))
}
fn read_index(core: &Core) -> Result<Option<Vec<SessionMeta>>, String> {
    read_index_at(&sessions_dir(core).join("index.json"))
}
fn index_or_empty(core: &Core) -> Result<Vec<SessionMeta>, String> {
    read_index(core).map(Option::unwrap_or_default)
}
fn read_index_at(path: &Path) -> Result<Option<Vec<SessionMeta>>, String> {
    let p = path.display();
    let text = match read_session_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("session index {p} is unreadable ({e})")),
    };
    #[cfg(any(test, feature = "test-hooks"))]
    INDEX_BYTES_READ.with(|r| r.set(r.get() + text.len()));
    let mut metas: Vec<SessionMeta> = serde_json::from_str(&text)
        .map_err(|e| format!("session index {p} does not parse ({e})"))?;
    metas.retain(|m| valid_session_id(&m.id));
    Ok(Some(metas))
}
fn load_index_checked(core: &Core) -> Result<Vec<SessionMeta>, String> {
    let _s = lock_store(core)?;
    index_or_empty(core)
}
fn indexed_locked(memo: &StoreMemo, core: &Core, id: &str) -> Result<bool, String> {
    if !valid_session_id(id) || memo.removed.contains(id) {
        return Ok(false);
    }
    if memo.listed.contains_key(id) {
        return Ok(true);
    }
    Ok(index_or_empty(core)?.iter().any(|m| m.id == id))
}
fn still_indexed_locked(memo: &StoreMemo, core: &Core, id: &str) -> bool {
    matches!(indexed_locked(memo, core, id), Ok(true))
}
fn save_index(core: &Core, metas: &[SessionMeta]) -> Result<(), String> {
    write_atomic_private(
        &sessions_dir(core).join("index.json"),
        serde_json::to_vec(metas).map_err(|e| e.to_string())?,
    )
}
pub(crate) struct FileLock(File);
impl FileLock {
    pub(crate) fn wait(f: File) -> io::Result<Self> {
        f.lock()?;
        Ok(Self(f))
    }
    pub(crate) fn try_take(f: File) -> Result<Self, fs::TryLockError> {
        f.try_lock()?;
        Ok(Self(f))
    }
}
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
fn with_index<R>(core: &Core, f: impl FnOnce(&mut Vec<SessionMeta>) -> R) -> Result<R, String> {
    let _s = lock_store(core)?;
    let mut metas = index_or_empty(core)?;
    let r = f(&mut metas);
    save_index(core, &metas)?;
    Ok(r)
}
fn lock_store(core: &Core) -> Result<(std::sync::MutexGuard<'_, StoreMemo>, FileLock), String> {
    #[cfg(any(test, feature = "test-hooks"))]
    STORE_LOCKS.with(|n| n.set(n.get() + 1));
    Ok((
        lock(&core.sessions_lock),
        lock_wait(&sessions_dir(core).join("index.lock"))?,
    ))
}
pub(crate) fn shifted_resume_points(
    points: &[u64],
    before: usize,
    after: usize,
    head: usize,
) -> Vec<u64> {
    let (h, mut out) = (head as u64, Vec::with_capacity(points.len()));
    for &p in points {
        let q = if p < h {
            p
        } else if after <= before {
            p.saturating_sub((before - after) as u64).max(h + 1)
        } else {
            p.saturating_add((after - before) as u64)
        };
        out.push(q);
    }
    out.sort_unstable();
    out.dedup();
    out
}
struct RollbackGuard(Vec<(PathBuf, File, u64, bool)>);
impl RollbackGuard {
    fn rollback(&mut self) {
        for (path, file, keep, existed) in self.0.drain(..).rev() {
            #[expect(clippy::disallowed_methods, reason = "compaction rollback")]
            let _ = file.set_len(keep);
            if !existed && keep == 0 {
                drop(file);
                let _ = fs::remove_file(&path);
            } else {
                let _ = sync(&file, &path);
            }
            let _ = sync_dir(parent_dir(&path));
        }
    }
}
impl Drop for RollbackGuard {
    fn drop(&mut self) {
        self.rollback();
    }
}
pub(crate) fn commit_compaction(
    core: &Core,
    id: &str,
    messages: &[ChatMessage],
    archive: &[ChatMessage],
    record: Option<&CompactionRecord>,
    before_len: usize,
    head: usize,
) -> Result<(), String> {
    ensure_owned(core, id)?;
    let (mut memo, _fl) = lock_store(core)?;
    flush_manifest(&mut memo, core, id);
    let Ok(Some(mut metas)) = read_index(core) else {
        return Err("compaction requires a readable session index".into());
    };
    let pos = metas
        .iter()
        .position(|m| m.id == id)
        .ok_or("compaction session was deleted")?;
    let msg_path = session_file(core, id, "messages.json");
    scan_transcript(&msg_path, true)?;
    let mut rb = RollbackGuard(Vec::new());
    let mut rec_append = |ext: &str, bytes: &[u8]| -> Result<(), String> {
        let p = session_file(core, id, ext);
        let existed = p.exists();
        let (_, f, keep) =
            append_records_open(&p, "", bytes, true, false).map_err(|e| e.to_string())?;
        rb.0.push((p, f, keep, existed));
        Ok(())
    };
    if !archive.is_empty() {
        rec_append("archive.jsonl", &serialize_jsonl(archive)?)?;
    }
    if let Some(r) = record {
        let mut line = serde_json::to_vec(r).map_err(|e| e.to_string())?;
        line.push(b'\n');
        rec_append("compaction.jsonl", &line)?;
    }
    let before = (
        metas[pos].resume_points.clone(),
        metas[pos].turn_ends.clone(),
    );
    metas[pos].resume_points = shifted_resume_points(&before.0, before_len, messages.len(), head);
    metas[pos].turn_ends = before
        .1
        .as_deref()
        .map(|e| shifted_resume_points(e, before_len, messages.len(), head));
    #[cfg(test)]
    if FAIL_COMPACTION_INDEX_WRITE.with(|f| f.replace(false)) {
        return Err("injected compaction index failure".into());
    }
    save_index(core, &metas)?;
    memo.transcripts.remove(id);
    let write_res = (|| {
        #[cfg(test)]
        if FAIL_COMPACTION_TRANSCRIPT_WRITE.with(|f| f.replace(false)) {
            return Err("injected compaction transcript failure".into());
        }
        write_atomic_private(&msg_path, serialize_jsonl(messages)?)
    })();
    if let Err(err) = write_res {
        rb.rollback();
        (metas[pos].resume_points, metas[pos].turn_ends) = before;
        return match save_index(core, &metas) {
            Ok(()) => Err(err),
            Err(r) => Err(format!(
                "{err}; the replay boundaries could not be restored either: {r}"
            )),
        };
    }
    rb.0.clear();
    if let Some(stamp) = stamp(&msg_path) {
        memo.transcripts.insert(
            id.into(),
            TranscriptState {
                stamp,
                clean: !messages.is_empty(),
                ours: true,
                file: None,
            },
        );
    }
    Ok(())
}
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}
fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    replace_atomic(path, bytes, mode, |_| Ok(())).map_err(|e| e.to_string())?;
    sync_dir(parent_dir(path)).map_err(|e| e.to_string())
}
pub fn write_atomic(path: &Path, bytes: impl AsRef<[u8]>) -> Result<(), String> {
    write_atomic_mode(path, bytes.as_ref(), 0o666)
}
pub(crate) fn write_atomic_private(path: &Path, bytes: impl AsRef<[u8]>) -> Result<(), String> {
    write_atomic_mode(path, bytes.as_ref(), 0o600)
}
pub(crate) fn replace_atomic(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    prepare: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    replace_atomic_opts(path, bytes, mode, true, prepare)
}
pub(crate) fn replace_atomic_opts(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    do_sync: bool,
    prepare: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seed = *SEED.get_or_init(|| {
        u64::from_le_bytes(uuid::Uuid::new_v4().as_bytes()[..8].try_into().unwrap())
    });
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let raw = path
        .file_name()
        .ok_or_else(|| io::Error::other("path has no file name"))?
        .to_string_lossy();
    let tmp = parent_dir(path).join(format!(
        "{}.{seed:016x}{seq:08x}.tmp",
        crate::util::truncate_bytes(&raw, 64)
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = opts.open(&tmp)?;
    let done = (|| {
        prepare(&file)?;
        file.write_all(bytes)?;
        if do_sync {
            sync(&file, &tmp)?;
        }
        drop(file);
        #[cfg(not(unix))]
        if path.is_dir() {
            return Err(io::Error::other(format!(
                "{} is a directory",
                path.display()
            )));
        }
        fs::rename(&tmp, path)
    })();
    done.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}
pub(crate) fn sync(file: &File, path: &Path) -> io::Result<()> {
    sync_device(file, path).map_err(|e| cannot_sync(e, path))
}
fn sync_device(file: &File, path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "test-hooks"))]
    SYNCED.with(|s| s.borrow_mut().push(path.to_path_buf()));
    #[cfg(test)]
    SYNC_LOG.lock().unwrap().push(path.to_path_buf());
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = path;
    if cfg!(test) {
        return Ok(());
    }
    #[cfg(target_vendor = "apple")]
    {
        let fd = std::os::fd::AsRawFd::as_raw_fd(file);
        if unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) != -1 || libc::fsync(fd) != -1 } {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    file.sync_all()
}
fn cannot_sync(e: io::Error, path: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("cannot sync {}: {e}", path.display()))
}
fn sync_dir(dir: &Path) -> io::Result<()> {
    if !cfg!(unix) {
        return Ok(());
    }
    let synced = sync_device(&File::open(dir).map_err(|e| cannot_sync(e, dir))?, dir);
    #[cfg(test)]
    let synced = FAIL_DIR_SYNC
        .with(|f| f.get())
        .map_or(synced, |c| Err(io::Error::from_raw_os_error(c)));
    #[cfg(unix)]
    #[allow(unreachable_patterns)]
    let ign = |c| {
        matches!(
            c,
            libc::EINVAL
                | libc::EBADF
                | libc::ENOTSUP
                | libc::EOPNOTSUPP
                | libc::EPERM
                | libc::EROFS
        )
    };
    #[cfg(not(unix))]
    let ign = |_| false;
    match synced {
        Err(e) if !e.raw_os_error().is_some_and(ign) => Err(cannot_sync(e, dir)),
        _ => Ok(()),
    }
}
fn estimate_jsonl_bytes(messages: &[ChatMessage]) -> usize {
    let (mut tot, opt) = (0usize, |s: &Option<String>| {
        s.as_deref().map_or(0, str::len)
    });
    for m in messages {
        let mut s =
            m.role.len() + opt(&m.content) + opt(&m.tool_call_id) + opt(&m.reasoning_content);
        s += opt(&m.reasoning)
            + opt(&m.reasoning_origin)
            + opt(&m.effort)
            + opt(&m.archived_tool_output);
        let (mut raw, mut tc) = (
            m.reasoning_details.as_deref().map_or(0, |r| r.get().len()),
            0usize,
        );
        if let Some(cs) = m.tool_calls.as_deref() {
            tc = 24 + cs.len() * 72;
            for c in cs {
                s += c.id.len() + c.kind.len() + c.function.name.len() + c.function.arguments.len();
                raw += c.extra_content.as_deref().map_or(0, |e| e.get().len());
            }
        }
        for im in m.images.as_deref().unwrap_or(&[]) {
            raw += 64 + im.mime.len() + im.data.len() + opt(&im.label);
        }
        tot = tot.saturating_add(160 + tc + s + (s >> 3) + raw);
    }
    tot
}
fn serialize_jsonl(messages: &[ChatMessage]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(estimate_jsonl_bytes(messages));
    for msg in messages {
        serde_json::to_writer(&mut out, msg).map_err(|e| e.to_string())?;
        out.push(b'\n');
    }
    Ok(out)
}
#[cfg(test)]
fn write_append_bytes(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    if let Some(n) = FAIL_APPEND_AFTER.with(|f| f.take()) {
        let _ = file.write_all(&bytes[..n.min(bytes.len())]);
        return Err(io::Error::other("injected partial append failure"));
    }
    file.write_all(bytes)
}
fn write_append_rollback(file: &mut File, keep: u64, bytes: &[u8]) -> io::Result<Option<Stamp>> {
    #[cfg(test)]
    let res = write_append_bytes(file, bytes).and_then(|()| {
        if FAIL_APPEND_META.with(|f| f.replace(false)) {
            return Err(io::Error::other("injected post-append metadata failure"));
        }
        file.metadata()
    });
    #[cfg(not(test))]
    let res = file.write_all(bytes).and_then(|()| file.metadata());
    match res {
        Ok(meta) => Ok(stamp_meta(&meta)),
        Err(e) => {
            #[expect(clippy::disallowed_methods, reason = "append rollback")]
            let _ = file.set_len(keep);
            Err(e)
        }
    }
}
fn append_records_open(
    path: &Path,
    opening: &str,
    text: &[u8],
    ordered: bool,
    clean: bool,
) -> io::Result<(Option<Stamp>, File, u64)> {
    let mut opts = OpenOptions::new();
    opts.create(!clean).append(true).read(true);
    open_session_opts(&mut opts);
    let mut file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    tighten_file_private(&file, &meta);
    let len = meta.len();
    let (mut keep, mut need_nl) = (len, false);
    let fast_clean = clean && len > 0 && {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(len - 1)).is_ok()
            && file.read_exact(&mut last).is_ok()
            && last[0] == b'\n'
    };
    if !fast_clean {
        let (mut block, mut end, mut start) = ([0u8; 4096], len, 0u64);
        while end > 0 {
            let begin = end.saturating_sub(4096);
            let part = &mut block[..(end - begin) as usize];
            file.seek(SeekFrom::Start(begin))?;
            file.read_exact(part)?;
            if let Some(i) = memchr::memrchr(b'\n', part) {
                start = begin + i as u64 + 1;
                break;
            }
            end = begin;
        }
        if start < len {
            let mut line = Vec::new();
            file.seek(SeekFrom::Start(start))?;
            file.read_to_end(&mut line)?;
            if is_torn(&line) {
                #[expect(clippy::disallowed_methods, reason = "cut torn tail")]
                file.set_len(start)?;
                keep = start;
            } else {
                need_nl = true;
            }
        }
    }
    let prefix = if keep == 0 { opening.as_bytes() } else { b"" };
    let st = if !need_nl && prefix.is_empty() {
        write_append_rollback(&mut file, keep, text)?
    } else {
        let mut buf = Vec::with_capacity(usize::from(need_nl) + prefix.len() + text.len());
        if need_nl {
            buf.push(b'\n');
        }
        buf.extend_from_slice(prefix);
        buf.extend_from_slice(text);
        write_append_rollback(&mut file, keep, &buf)?
    };
    if ordered {
        sync(&file, path)?;
        sync_dir(parent_dir(path))?;
    }
    Ok((st, file, keep))
}
fn is_torn(line: &[u8]) -> bool {
    let end = line.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    serde_json::from_slice::<serde::de::IgnoredAny>(&line[..end]).is_err_and(|e| e.is_eof())
}
pub fn list(core: &Core, project: &str) -> Result<Vec<SessionMeta>, String> {
    let wanted = crate::state::canonical_root(Path::new(project));
    let all = load_index_checked(core)?;
    let mut metas: Vec<_> = all
        .into_iter()
        .enumerate()
        .filter(|(_, m)| m.project == project || Path::new(&m.project) == wanted.as_path())
        .collect();
    metas.sort_by_key(|(i, m)| std::cmp::Reverse((m.updated_at, *i)));
    Ok(metas.into_iter().map(|(_, m)| m).collect())
}
pub fn latest(core: &Core, project: &str) -> Result<Option<SessionMeta>, String> {
    Ok(list(core, project)?.into_iter().next())
}
pub fn create(core: &Core, project: String) -> Result<SessionMeta, String> {
    let now = unix_now();
    let meta = SessionMeta {
        id: uuid::Uuid::new_v4().to_string(),
        project,
        title: UNTITLED.into(),
        created_at: now,
        updated_at: now,
        resume_points: Vec::new(),
        forked_from: None,
        turn_ends: Some(Vec::new()),
    };
    with_index(core, |metas| metas.push(meta.clone()))?;
    Ok(meta)
}
pub fn rewind_history(core: &Core, id: &str) -> Result<(Vec<ChatMessage>, Vec<usize>), String> {
    check_session_id(id)?;
    let _s = lock_store(core)?;
    let metas = index_or_empty(core)?;
    let parent = metas
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| format!("no session {id} to rewind"))?;
    fork_history(core, parent)
}
fn fork_history(
    core: &Core,
    parent: &SessionMeta,
) -> Result<(Vec<ChatMessage>, Vec<usize>), String> {
    let messages = scan_transcript(&session_file(core, &parent.id, "messages.json"), true)?
        .map_or_else(Vec::new, |(m, _)| m);
    let ends = turn_ends(parent.turn_ends.as_deref(), &messages);
    Ok((messages, ends))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkAt {
    End,
    Turn(usize),
}
pub fn fork(core: &Core, parent_id: &str, at: ForkAt) -> Result<SessionMeta, String> {
    check_session_id(parent_id)?;
    let (mut memo, _fl) = lock_store(core)?;
    flush_manifest(&mut memo, core, parent_id);
    let mut metas = index_or_empty(core)?;
    let parent = metas
        .iter()
        .find(|m| m.id == parent_id)
        .ok_or_else(|| format!("no session {parent_id} to fork"))?;
    let (messages, ends) = fork_history(core, parent)?;
    let cut = match at {
        ForkAt::End => messages.len(),
        ForkAt::Turn(n) => n
            .checked_sub(1)
            .and_then(|i| ends.get(i))
            .copied()
            .ok_or_else(|| format!("no turn {n} to rewind to; the session has {}", ends.len()))?,
    };
    if cut == 0 {
        return Err(format!(
            "nothing to fork: session {parent_id} has no message yet"
        ));
    }
    let mut copy = Vec::new();
    for ext in ["manifest.json", "compaction.jsonl"] {
        let p = session_file(core, parent_id, ext);
        match read_session_bytes(&p) {
            Ok(b) => copy.push((ext, b)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} is unreadable: {e}", p.display())),
        }
    }
    let (at, now) = (cut as u64, unix_now());
    let resume_points = parent
        .resume_points
        .iter()
        .copied()
        .filter(|&p| p < at)
        .collect();
    let forked_from = Some(ForkedFrom {
        parent_id: parent_id.into(),
        message_index: at,
        root_id: Some(root_of(parent).into()),
    });
    let turn_ends = Some(
        ends.into_iter()
            .filter(|&e| e <= cut)
            .map(|e| e as u64)
            .collect(),
    );
    let child = SessionMeta {
        id: uuid::Uuid::new_v4().to_string(),
        project: parent.project.clone(),
        title: parent.title.clone(),
        created_at: now,
        updated_at: now,
        resume_points,
        forked_from,
        turn_ends,
    };
    write_atomic_private(
        &session_file(core, &child.id, "messages.json"),
        serialize_jsonl(&messages[..cut])?,
    )?;
    for (ext, b) in copy {
        write_atomic_private(&session_file(core, &child.id, ext), b)?;
    }
    metas.push(child.clone());
    save_index(core, &metas)?;
    Ok(child)
}
pub fn turn_ends(recorded: Option<&[u64]>, messages: &[ChatMessage]) -> Vec<usize> {
    let len = messages.len();
    let Some(rec) = recorded else {
        let opens: Vec<_> = (0..len)
            .filter(|&i| messages[i].role == "user" && (i == 0 || messages[i - 1].role != "user"))
            .collect();
        let mut out = if opens.len() > 1 {
            opens[1..].to_vec()
        } else {
            Vec::new()
        };
        if !opens.is_empty() {
            out.push(len);
        }
        return out;
    };
    let mut ends: Vec<_> = rec
        .iter()
        .filter_map(|&e| (e > 0 && e as usize <= len).then_some(e as usize))
        .collect();
    ends.sort_unstable();
    ends.dedup();
    if messages[ends.last().copied().unwrap_or(0)..]
        .iter()
        .any(|m| m.role == "user" && !m.harness_note)
    {
        ends.push(len);
    }
    ends
}
pub fn meta(core: &Core, id: &str) -> Option<SessionMeta> {
    if !valid_session_id(id) {
        return None;
    }
    load_index_checked(core)
        .unwrap_or_default()
        .into_iter()
        .find(|m| m.id == id)
}
pub(crate) fn conversation_root(core: &Core, id: &str) -> String {
    lock(&core.sessions_lock)
        .listed
        .get(id)
        .cloned()
        .unwrap_or_else(|| id.into())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeEdit {
    Insert(u64),
    Remove(u64),
}
pub fn apply_resume_edits(core: &Core, id: &str, edits: &[ResumeEdit]) -> Result<(), String> {
    ensure_owned(core, id)?;
    with_index(core, |metas| {
        let Some(m) = metas.iter_mut().find(|m| m.id == id) else {
            return;
        };
        for pts in std::iter::once(&mut m.resume_points).chain(m.turn_ends.as_mut()) {
            for &edit in edits {
                match edit {
                    ResumeEdit::Insert(at) => pts
                        .iter_mut()
                        .filter(|p| **p >= at)
                        .for_each(|p| *p = p.saturating_add(1)),
                    ResumeEdit::Remove(at) => {
                        pts.iter_mut().filter(|p| **p > at).for_each(|p| *p -= 1);
                        pts.sort_unstable();
                        pts.dedup();
                    }
                }
            }
        }
    })
}
pub fn record_resume_point(core: &Core, id: &str, message_index: u64) {
    if !require_owned(core, id) || message_index == 0 {
        return;
    }
    let _ = with_index(core, |metas| {
        if let Some(m) = metas
            .iter_mut()
            .find(|m| m.id == id && !m.resume_points.contains(&message_index))
        {
            m.resume_points.push(message_index);
        }
    });
}
pub fn delete(core: &Core, id: &str) -> Result<(), String> {
    remove(core, id, false).map(|_| ())
}
pub fn discard_if_empty(core: &Core, id: &str) -> Result<bool, String> {
    check_session_id(id)?;
    if backed(core, id) {
        Ok(false)
    } else {
        remove(core, id, true)
    }
}
pub fn backed(core: &Core, id: &str) -> bool {
    valid_session_id(id)
        && ["messages.json", "archive.jsonl", "compaction.jsonl"]
            .iter()
            .any(|ext| session_file(core, id, ext).exists())
}
fn remove(core: &Core, id: &str, only_if_empty: bool) -> Result<bool, String> {
    check_session_id(id)?;
    {
        let (memo, _flock) = lock_store(core)?;
        if !indexed_locked(&memo, core, id)? {
            return Ok(false);
        }
    }
    claim_session(core, id, false, false)?;
    if !only_if_empty {
        core.cancel(id);
    }
    let (mut memo, flock) = lock_store(core)?;
    if only_if_empty && backed(core, id) {
        return Ok(false);
    }
    let mut metas = index_or_empty(core)?;
    let before = metas.len();
    metas.retain(|m| m.id != id);
    let was_indexed = metas.len() < before;
    if was_indexed {
        save_index(core, &metas)?;
    }
    memo.manifests.remove(id);
    memo.evict(id);
    memo.removed.insert(id.into());
    lock(&core.event_log).pending.remove(id);
    if was_indexed {
        for ext in
            "messages.json manifest.json compaction.jsonl archive.jsonl usage.jsonl events.jsonl lock"
                .split(' ')
        {
            let _ = fs::remove_file(session_file(core, id, ext));
        }
    }
    drop((memo, flock));
    if only_if_empty {
        core.cancel(id);
    }
    let _ = detach(core, id);
    Ok(was_indexed)
}
fn touch_meta(core: &Core, id: &str, f: impl FnOnce(&mut SessionMeta)) {
    if !require_owned(core, id) {
        return;
    }
    let _ = with_index(core, |metas| {
        if let Some(i) = metas.iter().position(|m| m.id == id) {
            let mut m = metas.remove(i);
            f(&mut m);
            m.updated_at = unix_now();
            metas.push(m);
        }
    });
}
pub fn set_title_if_new(core: &Core, id: &str, title: &str) {
    set_turn_title(core, id, title_of(title))
}
pub(crate) fn title_of(text: &str) -> String {
    text.trim().chars().take(48).collect()
}
pub(crate) fn set_turn_title(core: &Core, id: &str, title: String) {
    if title.is_empty() {
        let _ = require_owned(core, id);
        return;
    }
    touch_meta(core, id, |m| {
        #[cfg(test)]
        hold_touch(id);
        if m.title == UNTITLED {
            m.title = title;
        }
    });
}
pub fn touch(core: &Core, id: &str) {
    touch_meta(core, id, |_| {});
}
pub fn end_turn(core: &Core, id: &str, messages: &[ChatMessage]) {
    touch_meta(core, id, |m| {
        let ends = m.turn_ends.get_or_insert_with(|| {
            turn_ends(None, messages)
                .into_iter()
                .map(|e| e as u64)
                .collect()
        });
        let end = messages.len() as u64;
        if !ends.contains(&end) {
            ends.push(end);
            ends.sort_unstable();
        }
    });
}
pub fn load_messages(core: &Core, id: &str) -> Result<Option<Vec<ChatMessage>>, String> {
    check_session_id(id)?;
    let _s = lock_store(core)?;
    Ok(scan_transcript(&session_file(core, id, "messages.json"), true)?.map(|(m, _)| m))
}
fn scan_transcript(path: &Path, keep: bool) -> Result<Option<(Vec<ChatMessage>, bool)>, String> {
    let p = path.display();
    let bytes = match read_session_bytes(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "transcript {p} is unreadable: {e}; original file preserved"
            ))
        }
    };
    #[cfg(test)]
    TRANSCRIPT_READS.with(|r| r.set(r.get() + 1));
    let tail = memchr::memrchr(b'\n', &bytes).map_or(0, |i| i + 1);
    let end = if tail < bytes.len() && is_torn(&bytes[tail..]) {
        tail
    } else {
        bytes.len()
    };
    let text = std::str::from_utf8(&bytes[..end])
        .map_err(|e| format!("transcript {p} is unreadable: {e}; original file preserved"))?;
    let (mut parsed, mut any) = (Vec::new(), false);
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let msg: ChatMessage = serde_json::from_str(line).map_err(|e| {
            format!(
                "transcript {p} is damaged at line {}: {e}; original file preserved",
                i + 1
            )
        })?;
        if keep {
            parsed.push(msg);
        }
        any = true;
    }
    if !any {
        return Err(format!(
            "transcript {p} holds no complete record; original file preserved"
        ));
    }
    Ok(Some((parsed, bytes.ends_with(b"\n"))))
}
pub fn save_messages(
    core: &Core,
    id: &str,
    messages: &[ChatMessage],
    persisted: &mut usize,
    rewrite: bool,
) -> bool {
    match save_messages_inner(core, id, messages, persisted, rewrite) {
        Ok(()) => true,
        Err(reason) => {
            if rewrite && *persisted > 0 {
                *persisted = PERSISTED_STALE;
            }
            core.send_agent(
                id,
                AgentEvent::Error {
                    message: format!("warning: failed to persist session to disk: {reason}"),
                },
            );
            false
        }
    }
}
fn save_messages_inner(
    core: &Core,
    id: &str,
    messages: &[ChatMessage],
    persisted: &mut usize,
    rewrite: bool,
) -> Result<(), String> {
    ensure_owned(core, id)?;
    let needs_rewrite = rewrite || messages.len() < *persisted;
    if !needs_rewrite && *persisted > 0 && messages.len() == *persisted {
        return Ok(());
    }
    let whole = needs_rewrite || (*persisted == 0 && !messages.is_empty());
    let slice = if whole {
        messages
    } else {
        &messages[*persisted..]
    };
    let payload = (whole || !slice.is_empty())
        .then(|| serialize_jsonl(slice))
        .transpose()?;
    let path = session_file(core, id, "messages.json");
    let (mut memo, _fl) = lock_store(core)?;
    flush_manifest(&mut memo, core, id);
    if !indexed_locked(&memo, core, id)? {
        return Ok(());
    }
    let (exists, cur_st) = match fs::metadata(&path) {
        Ok(m) => (true, stamp_meta(&m)),
        Err(e) if e.kind() == ErrorKind::NotFound => (false, None),
        Err(_) => (true, None),
    };
    let clean = cur_st.and_then(|s| {
        let t = memo.transcripts.get(id)?;
        let aged = cfg!(unix) && s.4 .0 < (unix_now() as i64).saturating_sub(1);
        (t.stamp == s && (aged || (t.ours && !needs_rewrite))).then_some(t.clean)
    });
    if (if needs_rewrite {
        clean.is_none()
    } else {
        *persisted == 0
    }) && exists
        && scan_transcript(&path, false)?.is_some()
        && !needs_rewrite
    {
        return Err("an existing transcript must be loaded before appending".into());
    }
    let (known, wrote) = (whole || clean.is_some(), payload.is_some());
    let cached = (!whole && clean == Some(true))
        .then(|| memo.transcripts.get_mut(id)?.file.take())
        .flatten();
    let res = match payload {
        Some(bytes) if whole => write_atomic_private(&path, bytes).map(|()| (stamp(&path), None)),
        Some(bytes) => {
            let app = match cached {
                Some(mut f) => write_append_rollback(&mut f, cur_st.map_or(0, |s| s.2), &bytes)
                    .map(|st| (st, Some(f))),
                None => append_records_open(&path, "", &bytes, false, clean == Some(true))
                    .map(|(st, f, _)| (st, Some(f))),
            };
            app.or_else(|a| {
                let b = serialize_jsonl(messages)
                    .map_err(|r| format!("append failed ({a}); rewrite also failed: {r}"))?;
                write_atomic_private(&path, b)
                    .map(|()| (stamp(&path), None))
                    .map_err(|r| format!("append failed ({a}); rewrite also failed: {r}"))
            })
        }
        None => Ok((None, None)),
    };
    let Ok((st, file)) = res else {
        memo.transcripts.remove(id);
        return res.map(|_| ());
    };
    if wrote {
        if let Some(stamp) = st.filter(|_| known) {
            memo.transcripts.insert(
                id.into(),
                TranscriptState {
                    stamp,
                    clean: !messages.is_empty(),
                    ours: true,
                    file,
                },
            );
        } else {
            memo.transcripts.remove(id);
        }
    }
    *persisted = messages.len();
    Ok(())
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageEntry {
    pub calls: u64,
    pub ok: u64,
    pub err: u64,
    pub last_used: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageFile {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub tools: BTreeMap<String, UsageEntry>,
    #[serde(default)]
    pub skills: BTreeMap<String, UsageEntry>,
}
#[derive(Debug, Default)]
pub struct UsageDelta {
    pub tools: Vec<(String, bool)>,
    pub skills: Vec<String>,
}
impl UsageDelta {
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty() && self.skills.is_empty()
    }
}
fn extension_usage_dir(data_dir: &Path, project_root: &Path) -> PathBuf {
    data_dir
        .join("ledger")
        .join(crate::text::project_key(project_root))
}
pub fn load_extension_usage(data_dir: &Path, project_root: &Path) -> Result<UsageFile, String> {
    let path = extension_usage_dir(data_dir, project_root).join("usage.json");
    let text = match read_session_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(UsageFile::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_str(&text).map_err(|e| format!("{} is malformed: {e}", path.display()))
}
pub fn record_extension_usage(
    data_dir: &Path,
    project_root: &Path,
    delta: &UsageDelta,
) -> Result<(), String> {
    if delta.is_empty() {
        return Ok(());
    }
    let dir = extension_usage_dir(data_dir, project_root);
    create_dir_private(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let _lock = lock_wait(&dir.join("ledger.lock"))?;
    let (ts, mut file) = (
        unix_now(),
        load_extension_usage(data_dir, project_root).unwrap_or_default(),
    );
    file.version = 1;
    let bump = |map: &mut BTreeMap<String, UsageEntry>, name: &String, ok: bool, tot: &mut u64| {
        let e = map.entry(name.clone()).or_default();
        e.calls += 1;
        e.ok += u64::from(ok);
        e.err += u64::from(!ok);
        e.last_used = ts;
        *tot += 1;
    };
    for (n, ok) in &delta.tools {
        bump(&mut file.tools, n, *ok, &mut file.total_calls);
    }
    for n in &delta.skills {
        bump(&mut file.skills, n, true, &mut file.total_calls);
    }
    write_atomic_private(
        &dir.join("usage.json"),
        serde_json::to_vec(&file).map_err(|e| e.to_string())?,
    )
}
#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    static INDEX_BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STORE_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// The syncs, index bytes read and store locks taken on the calling thread so far.
#[cfg(feature = "test-hooks")]
pub fn thread_store_io() -> (usize, usize, usize) {
    (
        SYNCED.with(|s| s.borrow().len()),
        INDEX_BYTES_READ.with(std::cell::Cell::get),
        STORE_LOCKS.with(std::cell::Cell::get),
    )
}
#[cfg(test)]
thread_local! {
    static FAIL_COMPACTION_INDEX_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_COMPACTION_TRANSCRIPT_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_DIR_SYNC: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    static FAIL_APPEND_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static FAIL_APPEND_META: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TRANSCRIPT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) static SYNC_LOG: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
type TouchGate = (
    String,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
/// Turn-start title touches to hold, by session: each signals its sender once it holds the store lock, then waits for its receiver.
#[cfg(test)]
pub(crate) static TOUCH_GATES: std::sync::Mutex<Vec<TouchGate>> = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
fn hold_touch(id: &str) {
    let gate = {
        let mut gates = TOUCH_GATES.lock().unwrap();
        gates
            .iter()
            .position(|g| g.0 == id)
            .map(|i| gates.remove(i))
    };
    if let Some((_, held, release)) = gate {
        let _ = held.send(());
        let _ = release.recv();
    }
}
#[cfg(all(test, unix))]
pub(crate) fn raw_flock(path: &Path) -> Option<FileLock> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(path).unwrap();
    let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    held.then_some(FileLock(file))
}
#[cfg(test)]
pub fn append_compaction(core: &Core, id: &str, record: &CompactionRecord) {
    let memo = core.sessions_lock.lock().unwrap();
    if !still_indexed_locked(&memo, core, id) {
        return;
    }
    let Ok(line) = serde_json::to_string(record) else {
        return;
    };
    if let Err(e) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(compaction_path(core, id))
        .and_then(|mut f| writeln!(f, "{line}"))
    {
        core.send_agent(
            id,
            AgentEvent::Error {
                message: format!("warning: failed to persist compaction record: {e}"),
            },
        );
    }
}
#[cfg(test)]
pub fn append_archive(core: &Core, id: &str, messages: &[ChatMessage]) -> bool {
    if messages.is_empty() {
        return true;
    }
    let memo = core.sessions_lock.lock().unwrap();
    if !still_indexed_locked(&memo, core, id) {
        return true;
    }
    let mut lines = String::new();
    for msg in messages {
        let Ok(line) = serde_json::to_string(msg) else {
            continue;
        };
        lines.push_str(&line);
        lines.push('\n');
    }
    match OpenOptions::new()
        .create(true)
        .append(true)
        .open(archive_path(core, id))
        .and_then(|mut f| f.write_all(lines.as_bytes()))
    {
        Ok(()) => true,
        Err(e) => {
            core.send_agent(
                id,
                AgentEvent::Error {
                    message: format!("warning: failed to archive compacted messages: {e}"),
                },
            );
            false
        }
    }
}
#[cfg(test)]
pub fn load_archive(core: &Core, id: &str) -> Vec<ChatMessage> {
    let Ok(text) = fs::read_to_string(archive_path(core, id)) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}
#[cfg(test)]
pub(crate) fn touch_at(core: &Core, id: &str, ts: u64) {
    let _ = with_index(core, |metas| {
        if let Some(m) = metas.iter_mut().find(|m| m.id == id) {
            m.updated_at = ts;
        }
    });
}
#[cfg(test)]
fn index_path(core: &Core) -> PathBuf {
    sessions_dir(core).join("index.json")
}
#[cfg(test)]
fn lock_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "lock")
}
#[cfg(test)]
fn messages_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "messages.json")
}
#[cfg(test)]
fn manifest_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "manifest.json")
}
#[cfg(test)]
fn compaction_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "compaction.jsonl")
}
#[cfg(test)]
fn events_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "events.jsonl")
}
#[cfg(test)]
fn archive_path(core: &Core, id: &str) -> PathBuf {
    session_file(core, id, "archive.jsonl")
}
#[cfg(test)]
fn append_text(path: &Path, text: &str, ordered: bool) -> Result<(), String> {
    append_records_open(path, "", text.as_bytes(), ordered, false)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
#[cfg(test)]
pub(crate) fn set_fail_append_after_for_test(n: Option<usize>) {
    FAIL_APPEND_AFTER.with(|f| f.set(n));
}
#[cfg(test)]
pub(crate) fn write_append_rollback_for_test(
    file: &mut File,
    keep: u64,
    bytes: &[u8],
) -> io::Result<Option<Stamp>> {
    write_append_rollback(file, keep, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Core;
    use crate::types::ChatMessage;
    use std::sync::mpsc;
    use std::time::Duration;

    struct TestEnv {
        dir: PathBuf,
        core: std::sync::Arc<Core>,
        rx: tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("openmax-{tag}-{}", uuid::Uuid::new_v4()));
            let (core, rx) = Core::new(dir.clone()).unwrap();
            Self { dir, core, rx }
        }
        fn session(&self, project: &str) -> String {
            create(&self.core, project.into()).unwrap().id
        }
        fn second_core(&self) -> std::sync::Arc<Core> {
            Core::new(self.dir.clone()).unwrap().0
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn comp_rec(ts: u64, n: usize, digest: &str) -> CompactionRecord {
        CompactionRecord {
            ts,
            message_count: n,
            tools: vec![],
            paths: vec![format!("src/{ts}.rs")],
            user_snippets: vec![],
            prompts: Vec::new(),
            prompts_omitted: 0,
            digest: digest.into(),
        }
    }

    #[test]
    fn extension_usage_merges_and_respects_flock() {
        let env = TestEnv::new("ext-usage");
        let (data, root) = (env.dir.join("data"), env.dir.join("proj"));
        fs::create_dir_all(&root).unwrap();
        let mut delta = UsageDelta::default();
        delta.tools.push(("deploy".into(), true));
        delta.tools.push(("deploy".into(), false));
        delta.skills.push("release".into());
        record_extension_usage(&data, &root, &delta).unwrap();
        record_extension_usage(&data, &root, &delta).unwrap();
        let usage = load_extension_usage(&data, &root).unwrap();
        assert_eq!(usage.total_calls, 6);
        let deploy = &usage.tools["deploy"];
        assert_eq!((deploy.calls, deploy.ok, deploy.err), (4, 2, 2));
        assert_eq!(usage.skills["release"].calls, 2);
        assert!(deploy.last_used > 0);

        #[cfg(unix)]
        {
            let dir = extension_usage_dir(&data, &root);
            let older = raw_flock(&dir.join("ledger.lock")).unwrap();
            let (tx, rx) = mpsc::channel();
            let (d, r) = (data.clone(), root.clone());
            let writer = std::thread::spawn(move || {
                record_extension_usage(
                    &d,
                    &r,
                    &UsageDelta {
                        tools: vec![("t".into(), true)],
                        skills: vec![],
                    },
                )
                .unwrap();
                tx.send(()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
            drop(older);
            writer.join().unwrap();
            assert_eq!(load_extension_usage(&data, &root).unwrap().total_calls, 7);
        }
    }

    #[test]
    fn compaction_commit_atomicity_and_recovery() {
        let env = TestEnv::new("compact-atomic");
        let id = env.session("project");
        let mut orig = vec![ChatMessage::system("rules"), ChatMessage::user("first")];
        for i in 0..6 {
            orig.push(ChatMessage::user(format!("m{i}")));
        }
        assert!(save_messages(&env.core, &id, &orig, &mut 0, true));
        record_resume_point(&env.core, &id, 6);
        end_turn(&env.core, &id, &orig[..4]);
        end_turn(&env.core, &id, &orig);
        let cand = vec![
            orig[0].clone(),
            orig[1].clone(),
            ChatMessage::user("digest"),
            orig[7].clone(),
        ];

        FAIL_COMPACTION_INDEX_WRITE.with(|f| f.set(true));
        assert!(commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[2..7],
            Some(&comp_rec(1, 2, "d1")),
            orig.len(),
            2
        )
        .is_err());
        assert_eq!(meta(&env.core, &id).unwrap().resume_points, vec![6]);

        FAIL_COMPACTION_TRANSCRIPT_WRITE.with(|f| f.set(true));
        assert!(
            commit_compaction(&env.core, &id, &cand, &orig[2..7], None, orig.len(), 2).is_err()
        );
        assert_eq!(
            load_messages(&env.core, &id).unwrap().unwrap().len(),
            orig.len()
        );

        OpenOptions::new()
            .create(true)
            .append(true)
            .open(archive_path(&env.core, &id))
            .unwrap()
            .write_all(b"{\"role\":\"user\",\"content\":\"torn")
            .unwrap();
        commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[2..7],
            Some(&comp_rec(2, 2, "d2")),
            orig.len(),
            2,
        )
        .unwrap();
        assert_eq!(
            (
                meta(&env.core, &id).unwrap().resume_points,
                meta(&env.core, &id).unwrap().turn_ends
            ),
            (vec![3], Some(vec![3, 4]))
        );
        assert_eq!(
            load_messages(&env.core, &id).unwrap().unwrap().len(),
            cand.len()
        );
        let archived: Vec<String> = load_archive(&env.core, &id)
            .into_iter()
            .filter_map(|m| m.content)
            .collect();
        assert!(archived.ends_with(&["m0", "m1", "m2", "m3", "m4"].map(String::from)));

        OpenOptions::new()
            .append(true)
            .open(compaction_path(&env.core, &id))
            .unwrap()
            .write_all(b"{torn\n")
            .unwrap();
        assert_eq!(last_compaction(&env.core, &id).unwrap().digest, "d2");
    }

    #[test]
    fn replay_boundaries_ordering_and_fork() {
        let env = TestEnv::new("bounds-fork");
        assert_eq!(shifted_resume_points(&[2, 4, 10], 9, 6, 3), vec![2, 4, 7]);
        assert_eq!(shifted_resume_points(&[2, 3, 10], 9, 10, 3), vec![2, 4, 11]);
        let gated = vec![
            ChatMessage::system("s"),
            ChatMessage::user("u1"),
            ChatMessage::assistant(Some("a1".into()), None),
            ChatMessage::user("fix"),
            ChatMessage::assistant(Some("a2".into()), None),
            ChatMessage::user("u2"),
            ChatMessage::assistant(Some("a3".into()), None),
        ];
        assert_eq!(turn_ends(Some(&[7, 5, 5, 0, 12]), &gated), [5, 7]);
        assert_eq!(turn_ends(None, &gated), [3, 5, 7]);

        // Same-second tie-breaking & discard_if_empty.
        let (a, b) = (env.session("/tmp/tie"), env.session("/tmp/tie"));
        with_index(&env.core, |ms| {
            ms.iter_mut().for_each(|m| m.updated_at = 1_000)
        })
        .unwrap();
        assert_eq!(latest(&env.core, "/tmp/tie").unwrap().unwrap().id, b);
        touch(&env.core, &a);
        with_index(&env.core, |ms| {
            ms.iter_mut().for_each(|m| m.updated_at = 1_000)
        })
        .unwrap();
        assert_eq!(latest(&env.core, "/tmp/tie").unwrap().unwrap().id, a);
        save_manifest(
            &env.core,
            &b,
            &crate::registry::Registry::builtin_only().to_manifest(),
        );
        assert_eq!(discard_if_empty(&env.core, &b), Ok(true));
        assert!(!manifest_path(&env.core, &b).exists());

        // Fork copies prefix + manifest + compaction and preserves root_id; invalid forks leave store unchanged.
        let parent = env.session("/tmp/p");
        assert!(save_messages(&env.core, &parent, &gated, &mut 0, true));
        save_manifest(
            &env.core,
            &parent,
            &crate::registry::Registry::builtin_only().to_manifest(),
        );
        append_text(
            &compaction_path(&env.core, &parent),
            "{\"digest\":\"d\"}\n",
            false,
        )
        .unwrap();
        end_turn(&env.core, &parent, &gated[..5]);
        end_turn(&env.core, &parent, &gated);
        record_resume_point(&env.core, &parent, 5);
        apply_resume_edits(&env.core, &parent, &[ResumeEdit::Insert(0)]).unwrap();
        assert_eq!(meta(&env.core, &parent).unwrap().resume_points, vec![6]);
        apply_resume_edits(&env.core, &parent, &[ResumeEdit::Remove(0)]).unwrap();

        let child = fork(&env.core, &parent, ForkAt::Turn(1)).unwrap();
        assert_eq!(
            load_messages(&env.core, &child.id).unwrap().unwrap().len(),
            5
        );
        assert!(
            manifest_path(&env.core, &child.id).exists()
                && compaction_path(&env.core, &child.id).exists()
        );
        let gc = fork(&env.core, &child.id, ForkAt::End).unwrap();
        assert_eq!(root_of(&gc), parent);
        attach(&env.core, &gc.id).unwrap();
        assert_eq!(conversation_root(&env.core, &gc.id), parent);
        assert!(fork(&env.core, &parent, ForkAt::Turn(3)).is_err());
        assert!(fork(&env.core, "missing", ForkAt::End).is_err());
    }

    #[test]
    fn delete_prevents_resurrection_and_event_log_isolation() {
        let env = TestEnv::new("del-events");
        let other = env.second_core();
        let id = env.session("/tmp/p");
        // Event log respects ownership, flushes on Done/detach, single header on reattach.
        let log = events_path(&env.core, &id);
        let tok = |s: &str| AgentEvent::Token { text: s.into() };
        env.core.send_agent(&id, tok("unheld"));
        attach(&env.core, &id).unwrap();
        env.core.send_agent(&id, tok("held"));
        other.send_agent(&id, tok("foreign"));
        assert!(!log.exists());
        record_receipts(
            &env.core,
            &id,
            vec![AgentEvent::Done {
                stop_reason: "stop".into(),
            }],
        );
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("held") && !text.contains("foreign") && !text.contains("unheld"));
        detach(&env.core, &id).unwrap();
        attach(&other, &id).unwrap();
        other.send_agent(&id, tok("cont"));
        detach(&other, &id).unwrap();
        assert_eq!(
            fs::read_to_string(&log)
                .unwrap()
                .matches(EVENTS_HEADER)
                .count(),
            1
        );

        let u = |ts, p, c| TokenUsage {
            ts,
            prompt_tokens: p,
            completion_tokens: 10,
            cached_tokens: c,
            ..Default::default()
        };
        append_usage(&env.core, &id, &u(1, 1000, Some(900)));
        append_usage(&env.core, &id, &u(2, 5000, None));
        assert_eq!(
            cache_hit_totals(&load_usage(&env.core, &id)),
            Some((900, 1000))
        );

        // Delete cancels token and blocks resurrection across all sidecars.
        let cancel = std::sync::Arc::new(crate::state::CancelToken::default());
        env.core
            .cancel_flags
            .lock()
            .unwrap()
            .insert(id.clone(), cancel.clone());
        delete(&env.core, &id).unwrap();
        assert!(cancel.is_cancelled());
        assert!(attach(&env.core, &id).is_err() && !session_file(&env.core, &id, "lock").exists());
        append_usage(&env.core, &id, &u(9, 1, Some(1)));
        append_compaction(&env.core, &id, &comp_rec(9, 1, "late"));
        append_archive(&env.core, &id, &[ChatMessage::user("late")]);
        save_messages(&env.core, &id, &[ChatMessage::user("late")], &mut 0, true);
        env.core.send_agent(&id, tok("late"));
        for suffix in [
            "messages.json",
            "manifest.json",
            "compaction.jsonl",
            "archive.jsonl",
            "usage.jsonl",
            "events.jsonl",
        ] {
            assert!(
                !sessions_dir(&env.core)
                    .join(format!("{id}.{suffix}"))
                    .exists(),
                "{suffix}"
            );
        }
    }

    #[test]
    fn damaged_index_transcript_torn_tail_and_sync_durability() {
        let mut env = TestEnv::new("damage-sync");
        let id = env.session("/tmp/p");
        let idx = index_path(&env.core);
        fs::write(&idx, "[{\"id\":\"trunc").unwrap();
        touch(&env.core, &id);
        assert!(
            latest(&env.core, "/tmp/p").is_err()
                && create(&env.core, "/tmp/p".into()).is_err()
                && index_damage(&env.dir).is_some()
        );
        assert_eq!(fs::read_to_string(&idx).unwrap(), "[{\"id\":\"trunc");
        fs::remove_file(&idx).unwrap();

        let id = env.session("/tmp/p");
        let path = messages_path(&env.core, &id);
        let line = |m: &ChatMessage| serde_json::to_string(m).unwrap() + "\n";
        let msgs = vec![ChatMessage::system("rules"), ChatMessage::user("keep")];
        SYNCED.with(|s| s.take());
        assert!(save_messages(&env.core, &id, &msgs, &mut 0, false));
        assert!(SYNCED.with(|s| s.take())[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".tmp"));

        // Corrupt transcripts fail closed and are never overwritten.
        let good = line(&msgs[0]) + &line(&msgs[1]);
        for bad in [
            Vec::new(),
            b"{torn".to_vec(),
            [good.as_bytes(), b"{broken}\n", good.as_bytes()].concat(),
            [good.as_bytes(), b"{\"role\":5}"].concat(),
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(load_messages(&env.core, &id).is_err());
            assert!(!save_messages(&env.core, &id, &msgs[..1], &mut 0, true));
            assert_eq!(fs::read(&path).unwrap(), bad);
        }

        // Torn tail (partial JSON / split UTF-8 / NULs) recovers cleanly.
        for frag in [
            &b"{\"role\":\"assistant\",\"content\":\"half"[..],
            b"{\"role\":\"assistant\",\"content\":\"caf\xc3",
            b"\0\0\0\0",
        ] {
            fs::write(&path, [good.as_bytes(), frag].concat()).unwrap();
            let mut m = load_messages(&env.core, &id).unwrap().unwrap();
            assert_eq!(m.len(), 2);
            let mut p = 2;
            m.push(ChatMessage::user("next"));
            assert!(save_messages(&env.core, &id, &m, &mut p, false));
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                good.clone() + &line(&m[2])
            );
        }

        // Compaction syncs archive before transcript rewrite; dir-sync EIO fails closed while ENOTSUP succeeds.
        let cand = vec![msgs[0].clone(), ChatMessage::user("digest")];
        SYNCED.with(|s| s.take());
        commit_compaction(&env.core, &id, &cand, &msgs[1..], None, msgs.len(), 2).unwrap();
        let synced = SYNCED.with(|s| s.take());
        let arch = synced
            .iter()
            .position(|p| *p == archive_path(&env.core, &id))
            .unwrap();
        let rw = synced
            .iter()
            .position(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{id}.messages.json."))
            })
            .unwrap();
        assert!(arch < rw);
        #[cfg(unix)]
        {
            assert!(save_messages(&env.core, &id, &msgs, &mut 0, true));
            FAIL_DIR_SYNC.with(|f| f.set(Some(libc::ENOTSUP)));
            assert!(
                commit_compaction(&env.core, &id, &cand, &msgs[1..], None, msgs.len(), 2).is_ok()
            );
            assert!(save_messages(&env.core, &id, &msgs, &mut 0, true));
            FAIL_DIR_SYNC.with(|f| f.set(Some(libc::EIO)));
            assert!(
                commit_compaction(&env.core, &id, &cand, &msgs[1..], None, msgs.len(), 2).is_err()
            );
            FAIL_DIR_SYNC.with(|f| f.set(None));
        }
        assert!(std::iter::from_fn(|| env.rx.try_recv().ok())
            .any(|e| matches!(e.event, AgentEvent::Error { .. })));
    }

    #[test]
    fn ownership_flock_races_and_spawn_release() {
        let env = TestEnv::new("owner-races");
        let second = env.second_core();
        let id = env.session("/tmp/p");
        attach(&env.core, &id).unwrap();
        assert!(attach(&second, &id).is_err() && delete(&second, &id).is_err());
        assert!(!save_messages(
            &second,
            &id,
            &[ChatMessage::user("x")],
            &mut 0,
            false
        ));
        detach(&env.core, &id).unwrap();

        #[cfg(unix)]
        {
            let slock = lock_path(&env.core, &id);
            let older = raw_flock(&slock).unwrap();
            assert!(
                attach(&env.core, &id).is_err()
                    && delete(&env.core, &id).is_err()
                    && discard_if_empty(&env.core, &id).is_err()
            );
            drop(older);
            attach(&env.core, &id).unwrap();
            let spawning = crate::execution::PausedSpawn::start();
            detach(&env.core, &id).unwrap();
            attach(&second, &id).unwrap();
            detach(&second, &id).unwrap();
            drop(spawning);

            let store = lock_store(&env.core).unwrap();
            let sp2 = crate::execution::PausedSpawn::start();
            drop(store);
            assert!(raw_flock(&sessions_dir(&env.core).join("index.lock")).is_some());
            drop(sp2);
        }

        // 4-way concurrent attach race grants ownership to exactly one core.
        let bar = std::sync::Arc::new(std::sync::Barrier::new(4));
        let racers: Vec<_> = (0..4)
            .map(|_| {
                let (d, id, b) = (env.dir.clone(), id.clone(), bar.clone());
                std::thread::spawn(move || {
                    let (c, _) = Core::new(d).unwrap();
                    b.wait();
                    (attach(&c, &id).is_ok(), c)
                })
            })
            .collect();
        let res: Vec<_> = racers.into_iter().map(|r| r.join().unwrap()).collect();
        assert_eq!(res.iter().filter(|(ok, _)| *ok).count(), 1);
    }

    #[test]
    fn hot_path_tamper_detection_isolation_and_manifest() {
        let env = TestEnv::new("hot-iso");
        let id = env.session("/tmp/p");
        attach(&env.core, &id).unwrap();
        INDEX_BYTES_READ.with(|r| r.set(0));
        let msgs = vec![ChatMessage::system("rules"), ChatMessage::user("first")];
        assert!(save_messages(&env.core, &id, &msgs, &mut 0, false));
        append_usage(
            &env.core,
            &id,
            &TokenUsage {
                ts: 1,
                prompt_tokens: 10,
                completion_tokens: 1,
                ..Default::default()
            },
        );
        assert_eq!(INDEX_BYTES_READ.with(|r| r.get()), 0);

        // Outside transcript tamper detected even when mtime is restored (unix ctime check).
        TRANSCRIPT_READS.with(|r| r.set(0));
        attach(&env.core, &id).unwrap();
        assert_eq!(TRANSCRIPT_READS.with(|r| r.get()), 0);
        let path = messages_path(&env.core, &id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let saved = fs::metadata(&path).unwrap();
            let probe = env.dir.join("probe");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            for tick in 0u64.. {
                fs::write(&probe, tick.to_string()).unwrap();
                let pm = fs::metadata(&probe).unwrap();
                if (pm.ctime(), pm.ctime_nsec()) > (saved.ctime(), saved.ctime_nsec()) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut tampered = fs::read(&path).unwrap();
            let l2 = tampered.iter().position(|&b| b == b'\n').unwrap() + 1;
            tampered[l2] = b'x';
            fs::write(&path, &tampered).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(saved.modified().unwrap())
                .unwrap();
            assert!(attach(&env.core, &id)
                .unwrap_err()
                .contains("damaged at line 2"));
        }

        // Relative-path & symlink-retargeting isolation.
        let _stray = env.session(".");
        let here = std::env::current_dir().unwrap().display().to_string();
        assert!(list(&env.core, &here).unwrap().is_empty());
        #[cfg(unix)]
        {
            let (first, second, link) =
                (env.dir.join("f1"), env.dir.join("f2"), env.dir.join("lnk"));
            fs::create_dir_all(&first).unwrap();
            fs::create_dir_all(&second).unwrap();
            std::os::unix::fs::symlink(&first, &link).unwrap();
            let (r1, r2) = (
                fs::canonicalize(&first).unwrap(),
                fs::canonicalize(&second).unwrap(),
            );
            let s1 = env.session(&r1.display().to_string());
            let s2 = env.session(&r2.display().to_string());
            assert_eq!(
                latest(&env.core, &link.display().to_string())
                    .unwrap()
                    .unwrap()
                    .id,
                s1
            );
            fs::rename(&r1, env.dir.join("moved")).unwrap();
            std::os::unix::fs::symlink(&second, &r1).unwrap();
            assert_eq!(
                list(&env.core, &second.display().to_string())
                    .unwrap()
                    .into_iter()
                    .map(|m| m.id)
                    .collect::<Vec<_>>(),
                vec![s2]
            );
        }

        // Manifest round-trip without rediscovery & future version rejection.
        let proj = env.dir.join("project");
        fs::create_dir_all(proj.join(".openmax/tools")).unwrap();
        fs::write(
            proj.join(".openmax/tools/deploy.toml"),
            "name = \"deploy\"\ndescription = \"d\"\ncommand = \"/bin/true\"\nmutating = true\n",
        )
        .unwrap();
        let orig = crate::registry::Registry::build(&proj.join("data"), &proj);
        save_manifest(&env.core, &id, &orig.to_manifest());
        fs::remove_dir_all(proj.join(".openmax/tools")).unwrap();
        let reloaded =
            crate::registry::Registry::from_manifest(load_manifest(&env.core, &id).unwrap());
        assert_eq!(reloaded.tool_names(), orig.tool_names());
        let mut future = orig.to_manifest();
        future.version = crate::registry::MANIFEST_VERSION + 1;
        save_manifest(&env.core, &id, &future);
        assert!(load_manifest(&env.core, &id).is_none());

        // Same-second consecutive appends reuse clean fast-path while catching external torn tails.
        let fast = env.session("/proj/fast");
        let mut hist = vec![ChatMessage::user("m0")];
        let mut persisted = 0;
        assert!(save_messages(
            &env.core,
            &fast,
            &hist,
            &mut persisted,
            false
        ));
        for i in 1..=5 {
            hist.push(ChatMessage::assistant(Some(format!("r{i}")), None));
            assert!(save_messages(
                &env.core,
                &fast,
                &hist,
                &mut persisted,
                false
            ));
            assert_eq!(persisted, hist.len());
        }
        assert_eq!(
            load_messages(&env.core, &fast).unwrap().unwrap().len(),
            hist.len()
        );
        let p = session_file(&env.core, &fast, "messages.json");
        let mut torn = fs::read(&p).unwrap();
        torn.extend_from_slice(b"{\"role\":\"user\",\"content\":\"cut");
        fs::write(&p, &torn).unwrap();
        hist.push(ChatMessage::user("after-torn"));
        assert!(save_messages(
            &env.core,
            &fast,
            &hist,
            &mut persisted,
            false
        ));
        assert_eq!(
            load_messages(&env.core, &fast).unwrap().unwrap().len(),
            hist.len()
        );
    }

    #[test]
    fn persistent_handles_compact_index_usage_and_compaction_consistency() {
        let env = TestEnv::new("persist-handles");
        let id = env.session("/proj/hft");

        // Compact JSON for index.json (no pretty newlines/indentation) while remaining valid JSON.
        let idx_raw = fs::read_to_string(index_path(&env.core)).unwrap();
        assert!(
            !idx_raw.contains("\n  "),
            "index.json should use compact JSON: {idx_raw}"
        );
        assert_eq!(list(&env.core, "/proj/hft").unwrap().len(), 1);

        // Turn 1 (atomic whole write), Turn 2 (opens persistent transcript handle), Turns 3-6 (reuses open handle).
        let mut msgs = vec![ChatMessage::user("t0")];
        let mut persisted = 0;
        assert!(save_messages(&env.core, &id, &msgs, &mut persisted, false));
        for i in 1..=5 {
            msgs.push(ChatMessage::assistant(Some(format!("reply {i}")), None));
            assert!(save_messages(&env.core, &id, &msgs, &mut persisted, false));
            assert!(env
                .core
                .sessions_lock
                .lock()
                .unwrap()
                .transcripts
                .get(&id)
                .is_some_and(|t| t.file.is_some()));
            assert_eq!(
                load_messages(&env.core, &id).unwrap().unwrap().len(),
                msgs.len()
            );
        }

        // Persistent usage.jsonl handle writes immediately readable records.
        for i in 1..=4u64 {
            append_usage(
                &env.core,
                &id,
                &TokenUsage {
                    ts: i,
                    prompt_tokens: 100 * i,
                    completion_tokens: 10 * i,
                    cached_tokens: Some(50 * i),
                    cache_write_tokens: None,
                },
            );
            assert!(env
                .core
                .sessions_lock
                .lock()
                .unwrap()
                .usage
                .contains_key(&id));
        }
        let loaded_usage = load_usage(&env.core, &id);
        assert_eq!(loaded_usage.len(), 4);
        assert_eq!(cache_hit_totals(&loaded_usage), Some((500, 1000)));

        // commit_compaction drops stale transcript handle and subsequent appends reopen cleanly.
        let compact_msgs = vec![
            ChatMessage::user("summary"),
            ChatMessage::assistant(Some("ok".into()), None),
        ];
        commit_compaction(
            &env.core,
            &id,
            &compact_msgs,
            &msgs[..2],
            None,
            msgs.len(),
            1,
        )
        .unwrap();
        assert!(env
            .core
            .sessions_lock
            .lock()
            .unwrap()
            .transcripts
            .get(&id)
            .is_some_and(|t| t.file.is_none()));
        let mut msgs2 = compact_msgs;
        let mut persisted2 = msgs2.len();
        msgs2.push(ChatMessage::user("post-compact"));
        assert!(save_messages(
            &env.core,
            &id,
            &msgs2,
            &mut persisted2,
            false
        ));
        assert_eq!(load_messages(&env.core, &id).unwrap().unwrap().len(), 3);

        // detach releases all cached file handles cleanly.
        detach(&env.core, &id).unwrap();
        let memo = env.core.sessions_lock.lock().unwrap();
        assert!(!memo.transcripts.contains_key(&id) && !memo.usage.contains_key(&id));
    }

    #[test]
    fn cached_fd_write_events_and_append_usage_rollback_on_partial_write() {
        let env = TestEnv::new("cached-fd-rollback");
        let id = env.session("/proj/rollback");
        attach(&env.core, &id).unwrap();
        let log = events_path(&env.core, &id);

        // Prime cached FD for events.jsonl.
        record_receipts(
            &env.core,
            &id,
            vec![AgentEvent::Token { text: "ev1".into() }],
        );
        assert!(env
            .core
            .event_log
            .lock()
            .unwrap()
            .pending
            .get(&id)
            .is_some_and(|b| b.file.is_some()));

        // Buffer ev2, then flush [ev2, ev3] with a simulated ENOSPC mid-batch after all of ev2 + 10 bytes of ev3.
        let ev2_line = AgentEventEnvelope {
            session_id: id.clone(),
            event: AgentEvent::Token { text: "ev2".into() },
        }
        .to_json_line()
        .unwrap();
        env.core
            .send_agent(&id, AgentEvent::Token { text: "ev2".into() });
        FAIL_APPEND_AFTER.with(|f| f.set(Some(ev2_line.len() + 1 + 10)));
        record_receipts(
            &env.core,
            &id,
            vec![AgentEvent::Token { text: "ev3".into() }],
        );

        let raw = fs::read_to_string(&log).unwrap();
        assert_eq!(raw.matches(EVENTS_HEADER).count(), 1);
        assert_eq!(raw.matches("\"ev1\"").count(), 1);
        assert_eq!(
            raw.matches("\"ev2\"").count(),
            1,
            "ev2 must not duplicate after partial cached-FD write: {raw}"
        );
        assert_eq!(raw.matches("\"ev3\"").count(), 1);
        let mut replayed = Vec::new();
        replay_events(&log, &mut replayed).unwrap();
        assert_eq!(String::from_utf8(replayed).unwrap().lines().count(), 3);

        // External file replacement invalidates cached events FD cleanly.
        fs::remove_file(&log).unwrap();
        record_receipts(
            &env.core,
            &id,
            vec![AgentEvent::Token { text: "ev4".into() }],
        );
        let replaced = fs::read_to_string(&log).unwrap();
        assert!(
            replaced.starts_with(EVENTS_HEADER)
                && replaced.contains("\"ev4\"")
                && !replaced.contains("\"ev1\"")
        );

        // Prime cached FD for usage.jsonl, then simulate partial mid-record write failure on cached FD.
        let u = |ts, p| TokenUsage {
            ts,
            prompt_tokens: p,
            completion_tokens: 5,
            cached_tokens: Some(p / 2),
            cache_write_tokens: None,
        };
        let (u1, u2, u3) = (u(1, 100), u(2, 200), u(3, 300));
        append_usage(&env.core, &id, &u1);
        assert!(env
            .core
            .sessions_lock
            .lock()
            .unwrap()
            .usage
            .contains_key(&id));
        FAIL_APPEND_AFTER.with(|f| f.set(Some(10)));
        append_usage(&env.core, &id, &u2);
        let usage_raw = fs::read_to_string(session_file(&env.core, &id, "usage.jsonl")).unwrap();
        for line in usage_raw.lines() {
            assert!(
                serde_json::from_str::<TokenUsage>(line).is_ok(),
                "torn usage line left behind: {line:?}"
            );
        }
        assert_eq!(load_usage(&env.core, &id), vec![u1, u2]);

        // External replacement of usage.jsonl invalidates cached FD and writes cleanly to new file.
        fs::remove_file(session_file(&env.core, &id, "usage.jsonl")).unwrap();
        append_usage(&env.core, &id, &u3);
        assert_eq!(load_usage(&env.core, &id), vec![u3]);
    }

    #[test]
    fn scan_json_str_utf8_swar_parity_and_malformed_fallback() {
        // Valid UTF-8 symbols (…, ✓, ❯, café, CJK, emoji) across every 8-byte SWAR alignment offset 0..8.
        for pad in 0..9 {
            let s = format!("\"{}building café … ✓ ❯ 修复 🦀 end\"", "a".repeat(pad));
            assert_eq!(scan_json_str(s.as_bytes(), 1), Some(s.len()), "pad={pad}");
            let obj = format!("{{\"session_id\":\"s1\",\"type\":\"token\",\"text\":{s}}}\n");
            assert_eq!(
                fast_json(obj.as_bytes(), 0, 0),
                Some(obj.len() - 1),
                "fast_json pad={pad}"
            );
        }
        // Raw control bytes 0x00..=0x1F MUST fail scan_json_str at every alignment (including after space & UTF-8).
        for ctrl in 0x00u8..=0x1Fu8 {
            for prefix in [&b"aaaaaaaa"[..], b"       ", "café … ".as_bytes(), b""] {
                let mut buf = vec![b'"'];
                buf.extend_from_slice(prefix);
                buf.push(ctrl);
                buf.extend_from_slice(b"tail\"");
                assert_eq!(
                    scan_json_str(&buf, 1),
                    None,
                    "ctrl={ctrl:#x} prefix={prefix:?}"
                );
            }
        }
        // Invalid UTF-8 sequences MUST fail scan_json_str & replay_events.
        for bad in [
            &b"\"bad \xff\xfe\""[..],
            b"\"aaaaaaaa\xc3\x28tail\"",
            b"\"trunc\xe2\x80\"",
            b"\"surr\xed\xa0\x80\"",
        ] {
            assert_eq!(scan_json_str(bad, 1), None, "bad={bad:?}");
        }
        // DEL (0x7F) and valid escapes pass; \uXXXX and invalid \z return None so replay_events falls back to serde_json.
        assert_eq!(scan_json_str(b"\"a\x7fb\\\"\\\\\\/\\n\\t\"", 1), Some(15));
        assert_eq!(scan_json_str(b"\"esc\\u001b\"", 1), None);
        assert_eq!(scan_json_str(b"\"bad\\z\"", 1), None);

        // replay_events handles valid UTF-8 fast-path, \uXXXX slow-path, and rejects invalid UTF-8 / malformed JSON.
        let env = TestEnv::new("swar-replay");
        let log = env.dir.join("events.jsonl");
        let l1 = AgentEventEnvelope {
            session_id: "s1".into(),
            event: AgentEvent::Token {
                text: "ok … ✓ ❯ café".into(),
            },
        }
        .to_json_line()
        .unwrap();
        let l2 = "{\"session_id\":\"s1\",\"type\":\"token\",\"text\":\"ansi\\u001b[0m\"}";
        fs::write(&log, format!("{EVENTS_HEADER}{l1}\n{l2}\n")).unwrap();
        let mut out = Vec::new();
        replay_events(&log, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{l1}\n{l2}\n"));

        // Invalid UTF-8 on line 3 is rejected after flushing valid line 2.
        let mut bad_log = format!("{EVENTS_HEADER}{l1}\n").into_bytes();
        bad_log.extend_from_slice(
            b"{\"session_id\":\"s1\",\"type\":\"token\",\"text\":\"bad \xff\xfe\"}\n",
        );
        fs::write(&log, &bad_log).unwrap();
        let mut partial = Vec::new();
        let err = replay_events(&log, &mut partial).unwrap_err();
        assert!(err.contains("damaged at line 3"), "{err}");
        assert_eq!(String::from_utf8(partial).unwrap(), format!("{l1}\n"));

        // Malformed JSON & invalid escapes on line 3 are rejected.
        for bad_line in [
            "{broken}",
            "{\"session_id\":\"s1\",\"type\":\"token\",\"text\":\"bad\\z\"}",
        ] {
            fs::write(&log, format!("{EVENTS_HEADER}{l1}\n{bad_line}\n")).unwrap();
            let err2 = replay_events(&log, &mut io::sink()).unwrap_err();
            assert!(err2.contains("damaged at line 3"), "{bad_line}: {err2}");
        }
    }

    #[test]
    fn ce3_compaction_rollback_post_append_meta_rollback_and_write_atomic_dir_sync() {
        // CE-3A: commit_compaction rolls back archive.jsonl & compaction.jsonl on Step 3 & Step 4 failures.
        let env = TestEnv::new("ce3a-rollback");
        let id = env.session("/proj/ce3a");
        let orig: Vec<ChatMessage> = (0..6).map(|i| ChatMessage::user(format!("m{i}"))).collect();
        assert!(save_messages(&env.core, &id, &orig, &mut 0, true));
        let cand = vec![
            orig[0].clone(),
            ChatMessage::user("digest"),
            orig[5].clone(),
        ];

        // 1) Failure when archive.jsonl / compaction.jsonl did not exist leaves zero records behind.
        FAIL_COMPACTION_INDEX_WRITE.with(|f| f.set(true));
        assert!(commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[1..5],
            Some(&comp_rec(1, 4, "phantom-idx")),
            orig.len(),
            1
        )
        .is_err());
        assert!(
            load_archive(&env.core, &id).is_empty(),
            "archive must roll back on Step 3 failure"
        );
        assert!(
            last_compaction(&env.core, &id).is_none(),
            "compaction.jsonl must roll back on Step 3 failure"
        );

        FAIL_COMPACTION_TRANSCRIPT_WRITE.with(|f| f.set(true));
        assert!(commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[1..5],
            Some(&comp_rec(2, 4, "phantom-tx")),
            orig.len(),
            1
        )
        .is_err());
        assert!(
            load_archive(&env.core, &id).is_empty(),
            "archive must roll back on Step 4 failure"
        );
        assert!(
            last_compaction(&env.core, &id).is_none(),
            "compaction.jsonl must roll back on Step 4 failure"
        );

        // 2) Failure with pre-existing archive & compaction records restores exact pre-append state without duplicates.
        assert!(append_archive(
            &env.core,
            &id,
            &[ChatMessage::user("pre-existing")]
        ));
        append_compaction(&env.core, &id, &comp_rec(10, 1, "d0"));
        FAIL_COMPACTION_INDEX_WRITE.with(|f| f.set(true));
        assert!(commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[1..5],
            Some(&comp_rec(11, 4, "d-fail-idx")),
            orig.len(),
            1
        )
        .is_err());
        assert_eq!(
            load_archive(&env.core, &id)
                .into_iter()
                .filter_map(|m| m.content)
                .collect::<Vec<_>>(),
            vec!["pre-existing"]
        );
        assert_eq!(last_compaction(&env.core, &id).unwrap().digest, "d0");

        FAIL_COMPACTION_TRANSCRIPT_WRITE.with(|f| f.set(true));
        assert!(commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[1..5],
            Some(&comp_rec(12, 4, "d-fail-tx")),
            orig.len(),
            1
        )
        .is_err());
        assert_eq!(
            load_archive(&env.core, &id)
                .into_iter()
                .filter_map(|m| m.content)
                .collect::<Vec<_>>(),
            vec!["pre-existing"]
        );
        assert_eq!(last_compaction(&env.core, &id).unwrap().digest, "d0");

        // Final commit succeeds with zero duplicates.
        commit_compaction(
            &env.core,
            &id,
            &cand,
            &orig[1..5],
            Some(&comp_rec(13, 4, "d-ok")),
            orig.len(),
            1,
        )
        .unwrap();
        let archived: Vec<String> = load_archive(&env.core, &id)
            .into_iter()
            .filter_map(|m| m.content)
            .collect();
        assert_eq!(archived, vec!["pre-existing", "m1", "m2", "m3", "m4"]);
        assert_eq!(last_compaction(&env.core, &id).unwrap().digest, "d-ok");

        // CE-3B: write_append_rollback rolls back bytes when file.metadata() fails after write_all succeeded.
        let p = env.dir.join("ce3b.jsonl");
        fs::write(&p, b"line1\n").unwrap();
        let mut f = OpenOptions::new().append(true).read(true).open(&p).unwrap();
        FAIL_APPEND_META.with(|m| m.set(true));
        assert!(write_append_rollback(&mut f, 6, b"uncommitted-line2\n").is_err());
        assert_eq!(
            fs::read(&p).unwrap(),
            b"line1\n",
            "failed post-write metadata must roll back appended bytes"
        );

        // Also verify append_usage rolls back & retries cleanly without duplicating records.
        let u1 = TokenUsage {
            ts: 1,
            prompt_tokens: 100,
            completion_tokens: 10,
            cached_tokens: None,
            cache_write_tokens: None,
        };
        let u2 = TokenUsage {
            ts: 2,
            prompt_tokens: 200,
            completion_tokens: 20,
            cached_tokens: None,
            cache_write_tokens: None,
        };
        append_usage(&env.core, &id, &u1);
        FAIL_APPEND_META.with(|m| m.set(true));
        append_usage(&env.core, &id, &u2);
        assert_eq!(load_usage(&env.core, &id), vec![u1, u2]);

        // CE-3C: write_atomic propagates EIO from sync_dir while ignoring unsupported FS errnos.
        #[cfg(unix)]
        {
            let target = env.dir.join("ce3c.dat");
            for ok_err in [
                libc::EINVAL,
                libc::EBADF,
                libc::ENOTSUP,
                libc::EOPNOTSUPP,
                libc::EPERM,
                libc::EROFS,
            ] {
                FAIL_DIR_SYNC.with(|s| s.set(Some(ok_err)));
                assert!(
                    write_atomic(&target, b"ok").is_ok(),
                    "errno={ok_err} should be tolerated"
                );
            }
            FAIL_DIR_SYNC.with(|s| s.set(Some(libc::EIO)));
            assert!(
                write_atomic(&target, b"fail").is_err(),
                "EIO from sync_dir must propagate"
            );
            FAIL_DIR_SYNC.with(|s| s.set(None));
        }
    }

    #[test]
    fn push_event_and_serialize_jsonl_presize_parity() {
        let envs = [
            AgentEventEnvelope {
                session_id: "s1".into(),
                event: AgentEvent::Token {
                    text: "tok … ✓ ❯".into(),
                },
            },
            AgentEventEnvelope {
                session_id: "s1".into(),
                event: AgentEvent::Usage {
                    prompt_tokens: 42,
                    completion_tokens: 7,
                    cached_tokens: None,
                },
            },
            AgentEventEnvelope {
                session_id: "s1".into(),
                event: AgentEvent::Done {
                    stop_reason: "stop".into(),
                },
            },
        ];
        let mut eb = EventBuf::default();
        let mut expected = String::new();
        for e in &envs {
            push_event(&mut eb.lines, e);
            expected.push_str(&e.to_json_line().unwrap());
            expected.push('\n');
        }
        assert_eq!(String::from_utf8(eb.lines).unwrap(), expected);

        let rd = serde_json::value::RawValue::from_string(format!(
            r#"[{{"type":"reasoning","encrypted_content":"{}"}}]"#,
            "B".repeat(4_096)
        ))
        .unwrap();
        let msgs: Vec<ChatMessage> = (0..16)
            .map(|i| {
                let mut m = ChatMessage::assistant(
                    Some(format!(
                        "turn {i}: {}",
                        "fn step(x: usize) -> usize { x + 1 }\n".repeat(40)
                    )),
                    Some(vec![crate::types::ToolCall {
                        id: format!("call_{i}"),
                        kind: "function".into(),
                        function: crate::types::ToolCallFunction {
                            name: "edit_file".into(),
                            arguments: format!(r#"{{"path":"src/m{i}.rs","old":"a","new":"b"}}"#),
                        },
                        extra_content: None,
                    }]),
                );
                m.reasoning_content = Some("step reasoning ".repeat(30));
                m.reasoning_details = Some(rd.clone());
                m
            })
            .collect();
        let est = estimate_jsonl_bytes(&msgs);
        let bytes = serialize_jsonl(&msgs).unwrap();
        assert!(
            est >= bytes.len(),
            "pre-size estimate {est} < actual {}",
            bytes.len()
        );
        let decoded: Vec<ChatMessage> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(decoded.len(), msgs.len());
        assert_eq!(decoded[0].content, msgs[0].content);
        assert_eq!(decoded[0].reasoning_content, msgs[0].reasoning_content);
    }

    #[test]
    fn session_id_validation_path_traversal_unindexed_remove_and_private_perms() {
        assert!(valid_session_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(valid_session_id("abc_DEF-019"));
        assert!(valid_session_id(&"a".repeat(128)));
        for bad in [
            "",
            ".",
            "..",
            "../victim",
            "/tmp/victim",
            "a/b",
            "a\\b",
            "id\0null",
            "bad.id",
            &"a".repeat(129),
        ] {
            assert!(!valid_session_id(bad), "must reject session id {bad:?}");
        }

        let env = TestEnv::new("sec-m09-h16");
        let victim = env.dir.join("victim.messages.json");
        fs::write(&victim, "keep-victim").unwrap();
        let tmp_victim = env.dir.join("abs-victim.messages.json");
        fs::write(&tmp_victim, "keep-abs-victim").unwrap();
        let abs_id = env.dir.join("abs-victim").display().to_string();

        // Path traversal and absolute session IDs are rejected across all entrypoints.
        for bad in ["../victim", abs_id.as_str(), "/tmp/victim", "sub/id", ""] {
            assert!(delete(&env.core, bad).is_err(), "delete({bad:?}) must fail");
            assert!(attach(&env.core, bad).is_err(), "attach({bad:?}) must fail");
            assert!(load_messages(&env.core, bad).is_err(), "load_messages({bad:?}) must fail");
            assert!(fork(&env.core, bad, ForkAt::End).is_err(), "fork({bad:?}) must fail");
            assert!(discard_if_empty(&env.core, bad).is_err(), "discard_if_empty({bad:?}) must fail");
            assert!(meta(&env.core, bad).is_none());
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-victim");
        assert_eq!(fs::read_to_string(&tmp_victim).unwrap(), "keep-abs-victim");

        // Unindexed valid ID: remove must refuse to unlink stray files or create a lock.
        let stray = sessions_dir(&env.core).join("unindexed-id.messages.json");
        fs::write(&stray, "keep-stray").unwrap();
        delete(&env.core, "unindexed-id").unwrap();
        assert_eq!(fs::read_to_string(&stray).unwrap(), "keep-stray");
        assert!(!sessions_dir(&env.core).join("unindexed-id.lock").exists());

        // Malicious invalid IDs injected into index.json are filtered out on read.
        let valid_id = env.session("/proj/sec");
        let idx = index_path(&env.core);
        let mut raw: Vec<SessionMeta> = serde_json::from_str(&fs::read_to_string(&idx).unwrap()).unwrap();
        raw.push(SessionMeta {
            id: "../victim".into(),
            project: "/proj/sec".into(),
            title: "evil".into(),
            created_at: 1,
            updated_at: 2,
            resume_points: vec![],
            forked_from: None,
            turn_ends: None,
        });
        fs::write(&idx, serde_json::to_vec(&raw).unwrap()).unwrap();
        let listed = list(&env.core, "/proj/sec").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, valid_id);

        // Private permissions (0700 dir, 0600 files) & O_NOFOLLOW on Unix.
        attach(&env.core, &valid_id).unwrap();
        let msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant(Some("ok".into()), None)];
        assert!(save_messages(&env.core, &valid_id, &msgs, &mut 0, false));
        append_usage(&env.core, &valid_id, &TokenUsage { ts: 1, prompt_tokens: 5, completion_tokens: 2, ..Default::default() });
        save_manifest(&env.core, &valid_id, &crate::registry::Registry::builtin_only().to_manifest());
        record_receipts(&env.core, &valid_id, vec![AgentEvent::Token { text: "t".into() }]);
        commit_compaction(
            &env.core,
            &valid_id,
            &[ChatMessage::user("summary")],
            &msgs,
            Some(&comp_rec(1, 2, "d")),
            msgs.len(),
            0,
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sdir = sessions_dir(&env.core);
            let dmode = fs::metadata(&sdir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dmode, 0o700, "sessions dir must be 0700, got {dmode:o}");
            for name in [
                "index.json".to_string(),
                "index.lock".to_string(),
                format!("{valid_id}.lock"),
                format!("{valid_id}.messages.json"),
                format!("{valid_id}.archive.jsonl"),
                format!("{valid_id}.compaction.jsonl"),
                format!("{valid_id}.events.jsonl"),
                format!("{valid_id}.usage.jsonl"),
                format!("{valid_id}.manifest.json"),
            ] {
                let p = sdir.join(&name);
                let fmode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(fmode, 0o600, "{name} must be 0600, got {fmode:o}");
            }

            // Existing 0755 dirs and 0644 session files are tightened on upgrade, while symlinks are untouched.
            fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755)).unwrap();
            let usage_p = sdir.join(format!("{valid_id}.usage.jsonl"));
            let events_p = sdir.join(format!("{valid_id}.events.jsonl"));
            let msgs_p = sdir.join(format!("{valid_id}.messages.json"));
            for p in [&usage_p, &events_p, &msgs_p] {
                fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
            }
            lock(&env.core.sessions_lock).usage.clear();
            lock(&env.core.sessions_lock).transcripts.clear();
            assert_eq!(
                fs::metadata(sessions_dir(&env.core)).unwrap().permissions().mode() & 0o777,
                0o700,
                "existing 0755 sessions dir must be tightened to 0700"
            );
            append_usage(&env.core, &valid_id, &TokenUsage { ts: 2, prompt_tokens: 1, completion_tokens: 1, ..Default::default() });
            record_receipts(&env.core, &valid_id, vec![AgentEvent::Token { text: "u".into() }]);
            let mut persisted = msgs.len();
            let mut extended = msgs.clone();
            extended.push(ChatMessage::user("resumed"));
            assert!(save_messages(&env.core, &valid_id, &extended, &mut persisted, false));
            for p in [&usage_p, &events_p, &msgs_p] {
                let m = fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(m, 0o600, "existing 0644 {} must be tightened to 0600, got {m:o}", p.display());
            }
            let sym_target_dir = env.dir.join("outside-dir");
            fs::create_dir(&sym_target_dir).unwrap();
            fs::set_permissions(&sym_target_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let sym_dir = env.dir.join("sym-dir");
            std::os::unix::fs::symlink(&sym_target_dir, &sym_dir).unwrap();
            let _ = create_dir_private(&sym_dir);
            assert_eq!(
                fs::metadata(&sym_target_dir).unwrap().permissions().mode() & 0o777,
                0o755,
                "create_dir_private must not chmod through a symlink"
            );

            // Symlink planted in session file slot is rejected by O_NOFOLLOW.
            let target = env.dir.join("outside.txt");
            fs::write(&target, "{\"role\":\"user\",\"content\":\"secret\"}\n").unwrap();
            let mp = messages_path(&env.core, &valid_id);
            fs::remove_file(&mp).unwrap();
            std::os::unix::fs::symlink(&target, &mp).unwrap();
            assert!(load_messages(&env.core, &valid_id).is_err(), "load_messages must refuse symlink");
        }
    }
}
