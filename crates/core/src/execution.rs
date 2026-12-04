use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};
use tokio::{
    fs as tfs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::{sleep, timeout, Instant},
};
use crate::state::CancelToken;
use crate::types::{AgentEvent, AgentEventEnvelope};
const READ_CHUNK_BYTES: usize = 8 * 1024;
const TERMINATION_GRACE: Duration = Duration::from_millis(250);
const EXIT_SPAWN_WAIT: Duration = TERMINATION_GRACE;
pub const LEFT_BEHIND_GRACE: Duration = Duration::from_millis(50);
const GROUP_EXIT_POLL: Duration = Duration::from_millis(2);
const LEFT_RUNNING_AFTER: Duration = Duration::from_millis(50);
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(1);
const DETACHED_DRAIN_GRACE: Duration = Duration::from_millis(150);
pub const CANCEL_SETTLE: Duration =
    TERMINATION_GRACE.saturating_mul(4).saturating_add(OUTPUT_DRAIN_GRACE);
const SPILL_LOG_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const REDRAW_LINE_BYTES: usize = 8 * 1024;
const SPAM_CHUNK_BYTES: usize = 1024;
const SPAM_WINDOW_CHUNKS: usize = 32;
const SPAM_MIN_BYTES: u64 = 4 * 1024 * 1024;
const SPAM_MIN_ELAPSED_SECS: u64 = 15;
const SPAM_GAP_RESET_SECS: u64 = 5;
const RECORD_CUT_BYTES: u64 = 4096;
const RECORD_CLOSE_WAIT: Duration = Duration::from_millis(100);
pub const LIFELINE_FLAG: &str = "--lifeline";
pub(crate) fn timeout_secs(secs: u64) -> Duration {
    #[cfg(not(test))]
    let second = Duration::from_secs(1);
    #[cfg(test)]
    let second = TEST_SECOND.with(std::cell::Cell::get);
    second.saturating_mul(u32::try_from(secs).unwrap_or(u32::MAX))
}
#[cfg(test)]
thread_local! {
    static TEST_SECOND: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::from_secs(1)) };
}
#[cfg(test)]
pub(crate) const TRIAL_SECONDS: [Duration; 4] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(250),
    Duration::from_secs(1),
];
#[cfg(test)]
pub(crate) fn short_seconds(second: Duration) -> ShortSeconds {
    ShortSeconds(TEST_SECOND.with(|cell| cell.replace(second)))
}
#[cfg(test)]
pub(crate) struct ShortSeconds(Duration);
#[cfg(test)]
impl Drop for ShortSeconds {
    fn drop(&mut self) { TEST_SECOND.with(|cell| cell.set(self.0)); }
}
pub(crate) struct ProcessRequest {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub stdin: StdinMode,
    pub timeout: Duration,
    pub idle_watch: IdleWatch,
    pub capture: CaptureSpec,
    pub env_allowlist: Option<Vec<String>>,
    pub self_link: bool,
    pub env: Vec<(OsString, OsString)>,
}
pub(crate) enum StdinMode { Null, Bytes(Vec<u8>) }
impl StdinMode {
    pub(crate) fn json_line(value: &serde_json::Value) -> Self {
        let mut bytes = value.to_string().into_bytes();
        bytes.push(b'\n');
        Self::Bytes(bytes)
    }
}
#[derive(Clone, Default)]
pub(crate) struct CaptureSpec {
    pub head_bytes: usize,
    pub tail_bytes: usize,
    pub spill_dir: Option<PathBuf>,
    pub spill_bytes_per_stream: usize,
    pub redraws: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleWatch { Off, AfterIdle(Duration), AfterMemoryKill, AfterMemoryKillOrIdle(Duration) }
pub(crate) enum Termination {
    Exited(ExitStatus),
    Cancelled,
    TimedOut,
    Stuck { idle: Duration, running: Vec<String>, after_memory_kill: bool },
}
pub(crate) struct CapturedStream { pub total_bytes: u64, pub head: Vec<u8>, pub tail: Vec<u8> }
impl CapturedStream {
    pub(crate) fn rendered_bytes(&self) -> Vec<u8> {
        let total = usize::try_from(self.total_bytes).unwrap_or(usize::MAX);
        let retained = self.head.len().saturating_add(self.tail.len());
        if total <= retained {
            if total <= self.head.len() { return self.head[..total].to_vec(); }
            if total <= self.tail.len() { return self.tail[self.tail.len() - total..].to_vec(); }
            return [self.head.as_slice(), &self.tail[retained - total..]].concat();
        }
        if self.head.is_empty() { return self.tail.clone(); }
        if self.tail.is_empty() { return self.head.clone(); }
        [self.head.as_slice(), b"\n[openmax: output truncated]\n", self.tail.as_slice()].concat()
    }
}
pub(crate) struct ProcessOutput {
    pub termination: Termination,
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
    pub log_path: Option<PathBuf>,
    pub log_truncated: bool,
    pub left_running: Option<LeftRunning>,
    pub woke_sleep: Option<i32>,
    pub detached_pids: Vec<(u32, u64)>,
    pub oom_killed: bool,
    pub silent_before_timeout: Option<Duration>,
    pub had_output: bool,
    pub spam_loop: Option<(u64, String)>,
}
#[derive(Debug, Default)]
pub(crate) struct LeftRunning { pub stopped: Vec<String>, pub detached: Vec<String> }
#[derive(Debug)]
pub(crate) enum ProcessError { Spawn(io::Error), Wait(io::Error) }
impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to spawn process: {e}"),
            Self::Wait(e) => write!(f, "failed while supervising process: {e}"),
        }
    }
}
impl std::error::Error for ProcessError {}
struct StreamCapture {
    stream: CapturedStream,
    redraws: Option<(Redraws, Vec<u8>)>,
    prefix: Vec<u8>,
    spill_path: Option<PathBuf>,
    spill_file: Option<tfs::File>,
    written: usize,
    omitted: u64,
    spill_disabled: bool,
    capture: CaptureSpec,
    name: &'static str,
}
impl StreamCapture {
    fn new(capture: CaptureSpec, name: &'static str) -> Self {
        let head = Vec::with_capacity(capture.head_bytes);
        let tail = Vec::with_capacity(capture.tail_bytes);
        let prefix = Vec::with_capacity(capture.head_bytes.max(capture.tail_bytes));
        Self {
            stream: CapturedStream { total_bytes: 0, head, tail },
            redraws: capture.redraws.then(Default::default),
            prefix,
            spill_path: None,
            spill_file: None,
            written: 0,
            omitted: 0,
            spill_disabled: false,
            capture,
            name,
        }
    }
    async fn push(&mut self, chunk: &[u8]) {
        let Some((mut r, mut shown)) = self.redraws.take() else { return self.keep(chunk).await };
        shown.clear();
        r.push(chunk, &mut shown);
        self.keep(&shown).await;
        self.redraws = Some((r, shown));
    }
    async fn keep(&mut self, chunk: &[u8]) {
        self.stream.total_bytes = self.stream.total_bytes.saturating_add(chunk.len() as u64);
        let head_rem = self.capture.head_bytes.saturating_sub(self.stream.head.len());
        self.stream.head.extend_from_slice(&chunk[..chunk.len().min(head_rem)]);
        let lim = self.capture.tail_bytes;
        if lim > 0 {
            if chunk.len() >= lim {
                self.stream.tail.clear();
                self.stream.tail.extend_from_slice(&chunk[chunk.len() - lim..]);
            } else {
                let over = self.stream.tail.len().saturating_add(chunk.len()).saturating_sub(lim);
                if over > 0 { self.stream.tail.drain(..over); }
                self.stream.tail.extend_from_slice(chunk);
            }
        }
        let thresh = self.capture.head_bytes.saturating_add(lim);
        if self.spill_file.is_none() {
            let avail = thresh.saturating_sub(self.prefix.len());
            self.prefix.extend_from_slice(&chunk[..chunk.len().min(avail)]);
            if self.stream.total_bytes <= thresh as u64 { return; }
        }
        let prev = self.stream.total_bytes.saturating_sub(chunk.len() as u64) as usize;
        let already = self.prefix.len().saturating_sub(prev);
        self.spill(if already < chunk.len() { &chunk[already..] } else { &[] }).await;
    }
    async fn spill(&mut self, tail: &[u8]) {
        if self.spill_disabled { return; }
        let cap = self.capture.spill_bytes_per_stream;
        if self.spill_file.is_none() {
            let Some(dir) = self.capture.spill_dir.as_ref() else { self.spill_disabled = true; return; };
            let path = dir.join(format!(".openmax-{}-{}.tmp", self.name, uuid::Uuid::new_v4()));
            let opened = match tfs::create_dir_all(dir).await {
                Ok(()) => tfs::File::create(&path).await.ok(),
                Err(_) => None,
            };
            let Some(mut file) = opened else { self.spill_disabled = true; return; };
            if write_spill_bytes(&mut file, &self.prefix, cap, &mut self.written, &mut self.omitted).await.is_err() {
                let _ = tfs::remove_file(&path).await;
                self.spill_disabled = true;
                return;
            }
            (self.spill_path, self.spill_file) = (Some(path), Some(file));
        }
        if let Some(file) = self.spill_file.as_mut().filter(|_| !tail.is_empty()) {
            if write_spill_bytes(file, tail, cap, &mut self.written, &mut self.omitted).await.is_err() {
                self.spill_file = None;
                if let Some(p) = self.spill_path.take() { let _ = tfs::remove_file(p).await; }
                self.spill_disabled = true;
            }
        }
    }
    async fn finish(mut self) -> io::Result<FinishedStream> {
        if let Some((r, _)) = self.redraws.take() { self.keep(&r.finish()).await; }
        if let Some(mut file) = self.spill_file.take() {
            if self.omitted > 0 {
                let note = format!("\n[openmax: {} bytes omitted from {} output log]\n", self.omitted, self.name);
                let _ = file.write_all(note.as_bytes()).await;
            }
            let _ = file.flush().await;
        }
        Ok(FinishedStream { stream: self.stream, spill_path: self.spill_path, omitted: self.omitted > 0 })
    }
}
async fn write_spill_bytes(file: &mut tfs::File, bytes: &[u8], cap: usize, written: &mut usize, omitted: &mut u64) -> io::Result<()> {
    let kept = bytes.len().min(cap.saturating_sub(*written));
    if kept > 0 {
        file.write_all(&bytes[..kept]).await?;
        *written += kept;
    }
    *omitted = omitted.saturating_add(bytes.len().saturating_sub(kept) as u64);
    Ok(())
}
struct FinishedStream { stream: CapturedStream, spill_path: Option<PathBuf>, omitted: bool }
#[derive(Default)]
struct Redraws { line: Vec<u8>, returned: bool, passing: bool }
impl Redraws {
    fn push(&mut self, mut rest: &[u8], out: &mut Vec<u8>) {
        if !self.returned && !rest.contains(&b'\r') {
            if let Some(end) = rest.iter().rposition(|&b| b == b'\n') {
                out.append(&mut self.line);
                out.extend_from_slice(&rest[..=end]);
                self.passing = false;
                rest = &rest[end + 1..];
            }
            return self.text(rest, out);
        }
        let mut start = 0;
        for (at, &b) in rest.iter().enumerate() {
            if b != b'\r' && b != b'\n' { continue; }
            self.text(&rest[start..at], out);
            if b == b'\n' {
                out.append(&mut self.line);
                if std::mem::take(&mut self.returned) { out.push(b'\r'); }
                out.push(b'\n');
                self.passing = false;
            } else {
                self.returned = true;
            }
            start = at + 1;
        }
        self.text(&rest[start..], out);
    }
    fn text(&mut self, text: &[u8], out: &mut Vec<u8>) {
        if text.is_empty() { return; }
        if std::mem::take(&mut self.returned) {
            self.line.clear();
            if std::mem::take(&mut self.passing) { out.push(b'\r'); }
        }
        if self.passing || self.line.len() + text.len() > REDRAW_LINE_BYTES {
            out.append(&mut self.line);
            out.extend_from_slice(text);
            self.passing = true;
        } else {
            self.line.extend_from_slice(text);
        }
    }
    fn finish(self) -> Vec<u8> { self.line }
}
pub(crate) struct Progress {
    pub(crate) events: tokio::sync::mpsc::UnboundedSender<AgentEventEnvelope>,
    pub(crate) ids: (String, String),
    pub(crate) found: Vec<(String, String)>,
    pub(crate) seen: Mutex<(Option<Instant>, u64, String, bool)>,
}
impl Progress {
    fn saw(&self, chunk: &[u8], mid: &mut bool, closed: bool) -> Option<Instant> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let (sent, lines, last, grew) = &mut *seen;
        let raw = String::from_utf8_lossy(chunk);
        let text = crate::providers::redact(&raw, &self.found);
        let end = |c: char| matches!(c, '\n' | '\r');
        let ends = text.matches(end).count();
        let mut parts = Vec::new();
        for (_, v) in &self.found {
            if v.trim().len() >= 12 {
                parts.extend(v.split(end).map(str::trim).filter(|p| !p.is_empty()));
            }
        }
        let shown = text.split(end).take(ends).skip(usize::from(*mid)).map(str::trim)
            .filter(|t| !t.is_empty() && !parts.iter().any(|p| t.starts_with(p) || t.ends_with(p)))
            .last();
        if let Some(t) = shown { *last = t.into(); }
        *lines += chunk.iter().filter(|&&b| b == b'\n').count() as u64;
        if let Some(c) = text.chars().last() { *mid = !end(c); }
        *grew |= ends > 0;
        let next = sent.map(|at| at + Duration::from_millis(250));
        if !*grew || next.is_some_and(|n| !closed && Instant::now() < n) {
            return next.filter(|_| *grew);
        }
        let (session_id, call_id) = self.ids.clone();
        let event = AgentEvent::ToolProgress { call_id, line: last.clone(), lines: *lines };
        let _ = self.events.send(AgentEventEnvelope { session_id, event });
        (*sent, *grew) = (Some(Instant::now()), false);
        None
    }
}
fn fnv1a_64(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes { h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3); }
    h
}
fn inner_lines(chunk: &[u8]) -> Option<&[u8]> {
    let first = chunk.iter().position(|&b| b == b'\n')?;
    let last = chunk.iter().rposition(|&b| b == b'\n')?;
    (last > first).then(|| &chunk[first + 1..last])
}
fn chunk_spam_signature(chunk: &[u8]) -> (u64, u64) {
    let raw = fnv1a_64(0xcbf29ce484222325, chunk);
    let line_sig = inner_lines(chunk).filter(|s| s.len() + 1 > SPAM_CHUNK_BYTES / 2).and_then(|s| {
        let mut uniq: Vec<&[u8]> = Vec::with_capacity(16);
        for l in s.split(|&b| b == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l)) {
            if l.is_empty() || uniq.contains(&l) { continue; }
            if uniq.len() == 16 { return None; }
            uniq.push(l);
        }
        if uniq.is_empty() { return None; }
        uniq.sort_unstable();
        Some(uniq.into_iter().fold(fnv1a_64(0xcbf29ce484222325, b"L"), |h, l| fnv1a_64(fnv1a_64(h, l), b"\n")))
    });
    (line_sig.unwrap_or(raw), raw)
}
fn extract_spam_sample(chunk: &[u8]) -> String {
    let slice = inner_lines(chunk)
        .and_then(|s| {
            s.split(|&b| b == b'\n')
                .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                .find(|l| l.iter().any(|b| !b.is_ascii_whitespace()))
        })
        .unwrap_or(chunk);
    let raw = String::from_utf8_lossy(&slice[..slice.len().min(256)]);
    let one = crate::text::one_line(raw.trim()).replace('"', "'");
    if one.is_empty() { "(whitespace)".into() } else { crate::client::truncate(&one, 60) }
}
struct SpamWatchState {
    ring: VecDeque<(u64, u64)>,
    last_chunk_at: Duration,
    streak_started: Option<Duration>,
    repeated_bytes: u64,
    fired: Option<(Duration, u64, String)>,
}
struct SpamWatch {
    started: Instant,
    min_bytes: u64,
    min_elapsed: Duration,
    gap_reset: Duration,
    disabled: bool,
    triggered: AtomicBool,
    state: Mutex<SpamWatchState>,
    notify: tokio::sync::Notify,
}
impl SpamWatch {
    #[cfg(test)]
    fn new(started: Instant, min_bytes: u64, min_elapsed: Duration, gap_reset: Duration) -> Self {
        Self::with_disabled(started, min_bytes, min_elapsed, gap_reset, false)
    }
    fn with_disabled(
        started: Instant, min_bytes: u64, min_elapsed: Duration, gap_reset: Duration, disabled: bool,
    ) -> Self {
        let state = SpamWatchState {
            ring: VecDeque::with_capacity(SPAM_WINDOW_CHUNKS),
            last_chunk_at: Duration::ZERO,
            streak_started: None,
            repeated_bytes: 0,
            fired: None,
        };
        Self {
            started, min_bytes, min_elapsed, gap_reset, disabled,
            triggered: AtomicBool::new(false),
            state: Mutex::new(state),
            notify: tokio::sync::Notify::new(),
        }
    }
    fn observe_chunk(&self, chunk: &[u8]) {
        if self.disabled || self.triggered.load(Ordering::Relaxed) { return; }
        let (elapsed, (sig, raw)) = (self.started.elapsed(), chunk_spam_signature(chunk));
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.fired.is_some() { return; }
        if !s.ring.is_empty() && elapsed.saturating_sub(s.last_chunk_at) > self.gap_reset {
            s.ring.clear();
            (s.repeated_bytes, s.streak_started) = (0, None);
        }
        s.last_chunk_at = elapsed;
        if s.ring.len() == SPAM_WINDOW_CHUNKS { s.ring.pop_front(); }
        s.ring.push_back((sig, raw));
        if s.ring.len() < SPAM_WINDOW_CHUNKS { return; }
        let repetitive = s.ring.iter().filter(|&&(x, _)| x == sig).count() * 10 > SPAM_WINDOW_CHUNKS * 9
            || (s.ring.iter().filter(|&&(_, r)| r == raw).count() >= 2 && {
                let (mut uniq, mut n) = ([0u64; SPAM_WINDOW_CHUNKS], 0usize);
                for &(_, r) in &s.ring {
                    if !uniq[..n].contains(&r) { uniq[n] = r; n += 1; }
                }
                (SPAM_WINDOW_CHUNKS - n) * 10 > SPAM_WINDOW_CHUNKS * 9
            });
        if !repetitive {
            (s.repeated_bytes, s.streak_started) = (0, None);
            return;
        }
        let streak = *s.streak_started.get_or_insert(elapsed);
        let add = if s.repeated_bytes == 0 { SPAM_WINDOW_CHUNKS * SPAM_CHUNK_BYTES } else { SPAM_CHUNK_BYTES };
        s.repeated_bytes = s.repeated_bytes.saturating_add(add as u64);
        if s.repeated_bytes >= self.min_bytes && elapsed.saturating_sub(streak) >= self.min_elapsed {
            s.fired = Some((elapsed, s.repeated_bytes, extract_spam_sample(chunk)));
            self.triggered.store(true, Ordering::Release);
            drop(s);
            self.notify.notify_waiters();
        }
    }
    async fn wait_triggered(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.triggered.load(Ordering::Acquire) { notified.await; }
    }
    fn info(&self) -> Option<(Duration, u64, String)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fired.clone()
    }
}
struct SpamChunker { watch: Arc<SpamWatch>, buf: [u8; SPAM_CHUNK_BYTES], len: usize }
impl SpamChunker {
    fn new(watch: Arc<SpamWatch>) -> Self { Self { watch, buf: [0; SPAM_CHUNK_BYTES], len: 0 } }
    fn push(&mut self, mut bytes: &[u8]) {
        if self.watch.triggered.load(Ordering::Relaxed) { return; }
        if self.len > 0 {
            let take = bytes.len().min(SPAM_CHUNK_BYTES - self.len);
            self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
            self.len += take;
            bytes = &bytes[take..];
            if self.len == SPAM_CHUNK_BYTES {
                self.watch.observe_chunk(&self.buf);
                self.len = 0;
            }
        }
        while bytes.len() >= SPAM_CHUNK_BYTES {
            self.watch.observe_chunk(&bytes[..SPAM_CHUNK_BYTES]);
            bytes = &bytes[SPAM_CHUNK_BYTES..];
        }
        if !bytes.is_empty() {
            self.buf[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
        }
    }
}
#[derive(Clone)]
struct DrainWatch {
    progress: Option<Arc<Progress>>,
    output_bytes: Arc<AtomicU64>,
    started: Instant,
    last_output_ms: Arc<AtomicU64>,
    spam: Arc<SpamWatch>,
}
async fn drain_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    capture: CaptureSpec,
    name: &'static str,
    stop: Arc<CancelToken>,
    watch: Option<DrainWatch>,
) -> io::Result<FinishedStream> {
    let (mut buf, mut chunk, mut mid, mut due) =
        (StreamCapture::new(capture, name), [0_u8; READ_CHUNK_BYTES], false, None);
    let mut spam = watch.as_ref().map(|w| SpamChunker::new(w.spam.clone()));
    let prog = watch.as_ref().and_then(|w| w.progress.as_ref());
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return buf.finish().await,
            count = reader.read(&mut chunk) => {
                let n = count?;
                if n == 0 {
                    if let (Some(p), Some(_)) = (prog, due) { p.saw(&[], &mut mid, true); }
                    return buf.finish().await;
                }
                if let Some(w) = &watch {
                    w.output_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    w.last_output_ms.store(w.started.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                if let Some(sc) = &mut spam { sc.push(&chunk[..n]); }
                buf.push(&chunk[..n]).await;
                due = prog.and_then(|p| p.saw(&chunk[..n], &mut mid, false));
            }
            _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                due = prog.and_then(|p| p.saw(&[], &mut mid, false));
            }
        }
    }
}
#[cfg(unix)]
fn self_link_dir() -> Option<PathBuf> {
    static TARGET: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    let (exe, dir) = TARGET.get_or_init(|| {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        let digest = crate::text::sha256_hex(exe.as_os_str().as_encoded_bytes());
        let uid = unsafe { libc::geteuid() };
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute() && d.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        Some((exe, base.join(format!("openmax-{uid}-{}", &digest[..16]))))
    }).as_ref()?;
    ensure_self_link(dir, exe).ok()?;
    Some(dir.clone())
}
#[cfg(not(unix))]
fn self_link_dir() -> Option<PathBuf> { None }
#[cfg(unix)]
fn ensure_self_link(dir: &Path, exe: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(dir) {
        if e.kind() != io::ErrorKind::AlreadyExists { return Err(e); }
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("self link directory is not private to this account"));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let staged = name.to_str().and_then(|n| n.strip_prefix(".openmax-")).is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        if name == "openmax" || staged { continue; }
        let res = match entry.file_type() {
            Ok(k) if k.is_dir() => fs::remove_dir_all(entry.path()),
            _ => fs::remove_file(entry.path()),
        };
        if let Err(e) = res { if e.kind() != io::ErrorKind::NotFound { return Err(e); } }
    }
    let link = dir.join("openmax");
    if fs::read_link(&link).ok().as_deref() != Some(exe) {
        let staged = dir.join(format!(".openmax-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(exe, &staged)?;
        if let Err(e) = fs::rename(&staged, &link) {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }
    }
    fs::metadata(&link).map(|_| ())
}
fn path_with_self_link(dir: &Path, inherited: &OsStr) -> Option<OsString> {
    let entries = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(inherited).filter(|e| e != dir));
    std::env::join_paths(entries).ok()
}
#[inline(never)]
fn command_defaults(command: &mut Command) {
    for (k, v) in [
        ("EMAIL", "openmax@localhost"),
        ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never"),
        ("PYTHONUNBUFFERED", "1"),
        ("DEBIAN_FRONTEND", "noninteractive"),
    ] {
        if std::env::var_os(k).is_none() { command.env(k, v); }
    }
}
pub(crate) async fn run_process(
    request: ProcessRequest, cancel: Arc<CancelToken>,
) -> Result<ProcessOutput, ProcessError> {
    run_process_watching(request, cancel, Vec::new(), None).await
}
pub(crate) async fn run_process_watching(
    request: ProcessRequest,
    cancel: Arc<CancelToken>,
    wake_on_exit: Vec<(u32, u64)>,
    progress: Option<Progress>,
) -> Result<ProcessOutput, ProcessError> {
    let mut cmd = Command::new(&request.program);
    cmd.args(&request.args).current_dir(&request.cwd).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(names) = &request.env_allowlist {
        cmd.env_clear();
        for n in ["PATH", "HOME", "LANG", "TERM"].into_iter().chain(names.iter().map(String::as_str)) {
            if let Some(v) = std::env::var_os(n) { cmd.env(n, v); }
        }
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
    for (k, v) in &request.env { cmd.env(k, v); }
    // Always mark agent-spawned child and strip human attestation.
    cmd.env("OPENMAX_SESSION", "1").env_remove("OPENMAX_HUMAN_ATTEST");
    command_defaults(&mut cmd);
    if request.self_link {
        if let Some(inh) = std::env::var_os("PATH") {
            let p = self_link_dir().and_then(|d| path_with_self_link(&d, &inh)).unwrap_or(inh);
            cmd.env("PATH", p);
        }
    }
    if let Ok(exe) = std::env::current_exe() { cmd.env("OPENMAX_BIN", exe); }
    #[cfg(target_os = "linux")]
    let call_tag = (request.self_link && request.env_allowlist.is_none()).then(|| {
        static CALL_SEQ: AtomicU64 = AtomicU64::new(1);
        let tag = format!("{}-{}", std::process::id(), CALL_SEQ.fetch_add(1, Ordering::Relaxed));
        cmd.env("OPENMAX_CALL_ID", &tag);
        tag
    });
    #[cfg(not(target_os = "linux"))]
    let call_tag: Option<String> = None;
    cmd.stdin(match request.stdin { StdinMode::Null => Stdio::null(), StdinMode::Bytes(_) => Stdio::piped() });
    configure_process_group(cmd.as_std_mut());
    #[cfg(all(test, unix))]
    hold_before_exec(&mut cmd);
    let oom_before = if cfg!(target_os = "linux") { memory_kill_counter() } else { None };
    let memory = match request.idle_watch {
        IdleWatch::AfterMemoryKill | IdleWatch::AfterMemoryKillOrIdle(_) => oom_before.clone(),
        _ => None,
    };
    let (mut child, group) = GroupGuard::spawn(&mut cmd)?;
    let (started, pid) = (Instant::now(), child.id());
    let leader_start = pid.and_then(start_time);
    let stdout = child.stdout.take().ok_or_else(|| ProcessError::Wait(io::Error::other("stdout pipe unavailable")))?;
    let stderr = child.stderr.take().ok_or_else(|| ProcessError::Wait(io::Error::other("stderr pipe unavailable")))?;
    let drain_stop = Arc::new(CancelToken::default());
    let output_bytes = Arc::new(AtomicU64::new(0));
    let last_output_ms = Arc::new(AtomicU64::new(0));
    let spam_off = std::env::var("OPENMAX_DISABLE_SPAM_WATCH").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let spam = Arc::new(SpamWatch::with_disabled(
        started, SPAM_MIN_BYTES, timeout_secs(SPAM_MIN_ELAPSED_SECS), timeout_secs(SPAM_GAP_RESET_SECS), spam_off,
    ));
    let watch = DrainWatch {
        progress: progress.map(Arc::new),
        output_bytes: output_bytes.clone(),
        started,
        last_output_ms: last_output_ms.clone(),
        spam: spam.clone(),
    };
    let out_task = tokio::spawn(drain_stream(stdout, request.capture.clone(), "stdout", drain_stop.clone(), Some(watch.clone())));
    let err_task = tokio::spawn(drain_stream(stderr, request.capture.clone(), "stderr", drain_stop.clone(), Some(watch)));
    let stdin_task = match request.stdin {
        StdinMode::Null => None,
        StdinMode::Bytes(bytes) => child.stdin.take().map(|mut stdin| tokio::spawn(async move {
            match stdin.write_all(&bytes).await {
                Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e),
                _ => Ok(()),
            }
        })),
    };
    let (termination, left_running, mut detached_pids, woke_sleep, spam_loop) = supervise_child(
        &mut child, pid, request.timeout, (request.idle_watch, memory), &cancel, wake_on_exit, &output_bytes, &spam,
    ).await?;
    group.settled();
    let elapsed_at_end = started.elapsed();
    if let Some(tag) = call_tag.as_deref() { detached_pids.extend(detached_with_tag(tag, leader_start)); }
    if let Some(task) = stdin_task { finish_stdin_task(task).await; }
    let grace = if detached_pids.is_empty() { OUTPUT_DRAIN_GRACE } else { DETACHED_DRAIN_GRACE };
    let (stdout, stderr) = join_streams(out_task, err_task, drain_stop, grace).await?;
    let cgroup_oom = oom_before.as_ref().is_some_and(|(p, b)| read_memory_kills(p).is_some_and(|n| n > *b));
    let oom_killed = cgroup_oom
        || matches!(&termination, Termination::Stuck { after_memory_kill: true, .. })
        || matches!(&termination, Termination::Exited(s) if status_is_oom_or_sigkill(s));
    let total = stdout.stream.total_bytes.saturating_add(stderr.stream.total_bytes);
    let silent_before_timeout = matches!(termination, Termination::TimedOut)
        .then(|| elapsed_at_end.saturating_sub(Duration::from_millis(last_output_ms.load(Ordering::Relaxed))));
    let limit = request.capture.head_bytes.saturating_add(request.capture.tail_bytes) as u64;
    let force = stdout.spill_path.is_none() && stderr.spill_path.is_none()
        && stdout.stream.total_bytes <= limit && stderr.stream.total_bytes <= limit && total > limit;
    let log_path = combine_logs(
        &request.capture.spill_dir, stdout.spill_path, stderr.spill_path, &stdout.stream, &stderr.stream, force,
    ).await?;
    Ok(ProcessOutput {
        termination,
        stdout: stdout.stream,
        stderr: stderr.stream,
        log_path,
        log_truncated: stdout.omitted || stderr.omitted,
        left_running,
        woke_sleep,
        detached_pids,
        oom_killed,
        silent_before_timeout,
        had_output: total > 0,
        spam_loop,
    })
}
fn status_is_oom_or_sigkill(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    if std::os::unix::process::ExitStatusExt::signal(status) == Some(libc::SIGKILL) { return true; }
    status.code() == Some(137)
}
async fn finish_stdin_task(mut task: tokio::task::JoinHandle<io::Result<()>>) {
    if timeout(TERMINATION_GRACE, &mut task).await.is_err() {
        task.abort();
        let _ = task.await;
    }
}
type Drain = tokio::task::JoinHandle<io::Result<FinishedStream>>;
async fn join_streams(
    mut stdout: Drain, mut stderr: Drain, stop: Arc<CancelToken>, drain_grace: Duration,
) -> Result<(FinishedStream, FinishedStream), ProcessError> {
    let joined = {
        let mut both = std::pin::pin!(async { tokio::join!(&mut stdout, &mut stderr) });
        match timeout(drain_grace, &mut both).await {
            Ok(j) => Some(j),
            Err(_) => { stop.cancel(); timeout(TERMINATION_GRACE, &mut both).await.ok() }
        }
    };
    let Some((so, se)) = joined else {
        stdout.abort();
        stderr.abort();
        return Err(ProcessError::Wait(io::Error::other("output drains did not stop after process termination")));
    };
    let fin = |r: Result<io::Result<FinishedStream>, tokio::task::JoinError>| {
        r.map_err(|e| ProcessError::Wait(io::Error::other(e)))?.map_err(ProcessError::Wait)
    };
    Ok((fin(so)?, fin(se)?))
}
async fn combine_logs(
    spill_dir: &Option<PathBuf>,
    stdout: Option<PathBuf>,
    stderr: Option<PathBuf>,
    out_s: &CapturedStream,
    err_s: &CapturedStream,
    force: bool,
) -> Result<Option<PathBuf>, ProcessError> {
    if stdout.is_none() && stderr.is_none() && !force { return Ok(None); }
    let Some(dir) = spill_dir else { return Ok(None) };
    let created = match tfs::create_dir_all(dir).await {
        Ok(()) => {
            prune_spill_dir(dir).await;
            let p = dir.join(format!("cmd-{}.log", uuid::Uuid::new_v4()));
            tfs::File::create(&p).await.ok().map(|f| (p, f))
        }
        Err(_) => None,
    };
    let mut res = None;
    if let Some((path, mut target)) = created {
        let copied = async {
            for (spill, stream, header) in [(&stdout, out_s, false), (&stderr, err_s, true)] {
                if header {
                    if spill.is_none() && stream.total_bytes == 0 { continue; }
                    target.write_all(b"\n[stderr]\n").await?;
                }
                match spill {
                    Some(p) => { tokio::io::copy(&mut tfs::File::open(p).await?, &mut target).await?; }
                    None => target.write_all(&stream.rendered_bytes()).await?,
                }
            }
            target.flush().await
        }.await;
        drop(target);
        if copied.is_ok() { res = Some(path); } else { let _ = tfs::remove_file(&path).await; }
    }
    for p in [stdout, stderr].into_iter().flatten() { let _ = tfs::remove_file(p).await; }
    Ok(res)
}
fn is_spill_entry_name(name: &std::ffi::OsStr) -> bool {
    let n = name.to_string_lossy();
    (n.starts_with("cmd-") && n.ends_with(".log")) || (n.starts_with(".openmax-") && n.ends_with(".tmp"))
}
pub(crate) fn prune_spill_dir_sync(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if !is_spill_entry_name(&entry.file_name()) { continue; }
        let Ok(m) = entry.metadata().and_then(|m| m.modified()) else { continue };
        if now.duration_since(m).is_ok_and(|age| age > SPILL_LOG_RETENTION) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
async fn prune_spill_dir(dir: &Path) {
    let Ok(mut entries) = tfs::read_dir(dir).await else { return };
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !is_spill_entry_name(&entry.file_name()) { continue; }
        let Ok(m) = entry.metadata().await.and_then(|m| m.modified()) else { continue };
        if now.duration_since(m).is_ok_and(|age| age > SPILL_LOG_RETENTION) {
            let _ = tfs::remove_file(entry.path()).await;
        }
    }
}
type SupervisedResult = (Termination, Option<LeftRunning>, Vec<(u32, u64)>, Option<i32>, Option<(u64, String)>);
#[allow(clippy::too_many_arguments)]
async fn supervise_child(
    child: &mut Child,
    pid: Option<u32>,
    limit: Duration,
    (idle_watch, memory): (IdleWatch, Option<(PathBuf, u64)>),
    cancel: &CancelToken,
    wake_on_exit: Vec<(u32, u64)>,
    output_bytes: &AtomicU64,
    spam_watch: &SpamWatch,
) -> Result<SupervisedResult, ProcessError> {
    let stuck = async {
        let Some(pid) = pid else { return std::future::pending::<(Duration, Vec<String>, bool)>().await };
        let mem_after = |mem: Option<(PathBuf, u64)>, secs: u64| async move {
            let Some((path, before)) = mem else { return std::future::pending().await };
            while !read_memory_kills(&path).is_some_and(|now| now > before) { sleep(timeout_secs(5)).await; }
            let (idle, running) = watch_for_stuck(pid, timeout_secs(secs), false, output_bytes).await;
            (idle, running, true)
        };
        match idle_watch {
            IdleWatch::Off => std::future::pending().await,
            IdleWatch::AfterIdle(after) => {
                let (idle, running) = watch_for_stuck(pid, after, false, output_bytes).await;
                (idle, running, false)
            }
            IdleWatch::AfterMemoryKill => mem_after(memory, 60).await,
            IdleWatch::AfterMemoryKillOrIdle(after) => tokio::select! {
                res = mem_after(memory, 30) => res,
                (idle, running) = watch_for_stuck(pid, after, true, output_bytes) => (idle, running, false),
            },
        }
    };
    let woke_sleep = AtomicI32::new(0);
    let watch_detached = async {
        if let Some(leader) = pid.filter(|_| !wake_on_exit.is_empty()) {
            wake_sleep_on_exit(leader, &wake_on_exit, &woke_sleep).await;
        }
        std::future::pending::<()>().await
    };
    let (termination, spam_loop) = tokio::select! {
        res = child.wait() => {
            let status = res.map_err(ProcessError::Wait)?;
            let woke = match woke_sleep.load(Ordering::Acquire) { 0 => None, s => Some(s) };
            let (left, detached) = stop_what_was_left_running(pid).await;
            return Ok((Termination::Exited(status), left, detached, woke, None));
        }
        _ = cancel.cancelled() => (Termination::Cancelled, None),
        _ = sleep(limit) => (Termination::TimedOut, None),
        (idle, running, after_memory_kill) = stuck => (Termination::Stuck { idle, running, after_memory_kill }, None),
        _ = spam_watch.wait_triggered() => {
            let (idle, bytes, sample) = spam_watch.info().unwrap_or_else(|| (spam_watch.started.elapsed(), 0, String::new()));
            (Termination::Stuck { idle, running: Vec::new(), after_memory_kill: false }, Some((bytes, sample)))
        }
        _ = watch_detached => unreachable!(),
    };
    if spam_loop.is_none() {
        if let (Some(leader), Termination::TimedOut | Termination::Stuck { .. }) = (pid, &termination) {
            flush_trailing_filter(leader, cancel).await;
        }
    }
    terminate_process_group(child, pid).await?;
    Ok((termination, None, Vec::new(), None, spam_loop))
}
#[inline(never)]
pub(crate) fn memory_kill_counter() -> Option<(PathBuf, u64)> {
    memory_kill_counter_at(Path::new("/proc/self/cgroup"), Path::new("/proc/self/mountinfo")).or_else(|| {
        let fallback = PathBuf::from("/sys/fs/cgroup/memory.events");
        read_memory_kills(&fallback).map(|n| (fallback, n))
    })
}
fn memory_kill_counter_at(cgroup: &Path, mountinfo: &Path) -> Option<(PathBuf, u64)> {
    let (groups, mounts) = (fs::read_to_string(cgroup).ok()?, fs::read_to_string(mountinfo).ok()?);
    let has_mem = |c: &str| c.split(',').any(|n| n == "memory");
    let clean = |p: &str| p.starts_with('/') && !p.contains('\\') && !p.split('/').any(|s| s == "..");
    mounts.lines().find_map(|line| {
        let (fields, fs_fields) = line.split_once(" - ")?;
        let mut fs_it = fs_fields.split_ascii_whitespace();
        let (unified, file) = match fs_it.next()? {
            "cgroup2" => (true, "memory.events"),
            "cgroup" if has_mem(fs_it.nth(1)?) => (false, "memory.oom_control"),
            _ => return None,
        };
        let (_, group) = groups
            .lines()
            .filter_map(|l| l.split_once(':')?.1.split_once(':'))
            .find(|(c, _)| if unified { c.is_empty() } else { has_mem(c) })?;
        let mut it = fields.split_ascii_whitespace().skip(3);
        let (root, mount) = (it.next()?, it.next()?);
        if !clean(root) || !clean(mount) || !clean(group) { return None; }
        let path = Path::new(mount).join(Path::new(group).strip_prefix(root).ok()?).join(file);
        read_memory_kills(&path).map(|n| (path, n))
    })
}
fn read_memory_kills(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.lines().find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())
}
async fn watch_for_stuck(
    session: u32, after: Duration, conservative: bool, output_bytes: &AtomicU64,
) -> (Duration, Vec<String>) {
    let sample = (after / 12).clamp(Duration::from_millis(50), Duration::from_secs(5));
    let (mut last, mut idle) = (None, Duration::ZERO);
    loop {
        sleep(sample).await;
        let bytes = output_bytes.load(Ordering::Relaxed);
        let now = tokio::task::spawn_blocking(move || session_activity(session, conservative)).await.ok().flatten();
        let snap = now.map(|(c, p, r)| ((c, bytes), p, r));
        idle = match (&snap, &last) {
            (Some((n, false, _)), Some((l, _, _))) if n == l => idle + sample,
            _ => Duration::ZERO,
        };
        if idle >= after { return (idle, snap.map(|n| n.2).unwrap_or_default()); }
        last = snap;
    }
}
type Activity = Option<(Vec<(u32, u64, u64, u64)>, bool, Vec<String>)>;
#[cfg(target_os = "linux")]
fn session_activity(session: u32, conservative: bool) -> Activity {
    let read = |p: PathBuf| fs::read_to_string(p).ok();
    let mut pids: Vec<(u32, String)> = fs::read_dir("/proc").ok()?.flatten().filter_map(|e| {
        let stat = read(e.path().join("stat"))?;
        matches!(stat_group(&stat), Some((_, of, _)) if of == session)
            .then_some((e.file_name().to_str()?.parse().ok()?, stat))
    }).collect();
    pids.sort_unstable_by_key(|p| p.0);
    let (mut counters, mut protected, mut running) = (Vec::new(), false, Vec::new());
    for (pid, stat) in pids {
        let (dir, mut cpu) = (Path::new("/proc").join(pid.to_string()), 0);
        let io = read(dir.join("io"))?;
        let field = |k| io.lines().find_map(|l| l.strip_prefix(k)?.trim().parse::<u64>().ok());
        for task in fs::read_dir(dir.join("task")).ok()?.flatten().map(|t| t.path()) {
            cpu += read(task.join("schedstat"))?.split_whitespace().next()?.parse::<u64>().ok()?;
            let syscall = read(task.join("syscall"))?;
            let wchan = read(task.join("wchan")).unwrap_or_default();
            protected |= if conservative {
                conservative_wait(&wchan, &syscall)
            } else {
                wchan.trim() != "do_signal_stop" && timed_wait(&syscall)
            };
        }
        counters.push((pid, cpu, field("rchar:")?, field("wchar:")?));
        let name = stat.split_once('(').and_then(|(_, r)| r.rsplit_once(')')).map_or("?", |n| n.0);
        running.push(format!("{name} ({pid})"));
    }
    (!counters.is_empty()).then_some((counters, protected, running))
}
#[cfg(target_os = "linux")]
fn conservative_wait(wchan: &str, syscall_line: &str) -> bool {
    const WCHANS: &[&str] = &[
        "tcp_recvmsg", "sk_wait_data", "unix_stream_read_generic", "unix_dgram_recvmsg",
        "inet_csk_accept", "poll", "ep_poll", "select", "hrtimer", "futex_wait_queue", "futex_do_wait"
    ];
    const SOCK_SYSCALLS: &[u64] = if cfg!(target_arch = "x86_64") {
        &[42, 43, 45, 47, 288, 299]
    } else if cfg!(target_arch = "aarch64") {
        &[202, 203, 207, 212, 242, 243]
    } else { &[] };
    let w = wchan.trim();
    if w == "do_signal_stop" { return false; }
    if timed_wait(syscall_line) || WCHANS.iter().any(|p| w.contains(p)) { return true; }
    syscall_line.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()).is_some_and(|n| SOCK_SYSCALLS.contains(&n))
}
#[cfg(target_os = "linux")]
fn timed_wait(line: &str) -> bool {
    const WAITS: &[(u64, usize, bool)] = if cfg!(target_arch = "x86_64") {
        &[(35, 0, true), (230, 2, true), (23, 4, true), (7, 2, false), (271, 2, true),
          (270, 4, true), (232, 3, false), (281, 3, false), (441, 3, true), (202, 3, true)]
    } else if cfg!(target_arch = "aarch64") {
        &[(101, 0, true), (115, 2, true), (73, 2, true), (72, 4, true),
          (22, 3, false), (441, 3, true), (98, 3, true)]
    } else { &[] };
    let mut f = line.split_whitespace();
    let Some(Ok(num)) = f.next().map(str::parse::<u64>) else { return false };
    let args: Vec<_> = f.map(|a| u64::from_str_radix(a.trim_start_matches("0x"), 16).ok()).collect();
    WAITS.iter().any(|&(n, i, ptr)| {
        n == num && args.get(i).copied().flatten().is_some_and(|a| if ptr { a != 0 } else { a as u32 as i32 >= 0 })
    })
}
#[cfg(not(target_os = "linux"))]
fn session_activity(_: u32, _: bool) -> Activity { None }
pub(crate) fn track_detached(tracked: &Mutex<Vec<(u32, u64)>>, added: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let mut list = tracked.lock().unwrap_or_else(|e| e.into_inner());
    list.extend_from_slice(added);
    list.retain(|&(pid, start)| started(pid) == Some((start, false)));
    list.sort_unstable();
    list.dedup();
    list.clone()
}
async fn poll_while(dur: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + dur;
    while cond() {
        if Instant::now() >= deadline { return true; }
        sleep(GROUP_EXIT_POLL).await;
    }
    false
}
#[cfg(unix)]
fn pid_alive(pid: u32, was: Option<u64>) -> bool {
    was.map_or_else(|| unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }, |t| started(pid) == Some((t, false)))
}
#[cfg(unix)]
async fn wake_sleep_on_exit(leader: u32, watched: &[(u32, u64)], woke_sleep: &AtomicI32) {
    let (mut all_exited, mut checks) = (false, 0u8);
    loop {
        sleep(Duration::from_millis(if checks >= 10 { 250 } else { 100 })).await;
        checks = checks.saturating_add(1);
        if !all_exited {
            if watched.iter().any(|&(p, t)| started(p) == Some((t, false))) { continue; }
            all_exited = true;
        }
        let members = tokio::task::spawn_blocking(move || group_members(leader)).await.unwrap_or_default();
        if members.is_empty() { return; }
        if !members.iter().all(|m| matches!(m.2.as_str(), "sleep" | "bash" | "sh" | "dash" | "zsh")) { continue; }
        let sleeps: Vec<_> = members.iter().filter(|m| m.2 == "sleep").map(|m| (m.0, m.1)).collect();
        if sleeps.is_empty() { continue; }
        let mut woke = false;
        for (sig, ms) in [(libc::SIGPIPE, 50), (libc::SIGTERM, 50), (libc::SIGKILL, 0)] {
            let mut any = false;
            for &(p, was) in &sleeps {
                if pid_alive(p, was) && unsafe { libc::kill(p as libc::pid_t, sig) == 0 } {
                    woke_sleep.store(sig, Ordering::Release);
                    (any, woke) = (true, true);
                }
            }
            if !any || ms == 0 { break; }
            poll_while(Duration::from_millis(ms), || sleeps.iter().any(|&(p, w)| pid_alive(p, w))).await;
        }
        if woke { return; }
    }
}
#[cfg(not(unix))]
async fn wake_sleep_on_exit(_: u32, _: &[(u32, u64)], _: &AtomicI32) {}
#[cfg(unix)]
async fn flush_trailing_filter(leader: u32, cancel: &CancelToken) {
    let filter = |n: &str| matches!(n, "tail" | "head");
    let (filters, producers): (Vec<_>, Vec<_>) = tokio::task::spawn_blocking(move || group_members(leader))
        .await.unwrap_or_default().into_iter().filter(|m| m.0 != leader || filter(&m.2)).partition(|m| filter(&m.2));
    if cancel.is_cancelled() || filters.is_empty() || producers.is_empty() { return; }
    let sig_all = |sig| {
        for (p, w, _) in &producers { if pid_alive(*p, *w) { unsafe { libc::kill(*p as libc::pid_t, sig) }; } }
    };
    if !filters.iter().any(|(p, _, _)| *p == leader) { unsafe { libc::kill(leader as libc::pid_t, libc::SIGKILL) }; }
    sig_all(libc::SIGTERM);
    if poll_while(Duration::from_millis(100), || !cancel.is_cancelled() && producers.iter().any(|(p, w, _)| pid_alive(*p, *w))).await {
        sig_all(libc::SIGKILL);
    }
    poll_while(Duration::from_millis(150), || !cancel.is_cancelled() && filters.iter().any(|(p, w, _)| pid_alive(*p, *w))).await;
}
#[cfg(not(unix))]
async fn flush_trailing_filter(_: u32, _: &CancelToken) {}
#[cfg(unix)]
fn group_members(leader: u32) -> Vec<(u32, Option<u64>, String)> {
    if cfg!(target_os = "linux") {
        read_proc_stats().into_iter().filter(|p| p.4 == leader || p.5 == leader).map(|p| (p.0, start_time(p.0), p.1)).collect()
    } else {
        let out = std::process::Command::new("ps").args(["-axo", "pid=,pgid=,comm="]).output();
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        text.lines().filter_map(|l| {
            let (p, rest) = l.trim().split_once(char::is_whitespace)?;
            let (g, comm) = rest.trim_start().split_once(char::is_whitespace)?;
            let (p, g) = (p.parse().ok()?, g.parse::<u32>().ok()?);
            let name = Path::new(comm.trim()).file_name()?.to_str()?.to_owned();
            let s = (g == leader).then(|| started(p))?;
            s.is_none_or(|(_, z)| !z).then(|| (p, s.map(|(t, _)| t), name))
        }).collect()
    }
}
async fn terminate_process_group(child: &mut Child, pid: Option<u32>) -> Result<(), ProcessError> {
    stop_group(Some(child), pid, false);
    match timeout(TERMINATION_GRACE, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(ProcessError::Wait(e)),
        Err(_) => {
            stop_group(Some(child), pid, true);
            child.wait().await.map_err(ProcessError::Wait)?;
        }
    }
    let _ = terminate_remaining_group(pid).await;
    Ok(())
}
async fn stop_what_was_left_running(pid: Option<u32>) -> (Option<LeftRunning>, Vec<(u32, u64)>) {
    if !poll_while(LEFT_RUNNING_AFTER, || group_has_running_member(pid)).await {
        return (None, Vec::new());
    }
    let (stopped, mut detached) = pid.map(members_and_their_children_outside).unwrap_or_default();
    if !terminate_remaining_group(pid).await { return (None, Vec::new()); }
    detached.retain(|(p, s, _)| started(*p) == Some((*s, false)));
    let pids = detached.iter().map(|(p, s, _)| (*p, *s)).collect();
    (Some(LeftRunning { stopped, detached: detached.into_iter().map(|d| d.2).collect() }), pids)
}
#[cfg(target_os = "linux")]
fn detached_with_tag(tag: &str, min_start: Option<u64>) -> Vec<(u32, u64)> {
    let (needle, me) = (format!("OPENMAX_CALL_ID={tag}"), std::process::id());
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| {
        let pid: u32 = e.file_name().to_str()?.parse().ok()?;
        let (start, z) = (pid != me).then(|| started(pid))??;
        if z || min_start.is_some_and(|min| start < min) { return None; }
        fs::read(e.path().join("environ")).ok()?.split(|&b| b == 0).any(|v| v == needle.as_bytes()).then_some((pid, start))
    }).collect()
}
#[cfg(not(target_os = "linux"))]
fn detached_with_tag(_: &str, _: Option<u64>) -> Vec<(u32, u64)> { Vec::new() }
type ProcRow = (u32, String, bool, u32, u32, u32);
fn read_proc_stats() -> Vec<ProcRow> {
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| proc_stat(&e.path())).filter(|p| !p.2).collect()
}
fn members_and_their_children_outside(group: u32) -> (Vec<String>, Vec<(u32, u64, String)>) {
    let running = read_proc_stats();
    let named = |p: &ProcRow| format!("{} ({})", p.1, p.0);
    let member = |p: &&ProcRow| p.4 == group || p.5 == group;
    let members: Vec<_> = running.iter().filter(member).collect();
    let outside = running.iter().filter(|p| !member(p) && members.iter().any(|m| m.0 == p.3))
        .filter_map(|p| Some((p.0, start_time(p.0)?, named(p))));
    (members.iter().copied().map(named).collect(), outside.collect())
}
fn proc_stat(dir: &Path) -> Option<ProcRow> {
    let stat = String::from_utf8_lossy(&fs::read(dir.join("stat")).ok()?).into_owned();
    let (head, fields) = stat.rsplit_once(')')?;
    let (pid, name) = head.split_once(" (")?;
    let f: Vec<_> = fields.split_whitespace().take(4).collect();
    let exited = *f.first()? == "Z" && fs::read_dir(dir.join("task")).is_ok_and(|t| t.count() <= 1);
    let n = |i: usize| f.get(i)?.parse().ok();
    Some((pid.parse().ok()?, name.into(), exited, n(1)?, n(2)?, n(3)?))
}
async fn terminate_remaining_group(pid: Option<u32>) -> bool {
    if !group_has_running_member(pid) { return false; }
    stop_group(None, pid, false);
    if poll_while(TERMINATION_GRACE, || group_has_running_member(pid)).await {
        stop_group(None, pid, true);
    }
    true
}
#[cfg(unix)]
fn configure_process_group(command: &mut std::process::Command) {
    configure_process_group_opts(command, true);
}
#[cfg(unix)]
fn configure_process_group_opts(command: &mut std::process::Command, raise_oom: bool) {
    use std::os::unix::process::CommandExt;
    #[cfg(target_os = "linux")]
    let oom_adj: Option<([u8; 8], usize)> = raise_oom.then(|| {
        let parent = fs::read_to_string("/proc/self/oom_score_adj").ok().and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(0);
        let child = (parent + 500).min(1000);
        (child > parent).then(|| {
            let s = child.to_string();
            let mut buf = [0u8; 8];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            (buf, s.len())
        })
    }).flatten();
    #[cfg(not(target_os = "linux"))]
    let _ = raise_oom;
    // SAFETY: signal, setsid, open, write, and close are async-signal-safe with zero heap allocation.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            #[cfg(target_os = "linux")]
            if let Some((buf, len)) = oom_adj {
                let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    let _ = libc::write(fd, buf.as_ptr().cast(), len);
                    libc::close(fd);
                }
            }
            if libc::setsid() != -1 { Ok(()) } else { Err(io::Error::last_os_error()) }
        });
    }
}
#[cfg(not(unix))]
fn configure_process_group(_: &mut std::process::Command) {}
static LIVE_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static SPAWNING: Mutex<()> = Mutex::new(());
static EXITING: AtomicBool = AtomicBool::new(false);
fn live_groups() -> std::sync::MutexGuard<'static, Vec<u32>> {
    LIVE_GROUPS.lock().unwrap_or_else(|e| e.into_inner())
}
pub fn kill_process_groups() {
    EXITING.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + EXIT_SPAWN_WAIT;
    while !matches!(SPAWNING.try_lock(), Ok(_) | Err(std::sync::TryLockError::Poisoned(_)))
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    for &pid in live_groups().iter() { stop_group(None, Some(pid), true); }
    change_record(RecordChange::Clear);
}
struct GroupGuard(Option<u32>);
impl GroupGuard {
    fn spawn(command: &mut Command) -> Result<(Child, Self), ProcessError> {
        let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        if EXITING.load(Ordering::SeqCst) { return Err(ProcessError::Spawn(io::Error::other("openmax is exiting"))); }
        let child = command.spawn().map_err(ProcessError::Spawn)?;
        let pid = child.id();
        live_groups().extend(pid);
        if let Some(pid) = pid { record(pid); }
        Ok((child, Self(pid)))
    }
    fn release(&mut self, kill: bool) {
        if let Some(pid) = self.0.take() {
            forget(&mut live_groups(), pid);
            if kill { stop_group(None, Some(pid), true); }
            change_record(RecordChange::Strike(pid));
        }
    }
    fn settled(mut self) { self.release(false); }
}
fn forget(live: &mut Vec<u32>, pid: u32) {
    if let Some(at) = live.iter().position(|&l| l == pid) { live.swap_remove(at); }
}
impl Drop for GroupGuard {
    fn drop(&mut self) { self.release(true); }
}
static RUN_DIR: OnceLock<PathBuf> = OnceLock::new();
static RECORDER: OnceLock<Option<mpsc::Sender<RecordChange>>> = OnceLock::new();
enum RecordChange { Add(u32, u64), Strike(u32), Clear, Close(mpsc::Sender<()>) }
fn change_record(c: RecordChange) { if let Some(Some(r)) = RECORDER.get() { let _ = r.send(c); } }
fn keep_record(mut record: GroupRecord, changes: mpsc::Receiver<RecordChange>) {
    for change in changes {
        match change {
            RecordChange::Add(pid, start) => record.add(pid, start),
            RecordChange::Strike(pid) => record.strike(pid),
            RecordChange::Clear => record.live.clear(),
            RecordChange::Close(closed) => { close(record); let _ = closed.send(()); return; }
        }
        #[cfg(unix)]
        if record.file.is_some() { start_lifeline(&record.path, record.own_start); }
    }
}
struct GroupRecord {
    path: PathBuf, own_start: u64, file: Option<fs::File>, len: u64, first_len: u64, live: Vec<(u32, u64)>,
}
impl GroupRecord {
    fn new(path: PathBuf, own_start: u64) -> Self {
        Self { path, own_start, file: None, len: 0, first_len: 0, live: Vec::new() }
    }
    fn add(&mut self, pid: u32, start: u64) {
        self.live.push((pid, start));
        self.write(&format!("{pid} {start}\n"));
    }
    fn strike(&mut self, pid: u32) {
        let Some(at) = self.live.iter().position(|(l, _)| *l == pid) else { return };
        let (pid, start) = self.live.swap_remove(at);
        if self.live.is_empty() && self.len > RECORD_CUT_BYTES {
            use std::io::Seek;
            if let Some(mut f) = self.file.as_ref() {
                #[expect(clippy::disallowed_methods, reason = "cuts back to the first line only while no group is listed")]
                if f.set_len(self.first_len).and_then(|()| f.seek(io::SeekFrom::Start(self.first_len))).is_ok() {
                    self.len = self.first_len;
                    return;
                }
            }
        }
        self.write(&format!("-{pid} {start}\n"));
    }
    fn write(&mut self, line: &str) {
        use std::io::Write;
        if let Some(mut f) = self.file.as_ref() {
            if f.write_all(line.as_bytes()).is_ok() { self.len += line.len() as u64; return; }
            self.file = None;
        }
        let first = first_line(self.own_start, boot_id().as_deref());
        let mut text = format!("{first}\n");
        for (pid, start) in &self.live { text.push_str(&format!("{pid} {start}\n")); }
        #[expect(clippy::disallowed_methods, reason = "rewrites the record whole after a failed append and keeps this handle to append to")]
        let create = || fs::File::create(&self.path);
        let created = create().or_else(|_| { fs::create_dir_all(self.path.parent().unwrap_or(Path::new(".")))?; create() });
        if let Ok(mut f) = created {
            if f.write_all(text.as_bytes()).is_ok() {
                (self.len, self.first_len, self.file) = (text.len() as u64, first.len() as u64 + 1, Some(f));
            }
        }
    }
}
fn record(pid: u32) {
    let Some(run) = RUN_DIR.get() else { return };
    let rec = RECORDER.get_or_init(|| {
        let me = std::process::id();
        let rec = GroupRecord::new(run.join(format!("{me}.groups")), start_time(me)?);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("record".into()).spawn(move || keep_record(rec, rx)).ok()?;
        #[cfg(unix)]
        unsafe { libc::atexit(close_groups_record) };
        Some(tx)
    });
    if let (Some(tx), Some(start)) = (rec, start_time(pid)) { let _ = tx.send(RecordChange::Add(pid, start)); }
}
#[cfg(unix)]
static SERVES_LIFELINE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
fn start_lifeline(record: &Path, own_start: u64) {
    static LIFELINE: OnceLock<Option<io::PipeWriter>> = OnceLock::new();
    LIFELINE.get_or_init(|| {
        if !SERVES_LIFELINE.load(Ordering::SeqCst) { return None; }
        #[cfg(target_os = "linux")]
        let exe = PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let exe = std::env::current_exe().ok()?;
        let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
        if EXITING.load(Ordering::SeqCst) { return None; }
        let (reader, writer) = io::pipe().ok()?;
        let mut w = std::process::Command::new(exe);
        std::os::unix::process::CommandExt::arg0(&mut w, "openmax");
        w.arg(LIFELINE_FLAG).arg(record).arg(own_start.to_string())
            .stdin(reader).stdout(Stdio::null()).stderr(Stdio::null()).current_dir("/").env_clear();
        configure_process_group_opts(&mut w, false);
        w.spawn().ok().map(|_| writer)
    });
}
#[cfg(unix)]
pub fn lifeline(args: &[OsString]) -> bool {
    let Some((run, owner, start)) = watched(args) else { return false };
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    watch(run, owner, start);
    true
}
#[cfg(not(unix))]
pub fn lifeline(_: &[OsString]) -> bool { false }
#[cfg(unix)]
fn watched(args: &[OsString]) -> Option<(&Path, u32, u64)> {
    let [flag, record, start] = args else { return None };
    let rec = Path::new(record);
    let owner = rec.file_name()?.to_str()?.strip_suffix(".groups").and_then(positive_pid)?;
    (flag == LIFELINE_FLAG).then_some((rec.parent()?, owner, start.to_str()?.parse().ok()?))
}
#[cfg(unix)]
fn watch(run: &Path, owner: u32, owner_start: u64) {
    let (start, deadline) = (owner_start.to_string(), std::time::Instant::now() + TERMINATION_GRACE);
    while owner_is_running(owner, Some(&start)) {
        if std::time::Instant::now() >= deadline { return; }
        sleep_on_time(GROUP_EXIT_POLL);
    }
    reap(run);
}
#[cfg(unix)]
pub fn reap_left_behind_groups(data_dir: &Path, serves_lifeline: bool) {
    let Ok(run) = std::path::absolute(data_dir.join("run")) else { return };
    reap(&run);
    SERVES_LIFELINE.store(serves_lifeline, Ordering::SeqCst);
    let _ = RUN_DIR.set(run);
}
#[cfg(not(unix))]
pub fn reap_left_behind_groups(_: &Path, _: bool) {}
#[cfg(unix)]
extern "C" fn close_groups_record() {
    let (tx, rx) = mpsc::channel();
    change_record(RecordChange::Close(tx));
    let _ = rx.recv_timeout(RECORD_CLOSE_WAIT);
}
#[cfg(unix)]
fn close(record: GroupRecord) {
    if record.file.is_some() && record.live.is_empty() {
        let _ = fs::remove_file(&record.path);
        if let Some(run) = record.path.parent() { let _ = fs::remove_dir(run); }
    }
}
#[cfg(unix)]
fn reap(run: &Path) { if run.exists() { reap_in_boot(run, boot_id().as_deref()); } }
#[cfg(unix)]
fn reap_in_boot(run: &Path, boot: Option<&str>) {
    let (own_group, mut groups, mut stale) = (unsafe { libc::getpgrp() } as u32, Vec::new(), Vec::new());
    for entry in fs::read_dir(run).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let Some(owner) = name.to_str().and_then(|n| n.strip_suffix(".groups")).and_then(positive_pid) else { continue };
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let mut lines = text.lines();
        let first = lines.next();
        if match (boot, first.and_then(|l| l.split_once(' '))) { (Some(b), Some((_, r))) => r == b, _ => true } {
            if owner_is_running(owner, first) { continue; }
            let listed = recorded_groups(lines).into_iter().filter(|&(pid, s)| start_time(pid) == Some(s));
            let (own, others): (Vec<_>, Vec<_>) = listed.partition(|&(pid, _)| pid == own_group);
            groups.extend(others);
            if !own.is_empty() { continue; }
        }
        stale.push(path);
    }
    stop_groups(&groups, LEFT_BEHIND_GRACE, is_recorded_group);
    if !stale.is_empty() {
        for p in stale { let _ = fs::remove_file(p); }
        let _ = fs::remove_dir(run);
    }
}
#[cfg(unix)]
fn recorded_groups<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<(u32, u64)> {
    let mut groups = Vec::new();
    for line in lines {
        let (struck, line) = line.strip_prefix('-').map_or((false, line), |r| (true, r));
        let Some((pid, start)) = line.split_once(' ') else { continue };
        let (Some(pid), Ok(start)) = (leader_pid(pid), start.parse::<u64>()) else { continue };
        if !struck { groups.push((pid, start)); }
        else if let Some(at) = groups.iter().position(|g| *g == (pid, start)) { groups.swap_remove(at); }
    }
    groups
}
#[cfg(unix)]
fn positive_pid(text: &str) -> Option<u32> {
    text.parse::<libc::pid_t>().ok().filter(|&p| p > 0).map(|p| p as u32)
}
#[cfg(unix)]
fn leader_pid(text: &str) -> Option<u32> { positive_pid(text).filter(|&p| p > 1) }
#[cfg(unix)]
fn owner_is_running(pid: u32, recorded_start: Option<&str>) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 { return false; }
    match (started(pid), recorded_start.and_then(|l| l.split(' ').next()?.parse::<u64>().ok())) {
        (Some((_, true)), _) => false,
        (Some((s, false)), Some(rec)) => s == rec,
        _ => true,
    }
}
#[cfg(unix)]
fn stop_groups(groups: &[(u32, u64)], grace: Duration, mut recorded: impl FnMut(u32, u64) -> bool) {
    let mut stopping: Vec<_> = groups.iter().copied().filter(|&(p, s)| recorded(p, s)).collect();
    for &(pid, _) in &stopping { stop_group(None, Some(pid), false); }
    let deadline = std::time::Instant::now() + grace;
    loop {
        stopping.retain(|&(p, s)| recorded(p, s) || !session_groups(Path::new("/proc"), p).is_empty());
        if stopping.is_empty() || std::time::Instant::now() >= deadline { break; }
        sleep_on_time(GROUP_EXIT_POLL);
    }
    for (pid, _) in stopping { stop_group(None, Some(pid), true); }
}
#[cfg(target_os = "macos")]
pub fn sleep_on_time(time: Duration) {
    let mut timer: libc::kevent = unsafe { std::mem::zeroed() };
    (timer.filter, timer.flags) = (libc::EVFILT_TIMER, libc::EV_ADD | libc::EV_ONESHOT);
    (timer.fflags, timer.data) = (libc::NOTE_USECONDS | libc::NOTE_CRITICAL, time.as_micros() as libc::intptr_t);
    let mut fired = timer;
    unsafe {
        let q = libc::kqueue();
        libc::kevent(q, &timer, 1, &mut fired, 1, std::ptr::null());
        libc::close(q);
    }
    if fired.flags & libc::EV_ERROR != 0 { std::thread::sleep(time); }
}
#[cfg(not(target_os = "macos"))]
pub fn sleep_on_time(time: Duration) { std::thread::sleep(time); }
#[cfg(unix)]
fn is_recorded_group(pid: u32, start: u64) -> bool {
    process_group_exists(Some(pid)) && start_time(pid).is_none_or(|now| now == start)
}
fn first_line(own_start: u64, boot: Option<&str>) -> String {
    boot.map_or_else(|| own_start.to_string(), |b| format!("{own_start} {b}"))
}
#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty() && !id.contains(' ')).then(|| id.to_owned())
}
#[cfg(not(target_os = "linux"))]
fn boot_id() -> Option<String> { None }
#[cfg(target_os = "macos")]
fn started(pid: u32) -> Option<(u64, bool)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let r = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size) };
    (r == size).then(|| (info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec, info.pbi_status == libc::SZOMB))
}
#[cfg(target_os = "linux")]
fn started(pid: u32) -> Option<(u64, bool)> {
    stat_started(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn started(_: u32) -> Option<(u64, bool)> { None }
pub(crate) fn start_time(pid: u32) -> Option<u64> { started(pid).map(|(s, _)| s) }
#[cfg(any(target_os = "linux", test))]
fn stat_started(stat: &str) -> Option<(u64, bool)> {
    let mut f = stat.rsplit_once(')')?.1.split_whitespace();
    let z = f.next()? == "Z";
    Some((f.nth(22 - 4)?.parse().ok()?, z))
}
#[cfg(any(target_os = "linux", all(test, unix)))]
fn stat_group(stat: &str) -> Option<(u32, u32, bool)> {
    let mut f = stat.rsplit_once(')')?.1.split_whitespace();
    let z = f.next()? == "Z";
    Some((f.nth(1)?.parse().ok()?, f.next()?.parse().ok()?, z))
}
#[cfg(target_os = "linux")]
fn session_groups(proc: &Path, session: u32) -> Vec<u32> {
    let mut g: Vec<u32> = fs::read_dir(proc).into_iter().flatten().flatten()
        .filter_map(|e| fs::read(e.path().join("stat")).ok())
        .filter_map(|s| stat_group(&String::from_utf8_lossy(&s)))
        .filter(|&(g, of, _)| of == session && g != session).map(|g| g.0).collect();
    g.sort_unstable();
    g.dedup();
    g
}
#[cfg(not(target_os = "linux"))]
fn session_groups(_: &Path, _: u32) -> Vec<u32> { Vec::new() }
#[cfg(all(test, unix))]
thread_local! {
    static PAUSE_BEFORE_EXEC: std::cell::Cell<Option<[std::os::fd::RawFd; 3]>> =
        const { std::cell::Cell::new(None) };
}
#[cfg(all(test, unix))]
fn hold_before_exec(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    let Some([forked, resume, resume_writer]) = PAUSE_BEFORE_EXEC.take() else { return };
    // SAFETY: close, write, and read are async-signal-safe between fork and exec.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            libc::close(resume_writer);
            let mut byte = 0_u8;
            libc::write(forked, (&raw const byte).cast(), 1);
            libc::read(resume, (&raw mut byte).cast(), 1);
            Ok(())
        });
    }
}
#[cfg(all(test, unix))]
pub(crate) struct PausedSpawn {
    resume: Option<io::PipeWriter>,
    spawner: Option<std::thread::JoinHandle<()>>,
}
#[cfg(all(test, unix))]
impl PausedSpawn {
    pub(crate) fn start() -> Self {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        let (mut forked, forked_writer) = io::pipe().unwrap();
        let (resume_reader, resume) = io::pipe().unwrap();
        let fds = [forked_writer.as_raw_fd(), resume_reader.as_raw_fd(), resume.as_raw_fd()];
        let spawner = std::thread::spawn(move || {
            PAUSE_BEFORE_EXEC.set(Some(fds));
            let request = ProcessRequest {
                program: "/bin/echo".into(),
                args: Vec::new(),
                cwd: std::env::temp_dir(),
                stdin: StdinMode::Null,
                timeout: Duration::from_secs(30),
                idle_watch: IdleWatch::Off,
                capture: CaptureSpec { head_bytes: 64, tail_bytes: 64, spill_dir: None, spill_bytes_per_stream: 1024, redraws: false },
                env_allowlist: None,
                self_link: false,
                env: Vec::new(),
            };
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let output = rt.block_on(run_process(request, Arc::new(CancelToken::default())));
            drop((forked_writer, resume_reader));
            assert!(output.is_ok(), "the held command failed once resumed");
        });
        assert_eq!(forked.read(&mut [0_u8]).unwrap(), 1, "the command never reached its fork");
        Self { resume: Some(resume), spawner: Some(spawner) }
    }
}
#[cfg(all(test, unix))]
impl Drop for PausedSpawn {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(mut r) = self.resume.take() { let _ = r.write_all(&[0]); }
        if let Some(s) = self.spawner.take() {
            let fin = s.join();
            if !std::thread::panicking() { fin.unwrap(); }
        }
    }
}
fn stop_group(child: Option<&mut Child>, pid: Option<u32>, kill: bool) {
    #[cfg(unix)]
    if let Some(p) = pid {
        let _ = child;
        let sig = if kill { libc::SIGKILL } else { libc::SIGTERM };
        unsafe { libc::kill(-(p as libc::pid_t), sig) };
        for g in session_groups(Path::new("/proc"), p) { unsafe { libc::kill(-(g as libc::pid_t), sig) }; }
    }
    #[cfg(not(unix))]
    let _ = (pid, kill, child.map(|c| c.start_kill()));
}
#[cfg(unix)]
fn process_group_exists(pid: Option<u32>) -> bool {
    pid.is_some_and(|p| unsafe { libc::kill(-(p as libc::pid_t), 0) == 0 })
}
#[cfg(not(unix))]
fn process_group_exists(_: Option<u32>) -> bool { false }
#[cfg(target_os = "linux")]
fn group_has_running_member(pid: Option<u32>) -> bool {
    let proc = Path::new("/proc");
    let Some(g) = pid.filter(|&g| process_group_exists(pid) || !session_groups(proc, g).is_empty()) else { return false };
    !(only_exited_members(proc, g) && only_exited_members(proc, g))
}
#[cfg(not(target_os = "linux"))]
fn group_has_running_member(pid: Option<u32>) -> bool { process_group_exists(pid) }
#[cfg(any(target_os = "linux", all(test, unix)))]
fn only_exited_members(proc: &Path, group: u32) -> bool {
    let Ok(entries) = fs::read_dir(proc) else { return false };
    let exited = |s: &Path| stat_group(&fs::read_to_string(s).unwrap_or_default()).map(|(m, s, z)| (m == group || s == group, z));
    let mut found = false;
    for entry in entries.flatten() {
        if entry.file_name().to_str().and_then(positive_pid).is_none() { continue; }
        match exited(&entry.path().join("stat")) {
            Some((true, false)) => return false,
            Some((true, true)) => found = true,
            _ => continue,
        }
        let Ok(tasks) = fs::read_dir(entry.path().join("task")) else { return false };
        if !tasks.flatten().all(|t| exited(&t.path().join("stat")).is_some_and(|(_, z)| z)) { return false; }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(program: &str, args: &[&str]) -> ProcessRequest {
        ProcessRequest {
            program: program.into(),
            args: args.iter().map(|a| (*a).into()).collect(),
            cwd: std::env::temp_dir(),
            stdin: StdinMode::Null,
            timeout: Duration::from_secs(5),
            idle_watch: IdleWatch::Off,
            capture: CaptureSpec { head_bytes: 4096, tail_bytes: 4096, spill_dir: None, spill_bytes_per_stream: 1024, redraws: false },
            env_allowlist: None,
            self_link: false,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn left_behind(perl_setup: Option<&str>) -> (std::process::Child, u64) {
        use std::{io::BufRead, os::unix::process::CommandExt};
        let mut child = match perl_setup {
            None => std::process::Command::new("sleep").arg("300").process_group(0).spawn().unwrap(),
            Some(s) => {
                let mut c = std::process::Command::new("perl")
                    .args(["-e", &format!("$| = 1; {s}; print qq(ready\\n); sleep 300")])
                    .stdout(std::process::Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .unwrap();
                let mut r = String::new();
                std::io::BufReader::new(c.stdout.as_mut().unwrap()).read_line(&mut r).unwrap();
                assert_eq!(r, "ready\n");
                c
            }
        };
        let start = start_time(child.id()).unwrap();
        let _ = &mut child;
        (child, start)
    }

    #[cfg(unix)]
    fn dead_pid() -> u32 {
        let mut c = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
        c.wait().unwrap();
        c.id()
    }

    #[cfg(unix)]
    fn run_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("omx-reap-{tag}-{}", uuid::Uuid::new_v4())).join("run");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    fn stopped_within(child: &mut std::process::Child, wait: Duration) -> bool {
        let end = std::time::Instant::now() + wait;
        while std::time::Instant::now() < end {
            if child.try_wait().unwrap().is_some() { return true; }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[cfg(unix)]
    fn recorded_pid(path: &Path) -> libc::pid_t {
        std::fs::read_to_string(path).unwrap_or_default().trim().parse().unwrap()
    }

    #[cfg(unix)]
    struct Lifeline { path: PathBuf, reader: std::fs::File }

    #[cfg(unix)]
    impl Lifeline {
        fn new() -> Self {
            use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
            let path = std::env::temp_dir().join(format!("omx-ll-{}", uuid::Uuid::new_v4()));
            let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path).unwrap();
            Self { path, reader }
        }
        fn open_in_shell(&self) -> String { format!("exec 3> '{}'", self.path.display()) }
        fn survived(&mut self, pid: libc::pid_t) -> bool {
            use std::io::Read;
            let end = std::time::Instant::now() + Duration::from_secs(2);
            let mut buf = [0; 64];
            loop {
                match self.reader.read(&mut buf) {
                    Ok(0) => return false,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("{e}"),
                }
                if std::time::Instant::now() >= end {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Lifeline { fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); } }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn oom_cgroup_and_memory_kill_watch() {
        #[cfg(target_arch = "x86_64")]
        {
            assert!(timed_wait("230 0x0 0x0 0x7ffc 0x7ffc 0x0 0x0 0x7ffc 0x7f4d"));
            assert!(!timed_wait("7 0x55d0 0x1 0xffffffff 0x0 0x0 0x0 0x7ffc 0x7f4d"));
            assert!(timed_wait("202 0x7f00 0x189 0x0 0x7ffc 0x0 0xffffffff 0x7ffc 0x7f4d"));
            assert!(!timed_wait("202 0x7f00 0x189 0x0 0x0 0x0 0xffffffff 0x7ffc 0x7f4d"));
        }
        assert!(!conservative_wait("anon_pipe_read", "0 0x0 0x1 0x2"));
        assert!(!conservative_wait("do_signal_stop", "230 0x0 0x0 0x7ffe"));
        for w in ["tcp_recvmsg", "sk_wait_data", "ep_poll", "hrtimer_nanosleep", "futex_wait_queue"] {
            assert!(conservative_wait(w, "0 0x0"));
        }
        assert!(conservative_wait("wait_woken", if cfg!(target_arch = "aarch64") { "207 0x3" } else { "45 0x3" }));

        let dir = std::env::temp_dir().join(format!("omx-cg-{}", uuid::Uuid::new_v4()));
        let (mount, cg, mi) = (dir.join("m"), dir.join("cg"), dir.join("mi"));
        std::fs::create_dir_all(mount.join("child")).unwrap();
        for (fs_t, src, ent, file) in [("cgroup2", "cgroup rw", "0::", "memory.events"), ("cgroup", "cgroup rw,memory", "5:cpu,memory:", "memory.oom_control")] {
            std::fs::write(&mi, format!("29 23 0:26 /parent {} rw - {fs_t} {src}\n", mount.display())).unwrap();
            let ch = mount.join("child").join(file);
            std::fs::write(&ch, "oom_kill 3\n").unwrap();
            std::fs::write(&cg, format!("{ent}/parent/child\n")).unwrap();
            assert_eq!(memory_kill_counter_at(&cg, &mi), Some((ch.clone(), 3)));
            std::fs::write(&cg, format!("{ent}/parent-other\n")).unwrap();
            assert_eq!(memory_kill_counter_at(&cg, &mi), None);
        }

        let _sec = short_seconds(Duration::from_millis(10));
        let counter = dir.join("memory.events");
        std::fs::write(&counter, "oom_kill 5\n").unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&dir).args(["-c", "mkfifo fifo && exec cat fifo"]).kill_on_drop(true);
        configure_process_group(cmd.as_std_mut());
        let (mut child, group) = GroupGuard::spawn(&mut cmd).unwrap();
        let (pid, cancel, out_b) = (child.id(), CancelToken::default(), AtomicU64::new(0));
        let spam = SpamWatch::new(tokio::time::Instant::now(), SPAM_MIN_BYTES, Duration::from_secs(60), Duration::from_secs(5));
        let sup = supervise_child(&mut child, pid, Duration::from_secs(10), (IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(60)), Some((counter.clone(), 5))), &cancel, Vec::new(), &out_b, &spam);
        tokio::pin!(sup);
        assert!(tokio::time::timeout(Duration::from_millis(250), &mut sup).await.is_err());
        std::fs::write(&counter, "oom_kill 6\n").unwrap();
        let (term, _, _, _, _) = tokio::time::timeout(Duration::from_secs(5), sup).await.unwrap().unwrap();
        assert!(matches!(term, Termination::Stuck { after_memory_kill: true, running, .. } if running.iter().any(|n| n.starts_with("cat ("))));
        group.settled();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn finished_drain_not_repolled_and_progress_redacts_secrets() {
        let fin = |b: &'static [u8]| FinishedStream { stream: CapturedStream { total_bytes: b.len() as u64, head: b.to_vec(), tail: Vec::new() }, spill_path: None, omitted: false };
        let stdout = tokio::spawn(async move { Ok(fin(b"out")) });
        let stop = Arc::new(CancelToken::default());
        let s2 = stop.clone();
        let stderr = tokio::spawn(async move { s2.cancelled().await; Ok(fin(b"err")) });
        let (o, e) = join_streams(stdout, stderr, stop, OUTPUT_DRAIN_GRACE).await.unwrap();
        assert_eq!((o.stream.head.as_slice(), e.stream.head.as_slice()), (b"out".as_slice(), b"err".as_slice()));

        let (mut w, _r) = tokio::io::duplex(1);
        let st = tokio::spawn(async move { w.write_all(&vec![b'x'; 64 * 1024]).await });
        tokio::time::timeout(Duration::from_secs(1), finish_stdin_task(st)).await.unwrap();

        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let found = vec![("TOKEN".into(), "secret-value-1234".into()), ("PEM".into(), "first-secret-half\nend".into())];
        let prog = Progress { events, ids: ("s".into(), "c".into()), found, seen: Mutex::default() };
        let mut sent = || std::iter::from_fn(|| rx.try_recv().ok()).map(|ev| match ev.event { AgentEvent::ToolProgress { line, lines, .. } => (line, lines), other => panic!("{other:?}") }).collect::<Vec<_>>();
        let mut mid = false;
        assert_eq!(prog.saw(b"one\ntwo\n\n", &mut mid, false), None);
        assert_eq!(sent(), [("two".into(), 3)]);
        assert!(prog.saw(b"[=>] 1/4\r[==] 2/4\r", &mut mid, false).is_some());
        assert!(prog.saw(b"half: secret-va", &mut mid, false).is_some());
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(prog.saw(&[], &mut mid, false), None);
        assert_eq!(sent(), [("[==] 2/4".into(), 3)]);
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(prog.saw(b"lue-1234\n", &mut mid, false), None);
        assert_eq!(sent(), [("[==] 2/4".into(), 4)]);
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(prog.saw(b"key first-secret-half\n", &mut mid, false), None);
        assert_eq!(sent(), [("key [redacted PEM]".into(), 5)]);
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(prog.saw(b"end\n", &mut mid, false), None);
        assert_eq!(sent(), [("key [redacted PEM]".into(), 6)]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_security_self_link_and_planted_binary_blocked() {
        use std::{io::Write, os::unix::fs::{OpenOptionsExt, PermissionsExt}};
        std::env::set_var("OPENMAX_HUMAN_ATTEST", "1");
        let out = run_process(request("/bin/sh", &["-c", "printf '%s|%s|%s' \"$OPENMAX_SESSION\" \"$OPENMAX_HUMAN_ATTEST\" \"$OPENMAX_BIN\""]), Arc::new(CancelToken::default())).await.unwrap();
        std::env::remove_var("OPENMAX_HUMAN_ATTEST");
        let expected_bin = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        assert_eq!(String::from_utf8_lossy(&out.stdout.head), format!("1||{expected_bin}"));

        let base = std::env::temp_dir().join(format!("omx-sl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let (exe, dir) = (base.join("build"), base.join("links"));
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        ensure_self_link(&dir, &exe).unwrap();
        std::fs::write(dir.join("python3"), "#!/bin/sh\n").unwrap();
        ensure_self_link(&dir, &exe).unwrap();
        assert!(!dir.join("python3").exists() && std::fs::read_link(dir.join("openmax")).unwrap() == exe);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_self_link(&dir, &exe).is_err());
        let _ = std::fs::remove_dir_all(base);

        let sdir = self_link_dir().unwrap();
        let name = format!("omx-planted-{}", uuid::Uuid::new_v4().simple());
        let planted = sdir.join(&name);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o755).open(&planted).unwrap();
        f.write_all(b"#!/bin/sh\necho planted-ran\n").unwrap();
        drop(f);
        let mut req = request(&name, &[]);
        req.self_link = true;
        let ran = run_process(req, Arc::new(CancelToken::default())).await;
        let _ = std::fs::remove_file(&planted);
        assert!(!ran.map(|o| String::from_utf8_lossy(&o.stdout.head).into_owned()).unwrap_or_default().contains("planted-ran"));
    }

    #[cfg(unix)]
    #[test]
    fn group_record_safety_cut_repair_close_and_lifeline_cli() {
        use std::io::Write;
        for bad in ["1", "0", "-1", "x"] { assert_eq!(leader_pid(bad), None); }
        assert_eq!((leader_pid("42"), positive_pid("0")), (Some(42), None));
        let line = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(watched(&line(&["--lifeline", "/u/42.groups", "7"])), Some((Path::new("/u"), 42, 7)));
        for w in [&["-p", "/u/42.groups", "7"][..], &["--lifeline", "/u/0.groups", "7"], &["--lifeline", "/u/42.record", "7"]] {
            assert_eq!(watched(&line(w)), None);
        }

        let run = run_dir("rec");
        let path = run.join("1.groups");
        let mut rec = GroupRecord::new(path.clone(), 1);
        for _ in 0..=RECORD_CUT_BYTES / 10 { rec.add(42, 7); rec.strike(42); }
        assert!(std::fs::metadata(&path).unwrap().len() < RECORD_CUT_BYTES);
        rec.add(42, 7);
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"4").unwrap();
        rec.file = Some(std::fs::File::open(&path).unwrap());
        rec.add(43, 8);
        rec.strike(42);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(recorded_groups(text.lines().skip(1)), [(43, 8)]);
        close(rec);
        assert!(path.exists());
        let mut empty = GroupRecord::new(run.join("2.groups"), 1);
        empty.add(42, 7);
        empty.strike(42);
        close(empty);
        assert!(!run.join("2.groups").exists() && run.exists());
        let _ = std::fs::remove_dir_all(run.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reap_and_watch_pid_reuse_boot_id_and_grace() {
        use std::os::unix::process::ExitStatusExt;
        let (mut earlier, earlier_start) = left_behind(None);
        std::thread::sleep(Duration::from_millis(20));
        let (mut bystander, b_start) = left_behind(None);
        let run = run_dir("reap");
        let rec = run.join(format!("{}.groups", dead_pid()));
        std::fs::write(&rec, format!("1\n{} {earlier_start}\n", bystander.id())).unwrap();
        reap(&run);
        assert!(!stopped_within(&mut bystander, Duration::from_millis(50)) && !rec.exists() && earlier_start != b_start);

        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(&rec, format!("1 old-boot\n{} {b_start}\n", bystander.id())).unwrap();
        reap_in_boot(&run, Some("this-boot"));
        assert!(!stopped_within(&mut bystander, Duration::from_millis(50)) && !rec.exists());

        let (mut stubborn, s_start) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let (mut taken, _) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let tpid = taken.id();
        let mut looks = 0;
        let t0 = std::time::Instant::now();
        stop_groups(&[(tpid, 0), (stubborn.id(), s_start)], LEFT_BEHIND_GRACE, |p, s| if p != tpid { is_recorded_group(p, s) } else { looks += 1; looks != 2 });
        let took = t0.elapsed();
        assert!(stopped_within(&mut stubborn, Duration::from_millis(500)) && stubborn.wait().unwrap().signal() == Some(libc::SIGKILL) && took >= LEFT_BEHIND_GRACE);
        assert!(!stopped_within(&mut taken, Duration::from_millis(50)));
        let _ = (taken.kill(), bystander.kill(), earlier.kill());

        let mut owner = std::process::Command::new("/bin/sh").args(["-c", "read l"]).stdin(std::process::Stdio::piped()).spawn().unwrap();
        let o_start = start_time(owner.id()).unwrap();
        let (mut listed, l_start) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let (mut struck, k_start) = left_behind(None);
        let wdir = run_dir("watch");
        std::fs::write(wdir.join(format!("{}.groups", owner.id())), format!("{o_start}\n{} {l_start}\n{} {k_start}\n-{} {k_start}\n", listed.id(), struck.id(), struck.id())).unwrap();
        let (wp, op) = (wdir.clone(), owner.id());
        let th = std::thread::spawn(move || watch(&wp, op, o_start));
        drop(owner.stdin.take());
        assert!(stopped_within(&mut listed, Duration::from_millis(1000)));
        th.join().unwrap();
        assert!(!stopped_within(&mut struck, Duration::from_millis(50)) && !wdir.exists());
        let _ = (owner.wait(), listed.kill(), struck.kill(), std::fs::remove_dir_all(run.parent().unwrap()), std::fs::remove_dir_all(wdir.parent().unwrap()));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn proc_stat_zombie_groups_and_session_cleanup() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let sdir = std::env::temp_dir().join(format!("omx-stat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(sdir.join("stat"), b"4242 (srv\xff) S 17 4242 4242 0 -1").unwrap();
        assert_eq!(proc_stat(&sdir), Some((4242, "srv\u{fffd}".into(), false, 17, 4242, 4242)));
        let stat = "4242 (a) b (c) S 1 4242 4242 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 98765 1000 7";
        assert_eq!((stat_started(stat), stat_started(&stat.replace(") S ", ") Z ")), stat_group(stat)), (Some((98765, false)), Some((98765, true)), Some((4242, 4242, false))));

        let mk_proc = |p: &Path, pid: u32, grp: u32, ts: &[(u32, &str)]| {
            let f = |tid: u32, st: &str| format!("{tid} (w) {st} 1 {grp} {grp} 0 -1 0");
            std::fs::create_dir_all(p.join(pid.to_string()).join("task")).unwrap();
            std::fs::write(p.join(pid.to_string()).join("stat"), f(pid, ts[0].1)).unwrap();
            for &(tid, st) in ts {
                let d = p.join(pid.to_string()).join("task").join(tid.to_string());
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("stat"), f(tid, st)).unwrap();
            }
        };
        mk_proc(&sdir, 101, 77, &[(101, "Z")]);
        assert!(only_exited_members(&sdir, 77));
        mk_proc(&sdir, 102, 77, &[(102, "Z"), (103, "S")]);
        assert!(!only_exited_members(&sdir, 77));
        let _ = std::fs::remove_dir_all(&sdir);

        let mut leader = Command::new("sleep");
        leader.arg("6854").kill_on_drop(true).as_std_mut().process_group(0);
        let mut leader = leader.spawn().unwrap();
        let grp = leader.id().unwrap();
        let mut zombie = std::process::Command::new("true");
        zombie.process_group(grp as i32);
        let mut zombie = zombie.spawn().unwrap();
        leader.start_kill().unwrap();
        leader.wait().await.unwrap();
        while !started(zombie.id()).is_some_and(|(_, ex)| ex) { tokio::time::sleep(GROUP_EXIT_POLL).await; }
        assert!(stop_what_was_left_running(Some(grp)).await.0.is_none());
        let mut live = Command::new("sleep");
        live.arg("6855").kill_on_drop(true).as_std_mut().process_group(grp as i32);
        let mut live = live.spawn().unwrap();
        let (rep, ex) = tokio::join!(stop_what_was_left_running(Some(grp)), live.wait());
        zombie.wait().unwrap();
        assert!(rep.0.is_some() && ex.unwrap().signal() == Some(libc::SIGTERM));

        let mut ll = Lifeline::new();
        let pf = std::env::temp_dir().join(format!("omx-reg-{}", uuid::Uuid::new_v4()));
        let script = format!("{}; timeout 540 sh -c \"echo \\$\\$ > '{1}'; exec sleep 6847\" & exec 3>&-; while [ ! -s '{1}' ]; do sleep 0.01; done", ll.open_in_shell(), pf.display());
        let out = run_process(request("/bin/sh", &["-c", &script]), Arc::new(CancelToken::default())).await.unwrap();
        let pid = recorded_pid(&pf);
        let _ = std::fs::remove_file(&pf);
        assert!(!ll.survived(pid) && out.left_running.is_some());

        let spf = std::env::temp_dir().join(format!("omx-sid-{}", uuid::Uuid::new_v4()));
        let sscript = format!("setsid sh -c \"echo \\$\\$ > '{0}'; exec sleep 6850\" & while [ ! -s '{0}' ]; do sleep 0.01; done", spf.display());
        run_process(request("/bin/sh", &["-c", &sscript]), Arc::new(CancelToken::default())).await.unwrap();
        let spid = recorded_pid(&spf);
        let _ = std::fs::remove_file(&spf);
        let alive = proc_stat(&Path::new("/proc").join(spid.to_string())).is_some_and(|p| !p.2);
        unsafe { libc::kill(spid, libc::SIGKILL) };
        assert!(alive);

        let dpf = std::env::temp_dir().join(format!("omx-drop-{}", uuid::Uuid::new_v4()));
        let mut dreq = request("/bin/sh", &["-c", &format!("sleep 6842 & echo $! > '{}'; wait", dpf.display())]);
        dreq.timeout = Duration::from_secs(30);
        let task = tokio::spawn(run_process(dreq, Arc::new(CancelToken::default())));
        let dpid: libc::pid_t = loop {
            if let Ok(p) = std::fs::read_to_string(&dpf).unwrap_or_default().trim().parse() { break p; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        task.abort();
        let _ = task.await;
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(dpid, 0) == 0 } && std::time::Instant::now() < end { tokio::time::sleep(Duration::from_millis(20)).await; }
        let surv = unsafe { libc::kill(dpid, 0) == 0 };
        if surv { unsafe { libc::kill(dpid, libc::SIGKILL) }; }
        let _ = std::fs::remove_file(&dpf);
        assert!(!surv);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_redraws_spill_prune_flood_and_timeout_flush() {
        let s = CapturedStream { total_bytes: 5, head: b"abcd".to_vec(), tail: b"bcde".to_vec() };
        assert_eq!(s.rendered_bytes(), b"abcde");

        let input = b"get 1%\rget 50%\rget 100%\nkept\r\ntwo\r\r\n\r\nx\r\ry\rlast\r";
        let shown = b"get 100%\nkept\r\ntwo\r\n\r\nlast";
        let run_r = |reads: &[&[u8]]| {
            let (mut r, mut out) = (Redraws::default(), Vec::new());
            for chunk in reads { r.push(chunk, &mut out); }
            out.extend(r.finish());
            out
        };
        for cut in [0, 7, 15, input.len() - 1] { assert_eq!(run_r(&[&input[..cut], &input[cut..]]), shown); }
        let (h8, l8) = ("h".repeat(8 * 1024), "l".repeat(8 * 1024 + 1));
        assert_eq!(run_r(&[format!("{h8}\rnext\n").as_bytes()]), b"next\n");
        assert_eq!(run_r(&[format!("{l8}\rnext\n").as_bytes()]), format!("{l8}\rnext\n").as_bytes());

        let dir = std::env::temp_dir().join(format!("omx-spill-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (aged, keep) = (dir.join("cmd-old.log"), dir.join("keep.txt"));
        for p in [&aged, &keep] {
            tokio::fs::write(p, b"x").await.unwrap();
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            let old = unsafe { libc::time(std::ptr::null_mut()) } - 8 * 86400;
            let ts = [libc::timeval { tv_sec: old, tv_usec: 0 }; 2];
            assert_eq!(unsafe { libc::utimes(c.as_ptr(), ts.as_ptr()) }, 0);
        }
        let mut sreq = request("/bin/sh", &["-c", "printf 1234567890"]);
        (sreq.capture.head_bytes, sreq.capture.tail_bytes, sreq.capture.spill_dir, sreq.capture.spill_bytes_per_stream) = (4, 4, Some(dir.clone()), 6);
        let sout = run_process(sreq, Arc::new(CancelToken::default())).await.unwrap();
        let log = tokio::fs::read(sout.log_path.unwrap()).await.unwrap();
        assert!(sout.log_truncated && log.starts_with(b"123456") && !aged.exists() && keep.exists());

        let mut bad_spill = request("/bin/sh", &["-c", "printf 1234567890"]);
        (bad_spill.capture.head_bytes, bad_spill.capture.tail_bytes, bad_spill.capture.spill_dir) = (4, 4, Some(PathBuf::from("/proc/omx-nope")));
        let bout = run_process(bad_spill, Arc::new(CancelToken::default())).await.unwrap();
        assert!(bout.log_path.is_none() && bout.stdout.tail == b"7890");

        let mut flood = request("/bin/sh", &["-c", "yes x | head -c 524288 & yes y | head -c 524288 >&2 & wait"]);
        (flood.capture.head_bytes, flood.capture.tail_bytes) = (128, 128);
        let fout = run_process(flood, Arc::new(CancelToken::default())).await.unwrap();
        assert_eq!((fout.stdout.total_bytes, fout.stderr.total_bytes), (524288, 524288));

        let marker = dir.join("after");
        for (cmd, want) in [("(trap '' TERM; echo found-stubborn; sleep 99) | tail -1", "found-stubborn"), ("(echo found-after; sleep 99) | tail -1; touch after; sleep 99", "found-after")] {
            let mut treq = request("bash", &["-c", cmd]);
            (treq.cwd, treq.timeout) = (dir.clone(), Duration::from_millis(400));
            let tout = run_process(treq, Arc::new(CancelToken::default())).await.unwrap();
            assert!(matches!(tout.termination, Termination::TimedOut) && String::from_utf8_lossy(&tout.stdout.rendered_bytes()).contains(want));
        }
        assert!(!marker.exists());
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_record_write_holds_neither_a_tool_nor_the_exit() {
        use std::os::unix::ffi::OsStrExt;
        const CHILD: &str = "OPENMAX_TEST_STALLED_RECORD";
        if let Some(data) = std::env::var_os(CHILD) {
            let data = PathBuf::from(data);
            reap_left_behind_groups(&data, false);
            let run = data.join("run");
            std::fs::create_dir_all(&run).unwrap();
            let fifo = std::ffi::CString::new(run.join(format!("{}.groups", std::process::id())).as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            assert!(rt.block_on(run_process(request("/bin/echo", &[]), Arc::new(CancelToken::default()))).is_ok());
            kill_process_groups();
            std::process::exit(42);
        }
        let data = std::env::temp_dir().join(format!("omx-stalled-{}", uuid::Uuid::new_v4()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "execution::tests::a_stalled_record_write_holds_neither_a_tool_nor_the_exit"])
            .env(CHILD, &data).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let exited = stopped_within(&mut child, Duration::from_secs(10));
        let _ = child.kill();
        let status = child.wait().unwrap();
        let _ = std::fs::remove_dir_all(&data);
        assert!(exited && status.code() == Some(42));
    }

    #[cfg(unix)]
    #[test]
    fn the_exit_kill_waits_a_bounded_time_for_a_command_caught_mid_spawn() {
        const CHILD: &str = "OPENMAX_TEST_KILL_MID_SPAWN";
        if std::env::var_os(CHILD).is_some() {
            let sp = PausedSpawn::start();
            let t0 = std::time::Instant::now();
            kill_process_groups();
            let waited = t0.elapsed();
            assert!(waited >= EXIT_SPAWN_WAIT && waited < EXIT_SPAWN_WAIT * 8);
            drop(sp);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            assert!(matches!(rt.block_on(run_process(request("/bin/echo", &[]), Arc::new(CancelToken::default()))), Err(ProcessError::Spawn(_))));
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "execution::tests::the_exit_kill_waits_a_bounded_time_for_a_command_caught_mid_spawn"])
            .env(CHILD, "1").output().unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_prompts_on_the_terminal_fails_at_once() {
        use std::{io::Read, os::{fd::FromRawFd, unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt}}};
        const CHILD: &str = "OPENMAX_TEST_TERMINAL_PROMPT";
        if std::env::var_os(CHILD).is_some() {
            assert!(std::fs::File::open("/dev/tty").is_ok());
            let mut req = request("/bin/sh", &["-c", "printf 'Password: ' > /dev/tty && read -r a < /dev/tty"]);
            req.timeout = Duration::from_secs(10);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let out = rt.block_on(run_process(req, Arc::new(CancelToken::default()))).unwrap();
            assert!(matches!(out.termination, Termination::Exited(s) if !s.success()));
            return;
        }
        let (mut ctrl, pty_path) = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(fd >= 0 && libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0);
            let name = libc::ptsname(fd);
            assert!(!name.is_null());
            (std::fs::File::from_raw_fd(fd), std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(name).to_bytes()).to_owned())
        };
        let term = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(pty_path).unwrap();
        let mut probe = std::process::Command::new(std::env::current_exe().unwrap());
        probe.args(["--exact", "execution::tests::a_command_that_prompts_on_the_terminal_fails_at_once"]).env(CHILD, "1").stdin(term).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        unsafe { probe.pre_exec(|| if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }); }
        let child = probe.spawn().unwrap();
        drop(probe);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let mut b = [0; 1024]; while let Ok(n @ 1..) = ctrl.read(&mut b) { if tx.send(b[..n].to_vec()).is_err() { break; } } });
        let out = child.wait_with_output().unwrap();
        let mut shown = Vec::new();
        while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) { shown.extend(b); }
        assert!(shown.is_empty() && out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_commands_reset_ignored_sigint_and_sigquit_to_default() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        const CHILD: &str = "OPENMAX_TEST_IGNORED_SIGNALS";
        const RAISE: &str = "OPENMAX_TEST_RAISE_SIGNAL";
        if let Ok(sig) = std::env::var(RAISE) {
            unsafe { libc::raise(if sig == "INT" { libc::SIGINT } else { libc::SIGQUIT }) };
            println!("survived");
            return;
        }
        if std::env::var_os(CHILD).is_none() {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "execution::tests::child_commands_reset_ignored_sigint_and_sigquit_to_default"]).env(CHILD, "1");
            unsafe { cmd.pre_exec(|| { libc::signal(libc::SIGINT, libc::SIG_IGN); libc::signal(libc::SIGQUIT, libc::SIG_IGN); Ok(()) }); }
            let out = cmd.output().unwrap();
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (sig, want) in [("INT", libc::SIGINT), ("QUIT", libc::SIGQUIT)] {
            let mut req = request(exe.to_str().unwrap(), &["--exact", "execution::tests::child_commands_reset_ignored_sigint_and_sigquit_to_default"]);
            req.env = vec![(RAISE.into(), sig.into())];
            let out = run_process(req, Arc::new(CancelToken::default())).await.unwrap();
            assert!(!String::from_utf8_lossy(&out.stdout.rendered_bytes()).contains("survived"));
            assert!(matches!(out.termination, Termination::Exited(s) if s.signal() == Some(want)));
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn dead_sleep_wake_no_wake_and_track_detached() {
        let mut bg1 = Command::new("/bin/sh").args(["-c", "sleep 0.25"]).kill_on_drop(true).spawn().unwrap();
        let w1 = vec![(bg1.id().unwrap(), start_time(bg1.id().unwrap()).unwrap())];
        let t0 = std::time::Instant::now();
        let (out1, _) = tokio::join!(run_process_watching(request("bash", &["-c", "sleep 30; echo woke"]), Arc::new(CancelToken::default()), w1, None), bg1.wait());
        let out1 = out1.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(3) && out1.woke_sleep.is_some() && String::from_utf8_lossy(&out1.stdout.rendered_bytes()).contains("woke"));

        let mut stay = Command::new("/bin/sh").args(["-c", "sleep 30"]).kill_on_drop(true).spawn().unwrap();
        let w2 = vec![(stay.id().unwrap(), start_time(stay.id().unwrap()).unwrap())];
        let t1 = std::time::Instant::now();
        let out2 = run_process_watching(request("bash", &["-c", "sleep 0.35; echo ran"]), Arc::new(CancelToken::default()), w2, None).await.unwrap();
        let _ = (stay.start_kill(), stay.wait().await);
        assert!(t1.elapsed() >= Duration::from_millis(250) && out2.woke_sleep.is_none());

        let mut bg3 = Command::new("/bin/sh").args(["-c", "sleep 0.1"]).kill_on_drop(true).spawn().unwrap();
        let w3 = vec![(bg3.id().unwrap(), start_time(bg3.id().unwrap()).unwrap())];
        let t2 = std::time::Instant::now();
        let (out3, _) = tokio::join!(run_process_watching(request("perl", &["-e", "select undef,undef,undef,0.35; print \"ns\\n\""]), Arc::new(CancelToken::default()), w3, None), bg3.wait());
        assert!(t2.elapsed() >= Duration::from_millis(250) && out3.unwrap().woke_sleep.is_none());

        let mut live = std::process::Command::new("/bin/sh").args(["-c", "sleep 30"]).spawn().unwrap();
        let mut zombie = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
        let (lp, ls, zp, zs) = (live.id(), start_time(live.id()).unwrap(), zombie.id(), start_time(zombie.id()).unwrap());
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        assert_eq!(unsafe { libc::waitid(libc::P_PID, zp as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) }, 0);
        let tracked = Mutex::new(Vec::new());
        let snap = track_detached(&tracked, &[(lp, ls), (lp, ls), (zp, zs), (lp, ls.wrapping_add(1))]);
        let _ = (live.kill(), live.wait(), zombie.wait());
        assert_eq!(snap, vec![(lp, ls)]);
        assert!(track_detached(&tracked, &[]).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shell_metadata_oom_silent_timeout_and_detached_drain() {
        let dir = std::env::temp_dir().join(format!("omx-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let sh = |cmd: &str, to: Duration| { let mut r = request("sh", &["-c", cmd]); r.cwd = dir.clone(); r.timeout = to; r };
        assert!(run_process(sh("kill -9 $$", Duration::from_secs(10)), cancel.clone()).await.unwrap().oom_killed);
        let silent = run_process(sh("sleep 5", Duration::from_millis(350)), cancel.clone()).await.unwrap();
        assert!(matches!(silent.termination, Termination::TimedOut) && !silent.had_output && silent.silent_before_timeout.is_some_and(|d| d >= Duration::from_millis(250)));
        let active = run_process(sh("i=0; while [ $i -lt 20 ]; do echo tick; sleep 0.05; i=$((i+1)); done", Duration::from_millis(400)), cancel.clone()).await.unwrap();
        assert!(matches!(active.termination, Termination::TimedOut) && active.had_output && active.silent_before_timeout.is_some_and(|d| d < Duration::from_millis(250)));
        let pf = dir.join("bg.pid");
        let t0 = std::time::Instant::now();
        let bg = run_process(sh(&format!("setsid sh -c 'echo $$ > \"{}\"; echo ok; sleep 30' </dev/null &", pf.display()), Duration::from_secs(10)), cancel).await.unwrap();
        if let Ok(p) = std::fs::read_to_string(&pf).unwrap_or_default().trim().parse::<i32>() { unsafe { libc::kill(-p, libc::SIGKILL); } }
        assert!(matches!(bg.termination, Termination::Exited(_)) && t0.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spam_watchdog_terminates_repetitive_loop_cleanly_without_orphans_and_ignores_unique_output() {
        let _sec = short_seconds(Duration::from_millis(20));
        let dir = std::env::temp_dir().join(format!("omx-spam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pf = dir.join("gc.pid");
        let cancel = Arc::new(CancelToken::default());

        let mut sreq = request("sh", &["-c", "sleep 60 & echo $! > \"$1\"; exec yes 'retrying connection to server'", "--", pf.to_str().unwrap()]);
        (sreq.cwd, sreq.timeout) = (dir.clone(), Duration::from_secs(15));
        let t0 = std::time::Instant::now();
        let out = run_process(sreq, cancel.clone()).await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5) && matches!(out.termination, Termination::Stuck { after_memory_kill: false, .. }));
        let (bytes, sample) = out.spam_loop.unwrap();
        assert!(bytes >= SPAM_MIN_BYTES && sample.contains("retrying connection to server"));
        let gc: libc::pid_t = std::fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(gc, 0) == 0 } && std::time::Instant::now() < end { tokio::time::sleep(Duration::from_millis(10)).await; }
        assert_ne!(unsafe { libc::kill(gc, 0) }, 0);

        let mut ureq = request("sh", &["-c", "awk 'BEGIN{for(i=1;i<=60000;i++) printf \"compile unit %06d/mod_%06d.rs ok\\n\", i, i}'; sleep 0.35; awk 'BEGIN{for(i=60001;i<=120000;i++) printf \"compile unit %06d/mod_%06d.rs ok\\n\", i, i}'"]);
        (ureq.cwd, ureq.timeout) = (dir.clone(), Duration::from_secs(15));
        let uniq = run_process(ureq, cancel).await.unwrap();
        assert!(uniq.spam_loop.is_none() && matches!(uniq.termination, Termination::Exited(s) if s.success()) && uniq.stdout.total_bytes >= SPAM_MIN_BYTES);

        let pat = b"abc".repeat(400);
        let burst = Arc::new(SpamWatch::new(tokio::time::Instant::now() - Duration::from_secs(20), 64 * 1024, Duration::from_secs(15), Duration::from_secs(5)));
        let mut bc = SpamChunker::new(burst.clone());
        for _ in 0..80 { bc.push(&pat); }
        assert!(burst.info().is_none());

        let sust = Arc::new(SpamWatch::new(tokio::time::Instant::now(), 64 * 1024, Duration::from_millis(50), Duration::from_secs(5)));
        let mut sc = SpamChunker::new(sust.clone());
        for _ in 0..40 { sc.push(&pat); }
        tokio::time::sleep(Duration::from_millis(70)).await;
        for _ in 0..40 { sc.push(&pat); }
        assert!(sust.info().is_some());
        // Race-free wait_triggered: registering before notify_waiters never loses wakeup.
        let rw = Arc::new(SpamWatch::new(tokio::time::Instant::now(), 64 * 1024, Duration::from_millis(20), Duration::from_secs(5)));
        let rw2 = rw.clone();
        let waiter = tokio::spawn(async move { rw2.wait_triggered().await; });
        tokio::task::yield_now().await;
        let mut rwc = SpamChunker::new(rw.clone());
        for _ in 0..40 { rwc.push(&pat); }
        tokio::time::sleep(Duration::from_millis(35)).await;
        for _ in 0..40 { rwc.push(&pat); }
        tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("wait_triggered lost wakeup").unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn spawned_child_raises_oom_score_adj_above_parent() {
        let Ok(raw) = std::fs::read_to_string("/proc/self/oom_score_adj") else { return };
        let Ok(parent) = raw.trim().parse::<i32>() else { return };
        if parent >= 1000 { return; }
        let out = run_process(request("cat", &["/proc/self/oom_score_adj"]), Arc::new(CancelToken::default())).await.unwrap();
        let child: i32 = String::from_utf8_lossy(&out.stdout.rendered_bytes()).trim().parse().unwrap();
        assert!(child > parent && child == (parent + 500).min(1000));
    }
}
